#!/usr/bin/env bash
# Builds two Railpack plans translated to Dockerfiles by hand (scripts/forge/railpack) with BuildKit
# and with Kiri Forge, and compares each image with the one Railpack's own frontend builds: its
# files, its configuration and what it prints.
set -euo pipefail
cd "$(dirname "$0")/../.."
artifacts=${CI_ARTIFACTS:-target/ci/artifacts}
mkdir -p "$artifacts"
work=$(mktemp -d)
root=$PWD
git clone -q https://github.com/railwayapp/railpack "$work/railpack"
git -C "$work/railpack" checkout -q 4d49a9f
mkdir "$work/image"
./scripts/forge/fetch.sh "$work/image/kfg"
docker build -q -t forge:1 -f scripts/forge/Containerfile.probe "$work/image"
docker build -q -t railpack:1 -f images/railpack/Containerfile images/railpack
docker run -d --name registry -p 127.0.0.1:5000:5000 registry:3 >/dev/null
docker volume create forge-state >/dev/null
trap 'docker rm -f registry >/dev/null' EXIT

failed=0
for example in node-npm python-pip; do
  app=$work/railpack/examples/$example
  out=$artifacts/$example
  mkdir -p "$out"
  chmod 0777 "$out"
  docker run --rm -v "$app:/app" -v "$out:/out" railpack:1 \
    railpack prepare /app --plan-out /out/plan.json >/dev/null
  cp "$out/plan.json" "$app/railpack-plan.json"
  docker buildx build -q --build-arg BUILDKIT_SYNTAX=ghcr.io/railwayapp/railpack-frontend:v0.46.2 \
    -f "$app/railpack-plan.json" --load -t "$example:railpack" "$app"
  rm "$app/railpack-plan.json"
  cp "scripts/forge/railpack/$example.Dockerfile" "$work/Dockerfile"
  cp "scripts/forge/railpack/$example.Dockerfile.dockerignore" "$work/Dockerfile.dockerignore"
  docker buildx build --progress plain -f "$work/Dockerfile" --load -t "$example:buildkit" "$app"
  docker run --rm --privileged --network host -v "$work:$work" -v forge-state:/state \
    -e KIRI_FORGE_STATE=/state --entrypoint kfg forge:1 build --standalone --progress plain \
    --insecure-registry 127.0.0.1:5000 -f "$work/Dockerfile" \
    -t "127.0.0.1:5000/$example:forge" --push "$app"
  docker pull -q "127.0.0.1:5000/$example:forge"
  docker tag "127.0.0.1:5000/$example:forge" "$example:forge"
  for by in railpack buildkit forge; do
    docker inspect -f '{{json .Config}}' "$example:$by" | jq -S . >"$out/$by.config.json"
    docker run --rm "$example:$by" >"$out/$by.stdout" 2>"$out/$by.stderr" || failed=1
    docker run --rm --entrypoint /bin/bash "$example:$by" -c \
      'cd /; find app mise etc/mise root usr/local/bin -xdev ! -name "*.pyc" -printf "%M %u:%g %p %l\n" | LC_ALL=C sort -k3' \
      >"$out/$by.files"
    echo "== $example $by: $(docker image inspect -f '{{.Size}} bytes, {{len .RootFS.Layers}} layers' "$example:$by"), $(wc -l <"$out/$by.files") files"
    cat "$out/$by.stdout"
  done
  for by in buildkit forge; do
    echo "== $example: railpack against $by"
    diff "$out/railpack.config.json" "$out/$by.config.json" || true
    diff "$out/railpack.files" "$out/$by.files" | head -n 40 || true
  done
done
cd "$root"
exit "$failed"
