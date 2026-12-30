# shellcheck shell=bash
# Sourced by the scripts: `cargo` goes through kache when the shell has it.
cargo() {
  if command -v kache >/dev/null; then
    kache cargo -- "$@"
  else
    command cargo "$@"
  fi
}

# The last success stays in lastSuccessfulRun even when the next run fails.
# $1 = namespace, $2 = Build, $3 = BuildRun, or "" for the Build's newest, $4 = archive digest.
build_result() {
  local run
  run=$3
  [[ -n $run ]] || run=$(k -n "$1" get build "$2" -o jsonpath='{.status.lastRun.name}') || return 1
  [[ -n $run ]] || return 0
  k -n "$1" get buildrun "$run" --ignore-not-found -o json |
    jq -r --arg digest "$4" '
      select($digest == "" or .status.source.revision == $digest) |
      .status |
      if .phase == "Succeeded" and .image and .tags[0] and .imageDigest then
        "image \(.image):\(.tags[0])@\(.imageDigest)"
      elif .phase == "Failed" or .phase == "Cancelled" or .phase == "Unknown" then
        "failed \(.reason // .phase): \(.message // "")"
      else empty end'
}

# Asks for one build of what the Build's source holds now.
# $1 = namespace, $2 = Build, $3 = name of the BuildRun, $4 = cache policy, Use when left out.
request_run() {
  k -n "$1" create -f - >/dev/null <<EOF
apiVersion: builder.zeabur.com/v1alpha1
kind: BuildRun
metadata: {name: "$3", labels: {builder.zeabur.com/build: "$2"}}
spec: {buildRef: "$2", trigger: manual, cachePolicy: ${4:-Use}}
EOF
}
