#!/usr/bin/env bash
# Lints the chart and checks what an install needs: the ClusterBuilders, the buildkitd config and
# egress policy, the admission policy, images pinned by digest when a digest is set, and webhooks
# off unless enabled.
set -euo pipefail

chart="$(dirname "$0")/../deploy/chart"
version=$(helm show chart "$chart" | yq .version)
version=${version//./\\.}
base=(--set registry.host=registry.example:5000 --set registry.tokenSecretRef.namespace=zot
  --set registry.tokenSecretRef.name=zot-token-signer)

helm lint --strict "$chart" "${base[@]}"
helm lint --strict "$chart" "${base[@]}" --set webhooks.enabled=true \
  --set webhooks.ingress.enabled=true --set webhooks.ingress.host=hooks.example.com
helm lint --strict "$chart" "${base[@]}" --set webhooks.enabled=true \
  --set webhooks.httpRoute.enabled=true --set 'webhooks.httpRoute.parentRefs[0].name=gateway'

off=$(helm template builder "$chart" "${base[@]}" --set webhooks.ingress.enabled=true)
if rg -q 'kind: (Service|Ingress|HTTPRoute)$|--webhook-addr' <<<"$off"; then
  echo "webhooks are exposed although webhooks.enabled is false" >&2
  exit 1
fi

on=$(helm template builder "$chart" "${base[@]}" --set webhooks.enabled=true \
  --set webhooks.path=/git/ --set webhooks.ingress.enabled=true \
  --set webhooks.ingress.host=hooks.example.com)
for want in 'kind: Ingress' '--webhook-path=/git$' 'path: /git/$' 'host: "hooks.example.com"'; do
  if ! rg -q -- "$want" <<<"$on"; then
    echo "the enabled chart lacks $want" >&2
    exit 1
  fi
done
require() { # $1 = rendered chart, $2 = what is checked, then patterns it must hold
  local out=$1 what=$2
  shift 2
  for want in "$@"; do
    if ! rg -q -- "$want" <<<"$out"; then
      echo "$what: the chart lacks $want" >&2
      exit 1
    fi
  done
}

plain=$(helm template builder "$chart" "${base[@]}")
deployment=$(yq 'select(.kind == "Deployment" and .metadata.name == "zeabur-builder")' <<<"$off")
require "$deployment" "the Deployment" "app.kubernetes.io/version: \"$version\"$"
require "$plain" "default install" 'name: dockerfile$' 'name: railpack$' 'name: buildkitd$' \
  'name: buildkitd-egress$' '- 169.254.0.0/16$' 'ghcr.io/railwayapp/railpack-frontend",$' \
  "image: \"ghcr.io/zeabur-oss/builder:$version\"\$" 'kind: ValidatingAdmissionPolicy$' \
  "request.userInfo.username == 'system:serviceaccount:default:zeabur-builder'" \
  "c.image in \\['ghcr.io/zeabur-oss/builder-job:$version', 'ghcr.io/zeabur-oss/builder-railpack:$version'\\]" \
  '--buildkitd-image=docker.io/moby/buildkit:' '--buildkitd-cpu-limit=1$' '--buildkitd-memory-limit=1Gi$' \
  '--job-memory-request=128Mi$' '--job-memory-limit=512Mi$' \
  '--allowed-private-host=keel.keel.svc:9300"$' '--allowed-private-host=keel.keel.svc.cluster.local:9300"$' '--max-concurrent-builds=1$' '--max-cluster-builds=1$' "c.image == 'docker.io/moby/buildkit:" \
  "request.namespace in \['default', 'zot'\]"
if rg -q '^\s+\[registry\.|ZEABUR_BUILDER_REGISTRY_(CA|HTTP)|registry-ca' <<<"$plain"; then
  echo "default install: the chart sets registry http or a CA that nobody asked for" >&2
  exit 1
fi

require "$plain" "default image refs" "--github-app-secret=github-app\$" \
  '--github-app-grants=github-app-installations$' \
  '--buildkitd-image=docker.io/moby/buildkit:v[0-9.]+@sha256:[0-9a-f]{64}$' \
  "c.image == 'docker.io/moby/buildkit:v[0-9.]+@sha256:[0-9a-f]{64}'" \
  'source: "ghcr.io/railwayapp/railpack-frontend:v[0-9.]+"$'
set=$(helm template builder "$chart" "${base[@]}" --set githubApp.secretRef.name=app \
  --set githubApp.grantsConfigMapRef.name=grants --set webhooks.enabled=true \
  --set webhooks.ingress.enabled=true --set webhooks.ingress.host=hooks.example.com \
  --set webhooks.ingress.tls.secretName=hooks-tls --set buildkitdImage.tag=v9.9.9 \
  --set 'allowedPrivateHosts={git.internal:22}' \
  --set buildkitdImage.digest= --set railpackFrontend.digest="sha256:$(printf '1%.0s' {1..64})")
require "$set" "set values" '--allowed-private-host=git.internal:22"$' '--allowed-private-host=keel.keel.svc:9300"$' \
  '--github-app-secret=app$' '--github-app-grants=grants$' \
  'secretName: hooks-tls$' '--buildkitd-image=docker.io/moby/buildkit:v9.9.9$' \
  "c.image == 'docker.io/moby/buildkit:v9.9.9'" \
  'source: "ghcr.io/railwayapp/railpack-frontend:v[0-9.]+@sha256:1{64}"$'

if err=$(helm template builder "$chart" "${base[@]}" --set agent.enabled=true 2>&1); then
  echo "agent value: the chart renders, and an upgrade would delete the ClusterBuilder agent" >&2
  exit 1
fi
require "$err" "agent value" 'https://oss.zeabur.com/docs/builder/operations/upgrade-ai-builder/'
helm template builder "$chart" "${base[@]}" --set agent.enabled=false >/dev/null

if rg -q -- '--buildkitd-(cache-size|storage-class)' <<<"$plain"; then
  echo "default install: the chart sets a cache volume that nobody asked for" >&2
  exit 1
fi
cache=$(helm template builder "$chart" "${base[@]}" --set buildkitd.cacheSize=40Gi \
  --set buildkitd.storageClass=fast --set 'extraArgs[0]=--buildkitd-cache-size=10Gi')
require "$cache" "cache volume" '--buildkitd-storage-class=fast$'
# The controller takes the last one of a repeated flag.
if [[ $(rg -o -- '--buildkitd-cache-size=\S+' <<<"$cache" | paste -sd, -) \
  != --buildkitd-cache-size=40Gi,--buildkitd-cache-size=10Gi ]]; then
  echo "cache volume: extraArgs do not come after buildkitd.cacheSize" >&2
  exit 1
fi

providers="'https://api.anthropic.com', 'https://api.openai.com/v1'"
audiences=$(helm template builder "$chart" "${base[@]}" \
  --set 'admissionPolicy.extraAudiences[0]=api://AzureADTokenExchange')
require "$audiences" "extra audience" \
  "serviceAccountToken.audience in \\[$providers, 'api://AzureADTokenExchange'\\]"
# --reuse-values from a chart without the value.
reused=$(helm template builder "$chart" "${base[@]}" --set admissionPolicy.extraAudiences=null)
for rendered in "$plain" "$reused"; do
  require "$rendered" "no extra audience" "serviceAccountToken.audience in \\[$providers\\]"
done

digest=sha256:$(printf '0%.0s' {1..64})
pinned=$(helm template builder "$chart" "${base[@]}" --set image.digest="$digest" \
  --set jobImage.digest="$digest" --set railpackImage.digest="$digest" \
  --set registry.caSecretRef.namespace=zot --set registry.caSecretRef.name=zot-tls \
  --set 'admissionPolicy.extraImages[0]=example.com/planner:1' \
  --set registry.inCluster.namespace=zot --set registry.inCluster.podLabels.app=zot)
require "$pinned" "pinned install" "image: \"ghcr.io/zeabur-oss/builder@$digest\"" \
  "value: \"ghcr.io/zeabur-oss/builder-job@$digest\"" "image: \"ghcr.io/zeabur-oss/builder-railpack@$digest\"" \
  'ca = \["/etc/buildkit-registry-ca/ca.crt"\]' 'kubernetes.io/metadata.name: zot' \
  'name: ZEABUR_BUILDER_REGISTRY_CA$' 'value: "zot/zot-tls"$' 'value: "ca.crt"$' \
  'resourceNames: \[zot-tls\]$' 'verbs: \[get, list, watch\]$' 'verbs: \[patch\]$' 'resourceNames: \[registry-ca\]$' \
  'name: "system:authenticated"' \
  "c.image in \['ghcr.io/zeabur-oss/builder-job@$digest', 'ghcr.io/zeabur-oss/builder-railpack@$digest', 'example.com/planner:1'\]" \
  "request.namespace in \['default', 'zot'\]"
if rg -q -- '--buildkitd-.*-max' <<<"$plain"; then
  echo "default install: the chart sets a build ceiling that nobody asked for" >&2
  exit 1
fi
ceiling=$(helm template builder "$chart" "${base[@]}" --set buildkitd.resources.max.cpu=4 \
  --set buildkitd.resources.max.memory=8Gi)
require "$ceiling" "build ceiling" '--buildkitd-cpu-max=4$' '--buildkitd-memory-max=8Gi$'
http=$(helm template builder "$chart" "${base[@]}" --set registry.http=true)
require "$http" "plain HTTP registry" 'http = true$' 'name: ZEABUR_BUILDER_REGISTRY_HTTP, value: "true"'
if rg -q -- '--build-(node-selector|toleration)' <<<"$plain"; then
  echo "default install: the chart places builds although builds is empty" >&2
  exit 1
fi
placed=$(helm template builder "$chart" "${base[@]}" \
  --set-json 'builds.nodeSelector={"builder.zeabur.com/builds":"true"}' \
  --set-json 'builds.tolerations=[{"key":"builder.zeabur.com/builds","operator":"Equal","value":"true","effect":"NoSchedule"}]')
require "$placed" "build node" '- "--build-node-selector=builder.zeabur.com/builds=true"$' \
  '- "--build-toleration=\{\\"effect\\":\\"NoSchedule\\",\\"key\\":\\"builder.zeabur.com/builds\\",\\"operator\\":\\"Equal\\",\\"value\\":\\"true\\"\}"$'
controller() { # $1 = rendered chart: the controller's Pod spec and metadata
  yq 'select(.kind == "Deployment" and .metadata.name == "zeabur-builder") | .spec.template' <<<"$1"
}
if controller "$plain" | rg -q '^\s+(annotations|imagePullSecrets|nodeSelector|tolerations|affinity):'; then
  echo "default install: the controller's Pod has settings that nobody asked for" >&2
  exit 1
fi
require "$(controller "$plain")" "controller Pod defaults" 'runAsNonRoot: true$' 'type: RuntimeDefault$'
pod=$(helm template builder "$chart" "${base[@]}" \
  --set-json 'imagePullSecrets=[{"name":"mirror"}]' \
  --set-json 'podLabels={"team":"builds","app.kubernetes.io/name":"other"}' \
  --set podAnnotations.note=kept --set-json 'podSecurityContext={"runAsUser":2000}' \
  --set-json 'nodeSelector={"pool":"system"}' \
  --set-json 'tolerations=[{"key":"system","operator":"Exists"}]' \
  --set-json 'affinity={"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"zone","operator":"In","values":["a"]}]}]}}}')
pod=$(controller "$pod")
require "$pod" "controller Pod values" '^\s+- name: mirror$' 'team: builds$' \
  'app.kubernetes.io/name: zeabur-builder$' 'note: kept$' 'runAsUser: 2000$' 'pool: system$' \
  'key: system$' 'key: zone$'
if rg -q 'app.kubernetes.io/name: other$' <<<"$pod"; then
  echo "controller Pod values: podLabels replaced a selector label" >&2
  exit 1
fi
role() { # $1 = rendered chart, $2 = kind, $3 = name: the object
  yq "select(.kind == \"$2\" and .metadata.name == \"$3\")" <<<"$1"
}
verbs() { # $1 = a ClusterRole, $2 = resource: its verbs, sorted
  yq ".rules[] | select(.resources[] == \"$2\") | .verbs[]" <<<"$1" | sort | paste -sd, -
}
shared=$(role "$plain" ClusterRole builder-zeabur-builder)
scoped=$(role "$plain" ClusterRole builder-zeabur-builder-namespace)
for resource in secrets jobs; do
  want=$([[ $resource == secrets ]] && echo create,get || echo create,delete)
  if [[ $(verbs "$scoped" "$resource") != "$want" ]]; then
    echo "namespace role: $resource verbs are $(verbs "$scoped" "$resource"), not $want" >&2
    exit 1
  fi
done
own=$(role "$plain" Role zeabur-builder)
if [[ $(verbs "$own" configmaps) != get ]]; then
  echo "own role: configmaps verbs are $(verbs "$own" configmaps), not get" >&2
  exit 1
fi
for resource in builds clusterbuilders; do
  want=$([[ $resource == builds ]] && echo get,list,patch,watch || echo get)
  if [[ $(verbs "$shared" "$resource") != "$want" ]]; then
    echo "cluster role: $resource verbs are $(verbs "$shared" "$resource"), not $want" >&2
    exit 1
  fi
done
elsewhere=$(role "$(helm template other "$chart" -n builds "${base[@]}")" ClusterRole other-zeabur-builder-namespace)
if [[ $(yq '.metadata.labels["builder.zeabur.com/controller-namespace"]' <<<"$elsewhere") != builds ]]; then
  echo "namespace role: its label does not name the controller's namespace" >&2
  exit 1
fi
if [[ -n $(verbs "$shared" secrets) || $(verbs "$shared" jobs) != get,list,watch ]]; then
  echo "cluster role: it holds Secret rights or writes Jobs" >&2
  exit 1
fi
kinds() { # $1 = rendered chart: the kind of each binding of the namespace role
  yq 'select(.kind == "ClusterRoleBinding" or .kind == "RoleBinding")
    | select(.roleRef.name == "builder-zeabur-builder-namespace") | .kind' <<<"$1" | paste -sd, -
}
if [[ $(kinds "$plain") != ClusterRoleBinding ]]; then
  echo "default install: the namespace role is not bound cluster-wide" >&2
  exit 1
fi
contained=$(helm template builder "$chart" "${base[@]}" --set rbac.clusterWide=false)
if [[ $(kinds "$contained") != RoleBinding ]]; then
  echo "rbac.clusterWide=false: the namespace role is bound outside the controller's namespace" >&2
  exit 1
fi
reused=$(helm template builder "$chart" "${base[@]}" --set rbac=null)
if [[ $(kinds "$reused") != ClusterRoleBinding ]]; then
  echo "upgrade with reused values: the namespace role is not bound cluster-wide" >&2
  exit 1
fi
if [[ $(role "$contained" ClusterRole builder-zeabur-builder | yq .rules | wc -l) \
  != $(role "$plain" ClusterRole builder-zeabur-builder | yq .rules | wc -l) ]]; then
  echo "rbac.clusterWide=false: the cluster role changed" >&2
  exit 1
fi
tokens=$plain
require "$tokens" "registry tokens" 'value: "zot/zot-token-signer"$' 'namespace: zot$' \
  'resourceNames: \[zot-token-signer\]$' "request.namespace in \['default', 'zot'\]"
for half in namespace name; do
  if helm template builder "$chart" "${base[@]}" --set "registry.caSecretRef.$half=x" >/dev/null 2>&1; then
    echo "registry CA: the chart renders with registry.caSecretRef.$half alone" >&2
    exit 1
  fi
done
for missing in "registry.tokenSecretRef.namespace=" "registry.tokenSecretRef.name="; do
  if err=$(helm template builder "$chart" --set registry.host=registry.example:5000 \
    --set registry.tokenSecretRef.namespace=zot --set registry.tokenSecretRef.name=zot-token-signer \
    --set "$missing" 2>&1); then
    echo "missing token key: the chart renders without ${missing%=}" >&2
    exit 1
  fi
  if ! rg -qF -- "${missing%=} is required" <<<"$err"; then
    echo "missing token key: the error does not name ${missing%=}" >&2
    exit 1
  fi
done
echo "chart ok"
