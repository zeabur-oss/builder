#!/usr/bin/env bash
# Checks which Dockerfile the `agent` builder builds with, and when it calls the model:
#   scripts/deploy-example.sh <context>
#   scripts/example-agent-plan.sh <context>
# The model is a Pod that answers every request with the next Dockerfile and counts the requests, so
# no build needs a real key. Each Dockerfile sets a label that says where it came from.
# Environment: A (team-a), TIMEOUT (600).
set -euo pipefail

context="${1:?usage: example-agent-plan.sh <context>}"
a="${A:-team-a}"
timeout="${TIMEOUT:-600}"
root="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=scripts/lib.sh
source "$root/scripts/lib.sh"

k() { kubectl --context "$context" "$@"; }
failures=0
ok() { echo "ok    $1"; }
wrong() {
  echo "WRONG $1"
  failures=$((failures + 1))
}
cleanup() {
  k -n "$a" delete build written committed --ignore-not-found --wait=false >/dev/null 2>&1 || true
  k -n "$a" delete pod,service,configmap,secret -l app=fake-model --ignore-not-found --wait=false >/dev/null 2>&1 || true
  k -n "$a" delete pod image-check --ignore-not-found --wait=false >/dev/null 2>&1 || true
  k delete clusterbuilder fake-agent --ignore-not-found --wait=false >/dev/null 2>&1 || true
}
trap cleanup EXIT

start_model() {
  k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: ConfigMap
metadata: {name: fake-model, namespace: $a, labels: {app: fake-model}}
data:
  # One reply with both tool calls: build this Dockerfile, then finish.
  model: |
    #!/bin/sh
    cat > /dev/null
    echo call >> /tmp/calls
    n=\$(wc -l < /tmp/calls | tr -d ' ')
    printf 'Content-Type: application/json\r\n\r\n'
    cat <<JSON
    {"id":"reply-\$n","object":"chat.completion","created":0,"model":"fake","choices":[{"index":0,
    "finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[
    {"id":"build-\$n","type":"function","function":{"name":"build","arguments":
    "{\\\\"dockerfile\\\\":\\\\"FROM docker.io/library/busybox:1.38.0\\\\\\\\nLABEL from=model-\$n\\\\\\\\nCOPY . /app\\\\\\\\nUSER 1000\\\\\\\\n\\\\",\\\\"facts\\\\":\\\\"none\\\\"}"}},
    {"id":"finish-\$n","type":"function","function":{"name":"finish","arguments":"{\\\\"language\\\\":\\\\"none\\\\"}"}}]}}],
    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}
    JSON
---
apiVersion: v1
kind: Pod
metadata: {name: fake-model, namespace: $a, labels: {app: fake-model}}
spec:
  containers:
    - name: httpd
      image: docker.io/library/busybox:1.38.0
      command: [sh, -c, "touch /tmp/calls && exec httpd -f -p 8080 -h /www"]
      readinessProbe: {tcpSocket: {port: 8080}}
      volumeMounts: [{name: cgi, mountPath: /www/cgi-bin}]
  volumes: [{name: cgi, configMap: {name: fake-model, defaultMode: 0755}}]
---
apiVersion: v1
kind: Service
metadata: {name: fake-model, namespace: $a, labels: {app: fake-model}}
spec: {selector: {app: fake-model}, ports: [{port: 8080}]}
---
apiVersion: builder.zeabur.com/v1alpha1
kind: ClusterBuilder
metadata: {name: fake-agent}
spec:
  type: agent
  agent:
    model:
      provider: llamacpp
      model: fake
      baseUrl: http://fake-model.$a.svc.cluster.local:8080/cgi-bin/model
      auth: {type: apiKey, apiKey: {name: fake-model, key: key}}
  frontend: {type: dockerfile.v0}
EOF
  k -n "$a" wait pod/fake-model --for=condition=Ready --timeout 120s >/dev/null
}
create_key() {
  k apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Secret
metadata: {name: fake-model, namespace: $a, labels: {app: fake-model}}
stringData: {key: not-a-key}
EOF
}
apply() { # $1 = Build, $2 = more of spec.source, $3 = spec.env
  # Suspended, so that only the runs made here call the model.
  k apply -f - >/dev/null <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: Build
metadata: {name: $1, namespace: $a}
spec:
  source: {type: archive$2}
  builderRef: fake-agent
  suspend: true
  env: $3
EOF
}
start_run() { # $1 = Build, $2 = BuildRun, $3 = the digest of an uploaded archive, or nothing to wait for an upload
  k -n "$a" create -f - >/dev/null <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: BuildRun
metadata: {name: $2, labels: {builder.zeabur.com/build: $1}}
spec: {buildRef: $1, trigger: manual${3:+, revision: "$3"}}
EOF
}
upload() { # $1 = BuildRun, $2 = the label of the root's Dockerfile, or nothing for none; prints the digest
  {
    echo 'mkdir -p app/web && echo hello > app/hello.txt && echo web > app/web/hello.txt'
    [[ -z ${2:-} ]] ||
      echo "{ echo FROM docker.io/library/busybox:1.38.0; echo LABEL from=$2; echo USER 1000; } > app/Dockerfile"
  } | push_archive "$a" "$1"
}
expect() { # $1 = what, $2 = Build, $3 = BuildRun, $4 = the label, $5 = the source in status.plan, $6 = all model calls so far
  local image got want="$4, $5, $6 model calls"
  image=$(wait_for_image "$a" "$2" "$3" "$timeout") || { wrong "$1: no image"; return; }
  got=$(image_config "$a" "$image" | jq -r '.config.Labels.from')
  got+=", $(k -n "$a" get buildrun "$3" -o jsonpath='{.status.plan.dockerfile}')"
  got+=", $(k -n "$a" exec fake-model -- sh -c 'wc -l < /tmp/calls' | tr -d ' ') model calls"
  if [[ $got == "$want" ]]; then ok "$1: $got"; else wrong "$1: $got; expected $want"; fi
}

start_model
create_key
start_image_check "$a" written committed

echo "== the model writes the Dockerfile"
apply written '' '[]'
start_run written written-1
none=$(upload written-1)
expect "a source without a Dockerfile" written written-1 model-1 agent 1
apply committed '' '[]'
start_run committed committed-1
upload committed-1 committed-1 >/dev/null
expect "a source with a Dockerfile" committed committed-1 committed-1 repository 1

echo "== without the model key"
k -n "$a" delete secret fake-model >/dev/null
start_run written written-2 "$none"
expect "nothing changed" written written-2 model-1 previous 1
apply written '' '[{name: GREETING, value: hello}]'
start_run written written-3 "$none"
expect "a changed build variable" written written-3 model-1 previous 1
start_run written written-4
upload written-4 added >/dev/null
expect "an added Dockerfile" written written-4 added repository 1
start_run written written-5
upload written-5 edited >/dev/null
expect "the added Dockerfile, edited" written written-5 edited repository 1
start_run written written-6 "$none"
expect "the added Dockerfile, removed" written written-6 model-1 previous 1
start_run committed committed-2
upload committed-2 committed-2 >/dev/null
expect "the first Dockerfile, edited" committed committed-2 committed-2 repository 1

echo "== another root directory"
apply written ', contextDir: web' '[]'
start_run written written-7 "$none"
if k -n "$a" wait buildrun/written-7 --timeout 60s \
  --for 'jsonpath={.status.reason}=ModelKeyMissing' >/dev/null 2>&1; then
  ok "the run waits for the model key: $(k -n "$a" get buildrun written-7 -o jsonpath='{.status.message}')"
else
  wrong "the run does not wait for the model key"
fi
create_key
expect "a changed root directory" written written-7 model-2 agent 2
start_run written written-8 "$none"
expect "the same root directory again" written written-8 model-2 previous 2

if ((failures)); then
  echo "$failures checks failed" >&2
  exit 1
fi
echo "all checks passed"
