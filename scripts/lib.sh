# shellcheck shell=bash
# Sourced by the scripts: `cargo` goes through kache when the shell has it.
cargo() {
  if command -v kache >/dev/null; then
    kache cargo -- "$@"
  else
    command cargo "$@"
  fi
}

# The last success stays in lastSuccessfulRun even when the next run fails.
# $1 = namespace, $2 = Build, $3 = BuildRun, or "" for the Build's newest, $4 = archive digest.
build_result() {
  local run
  run=$3
  [[ -n $run ]] || run=$(k -n "$1" get build "$2" -o jsonpath='{.status.lastRun.name}') || return 1
  [[ -n $run ]] || return 0
  k -n "$1" get buildrun "$run" --ignore-not-found -o json |
    jq -r --arg digest "$4" '
      select($digest == "" or .status.source.revision == $digest) |
      .status |
      if .phase == "Succeeded" and .image and .tags[0] and .imageDigest then
        "image \(.image):\(.tags[0])@\(.imageDigest)"
      elif .phase == "Failed" or .phase == "Cancelled" or .phase == "Unknown" then
        "failed \(.reason // .phase): \(.message // "")"
      else empty end'
}

# Asks for one build of what the Build's source holds now.
# $1 = namespace, $2 = Build, $3 = name of the BuildRun, $4 = cache policy, Use when left out.
request_run() {
  k -n "$1" create -f - >/dev/null <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: BuildRun
metadata: {name: "$3", labels: {builder.zeabur.com/build: "$2"}}
spec: {buildRef: "$2", trigger: manual, cachePolicy: ${4:-Use}}
EOF
}

# Uploads a folder for a BuildRun that waits for one, as docs/builds/archive-source.mdx describes:
# the empty config and the layer, then the manifest. Prints the archive's digest.
# $1 = namespace, $2 = BuildRun; stdin = a shell script that makes the folder `app`.
push_archive() {
  local ns=$1 image secret token ca host path push
  k -n "$ns" wait "buildrun/$2" --timeout 60s --for=jsonpath='{.status.reason}'=WaitingForUpload >/dev/null || return 1
  image=$(k -n "$ns" get buildrun "$2" -o jsonpath='{.status.upload.image}') || return 1
  secret=$(k -n "$ns" get buildrun "$2" -o jsonpath='{.status.upload.secretName}') || return 1
  token=$(k -n "$ns" get secret "$secret" -o jsonpath='{.data.token}' | base64 -d) || return 1
  ca=$(k -n builder-system get secret registry-ca -o jsonpath='{.data.ca\.crt}' | base64 -d) || return 1
  host=${image%%/*}
  path=${image#*/}
  push=$({
    echo 'cd /tmp'
    cat
    cat <<'EOF'
printf '%s\n' "$CA" > ca.crt
export CURL_CA_BUNDLE=/tmp/ca.crt
tar -czf app.tar.gz -C app .
printf '{}' > config.json
blob() { # $1 = file; prints its digest
  sum=$(sha256sum "$1")
  digest="sha256:${sum%% *}"
  location=$(curl -fsS -H "$AUTH" -X POST -o /dev/null -w '%header{location}' "$BASE/v2/$REPO/blobs/uploads/")
  case $location in /*) location="$BASE$location" ;; esac
  case $location in *\?*) sep='&' ;; *) sep='?' ;; esac
  curl -fsS -H "$AUTH" -X PUT -H 'Content-Type: application/octet-stream' \
    --data-binary "@$1" "$location${sep}digest=$digest" -o /dev/null
  echo "$digest"
}
config=$(blob config.json)
layer=$(blob app.tar.gz)
size=$(wc -c < app.tar.gz | tr -d ' ')
printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","artifactType":"application/vnd.zeabur.source.v1+tar","config":{"mediaType":"application/vnd.oci.empty.v1+json","digest":"%s","size":2},"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"%s","size":%s}]}' \
  "$config" "$layer" "$size" > manifest.json
curl -fsS -H "$AUTH" -X PUT -H 'Content-Type: application/vnd.oci.image.manifest.v1+json' \
  --data-binary @manifest.json "$BASE/v2/$REPO/manifests/$TAG" -o /dev/null
sum=$(sha256sum manifest.json)
echo "digest=sha256:${sum%% *}"
EOF
  } | k -n "$ns" run archive-push --rm -i --quiet --restart Never \
    --image docker.io/curlimages/curl:8.11.1 --env "AUTH=Authorization: Bearer $token" \
    --env "BASE=https://$host" --env "CA=$ca" \
    --env "REPO=${path%:*}" --env "TAG=${path##*:}" --command -- sh -eu -s) || return 1
  push=${push##*digest=}
  [[ $push =~ ^sha256:[0-9a-f]{64}$ ]] || { echo "the push printed no digest: $push" >&2; return 1; }
  echo "$push"
}

# Waits for a BuildRun to end and prints its image.
# $1 = namespace, $2 = Build, $3 = BuildRun, $4 = seconds to wait.
wait_for_image() {
  local deadline=$(($(date +%s) + $4)) result
  while (($(date +%s) < deadline)); do
    result=$(build_result "$1" "$2" "$3" "") || return 1
    case $result in
      "image "*) echo "${result#image }"; return ;;
      "failed "*) echo "$1/$3 $result" >&2; return 1 ;;
    esac
    sleep 2
  done
  echo "$1/$3: no image after $4s" >&2
  return 1
}

# Starts the Pod `image-check`, which image_config reads the images of some Builds with.
# $1 = namespace, $2... = the Builds
start_image_check() {
  local ns=$1 build repositories=() token ca
  shift
  for build in "$@"; do repositories+=(--repository "$ns/$build"); done
  ca=$(k -n builder-system get secret registry-ca -o jsonpath='{.data.ca\.crt}' | base64 -d) || return 1
  token=$(k -n builder-system exec deploy/zeabur-builder -- /zeabur-builder registry-token \
    "${repositories[@]}" --ttl 1h) || return 1
  k -n "$ns" delete pod image-check --ignore-not-found --grace-period 1 >/dev/null || return 1
  # shellcheck disable=SC2016 # expanded in the Pod
  k -n "$ns" run image-check --restart Never --image docker.io/curlimages/curl:8.11.1 \
    --env "AUTH=Authorization: Bearer $token" --env "CA=$ca" --env CURL_CA_BUNDLE=/tmp/ca.crt \
    --command -- sh -c 'printf "%s\n" "$CA" > /tmp/ca.crt && sleep 3600' >/dev/null || return 1
  k -n "$ns" wait pod/image-check --for=condition=Ready --timeout 120s >/dev/null
}

# Prints an image's config as JSON. $1 = namespace, $2 = <registry>/<repository>:<tag>@<digest>
image_config() {
  local registry=${2%%/*} repository=${2#*/} digest
  repository=${repository%%:*}
  digest=$(registry_get "$1" "$registry/v2/$repository/manifests/${2##*@}" | jq -er .config.digest) || return 1
  registry_get "$1" "$registry/v2/$repository/blobs/$digest"
}
registry_get() { # $1 = namespace, $2 = URL without the scheme
  # shellcheck disable=SC2016 # expanded in the Pod
  k -n "$1" exec image-check -- sh -c \
    'curl -fsSL -H "$AUTH" -H "Accept: application/vnd.oci.image.manifest.v1+json" "https://$0"' "$2"
}
