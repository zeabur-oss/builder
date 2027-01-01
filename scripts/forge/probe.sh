#!/usr/bin/env bash
# Which Pod rights Kiri Forge needs for RUN steps, and which Pod Security level admits them.
set -euo pipefail
cd "$(dirname "$0")/../.."
work=$(mktemp -d)
export KUBECONFIG="$work/kubeconfig"
trap 'k3d cluster delete forge-probe >/dev/null 2>&1 || true' EXIT
k3d cluster create forge-probe --image rancher/k3s:v1.37.4-k3s1 --no-lb --wait --timeout 300s &
cluster=$!
scripts/forge/fetch.sh "$work/kfg"
docker build -q -f scripts/forge/Containerfile.probe -t forge-probe:1 "$work"
wait "$cluster"
k3d image import -c forge-probe forge-probe:1
for level in privileged baseline restricted; do
  kubectl create namespace "$level"
  kubectl label namespace "$level" "pod-security.kubernetes.io/enforce=$level"
done
kubectl create configmap src -n privileged --from-literal=Dockerfile='FROM debian:13-slim
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends curl >/dev/null && curl --version | head -1
RUN --mount=type=cache,target=/c echo kept > /c/x
RUN useradd -m app
USER app
RUN id && touch /home/app/x
USER root
RUN grep -E "^(Cap(Eff|Bnd)|Seccomp|NoNewPrivs)" /proc/self/status; cat /proc/self/attr/current; echo; ls /sys/class/net; ls /etc/zeabur-secret 2>&1 | head -1; mount -t tmpfs t /mnt 2>&1 | head -1
'
# name|hostUsers|pod+container security context
cases=(
  'today|true|{runAsNonRoot: true, runAsUser: 1000, allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}, seccompProfile: {type: RuntimeDefault}}'
  'today-userns|false|{runAsNonRoot: true, runAsUser: 1000, allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}, seccompProfile: {type: RuntimeDefault}}'
  'user-noseccomp|false|{runAsNonRoot: true, runAsUser: 1000, seccompProfile: {type: Unconfined}, appArmorProfile: {type: Unconfined}}'
  'user-noseccomp-unmasked|false|{runAsNonRoot: true, runAsUser: 1000, procMount: Unmasked, seccompProfile: {type: Unconfined}, appArmorProfile: {type: Unconfined}}'
  'root-default|false|{seccompProfile: {type: RuntimeDefault}}'
  'root-unmasked|false|{procMount: Unmasked, seccompProfile: {type: RuntimeDefault}}'
  'root-noseccomp-unmasked|false|{procMount: Unmasked, seccompProfile: {type: Unconfined}, appArmorProfile: {type: Unconfined}}'
  'admin|false|{capabilities: {add: [SYS_ADMIN]}, seccompProfile: {type: RuntimeDefault}}'
  'admin-noapparmor|false|{capabilities: {add: [SYS_ADMIN]}, seccompProfile: {type: RuntimeDefault}, appArmorProfile: {type: Unconfined}}'
  'admin-noapparmor-unmasked|false|{capabilities: {add: [SYS_ADMIN]}, procMount: Unmasked, seccompProfile: {type: RuntimeDefault}, appArmorProfile: {type: Unconfined}}'
  'buildkitd|false|{capabilities: {add: [SYS_ADMIN, NET_ADMIN, SYS_PTRACE]}, procMount: Unmasked, seccompProfile: {type: Unconfined}, appArmorProfile: {type: Unconfined}}'
)
pod() {
  cat <<YAML
apiVersion: v1
kind: Pod
metadata: {name: $1}
spec:
  restartPolicy: Never
  hostUsers: $2
  automountServiceAccountToken: false
  securityContext: {fsGroup: 1000}
  containers:
    - name: build
      image: forge-probe:1
      imagePullPolicy: Never
      env: [{name: HOME, value: /tmp}, {name: KIRI_FORGE_STATE, value: /state}]
      command: [sh, -c, "kfg build --standalone --progress plain -t probe:1 /src 2>&1"]
      securityContext: $3
      volumeMounts:
        - {name: state, mountPath: /state}
        - {name: secret, mountPath: /etc/zeabur-secret}
        - {name: tmp, mountPath: /tmp}
        - {name: src, mountPath: /src}
  volumes: [{name: state, emptyDir: {}}, {name: tmp, emptyDir: {}}, {name: secret, emptyDir: {}}, {name: src, configMap: {name: src}}]
YAML
}
for case in "${cases[@]}"; do
  IFS='|' read -r name users context <<<"$case"
  pod "$name" "$users" "$context" >"$work/$name.yaml"
  for level in baseline restricted; do
    kubectl apply -n "$level" --dry-run=server -f "$work/$name.yaml" >"$work/$name.$level" 2>&1 && echo "$name $level: admitted" ||
      echo "$name $level: refused: $(tail -1 "$work/$name.$level" | cut -c1-400)"
  done
  kubectl apply -n privileged -f "$work/$name.yaml" || true
done
for case in "${cases[@]}"; do
  name=${case%%|*}
  for _ in $(seq 60); do
    phase=$(kubectl -n privileged get pod "$name" -o jsonpath='{.status.phase}')
    [[ $phase != Succeeded && $phase != Failed ]] || break
    sleep 2
  done
  echo "=== $name: $phase"
  kubectl -n privileged logs "$name" 2>&1 | tail -40 || true
  [[ $phase != Pending ]] || kubectl -n privileged describe pod "$name" | tail -8
done
