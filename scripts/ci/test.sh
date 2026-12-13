#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/lib.sh

cargo nextest run --workspace --all-features --locked --no-tests=warn
cargo build --locked -p zeabur-builder-jobspec --example actions
node --test actions/build/*.test.ts
