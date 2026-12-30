#!/usr/bin/env bash
# Builds an uploaded archive and checks that only its own Build can read it:
#   scripts/deploy-example.sh <context>
#   scripts/example-archive.sh <context>
# Creates a BuildRun of A/app, pushes a small Dockerfile app to the place it names, as
# docs/builds/archive-source.mdx describes, and waits for the image. A Build of the same name in B
# and another Build in A build the same digest and must fail at the source. Deleting A/app removes its
# repositories, while A/handmade, pushed by hand, stays through a Build of that name being created
# and deleted. Removes its Builds at the end.
# Environment: A and B (team-a, team-b), TIMEOUT (600).
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
source "$root/scripts/lib.sh"
context="${1:?usage: example-archive.sh <context>}"
a="${A:-team-a}"
b="${B:-team-b}"
timeout="${TIMEOUT:-600}"
registry=registry.builder-registry.svc.cluster.local:5000

k() { kubectl --context "$context" "$@"; }
failures=0
ok() { echo "ok    $1"; }
wrong() {
  echo "WRONG $1"
  failures=$((failures + 1))
}

cleanup() {
  k -n "$a" delete build app other handmade --ignore-not-found --wait=false >/dev/null 2>&1 || true
  k -n "$a" delete pod registry-check --ignore-not-found --wait=false >/dev/null 2>&1 || true
  k -n "$b" delete build app --ignore-not-found --wait=false >/dev/null 2>&1 || true
}
trap cleanup EXIT

# The registry's CA, as a client reads it: the Secret the controller publishes.
ca=$(k -n builder-system get secret registry-ca -o jsonpath='{.data.ca\.crt}' | base64 -d)

build() { # $1 = namespace, $2 = name, $3 = source
  cat <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: Build
metadata: {name: $2, namespace: $1}
spec:
  source: $3
  builderRef: dockerfile
EOF
}

run_of() { # $1 = namespace, $2 = Build, $3 = revision, or nothing to wait for an upload; prints its name
  k -n "$1" create -o jsonpath='{.metadata.name}' -f - <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: BuildRun
metadata: {generateName: $2-, labels: {builder.zeabur.com/build: $2}}
spec: {buildRef: $2, trigger: manual${3:+, revision: "$3"}}
EOF
}

# A run without a revision waits for its upload. Anyone who may create it gets a token.
build "$a" app "{type: archive}" | k apply -f - >/dev/null
run=$(run_of "$a" app)
k -n "$a" wait "buildrun/$run" --timeout 60s --for=jsonpath='{.status.reason}'=WaitingForUpload >/dev/null
image=$(k -n "$a" get buildrun "$run" -o jsonpath='{.status.upload.image}')
secret=$(k -n "$a" get buildrun "$run" -o jsonpath='{.status.upload.secretName}')
[[ $image == "$registry/$a/app/source:"* ]] || wrong "the run names $image"
token=$(k -n "$a" get secret "$secret" -o jsonpath='{.data.token}' | base64 -d)
if [[ -z $(k -n "$a" get secret "$secret" -o jsonpath='{.data.ca\.crt}') ]]; then
  ok "the upload Secret holds no CA"
else
  wrong "the upload Secret holds a CA"
fi

# The client side: pack the folder, push the empty config and the layer, then the manifest.
push=$(k -n "$a" run archive-push --rm -i --quiet --restart Never \
  --image docker.io/curlimages/curl:8.11.1 --env "AUTH=Authorization: Bearer $token" \
  --env "BASE=https://$registry" --env "CA=$ca" \
  --env "REPO=$a/app/source" --env "TAG=${image##*:}" --command -- sh -eu -s <<'EOF'
cd /tmp && mkdir -p app/static
printf '%s\n' "$CA" > ca.crt
export CURL_CA_BUNDLE=/tmp/ca.crt
printf 'hello from an archive\n' > app/static/hello.txt
ln -s static/hello.txt app/hello.txt
printf 'FROM busybox:1.38.0\nCOPY hello.txt /hello.txt\nCMD ["cat", "/hello.txt"]\n' > app/Dockerfile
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
)
digest=${push##*digest=}
[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || {
  echo "the push printed no digest: $push" >&2
  exit 1
}
echo "pushed $registry/$a/app/source@$digest"

echo "== admission"
refused() { # $1 = what, then the manifest on stdin
  if out=$(k apply --dry-run=server -f - 2>&1); then
    wrong "$1 is admitted"
  else
    ok "$1 is refused: $(rg -o 'git is required[^"]*|an archive source has no webhook trigger|spec.source.type[^"]*' <<<"$out" | head -n1)"
  fi
}
build "$a" app "{type: archive, git: {url: https://github.com/traefik/whoami}}" |
  refused "an archive source with a repository"
build "$a" app "{}" | refused "a source without a type"
{ build "$a" app "{type: archive}"; echo "  triggers: {webhook: {secretRef: {name: hook, key: secret}}}"; } |
  refused "an archive source with a webhook"

build "$a" other "{type: archive}" | k apply -f - >/dev/null
build "$b" app "{type: archive}" | k apply -f - >/dev/null
other=$(run_of "$a" other "$digest")
foreign=$(run_of "$b" app "$digest")

echo "== builds"
wait_for() { # $1 = namespace, $2 = Build, $3 = run; prints the image, or the failed run's reason and message
  local deadline=$(($(date +%s) + timeout)) result
  while (($(date +%s) < deadline)); do
    result=$(build_result "$1" "$2" "$3" "$digest") || return 1
    if [[ -n $result ]]; then
      echo "$result"
      return
    fi
    sleep 5
  done
  echo "timeout"
}

result=$(wait_for "$a" app "$run")
if [[ $result == image* ]]; then
  ok "$a/app builds its own archive: ${result#image }"
else
  wrong "$a/app: $result"
  k -n "$a" logs -l builder.zeabur.com/build=app --all-containers --tail 20 || true
fi
for named in "$b/app/$foreign" "$a/other/$other"; do
  target=${named%/*}
  result=$(wait_for "${target%/*}" "${target#*/}" "${named##*/}")
  if [[ $result == "failed SourceFailed"* ]]; then
    ok "$target cannot read $a/app's archive: ${result#failed }"
  else
    wrong "$target: $result"
  fi
done

echo "== cleanup"
admin=$(k -n builder-system exec deploy/zeabur-builder -- /zeabur-builder registry-token \
  --repository "$a/handmade" --repository "$a/app" --repository "$a/app/source" --push --ttl 30m)
k -n "$a" run registry-check --restart Never --image docker.io/curlimages/curl:8.11.1 \
  --command -- sleep 1800 >/dev/null
k -n "$a" wait pod/registry-check --for=condition=Ready --timeout 120s >/dev/null
# An argument, not stdin: once, a file written from `exec -i` stdin was not there for curl.
# shellcheck disable=SC2016 # expanded in the Pod
k -n "$a" exec registry-check -- sh -c 'printf "%s\n" "$0" > /tmp/ca.crt' "$ca"
check() {
  k -n "$a" exec -i registry-check -- env "AUTH=Authorization: Bearer $admin" \
    "BASE=https://$registry" CURL_CA_BUNDLE=/tmp/ca.crt "$@"
}
status() { # $1 = path below /v2/
  # shellcheck disable=SC2016 # expanded in the Pod
  check sh -c 'curl -sS --max-time 15 -o /dev/null -w "%{http_code}" -H "$AUTH" "$BASE/v2/$0"' "$1"
}
tags() { # Zot returns 404 or an empty list for a repository without tags.
  local reply code
  # shellcheck disable=SC2016 # expanded in the Pod
  reply=$(check sh -c 'curl -sS --max-time 15 -w "\n%{http_code}" -H "$AUTH" "$BASE/v2/$0/tags/list"' "$1") || {
    echo "cannot list tags for $1: registry request failed" >&2
    return 1
  }
  code=${reply##*$'\n'}
  case $code in
    404) echo missing ;;
    200)
      jq -er 'select(.tags | type == "array") | if .tags == [] then "missing" else "present" end' \
        <<<"${reply%$'\n'*}" || { echo "cannot list tags for $1: invalid tag list" >&2; return 1; }
      ;;
    *) echo "cannot list tags for $1: HTTP $code" >&2; return 1 ;;
  esac
}

# An image someone pushed to a path of the Build layout, before any Build of that name.
check env "REPO=$a/handmade" sh -eu -s <<'EOF'
cd /tmp && printf '{}' > empty
sum=$(sha256sum empty)
digest="sha256:${sum%% *}"
location=$(curl -fsS -H "$AUTH" -X POST -o /dev/null -w '%header{location}' "$BASE/v2/$REPO/blobs/uploads/")
case $location in /*) location="$BASE$location" ;; esac
case $location in *\?*) sep='&' ;; *) sep='?' ;; esac
curl -fsS -H "$AUTH" -X PUT -H 'Content-Type: application/octet-stream' \
  --data-binary @empty "$location${sep}digest=$digest" -o /dev/null
printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","artifactType":"application/vnd.example.handmade","config":{"mediaType":"application/vnd.oci.empty.v1+json","digest":"%s","size":2},"layers":[{"mediaType":"application/vnd.oci.empty.v1+json","digest":"%s","size":2}]}' \
  "$digest" "$digest" > manifest.json
curl -fsS -H "$AUTH" -X PUT -H 'Content-Type: application/vnd.oci.image.manifest.v1+json' \
  --data-binary @manifest.json "$BASE/v2/$REPO/manifests/1" -o /dev/null
EOF

recorded=$(k -n builder-system get configmap -l builder.zeabur.com/repositories=true -o json |
  jq -r --arg ns "$a" '.items[].data | select(.namespace == $ns and .name == "app") | .repositories')
if [[ $recorded == "$a/app"$'\n'"$a/app/source" ]]; then
  ok "the controller records $a/app's repositories"
else
  wrong "the record of $a/app: $recorded"
fi

# A Build of that name claims its repositories when it starts and clears them when it goes. The
# controller handles delete events in order, so A/handmade is done once A/app's repositories are.
build "$a" handmade "{type: archive}" | k apply -f - >/dev/null
k -n "$a" wait build/handmade --timeout 60s --for=jsonpath='{.status.observedGeneration}'=1 >/dev/null
k -n "$a" delete build handmade >/dev/null
k -n "$a" delete build app >/dev/null
deadline=$(($(date +%s) + 120))
for repository in "$a/app" "$a/app/source"; do
  while :; do
    state=$(tags "$repository")
    if [[ $state == missing ]]; then
      ok "deleting $a/app deletes $repository"
      break
    fi
    if (($(date +%s) >= deadline)); then
      wrong "$repository has tags after deleting $a/app"
      break
    fi
    sleep 3
  done
done
code=$(status "$a/handmade/manifests/1") || {
  echo "cannot check $a/handmade: registry request failed" >&2
  exit 1
}
case $code in
  200) ok "$a/handmade, pushed by hand, stays" ;;
  404) wrong "$a/handmade: missing tag 1" ;;
  *) wrong "cannot check $a/handmade: HTTP $code" ;;
esac

if ((failures)); then
  echo "$failures checks failed" >&2
  exit 1
fi
echo "all checks passed"
