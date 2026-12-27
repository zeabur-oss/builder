#!/usr/bin/env bash
# Run both examples with kubectl, Helm and the registry replaced.
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p target
tmp=$(mktemp -d "$PWD/target/examples.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
export tmp TIMEOUT=5
digest="sha256:$(printf 'a%.0s' {1..64})"
export digest

helm() { :; }
date() { if [[ -e $tmp/expired ]]; then echo 200; else echo 1; fi; }
sleep() {
  case "$1" in
    3) touch "$tmp/expired" ;;
    5) [[ ! -e $tmp/resolved ]] || exit 1; touch "$tmp/resolved" ;;
    *) exit 1 ;;
  esac
}
kubectl() {
  shift 2 # --context test
  case "$*" in
    'apply -f -')
      cat >"$tmp/applied"
      ;;
    *'apply --dry-run=server'*)
      cat >/dev/null
      echo 'set exactly one' >&2
      exit 1
      ;;
    *'run archive-push '*)
      cat >/dev/null
      echo "digest=$digest"
      ;;
    *'get configmap '*)
      printf '%s\n' '{"items":[{"data":{"namespace":"team-a","name":"app","repositories":"team-a/app\nteam-a/app/source"}}]}'
      ;;
    *'exec -i registry-check '*)
      case "${!#}" in
        team-a/app|team-a/app/source)
          case "$LOOKUP" in
            error) return 7 ;;
            missing|gone|offline) echo "{}"; echo 404 ;;
            empty) echo '{"tags":[]}'; echo 200 ;;
            denied) echo "{}"; echo 403 ;;
            invalid) echo "{}"; echo 200 ;;
            present) echo '{"tags":["old"]}'; echo 200 ;;
          esac
          ;;
        team-a/handmade/manifests/1)
          case "$LOOKUP" in
            gone) echo 404 ;;
            offline) return 7 ;;
            *) echo 200 ;;
          esac
          ;;
        *) cat >/dev/null ;;
      esac
      ;;
    *'get build '*latestImage*)
      case "$2/$5" in team-a/whoami|team-a/app) echo "registry/app:old@old" ;; esac
      ;;
    *'get build '*lastBuildRunRef*) echo "$5-run" ;;
    *'get buildrun '*)
      local request="" phase=Succeeded revision=$digest
      case "$2/$5" in
        team-a/whoami-run)
          local manifest=$tmp/applied
          if [[ -e $tmp/previous && ! -e $tmp/resolved ]]; then
            manifest=$tmp/previous
          else
            phase=$OUTCOME
          fi
          request=$(yq -r 'select(.kind == "Build" and .metadata.name == "whoami" and .metadata.namespace == "team-a")
            | .metadata.annotations."builder.zeabur.com/rebuild"' "$manifest")
          ;;
        team-a/app-run) if [[ ! -e $tmp/resolved ]]; then revision=old; phase=Failed; fi ;;
        *) phase=Failed ;;
      esac
      jq -n --arg req "$request" --arg phase "$phase" --arg digest "$digest" --arg revision "$revision" \
        '{spec:{revision:$revision},status:{observedRebuild:$req,phase:$phase,reason:"SourceFailed",
          message:"this attempt",image:"registry/app",tags:["new"],imageDigest:$digest}}'
      ;;
  esac
}
export -f helm date sleep kubectl

OUTCOME=Succeeded bash scripts/deploy-example.sh test whoami >"$tmp/first"
cp "$tmp/applied" "$tmp/previous"
if OUTCOME=Failed bash scripts/deploy-example.sh test whoami >"$tmp/second" 2>&1; then
  echo "failed rebuild accepted an old image" >&2
  cat "$tmp/second" >&2
  exit 1
fi
grep -F "registry/app:new@$digest" "$tmp/first"
grep -F 'SourceFailed: this attempt' "$tmp/second"

archive() {
  rm -f "$tmp/resolved" "$tmp/expired"
  LOOKUP=$1 bash scripts/example-archive.sh test
}
archive missing >"$tmp/missing"
grep -F 'deleting team-a/app deletes team-a/app/source' "$tmp/missing"
archive empty >"$tmp/empty"

reject() {
  if archive "$1" >"$tmp/error" 2>&1; then
    echo "archive check accepted $1" >&2
    exit 1
  fi
  grep -Fq "$2" "$tmp/error" || { cat "$tmp/error" >&2; exit 1; }
}
reject error 'cannot list tags for team-a/app: registry request failed'
reject denied 'cannot list tags for team-a/app: HTTP 403'
reject invalid 'invalid tag list'
reject present 'team-a/app has tags'
reject gone 'team-a/handmade: missing tag 1'
reject offline 'cannot check team-a/handmade: registry request failed'
