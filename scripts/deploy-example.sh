#!/usr/bin/env bash
# Installs the chart on a test cluster with a test registry, applies the sample Builds and waits
# for a Build's image:
#   scripts/deploy-example.sh <context> [[namespace/]build...]   # default: team-a/whoami
# Environment:
#   IMAGE_PREFIX, TAG     the images the cluster pulls (zeabur-builder, dev): those of
#                         scripts/build-images.sh, or on k3d those that scripts/push-images.sh pushed
#   IDLE                  time before an idle buildkitd scales to zero (10m)
#   NAMESPACES            build namespaces to create (team-a team-b)
#   RBAC                  clusterWide (default) or namespaced: rbac.clusterWide=false, and a
#                         RoleBinding of the controller's namespace role in each of NAMESPACES, as
#                         docs/operations/controller-permissions.mdx shows
#   TIMEOUT               seconds to wait for the Builds (900); the first failed BuildRun stops
#                         the wait
set -euo pipefail

context="${1:?usage: deploy-example.sh <context> [[namespace/]build...]}"
shift
builds=("$@")
[[ ${#builds[@]} -gt 0 ]] || builds=(whoami)
prefix="${IMAGE_PREFIX:-zeabur-builder}"
tag="${TAG:-dev}"
idle="${IDLE:-10m}"
read -r -a namespaces <<<"${NAMESPACES:-team-a team-b}"
timeout="${TIMEOUT:-900}"
rbac="${RBAC:-clusterWide}"
case $rbac in
  clusterWide) cluster_wide=true ;;
  namespaced) cluster_wide=false ;;
  *) echo "RBAC must be clusterWide or namespaced, not $rbac" >&2; exit 1 ;;
esac
root="$(cd "$(dirname "$0")/.." && pwd)"
source "$root/scripts/lib.sh"
manifests="$root/deploy/examples"
registry=registry.builder-registry.svc.cluster.local:5000

k() { kubectl --context "$context" "$@"; }
ensure_namespace() { k create namespace "$1" --dry-run=client -o yaml | k apply -f - >/dev/null; }

for ns in builder-system builder-registry "${namespaces[@]}"; do ensure_namespace "$ns"; done

# The key that signs registry tokens, as the Zeabur Catalog's zot-token-signer: the controller
# reads tls.key, the registry checks tokens with tls.crt. A rerun keeps it.
if ! k -n builder-registry get secret zot-token-signer >/dev/null 2>&1; then
  keys=$(mktemp -d)
  openssl genpkey -algorithm ed25519 -out "$keys/tls.key"
  openssl req -x509 -key "$keys/tls.key" -subj /CN=zot-token-signer -days 3650 -out "$keys/tls.crt"
  k -n builder-registry create secret tls zot-token-signer --cert "$keys/tls.crt" \
    --key "$keys/tls.key" >/dev/null
  rm -rf "$keys"
fi
# The registry's certificate, from a CA of its own, as the Zeabur Catalog's zot-tls. A rerun keeps
# it; scripts/example-registry-ca.sh rotates it.
if ! k -n builder-registry get secret zot-tls >/dev/null 2>&1; then
  "$root/scripts/registry-tls.sh" "$context"
fi
k apply -f "$manifests/registry.yaml"
# A changed config needs a restart.
config_sum=$(sha256sum "$manifests/registry.yaml")
k -n builder-registry patch deployment registry --type merge -p \
  "{\"spec\":{\"template\":{\"metadata\":{\"annotations\":{\"zot-config\":\"${config_sum:0:16}\"}}}}}"

# Helm installs the CRDs only on the first install; a rerun applies them itself.
if helm --kube-context "$context" -n builder-system status builder >/dev/null 2>&1; then
  k apply --server-side -f "$root/deploy/chart/crds/crds.yaml"
fi
helm --kube-context "$context" upgrade --install builder "$root/deploy/chart" -n builder-system \
  --set image.repository="$prefix/builder" --set image.tag="$tag" \
  --set jobImage.repository="$prefix/builder-job" --set jobImage.tag="$tag" \
  --set railpackImage.repository="$prefix/builder-railpack" --set railpackImage.tag="$tag" \
  --set registry.host="$registry" \
  --set registry.caSecretRef.namespace=builder-registry --set registry.caSecretRef.name=zot-tls \
  --set registry.inCluster.namespace=builder-registry \
  --set registry.inCluster.podLabels.app\\.kubernetes\\.io/name=registry \
  --set registry.tokenSecretRef.namespace=builder-registry --set registry.tokenSecretRef.name=zot-token-signer \
  --set rbac.clusterWide="$cluster_wide" \
  --set-json "extraArgs=[\"--buildkitd-cache-size=10Gi\",\"--buildkitd-idle=$idle\"]"
if [[ $rbac == namespaced ]]; then
  for ns in "${namespaces[@]}"; do
    k -n "$ns" create rolebinding zeabur-builder --clusterrole=builder-zeabur-builder-namespace \
      --serviceaccount=builder-system:zeabur-builder --dry-run=client -o yaml | k apply -f - >/dev/null
  done
fi
# The controller restarts so that a new image with the same tag is picked up.
k -n builder-system rollout restart deployment/zeabur-builder
k -n builder-system rollout status deployment/zeabur-builder --timeout 120s
k -n builder-registry rollout status deployment/registry --timeout 120s

start=$(date +%s)
deadline=$((start + timeout))
pending=()
for build in "${builds[@]}"; do
  [[ $build == */* ]] || build="team-a/$build"
  pending+=("$build")
done
# Apply the request with the spec so the first install starts only one run.
request=$(openssl rand -hex 16)
# shellcheck disable=SC2016 # yq binds $name
BUILDS="${pending[*]}" REQUEST="$request" yq '
  (select(.kind == "Build") |
   select((.metadata.namespace + "/" + .metadata.name) as $name |
          strenv(BUILDS) | split(" ") | any_c(. == $name)) |
   .metadata.annotations."builder.zeabur.com/rebuild") = strenv(REQUEST)
' "$manifests/builds.yaml" | k apply -f - >/dev/null
echo "waiting for ${pending[*]}"
# All at once, so that the first failure stops the wait, whichever Build it is.
while :; do
  waiting=()
  for build in "${pending[@]}"; do
    ns="${build%%/*}"
    name="${build#*/}"
    result=$(build_result "$ns" "$name" "$request" "")
    case "$result" in
      "image "*)
        echo "$build: ${result#image } after $(($(date +%s) - start))s"
        continue
        ;;
      "failed "*)
        echo "$build failed: ${result#failed }" >&2
        exit 1
        ;;
    esac
    waiting+=("$build")
  done
  [[ ${#waiting[@]} -gt 0 ]] || break
  pending=("${waiting[@]}")
  if (($(date +%s) > deadline)); then
    echo "${pending[*]}: no image after ${timeout}s" >&2
    k get build,buildrun,job,pod -A >&2
    exit 1
  fi
  sleep 5
done
k get build,buildrun -A
