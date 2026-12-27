#!/usr/bin/env bash
# Runs the "Pick macOS runners" step of .github/workflows/mac-route.yml against made-up
# runner lists and compares its four outputs. The step's own text is cut out of the workflow
# and run, so the test cannot drift from it. `curl` is a stub: nothing reaches the network.
#
# Usage: mac-route-test.sh [workflow file]   (needs bash 4+ and jq, like the step itself)
set -uo pipefail
wf=${1:-$(cd "$(dirname "$0")/../.." && pwd)/.github/workflows/mac-route.yml}
tmp=$(mktemp -d) || exit 1
trap 'rm -rf "$tmp"' EXIT

# The first `run: |` block; its lines are indented by 10 spaces.
awk '/^        run: \|$/ {on=1; next} on && /^ {0,9}[^ ]/ {exit} on {print substr($0, 11)}' "$wf" > "$tmp/step.sh"
grep -q 'GITHUB_OUTPUT' "$tmp/step.sh" || { echo "FAIL: no pick step found in $wf"; exit 1; }

mkdir "$tmp/bin"
cat > "$tmp/bin/curl" <<'STUB'
#!/bin/sh
[ -n "$FAKE_RUNNERS" ] || exit 22
printf '%s\n' "$FAKE_RUNNERS"
STUB
chmod +x "$tmp/bin/curl"

hosted='"macos-latest"'
mini='["self-hosted","macOS","ARM64","mac-mini-16"]'
fails=0
n=0

# runner <name> <status> <busy>
runner() {
  printf '{"name":"%s","status":"%s","busy":%s,"labels":[{"name":"self-hosted"},{"name":"macOS"},{"name":"ARM64"},{"name":"%s"},{"name":"xcode"}]}' "$1" "$2" "$3" "$1"
}
list() { local IFS=,; printf '{"runners":[%s]}' "$*"; }

# check <title> <rs and app expected> <runner list> [VAR=value ...]; tw and ios are always hosted.
check() {
  local title=$1 heavy=$2 runners=$3 want got
  shift 3
  n=$((n + 1))
  want=$(printf 'rs=%s\ntw=%s\napp=%s\nios=%s' "$heavy" "$hosted" "$heavy" "$hosted")
  : > "$tmp/out"
  # The same shell options GitHub uses for `shell: bash`.
  env PATH="$tmp/bin:$PATH" GITHUB_OUTPUT="$tmp/out" FAKE_RUNNERS="$runners" \
    TOKEN=x SWITCH= EVENT=push REPO=o/r HEAD_REPO= "$@" \
    "$BASH" --noprofile --norc -eo pipefail "$tmp/step.sh" > "$tmp/log" 2>&1
  local code=$?
  got=$(cat "$tmp/out")
  if [[ $code == 0 && "$got" == "$want" ]]; then
    echo "ok   $title"
  else
    echo "FAIL $title (exit $code)"
    printf 'want:\n%s\ngot:\n%s\nlog:\n%s\n' "$want" "$got" "$(cat "$tmp/log")"
    fails=$((fails + 1))
  fi
}

m16_idle=$(runner mac-mini-16 online false)
m16_busy=$(runner mac-mini-16 online true)
m16_off=$(runner mac-mini-16 offline false)
m8_idle=$(runner mac-mini-8 online false)
m8_busy=$(runner mac-mini-8 online true)
m8_off=$(runner mac-mini-8 offline false)

check "both idle"                          "$mini"   "$(list "$m16_idle" "$m8_idle")"
check "both idle, other order"             "$mini"   "$(list "$m8_idle" "$m16_idle")"
check "mac-mini-16 busy, other idle"       "$mini"   "$(list "$m16_busy" "$m8_idle")"
check "mac-mini-16 idle, other busy"       "$mini"   "$(list "$m16_idle" "$m8_busy")"
check "both busy"                          "$mini"   "$(list "$m16_busy" "$m8_busy")"
check "other removed, mac-mini-16 idle"    "$mini"   "$(list "$m16_idle")"
check "other removed, mac-mini-16 busy"    "$mini"   "$(list "$m16_busy")"
check "mac-mini-16 offline, other idle"    "$hosted" "$(list "$m16_off" "$m8_idle")"
check "mac-mini-16 removed, other idle"    "$hosted" "$(list "$m8_idle")"
check "both offline"                       "$hosted" "$(list "$m16_off" "$m8_off")"
check "no runner registered"               "$hosted" "$(list)"
check "answer is not JSON"                 "$hosted" "<html>"
check "runner API call fails"              "$hosted" ""

both=$(list "$m16_idle" "$m8_idle")
check "kill switch"                        "$hosted" "$both" SWITCH=Off
check "no token"                           "$hosted" "$both" TOKEN=
check "merge queue"                        "$hosted" "$both" EVENT=merge_group
check "pull request from a fork"           "$hosted" "$both" EVENT=pull_request HEAD_REPO=fork/r
check "pull request from this repo"        "$mini"   "$both" EVENT=pull_request HEAD_REPO=o/r
check "started by hand"                    "$mini"   "$both" EVENT=workflow_dispatch

echo "$((n - fails)) of $n passed"
[[ $fails == 0 ]]
