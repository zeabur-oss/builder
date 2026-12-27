#!/usr/bin/env bash
# Run the build action's post step without Docker.
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p target
runner=$(mktemp -d "$PWD/target/cleanup.XXXXXXXX")
trap 'rm -rf "$runner"' EXIT
export RUNNER_TEMP="$runner" PATH="$runner:$PATH"
post=$(yq -er '.runs.post' actions/build/action.yml)
main=$(yq -er '.runs.main' actions/build/action.yml)
cat >"$runner/zeabur-builder-actions" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ $1 == build && $2 == --state && $3 == "$RUNNER_TEMP/plan" ]]
[[ $ZB_BUILD_SECRETS == '{}' && $ZB_GITHUB_TOKEN == token ]]
id=$(printf '%064d' 1)
touch "$RUNNER_TEMP/$id"
echo "registry=$id" >>"$GITHUB_STATE"
EOF
cat >"$runner/docker" <<'EOF'
#!/usr/bin/env bash
set -eu
if [[ $1 == ps && $5 == "id=$STATE_registry" ]]; then
  if [[ -f $RUNNER_TEMP/$STATE_registry ]]; then echo "$STATE_registry"; fi
  exit 0
fi
[[ $1 == rm && $2 == -f && $3 == "$STATE_registry" ]] || exit 1
rm "$RUNNER_TEMP/$3"
EOF
chmod +x "$runner/docker" "$runner/zeabur-builder-actions"
export GITHUB_STATE="$runner/state"
env INPUT_STATE="$runner/plan" 'INPUT_SECRETS-JSON={}' INPUT_GITHUB-TOKEN=token bun "actions/build/$main"
export STATE_registry
STATE_registry=$(sed -n 's/^registry=//p' "$GITHUB_STATE")
[[ -f $runner/$STATE_registry ]]
touch "$runner/other"
bun "actions/build/$post"
[[ ! -e "$runner/$STATE_registry" && -e "$runner/other" ]]
bun "actions/build/$post"
STATE_registry='' bun "actions/build/$post"
