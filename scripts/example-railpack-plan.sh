#!/usr/bin/env bash
# Checks that Railpack plans every build:
#   scripts/deploy-example.sh <context>
#   scripts/example-railpack-plan.sh <context>
# Uploads a static website as A/planned, then a Procfile with it, then changes a build variable. Each
# sets the start command, which only the plan carries, and an ordinary build must pick it up. Prints
# how long a build takes that changes nothing, for A/planned and A/hello-python.
# Environment: A (team-a), TIMEOUT (600).
set -euo pipefail

context="${1:?usage: example-railpack-plan.sh <context>}"
a="${A:-team-a}"
timeout="${TIMEOUT:-600}"
root="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=scripts/lib.sh
source "$root/scripts/lib.sh"
registry=registry.builder-registry.svc.cluster.local:5000

k() { kubectl --context "$context" "$@"; }
failures=0
ok() { echo "ok    $1"; }
wrong() {
  echo "WRONG $1"
  failures=$((failures + 1))
}
cleanup() {
  k -n "$a" delete build planned --ignore-not-found --wait=false >/dev/null 2>&1 || true
  k -n "$a" delete pod image-check --ignore-not-found --wait=false >/dev/null 2>&1 || true
}
trap cleanup EXIT

apply() { # $1 = spec.env
  k apply -f - >/dev/null <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: Build
metadata: {name: planned, namespace: $a}
spec:
  source: {type: archive}
  builderRef: railpack
  env: $1
EOF
}
wait_for() { # $1 = Build, $2 = BuildRun; prints the image
  local deadline=$(($(date +%s) + timeout)) result
  while (($(date +%s) < deadline)); do
    result=$(build_result "$a" "$1" "$2" "") || return 1
    case $result in
      "image "*) echo "${result#image }"; return ;;
      "failed "*) echo "$a/$2 $result" >&2; return 1 ;;
    esac
    sleep 2
  done
  echo "$a/$2: no image after ${timeout}s" >&2
  return 1
}
run_planned() { # $1 = BuildRun, $2 = the digest of an uploaded archive, or nothing to wait for an upload
  k -n "$a" create -f - >/dev/null <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: BuildRun
metadata: {name: $1, labels: {builder.zeabur.com/build: planned}}
spec: {buildRef: planned, trigger: manual${2:+, revision: "$2"}}
EOF
}
start_command() { # $1 = <repository>:<tag>@<digest>; prints the image's command
  local repository=${1#"$registry/"} digest=${1##*@} config
  repository=${repository%%:*}
  config=$(fetch "$repository/manifests/$digest" | jq -er .config.digest) || return 1
  fetch "$repository/blobs/$config" | jq -er '(.config.Entrypoint // []) + (.config.Cmd // []) | join(" ")'
}
fetch() { # $1 = path below /v2/
  # shellcheck disable=SC2016 # expanded in the Pod
  k -n "$a" exec image-check -- env "AUTH=Authorization: Bearer $token" CURL_CA_BUNDLE=/tmp/ca.crt \
    sh -c 'curl -fsSL -H "$AUTH" -H "Accept: application/vnd.oci.image.manifest.v1+json" "https://$0/v2/$1"' \
    "$registry" "$1"
}
expect() { # $1 = what, $2 = image, $3 = text in the start command
  local command
  command=$(start_command "$2")
  if [[ $command == *"$3"* ]]; then ok "$1: $command"; else wrong "$1, but the image starts $command"; fi
}
times() { # $1 = BuildRun
  k -n "$a" get buildrun "$1" -o json | jq -r '
    def seconds: capture("^(?<whole>[^.Z]+)(?<part>[.][0-9]+)?Z$") |
      (.whole + "Z" | fromdateiso8601) + ("0" + (.part // "") | tonumber);
    .status | "\((.completionTime | seconds) - (.startTime | seconds) | . * 10 | round / 10)s, phases \(.phaseDurations | tojson), plan \(.planSource)"'
}

ca=$(k -n builder-system get secret registry-ca -o jsonpath='{.data.ca\.crt}' | base64 -d)
token=$(k -n builder-system exec deploy/zeabur-builder -- /zeabur-builder registry-token \
  --repository "$a/planned" --ttl 1h)
k -n "$a" run image-check --restart Never --image docker.io/curlimages/curl:8.11.1 \
  --command -- sleep 3600 >/dev/null
k -n "$a" wait pod/image-check --for=condition=Ready --timeout 120s >/dev/null
# shellcheck disable=SC2016 # expanded in the Pod
k -n "$a" exec image-check -- sh -c 'printf "%s\n" "$0" > /tmp/ca.crt' "$ca"

apply '[]'
run_planned planned-1
digest=$(push_archive "$a" planned-1 <<'EOF'
mkdir app && echo hello > app/index.html
EOF
)
image=$(wait_for planned planned-1)
expect "a static website starts its web server" "$image" "caddy run"

echo "== a second build"
id=$(openssl rand -hex 4)
request_run "$a" hello-python "hello-python-$id"
wait_for hello-python "hello-python-$id" >/dev/null
echo "      hello-python: $(times "hello-python-$id")"
run_planned planned-2 "$digest"
wait_for planned planned-2 >/dev/null
echo "      planned: $(times planned-2), after $(times planned-1)"

echo "== changes"
run_planned planned-3
digest=$(push_archive "$a" planned-3 <<'EOF'
mkdir app && echo hello > app/index.html && echo 'web: echo from-the-source' > app/Procfile
EOF
)
image=$(wait_for planned planned-3)
expect "a changed source changes the plan" "$image" from-the-source
apply '[{name: RAILPACK_START_CMD, value: echo from-a-variable}]'
run_planned planned-4 "$digest"
image=$(wait_for planned planned-4)
expect "a changed build variable changes the plan" "$image" from-a-variable

saved=$(k -n "$a" get build planned -o jsonpath='{.status.plan}')
if [[ -z $saved ]]; then ok "the Build records no plan"; else wrong "the Build records the plan $saved"; fi

if ((failures)); then
  echo "$failures checks failed" >&2
  exit 1
fi
echo "all checks passed"
