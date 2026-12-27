#!/usr/bin/env bash
# Exercise the workflow's source check before a fake registry accepts the image.
set -euo pipefail
cd "$(dirname "$0")/../.."
workflow=.github/workflows/build-and-push.yml
check=$(yq -r '.jobs.publish.steps[] | select(.name == "Check the release source").run' "$workflow")
export GITHUB_REPOSITORY=example/app GITHUB_REF=refs/heads/main DEFAULT_BRANCH=main ARCH=amd64
export GITHUB_ACTOR=builder GH_TOKEN=test
export older=1111111111111111111111111111111111111111 newer=2222222222222222222222222222222222222222
gh() {
  case "$*" in
    "api repos/example/app/git/ref/heads/main --jq .object.sha") echo "$HEAD_SHA" ;;
    "api repos/example/app/compare/$older...$newer --jq .status") echo ahead ;;
    "api repos/example/app/compare/$newer...$older --jq .status") echo behind ;;
    *) exit 2 ;;
  esac
}
curl() {
  case "${!#}" in
    'https://ghcr.io/token?service=ghcr.io&scope=repository:example/app:pull')
      echo '{"token":"read"}' ;;
    https://ghcr.io/v2/example/app/manifests/latest)
      case "$LATEST" in
        '') echo '{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'; echo 404 ;;
        denied) echo '{}'; echo 403 ;;
        unknown) echo '{}'; echo 200 ;;
        wrong_path) echo '{}'; echo 404 ;;
        *) jq -n --arg sha "$LATEST" '{annotations:{"org.opencontainers.image.revision":$sha}}'; echo 200 ;;
      esac ;;
    *) exit 2 ;;
  esac
}
export -f gh curl

declare -A registry
publish() {
  LATEST=${registry[latest]-} GITHUB_SHA=$1 GITHUB_RUN_ATTEMPT=$2 bash -eo pipefail -c "$check" || return 1
  registry[latest]=$1
}

# A slow prerequisite can send an older first attempt to the queue last.
export HEAD_SHA=$newer
for attempt in 1 2; do
  publish "$newer" "$attempt"
  if publish "$older" "$attempt" >/dev/null || [[ ${registry[latest]} != "$newer" ]]; then
    echo "attempt $attempt moved latest back to ${registry[latest]}" >&2
    exit 1
  fi
done

# A later push that starts no run must not stop this one.
HEAD_SHA=3333333333333333333333333333333333333333
unset 'registry[latest]'
publish "$older" 1
publish "$newer" 1
for value in denied unknown wrong_path; do
  registry[latest]=$value
  if publish "$older" 1 >/dev/null; then
    echo "published without knowing the current revision" >&2
    exit 1
  fi
done

# All callers that write this package must hold the same lock through publication.
# shellcheck disable=SC2016 # GitHub expression
yq -o json '.jobs.publish.concurrency' "$workflow" |
  jq -e '.group == "zeabur-ghcr-${{ github.repository }}" and ."cancel-in-progress" == false and .queue == "max"' >/dev/null
