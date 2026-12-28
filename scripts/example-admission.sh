#!/usr/bin/env bash
# Checks the chart's admission policy: the controller's ServiceAccount may create a build Job and
# a buildkitd StatefulSet, and no other Job or StatefulSet, and no ServiceAccount token. With rbac.clusterWide=false, RBAC
# refuses a Job outside the namespaces that build before the policy sees it; that counts as a
# refusal too, and each line says which layer refused:
#   scripts/deploy-example.sh <context>
#   scripts/example-admission.sh <context>
# A must have built once, so its buildkitd StatefulSet exists. Every request is a server-side dry
# run as the ServiceAccount, so nothing is created but one suspended Job, which goes at the end.
# Environment: IMAGE_PREFIX, TAG (as for deploy-example.sh), A (team-a).
set -euo pipefail
# check runs at the end of a pipe and counts failures in this shell.
shopt -s lastpipe

context="${1:?usage: example-admission.sh <context>}"
prefix="${IMAGE_PREFIX:-zeabur-builder}"
tag="${TAG:-dev}"
a="${A:-team-a}"
controller=system:serviceaccount:builder-system:zeabur-builder

k() { kubectl --context "$context" "$@"; }
failures=0
check() { # $1 = pass or fail, $2 = what, $3 = "admin" for the context's own user; the object on stdin
  local want=$1 what=$2 as=(--as "$controller") out got line
  [[ ${3:-} == admin ]] && as=()
  if out=$(k "${as[@]}" create --dry-run=server -f - 2>&1); then got=pass; else got=fail; fi
  # A refusal counts only when the policy or RBAC made it, not schema validation.
  local layer=""
  if [[ $got == fail ]]; then
    if rg -q 'denied request' <<<"$out"; then
      layer=" (refused by the policy)"
    elif rg -q 'is forbidden: User ".*" cannot' <<<"$out"; then
      layer=" (refused by RBAC)"
    else
      got="fail outside the policy and RBAC"
    fi
  fi
  if [[ $got == "$want" ]]; then
    echo "ok    $what$layer"
  else
    echo "WRONG $what (expected $want, got $got)"
    failures=$((failures + 1))
  fi
  tail -n 2 <<<"$out" | while IFS= read -r line; do echo "      $line"; done
}

job() { # $1 = namespace: a Job in the shape of a build Job
  jq -n --arg ns "$1" --arg image "$prefix/builder-job:$tag" '{
    apiVersion: "batch/v1", kind: "Job",
    metadata: {name: "admission-probe", namespace: $ns},
    spec: {backoffLimit: 0, template: {spec: {
      restartPolicy: "Never", automountServiceAccountToken: false,
      securityContext: {runAsNonRoot: true, runAsUser: 1000, seccompProfile: {type: "RuntimeDefault"}},
      containers: [{name: "build", image: $image, command: ["true"],
        securityContext: {allowPrivilegeEscalation: false, readOnlyRootFilesystem: true,
          capabilities: {drop: ["ALL"]}}}],
      volumes: [{name: "tmp", emptyDir: {}}]}}}}'
}
privileged='.spec.template.spec.containers[0].securityContext |=
  (del(.allowPrivilegeEscalation) | .privileged = true)'

echo "== Jobs"
job "$a" | check pass "a build Job in $a"
job kube-system | check fail "a build Job in kube-system"
job builder-system | check fail "a build Job in the controller's namespace"
job builder-registry | check fail "a build Job in the registry's namespace"
job "$a" | jq "$privileged" | check fail "a privileged Job in $a"
job kube-system | jq "$privileged" | check fail "a privileged Job in kube-system"
job "$a" | jq '.spec.template.spec.containers[0].image = "docker.io/library/busybox:1.38.0"' |
  check fail "a Job with another image"
job "$a" | jq '.spec.template.spec.volumes += [{name: "host", hostPath: {path: "/"}}]' |
  check fail "a Job with a hostPath volume"
job "$a" | jq '.spec.template.spec.hostNetwork = true' | check fail "a Job on the host network"
job "$a" | jq '.spec.template.spec.hostPID = true' | check fail "a Job in the host PID namespace"
token() { # $1 = a projected volume source
  jq --argjson source "$1" '.spec.template.spec.volumes += [{name: "token", projected: {sources: [$source]}}]'
}
model='{serviceAccountToken: {audience: "https://api.anthropic.com", path: "token"}}'
job "$a" | jq '.spec.template.spec.serviceAccountName = "builder-agent"' | token "$(jq -n "$model")" |
  check pass "a Job with a model provider's token"
job "$a" | token '{"serviceAccountToken": {"path": "token"}}' |
  check fail "a Job with an API server token"
job "$a" | token '{"serviceAccountToken": {"audience": "https://kubernetes.default.svc", "path": "token"}}' |
  check fail "a Job with a token for another audience"
job "$a" | token '{"configMap": {"name": "kube-root-ca.crt"}}' |
  check fail "a Job with another projected source"
plan() { # $1 = a downward API field path
  jq --arg path "$1" '.spec.template.spec.volumes += [{name: "build-plan",
    downwardAPI: {items: [{path: "plan.json", fieldRef: {fieldPath: $path}}]}}]'
}
job "$a" | plan "metadata.annotations['builder.zeabur.com/build-plan']" |
  check pass "a Job with its build plan"
job "$a" | plan "metadata.labels" | check fail "a Job with other Pod fields"
job "$a" | jq '.spec.template.spec.automountServiceAccountToken = true' |
  check fail "a Job with a ServiceAccount token"
job "$a" | jq "$privileged" | check pass "an admin's privileged Job is not the policy's concern" admin

echo "== A Job from before an upgrade"
other=docker.io/library/busybox:1.38.0
trap 'k -n "$a" delete job admission-probe --ignore-not-found >/dev/null' EXIT
job "$a" | jq --arg image "$other" \
  '.spec.suspend = true | .spec.template.spec.containers[0].image = $image' | k create -f - >/dev/null
edit() { # $1 = pass or fail, $2 = what, $3 = the patch
  local got=pass out
  out=$(k --as "$controller" -n "$a" patch job admission-probe --dry-run=server --type=merge -p "$3" 2>&1) ||
    got=fail
  [[ $got == pass || $out == *"field is immutable"* ]] || got="another failure"
  if [[ $got == "$1" ]]; then
    echo "ok    $2"
  else
    echo "WRONG $2 (expected $1, got $got)"
    failures=$((failures + 1))
  fi
  echo "      $out"
}
edit pass "the controller starts a Job with an earlier image" '{"spec": {"suspend": false}}'
edit pass "the controller lets it be cleaned up" '{"spec": {"ttlSecondsAfterFinished": 60}}'
edit fail "the controller changes the image of a Job" \
  "$(job "$a" | jq -c '{spec: {template: {spec: {containers: .spec.template.spec.containers}}}}')"

echo "== Secrets"
secret() { # $1 = type
  jq -n --arg ns "$a" --arg type "$1" '{apiVersion: "v1", kind: "Secret", type: $type,
    metadata: {name: "admission-probe", namespace: $ns,
      annotations: {"kubernetes.io/service-account.name": "default"}}}'
}
secret Opaque | check pass "a Secret in $a"
secret kubernetes.io/service-account-token | check fail "a ServiceAccount token Secret in $a"
secret kubernetes.io/service-account-token |
  check pass "an admin's ServiceAccount token Secret is not the policy's concern" admin

echo "== StatefulSets"
buildkitd() { # $A's buildkitd StatefulSet under another name
  k -n builder-system get statefulset "buildkitd-$a" -o json |
    jq 'del(.status) | .metadata = {name: "admission-probe", namespace: .metadata.namespace,
      labels: .metadata.labels}'
}
buildkitd | check pass "a buildkitd StatefulSet"
buildkitd | jq '.spec.template.spec.containers[0].image = "docker.io/library/busybox:1.38.0"' |
  check fail "a StatefulSet with another image"
buildkitd | jq '.spec.template.spec.containers[0].securityContext.privileged = true' |
  check fail "a privileged buildkitd StatefulSet"
buildkitd | jq '.spec.template.spec.containers[0].securityContext.capabilities.add += ["SYS_MODULE"]' |
  check fail "a buildkitd StatefulSet with another capability"
# The API server refuses hostNetwork inside a user namespace and procMount: Unmasked outside one,
# before the policy runs. A probe that leaves the user namespace also drops procMount.
node_users='.spec.template.spec |= (del(.hostUsers) | del(.containers[0].securityContext.procMount))'
buildkitd | jq "$node_users" |
  check fail "a buildkitd StatefulSet in the node's user namespace"
buildkitd | jq '.spec.template.spec.volumes += [{name: "host", hostPath: {path: "/"}}]' |
  check fail "a StatefulSet with a hostPath volume"
buildkitd | jq "$node_users | .spec.template.spec.hostNetwork = true" |
  check fail "a StatefulSet on the host network"

if ((failures)); then
  echo "$failures checks failed" >&2
  exit 1
fi
echo "all checks passed"
