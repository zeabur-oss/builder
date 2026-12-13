#!/usr/bin/env bash
# A release tag exists only after the release commit. Keep a tested SHA until the first release.
set -euo pipefail
version=${1:?pass the Builder release tag}
[[ $version =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$ ]] || exit 1
if [[ $version != *-* ]]; then
  version=${version%.*}
  version=${version#v}
fi
files=(docs/{,zh-TW/,zh-CN/}builds/github-actions*.mdx)
pattern='(uses: zeabur-oss/builder/(\.github/workflows/build-and-push\.yml|actions/(plan|build|publish))@)[^[:space:]]+'
for file in "${files[@]}"; do
  grep -Eq "$pattern" "$file" || { echo "No Builder example in $file" >&2; exit 1; }
  if [[ ${2:-} == --check ]]; then
    diff -u "$file" <(sed -E "s#$pattern#\\1$version#" "$file")
  else
    sed -i -E "s#$pattern#\\1$version#" "$file"
  fi
done
if [[ ${2:-} != --check ]]; then git add -- "${files[@]}"; fi
