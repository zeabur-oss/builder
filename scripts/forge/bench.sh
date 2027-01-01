#!/usr/bin/env bash
# Measures BuildKit and Kiri Forge on a k3d cluster with one project: $1 is small, go or compile.
# In each of three rounds both engines start with an empty cache in a namespace of their own, and
# build the project for the first time, again unchanged, and with one file changed. BuildKit also
# builds it unchanged with its buildkitd stopped. One line `RESULT` of JSON per build.
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/lib.sh

project=${1:?usage: bench.sh small|go|compile}
rounds=${ROUNDS:-3}
cpu='' memory=''
case $project in
  small) repo=https://github.com/dockersamples/helloworld-demo-node
    before=20ec0f1847af087c0fbb6e11447db9ee7303f220 after=28af718348d2ab9447d2029373fff0950588183f ;;
  go) repo=https://github.com/traefik/whoami
    before=b49779da6892cf6838b3452d436136a63539958d after=7e57190724ca7c0a74aa7f878b6cefe13b11994f ;;
  compile) repo=https://github.com/TwiN/gatus cpu=2 memory=4Gi
    before=adc07198daf2178cddef4d1b50879f950cc5d5f6 after=59a938602b80ba6a928b4d0a22888207e2965322 ;;
  *) echo "no project $project" >&2; exit 1 ;;
esac
artifacts=${CI_ARTIFACTS:-target/ci/artifacts}
mkdir -p "$artifacts" target/ci
export KUBECONFIG=$PWD/target/ci/kubeconfig
node=k3d-zeabur-builder-server-0
k() { kubectl "$@"; }

trap 'k3d cluster delete zeabur-builder >/dev/null 2>&1 || true' EXIT
k3d cluster create zeabur-builder --image rancher/k3s:v1.37.4-k3s1 --no-lb --wait --timeout 300s \
  --registry-create zeabur-builder-registry
ZEABUR_BUILDER_PROFILE=ci ./scripts/build-images.sh zeabur-builder ci
IMAGE_PREFIX=$(./scripts/push-images.sh zeabur-builder-registry zeabur-builder ci forge)
export IMAGE_PREFIX
TAG=forge ./scripts/deploy-example.sh k3d-zeabur-builder team-a/whoami
k delete build -A --all --wait=true --timeout=120s
nproc; free -m; grep -m1 'model name' /proc/cpuinfo; uname -r

# The memory of every Pod on the node, three times a second: name of its cgroup, anonymous, all.
docker exec -d "$node" sh -c 'while :; do
  for pod in $(find /sys/fs/cgroup -type d -name "*pod*[-_]*" 2>/dev/null); do
    [ -e "$pod/memory.current" ] || continue
    echo "${pod##*/} $(awk "/^anon /{print \$2}" "$pod/memory.stat") $(cat "$pod/memory.current")"
  done >>/tmp/memory.log 2>/dev/null
  sleep 0.3
done'

# $1 = Pod uid, $2 = first line of the log: the peaks in MiB, anonymous and all, as JSON.
peaks() {
  docker exec "$node" tail -n "+$2" /tmp/memory.log | tr _ - |
    awk -v uid="$1" 'index($1, uid) { if ($2 > a) a = $2; if ($3 > c) c = $3 }
      END { printf "[%d,%d]", a / 1048576, c / 1048576 }'
}

engine() {
  local args='"--buildkitd-cache-size=10Gi","--buildkitd-idle=30m"'
  [[ $1 != forge ]] || args+=',"--forge"'
  helm upgrade builder deploy/chart -n builder-system --reuse-values \
    --set-json "extraArgs=[$args]" >/dev/null
  k -n builder-system rollout status deployment/zeabur-builder --timeout 120s >/dev/null
  # The chart allows no Job with the rights Forge needs.
  [[ $1 != forge ]] ||
    k delete validatingadmissionpolicybinding builder-zeabur-builder-jobs --ignore-not-found
}

buildkitd() { k -n builder-system get "$1" -o name | grep -- "buildkitd-$ns" | head -n 1 || true; }

# $1 = engine, $2 = round, $3 = scenario, $4 = revision. The namespace is $ns.
build() {
  local run="$3-$RANDOM" from start end phase pod uid daemon peak_job peak_daemon='[0,0]' disk
  from=$(docker exec "$node" sh -c 'wc -l </tmp/memory.log')
  start=$(date +%s%N)
  k -n "$ns" create -f - >/dev/null <<YAML
apiVersion: builder.zeabur.com/v1alpha1
kind: BuildRun
metadata: {name: $run, labels: {builder.zeabur.com/build: app}}
spec: {buildRef: app, trigger: manual, revision: $4}
YAML
  while :; do
    phase=$(k -n "$ns" get buildrun "$run" -o jsonpath='{.status.phase}')
    [[ $phase != Succeeded && $phase != Failed && $phase != Cancelled ]] || break
    (($(date +%s%N) - start < 1500000000000)) || { phase=Timeout; break; }
    sleep 0.3
  done
  end=$(date +%s%N)
  pod=$(k -n "$ns" get pod -l "builder.zeabur.com/buildrun=$run" -o name | head -n 1)
  [[ -z $pod ]] || k -n "$ns" logs "$pod" --all-containers --timestamps \
    >"$artifacts/$1-$2-$3.log" 2>&1 || true
  if [[ $phase != Succeeded ]]; then
    k -n "$ns" get buildrun "$run" -o yaml
    k -n "$ns" describe job,pod
    k get events -A --sort-by=.lastTimestamp | tail -n 30
    tail -n 60 "$artifacts/$1-$2-$3.log" || true
    return 1
  fi
  uid=$(k -n "$ns" get "$pod" -o jsonpath='{.metadata.uid}')
  peak_job=$(peaks "$uid" "$from")
  daemon=$(buildkitd pod)
  [[ -z $daemon ]] || peak_daemon=$(peaks \
    "$(k -n builder-system get "$daemon" -o jsonpath='{.metadata.uid}')" "$from")
  disk=$(docker exec "$node" sh -c "du -sm /var/lib/rancher/k3s/storage/*$ns* | awk '{s += \$1} END {print s}'")
  k -n "$ns" get buildrun "$run" -o json | jq -c --arg engine "$1" --arg project "$project" \
    --argjson round "$2" --arg scenario "$3" --argjson ms "$(((end - start) / 1000000))" \
    --argjson job "$peak_job" --argjson daemon "$peak_daemon" --argjson disk "$disk" \
    '{$engine, $project, $round, $scenario, seconds: ($ms / 1000), phases: .status.phaseDurations,
      cache: .status.cacheStats, memory_job: $job, memory_daemon: $daemon, disk: $disk}' |
    sed 's/^/RESULT /'
}

for round in $(seq "$rounds"); do
  for engine in buildkit forge; do
    ns=bench-$engine-$round
    engine "$engine"
    k create namespace "$ns"
    [[ -z $cpu ]] || k annotate namespace "$ns" "builder.zeabur.com/build-cpu=$cpu" \
      "builder.zeabur.com/build-memory=$memory"
    k -n "$ns" apply -f - <<YAML
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: builder-cache}
spec: {accessModes: [ReadWriteOnce], resources: {requests: {storage: 10Gi}}}
---
apiVersion: builder.zeabur.com/v1alpha1
kind: Build
metadata: {name: app}
spec: {source: {type: git, git: {url: $repo}}, builderRef: dockerfile, suspend: true}
YAML
    build "$engine" "$round" first "$before"
    build "$engine" "$round" same "$before"
    if [[ $engine == buildkit ]]; then
      k -n builder-system scale "$(buildkitd statefulset)" --replicas 0
      k -n builder-system wait --for=delete "$(buildkitd pod)" --timeout 120s || true
      build "$engine" "$round" same-stopped "$before"
    fi
    build "$engine" "$round" changed "$after"
    [[ $engine != buildkit ]] || k -n builder-system scale "$(buildkitd statefulset)" --replicas 0
  done
done
