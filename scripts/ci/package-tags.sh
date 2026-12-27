#!/usr/bin/env bash
# Exercise the workflow's source check before a fake registry accepts the image.
set -euo pipefail
cd "$(dirname "$0")/../.."
workflow=.github/workflows/build-and-push.yml
check=$(yq -r '.jobs.publish.steps[] | select(.name == "Check the release source").run' "$workflow")
export GITHUB_REPOSITORY=example/app GITHUB_REF=refs/heads/main DEFAULT_BRANCH=main ARCH=amd64
gh() {
  [[ $* == "api repos/example/app/git/ref/heads/main --jq .object.sha" ]] || exit 2
  echo "$HEAD_SHA"
}
export -f gh

declare -A registry
publish() {
  GITHUB_SHA=$1 GITHUB_RUN_ATTEMPT=$2 bash -eo pipefail -c "$check" || return 1
  registry[latest]=$1
}

export HEAD_SHA=newer
# A later push that starts no run must not stop this one.
publish older 1
publish newer 1
publish newer 2
if publish older 2 >/dev/null || [[ ${registry[latest]} != newer ]]; then
  echo "the older run moved latest back to ${registry[latest]}" >&2
  exit 1
fi

# All callers that write this package must hold the same lock through publication.
# shellcheck disable=SC2016 # GitHub expression
yq -o json '.jobs.publish.concurrency' "$workflow" |
  jq -e '.group == "zeabur-ghcr-${{ github.repository }}" and ."cancel-in-progress" == false and .queue == "max"' >/dev/null
