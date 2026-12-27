# shellcheck shell=bash
# Sourced by the scripts: `cargo` goes through kache when the shell has it.
cargo() {
  if command -v kache >/dev/null; then
    kache cargo -- "$@"
  else
    command cargo "$@"
  fi
}

# The last success stays in latestImage even when the next run fails.
# $1 = namespace, $2 = Build, $3 = rebuild request, $4 = archive digest.
build_result() {
  local run
  run=$(k -n "$1" get build "$2" -o jsonpath='{.status.lastBuildRunRef}') || return 1
  [[ -n $run ]] || return 0
  k -n "$1" get buildrun "$run" --ignore-not-found -o json |
    jq -r --arg request "$3" --arg digest "$4" '
      select(($request == "" or .status.observedRebuild == $request) and
             ($digest == "" or .spec.revision == $digest)) |
      .status |
      if .phase == "Succeeded" and .image and .tags[0] and .imageDigest then
        "image \(.image):\(.tags[0])@\(.imageDigest)"
      elif .phase == "Failed" or .phase == "Cancelled" or .phase == "Unknown" then
        "failed \(.reason // .phase): \(.message // "")"
      else empty end'
}
