#!/usr/bin/env bash
# Downloads the Kiri Forge release binary for this machine, checked against pinned digests, to $1.
set -euo pipefail
version=0.1.6
machine=$(uname -m)
case $machine in
  x86_64) sum=fbfc17155766f38ad2f2769f1d87618e65c68352dad9b02bc264d495ed25ab87 ;;
  aarch64) sum=04c97aedc68c94183b2f645bde1f6a26cec7d0949ee116553a7cceac53d3acfe ;;
  *) echo "no Kiri Forge for $machine" >&2; exit 1 ;;
esac
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL -o "$dir/forge.tar.gz" \
  "https://github.com/libracoder/kiri-forge/releases/download/v$version/kiri-forge-$version-linux-$machine.tar.gz"
echo "$sum  $dir/forge.tar.gz" | sha256sum -c - >&2
tar -xzf "$dir/forge.tar.gz" -C "$dir" kiri-forge
install -m 0755 "$dir/kiri-forge" "$1"
