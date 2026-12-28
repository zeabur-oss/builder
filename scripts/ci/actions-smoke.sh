#!/usr/bin/env bash
# GitHub Actions without a cluster: copies zeabur-builder-actions out of the job image built here,
# as the plan action does, and runs plan, build and publish for a Dockerfile app and a Railpack
# app in a throwaway Git repository. Each image is started from the loopback registry before
# publication and must answer over HTTP. Publish copies it to a second loopback registry with the
# commit and `latest` tags. The Dockerfile app is built a second time on the buildkitd state the
# first build saved, as the Actions cache would restore it, and its step must come from the cache.
# Usage: scripts/ci/actions-smoke.sh [<image tag>] (default ci), with the
# images zeabur-builder/builder-job:<tag> and zeabur-builder/builder-railpack:<tag> in Docker.
set -euo pipefail
cd "$(dirname "$0")/../.."

tag="${1:-ci}"
job="zeabur-builder/builder-job:$tag"
railpack="zeabur-builder/builder-railpack:$tag"
# The chart's frontend, as the plan action reads it.
frontend=$(yq -r '.railpackFrontend.repository + ":" + .railpackFrontend.tag' deploy/chart/values.yaml)
digest=$(yq -r '.railpackFrontend.digest // ""' deploy/chart/values.yaml)
if [[ -n $digest ]]; then frontend+="@$digest"; fi
work="$(mktemp -d)"
target=zeabur-actions-smoke-target
cleanup() {
  docker rm -f "$target" >/dev/null 2>&1 || true
  # buildkitd's kept state belongs to root.
  docker run --rm -v "$work:/work" --entrypoint rm "$job" -rf /work >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

id=$(docker create "$job")
docker cp "$id:/usr/bin/zeabur-builder-actions" "$work/zeabur-builder-actions"
docker rm "$id" >/dev/null
bin="$work/zeabur-builder-actions"

docker run -d --name "$target" -p 127.0.0.1:5050:5000 \
  docker.io/library/registry:3@sha256:478f5cb50b0be69cec368703677c25cfc92f69b47dc35ad0d79f797f461f00d2 >/dev/null
mkdir -p "$work/docker"
echo '{}' >"$work/docker/config.json"

# A repository with one commit: `$1` names the app, the rest are its files and contents.
fixture() {
  local dir="$work/$1"
  shift
  mkdir -p "$dir"
  while (($#)); do
    printf '%s' "$2" >"$dir/$1"
    shift 2
  done
  git -C "$dir" init -q -b main
  git -C "$dir" add -A
  git -C "$dir" -c user.name=ci -c user.email=ci@example.invalid commit -qm fixture
  echo "$dir"
}

server='import http.server
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"smoke-ok")
http.server.HTTPServer(("", 8080), H).serve_forever()
'

# Runs the three stages in `$1` and checks the image before and after publication. Further
# arguments go to plan. An archive in `$seed` is restored as the Actions cache would. The build's
# outputs are left in `$built` and its result, with the cache statistics, in `$result`.
seed=""
built=""
result=""
smoke() {
  local dir=$1 name=$2 expected=$3
  shift 3
  local runner="$work/runner-$name" out state image
  mkdir -p "$runner"
  if [[ -n $seed ]]; then cp "$seed" "$runner/zeabur-buildkit.tar"; fi
  export GITHUB_REPOSITORY="acme/$name" GITHUB_REPOSITORY_OWNER=acme GITHUB_REF=refs/heads/main \
    ZB_DEFAULT_BRANCH=main GITHUB_RUN_ID=1 GITHUB_EVENT_NAME=workflow_dispatch GITHUB_ACTOR=ci \
    RUNNER_TEMP="$runner"
  GITHUB_SHA=$(git -C "$dir" rev-parse HEAD)
  export GITHUB_SHA
  unset GITHUB_OUTPUT
  out=$(cd "$dir" && "$bin" plan --job-image "$job" --railpack-image "$railpack" \
    --railpack-frontend "$frontend" "$@")
  grep -qx "builder=$expected" <<<"$out" || { echo "$name: expected $expected, got: $out" >&2; exit 1; }
  state=$(sed -n 's/^state=//p' <<<"$out")
  built=$("$bin" build --state "$state")
  result=$(<"$state/termination")
  image=$(sed -n 's/^image=//p' <<<"$built")
  local app
  app=$(docker run -d --rm -p 127.0.0.1::8080 "$image")
  local port reply=""
  port=$(docker port "$app" 8080/tcp | head -n1)
  for _ in {1..30}; do
    reply=$(curl -fsS "http://$port/" 2>/dev/null) && break
    sleep 1
  done
  docker rm -f "$app" >/dev/null
  [[ $reply == smoke-ok ]] || { echo "$name: the image did not answer" >&2; exit 1; }
  DOCKER_CONFIG="$work/docker" "$bin" publish --state "$state" --image "localhost:5050/acme/$name" >/dev/null
  # The controller's default tag, main-<unix time>-<short SHA>, and latest.
  curl -fsS "http://127.0.0.1:5050/v2/acme/$name/tags/list" | jq -e --arg sha "${GITHUB_SHA:0:7}" \
    '.tags | length == 2 and any(. == "latest") and any(test("^main-[0-9]+-" + $sha + "$"))' >/dev/null
  curl -fsS -H 'Accept: application/vnd.oci.image.manifest.v1+json' "http://127.0.0.1:5050/v2/acme/$name/manifests/latest" |
    jq -e --arg sha "$GITHUB_SHA" '.annotations["org.opencontainers.image.revision"] == $sha' >/dev/null
  echo "$name: $expected built, answered and published"
}

dockerfile=$(fixture dockerfile server.py "$server" Dockerfile 'FROM docker.io/library/python:3.13-alpine
COPY server.py /app/server.py
USER 1000
EXPOSE 8080
CMD ["python", "/app/server.py"]
')
smoke "$dockerfile" dockerfile dockerfile --cache
seed=$(sed -n 's/^cache=//p' <<<"$built")
[[ -s $seed ]] || { echo "dockerfile: a build of the default branch saved no state" >&2; exit 1; }
cp "$seed" "$work/saved.tar"
seed="$work/saved.tar"
smoke "$dockerfile" dockerfile-cached dockerfile --cache
grep -q '^{"result":"succeeded".*"cache":{"total":[0-9]*,"cached":[1-9]' <<<"$result" ||
  { echo "dockerfile: the restored state served no step from the cache" >&2; exit 1; }
seed=""

railpack_app=$(fixture railpack main.py "$server" requirements.txt '')
smoke "$railpack_app" railpack railpack
