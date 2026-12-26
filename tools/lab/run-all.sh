#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
output="${1:?usage: $0 OUTPUT_DIR [CONNECTIONS] [ENDURANCE_SECONDS]}"
connections="${2:-20}"
endurance="${3:-0}"
mkdir -p "$output"
output="$(cd "$output" && pwd)"
"$root/tools/lab/build-app.sh" "$output/bin" >"$output/build.log" 2>&1
lab="$output/bin/stadesk-lab"
failures=0

measure() {
  local name="$1"
  shift
  "$lab" "$@" >"$output/$name.json" 2>"$output/$name.log" || true
  local verdict
  verdict="$(jq -rs 'if length == 0 then "INVALID" elif all(.[]; .result == "PASS") then "PASS" else "FAIL" end' "$output/$name.json")"
  printf '%-28s %s\n' "$name" "$verdict"
  [ "$verdict" = "PASS" ] || failures=$((failures + 1))
}

latency_below() {
  local name="$1" limit="$2"
  if jq -e --argjson limit "$limit" '.latency_ms_p95 < $limit' "$output/$name.json" >/dev/null 2>&1; then
    printf '%-28s PASS\n' "$name-latency"
  else
    printf '%-28s FAIL\n' "$name-latency"
    failures=$((failures + 1))
  fi
}

run_check() {
  local name="$1"
  shift
  if "$@" >"$output/$name.log" 2>&1; then
    printf '%-28s PASS\n' "$name"
  else
    printf '%-28s FAIL\n' "$name"
    failures=$((failures + 1))
  fi
}

cd "$root/app"
run_check viewer-tests node --test tests/video.mjs
run_check viewer-types npx tsc --noEmit -p .
cd "$root"
run_check rust-tests cargo test --release --workspace
measure connections session --scene static --seconds 1 --repeat "$connections"
measure lost-keyframe session --scene static --viewer late --decoder-delay-ms 150 --seconds 4
measure older-viewer session --scene static --viewer legacy --decoder-delay-ms 150 --seconds 4
measure mouse session --scene mouse --seconds 6
measure motion session --scene motion --seconds 6
measure resize session --scene resize --seconds 6
measure relay session --scene mouse --route relay --seconds 6
measure slow-link session --scene motion --route relay --bandwidth-kbps 3000 --delay-ms 25 --seconds 10
measure slow-viewer session --scene motion --route relay --slow-side viewer --bandwidth-kbps 1000 --delay-ms 30 --seconds 12
latency_below slow-viewer 1500
for scene in static motion mouse; do
  measure "app-$scene" app --app "$output/bin/stadesk-lab-app" --work "$output/work-$scene" --scene "$scene" --seconds 5
done
jq -r '"window visible: \(.window_visible), input: \(.input)"' "$output/app-mouse.json" 2>/dev/null || true
if [ "$endurance" -gt 0 ]; then
  measure endurance session --scene mouse --seconds "$endurance"
fi
echo "failures: $failures"
[ "$failures" -eq 0 ]
