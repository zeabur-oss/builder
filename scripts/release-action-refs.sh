#!/usr/bin/env bash
# Points every `uses: zeabur-oss/builder/…@<ref>` in the GitHub Actions docs and examples at the
# release tag being cut. knope runs it in the release commit (knope.toml), because the tag exists
# only after that commit. With --check, the release workflow fails if a ref is not the tag.
# Usage: scripts/release-action-refs.sh v1.2.3 [--check]
set -euo pipefail
version=${1:?pass the Builder release tag}
[[ $version =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$ ]] || exit 1
files=(docs/{,zh-TW/,zh-CN/}builds/github-actions*.mdx examples/github-actions/*.yml)
pattern='(uses: zeabur-oss/builder/(\.github/workflows/(build-and-push|review-dockerfile)\.yml|actions/(plan|build|publish))@)[^[:space:]]+'
for file in "${files[@]}"; do
  grep -Eq "$pattern" "$file" || { echo "No Builder example in $file" >&2; exit 1; }
  if [[ ${2:-} == --check ]]; then
    diff -u "$file" <(sed -E "s#$pattern#\\1$version#" "$file")
  else
    sed -i -E "s#$pattern#\\1$version#" "$file"
  fi
done
if [[ ${2:-} != --check ]]; then git add -- "${files[@]}"; fi
