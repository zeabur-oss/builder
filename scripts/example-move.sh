#!/usr/bin/env bash
# Builds whose cache is on a node that cannot take them, on a k3d cluster with a server and an
# agent (scripts/ci/kubernetes.sh):
#   scripts/deploy-example.sh <context> team-b/whoami
#   scripts/example-move.sh <context>
# 1. No node has room: the build waits and the cache stays, also after the controller looked for
#    room elsewhere.
# 2. The other node gets room: the build moves there with an empty cache.
# 3. The label that builds.nodeSelector names moves to the first node: the next build follows it.
# The controller waits 2 minutes before it looks for room elsewhere.
# Environment: NAMESPACE (team-b), TIMEOUT (600).
set -euo pipefail

context="${1:?usage: example-move.sh <context>}"
ns="${NAMESPACE:-team-b}"
timeout="${TIMEOUT:-600}"
root="$(cd "$(dirname "$0")/.." && pwd)"
source "$root/scripts/lib.sh"
claim="cache-buildkitd-$ns-0"
label=builder.zeabur.com/builds

k() { kubectl --context "$context" "$@"; }
fail() {
  echo "$1" >&2
  k get node,pod -A -o wide >&2
  k -n builder-system get statefulset,pvc >&2
  k -n "$ns" get buildrun -o yaml >&2
  exit 1
}
# $1 = message, then a command to repeat until it succeeds.
until_true() {
  local message=$1 deadline=$(($(date +%s) + timeout))
  shift
  until "$@"; do
    (($(date +%s) < deadline)) || fail "$message"
    sleep 3
  done
}

# Takes the memory of the node $1: Pods of 1Gi, then small ones for what is left. The Pods that do
# not fit wait, and take what another Pod gives back.
fill() {
  local gib
  gib=$(k get node "$1" -o jsonpath='{.status.allocatable.memory}' | sed 's/Ki$//')
  filler "$1" big 1Gi $((gib / 1048576 + 1))
  filler "$1" small 200Mi 6
}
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
}
is_full() {
  k -n "$ns" get pod -l "fill=$1-small" -o json |
    jq -e 'any(.items[].status.conditions[]?; .reason == "Unschedulable")' >/dev/null
}
empty() { k -n "$ns" delete deployment -l "fill=$1" --cascade=foreground --wait >/dev/null; }

stop_daemon() {
  k -n builder-system scale statefulset "buildkitd-$ns" --replicas 0 >/dev/null
  k -n builder-system wait --for=delete "pod/buildkitd-$ns-0" --timeout 120s >/dev/null
}
cache() { k -n builder-system get pvc "$claim" -o jsonpath='{.metadata.uid}'; }
run_field() { k -n "$ns" get buildrun "$1" -o jsonpath="{.status.$2}"; }
waits_for_room() { [[ $(run_field "$1" reason) == InsufficientResources ]]; }
room_pod() {
  k -n builder-system get pod -l "app.kubernetes.io/name=buildkit-room,builder.zeabur.com/namespace=$ns" -o name
}
looks_for_room() { [[ -n $(room_pod) ]]; }
no_room_pod() { [[ -z $(room_pod) ]]; }
finished() {
  case $(run_field "$1" phase) in
    Succeeded) ;;
    Failed | Cancelled) fail "$ns/$1 failed: $(run_field "$1" reason): $(run_field "$1" message)" ;;
    *) return 1 ;;
  esac
}
# The BuildRun $1 ran on the node $2 after a build on the node $3, with another cache than $4.
moved() {
  until_true "$ns/$1 did not finish on $2 within ${timeout}s" finished "$1"
  [[ $(run_field "$1" node) == "$2" && $(run_field "$1" movedFrom) == "$3" ]] ||
    fail "$ns/$1 says node $(run_field "$1" node), moved from $(run_field "$1" movedFrom), not $2 from $3"
  [[ $(cache) != "$4" ]] || fail "$claim is still the one of $3"
  until_true "$ns still holds room on another node" no_room_pod
  echo "ok    $ns/$1 moved from $3 to $2"
}

suffix=$(openssl rand -hex 3)
first=$(k -n "$ns" get buildrun -o jsonpath='{.items[0].status.node}')
other=$(k get node -o name | sed 's|^node/||' | grep -vxF "$first")
[[ -n $first && -n $other && $other != *$'\n'* ]] || fail "expected two nodes, one with a build of $ns"
k uncordon "$other" >/dev/null

echo "--- no node has room"
before=$(cache)
stop_daemon
fill "$first"
fill "$other"
until_true "$first is not full" is_full "$first"
until_true "$other is not full" is_full "$other"
request_run "$ns" whoami "move-$suffix"
until_true "the build does not wait for room" waits_for_room "move-$suffix"
until_true "the controller does not look for room elsewhere" looks_for_room
# Longer than the minute after which the controller looks at the run again.
sleep 75
waits_for_room "move-$suffix" || fail "the build does not wait any more"
[[ $(cache) == "$before" ]] || fail "the cache is gone, and no node has room"
echo "ok    $ns/move-$suffix waits, and its cache stays: $(run_field "move-$suffix" message)"

echo "--- $other gets room"
empty "$other"
moved "move-$suffix" "$other" "$first" "$before"
empty "$first"

echo "--- the label for builds moves from $other to $first"
k label node "$other" "$label=true" >/dev/null
helm --kube-context "$context" -n builder-system upgrade builder "$root/deploy/chart" --reuse-values \
  --set-json "builds={\"nodeSelector\":{\"$label\":\"true\"}}" >/dev/null
k -n builder-system rollout status deployment/zeabur-builder --timeout 120s
stop_daemon
request_run "$ns" whoami "labelled-$suffix"
until_true "$ns/labelled-$suffix did not finish within ${timeout}s" finished "labelled-$suffix"
[[ $(run_field "labelled-$suffix" node) == "$other" ]] || fail "$ns/labelled-$suffix did not run on $other"
before=$(cache)
stop_daemon
k label node "$other" "$label-" >/dev/null
k label node "$first" "$label=true" >/dev/null
request_run "$ns" whoami "follows-$suffix"
moved "follows-$suffix" "$first" "$other" "$before"
