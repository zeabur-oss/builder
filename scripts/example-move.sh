#!/usr/bin/env bash
# A build whose cache is on a node that cannot take it finishes on another node, on a k3d cluster
# with a server and an agent (scripts/ci/kubernetes.sh):
#   scripts/deploy-example.sh <context> team-b/whoami
#   scripts/example-move.sh <context> one-full|both-full|label
# one-full: the node with the cache has no room.
# both-full: no node has room, so the build waits until the other node has.
# label: the label that builds.nodeSelector names moves to the other node.
# The controller lets go of the cache after 2 minutes.
# Environment: NAMESPACE (team-b), TIMEOUT (600).
set -euo pipefail

usage="usage: example-move.sh <context> one-full|both-full|label"
context="${1:?$usage}"
scenario="${2:?$usage}"
ns="${NAMESPACE:-team-b}"
timeout="${TIMEOUT:-600}"
root="$(cd "$(dirname "$0")/.." && pwd)"
source "$root/scripts/lib.sh"
label=builder.zeabur.com/builds

k() { kubectl --context "$context" "$@"; }
fail() {
  echo "$1" >&2
  k get node,pod -A -o wide >&2
  k -n builder-system get statefulset,pvc >&2
  k -n "$ns" get buildrun -o yaml >&2
  exit 1
}
# $1 = what did not happen, then a command to repeat until it succeeds.
until_true() {
  local message=$1 deadline=$(($(date +%s) + timeout))
  shift
  until "$@"; do
    (($(date +%s) < deadline)) || fail "$message"
    sleep 3
  done
}

# Takes the memory of the node $1: Pods of 1Gi until one does not fit, then small ones for the rest.
fill() {
  local kib
  kib=$(k get node "$1" -o jsonpath='{.status.allocatable.memory}' | sed 's/Ki$//')
  filler "$1" big 1Gi $((kib / 1048576 + 1))
  filler "$1" small 200Mi 12
}
# Pods on the node $1, named $2, that request $3 of memory each, $4 of them. Returns once one waits.
filler() {
  k apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: fill-$1-$2, namespace: $ns, labels: {fill: $1}}
spec:
  replicas: $4
  selector: {matchLabels: {fill: $1-$2}}
  template:
    metadata: {labels: {fill: $1-$2}}
    spec:
      nodeSelector: {kubernetes.io/hostname: $1}
      tolerations: [{operator: Exists}]
      terminationGracePeriodSeconds: 0
      containers:
        - {name: pause, image: registry.k8s.io/pause:3.10, resources: {requests: {memory: $3}}}
YAML
  until_true "$1 still has room for a Pod of $3" is_full "$1-$2"
}
is_full() {
  k -n "$ns" get pod -l "fill=$1" -o json |
    jq -e 'any(.items[].status.conditions[]?; .reason == "Unschedulable")' >/dev/null
}
empty() { k -n "$ns" delete deployment -l "fill=$1" --cascade=foreground --wait >/dev/null; }

run_field() { k -n "$ns" get buildrun "$1" -o jsonpath="{.status.$2}"; }
finished() {
  case $(run_field "$1" phase) in
    Succeeded) ;;
    Failed | Cancelled) fail "$ns/$1 failed: $(run_field "$1" reason): $(run_field "$1" message)" ;;
    *) return 1 ;;
  esac
}
cache_dropped() {
  k -n "$ns" get events.events.k8s.io -o json |
    jq -e --arg run "$1" 'any(.items[]; .reason == "CacheDropped" and .regarding.name == $run)' >/dev/null
}
stop_buildkitd() {
  k -n builder-system scale statefulset "buildkitd-$ns" --replicas 0 >/dev/null
  k -n builder-system wait --for=delete "pod/buildkitd-$ns-0" --timeout 120s >/dev/null
}
# Waits for the BuildRun $1 and checks that it ran on the node $2.
builds_on() {
  until_true "$ns/$1 did not finish within ${timeout}s" finished "$1"
  [[ $(run_field "$1" node) == "$2" ]] || fail "$ns/$1 ran on $(run_field "$1" node), not on $2"
}

suffix=$(openssl rand -hex 3)
run="move-$suffix"
first=$(k -n "$ns" get buildrun -o json |
  jq -r '[.items[].status | select(.node)] | sort_by(.startTime) | last.node // empty')
other=$(k get node -o name | sed 's|^node/||' | grep -vxF "$first")
[[ -n $first && -n $other && $other != *$'\n'* ]] || fail "expected two nodes, one with a build of $ns"

if [[ $scenario == label ]]; then
  k label node "$first" "$label=true" >/dev/null
  helm --kube-context "$context" -n builder-system upgrade builder "$root/deploy/chart" \
    --reuse-values --set-json "builds={\"nodeSelector\":{\"$label\":\"true\"}}" >/dev/null
  k -n builder-system rollout status deployment/zeabur-builder --timeout 120s
fi

# A cache on $first with the current settings, and no buildkitd. A running one keeps old settings.
stop_buildkitd
k cordon "$other" >/dev/null
request_run "$ns" whoami "first-$suffix"
builds_on "first-$suffix" "$first"
stop_buildkitd
k uncordon "$other" >/dev/null

case $scenario in
  one-full) fill "$first" ;;
  both-full)
    fill "$first"
    fill "$other"
    ;;
  label)
    k label node "$first" "$label-" >/dev/null
    k label node "$other" "$label=true" >/dev/null
    ;;
  *) fail "$usage" ;;
esac
request_run "$ns" whoami "$run"
until_true "$ns/$run still waits for the node with its cache" cache_dropped "$run"
if [[ $scenario == both-full ]]; then
  sleep 30
  [[ $(run_field "$run" phase) == Pending ]] || fail "$ns/$run does not wait, and no node has room"
  empty "$other"
fi
builds_on "$run" "$other"
empty "$first"
echo "ok    $scenario: $ns/$run left its cache on $first and ran on $other"
