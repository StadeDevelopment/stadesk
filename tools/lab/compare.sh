#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: $0 BASELINE_LAB CANDIDATE_LAB OUTPUT_DIR [SECONDS]" >&2
  exit 2
fi
baseline="$1"
candidate="$2"
output="$3"
seconds="${4:-8}"
mkdir -p "$output"

scenarios=(
  "static-ready|--scene static"
  "static-lost-keyframe|--scene static --viewer late --decoder-delay-ms 150"
  "static-old-viewer|--scene static --viewer legacy --decoder-delay-ms 150"
  "mouse-direct|--scene mouse"
  "typing-direct|--scene typing"
  "motion-direct|--scene motion"
  "mouse-relay|--scene mouse --route relay"
  "motion-3mbps|--scene motion --route relay --bandwidth-kbps 3000 --delay-ms 25"
  "mouse-3mbps|--scene mouse --route relay --bandwidth-kbps 3000 --delay-ms 25"
  "typing-1mbps|--scene typing --route relay --bandwidth-kbps 1000 --delay-ms 60"
)

for scenario in "${scenarios[@]}"; do
  name="${scenario%%|*}"
  read -r -a arguments <<<"${scenario#*|}"
  "$baseline" session "${arguments[@]}" --seconds "$seconds" >"$output/$name.before.json" &
  first=$!
  "$candidate" session "${arguments[@]}" --seconds "$seconds" >"$output/$name.after.json" &
  second=$!
  wait "$first" || true
  wait "$second" || true
done

{
  printf 'scenario\tside\tresult\tpath\tfirst\tfps\tp50\tp95\tinput95\tgap\tkbps\tcpu\tmem\tkeys\treq\n'
  for scenario in "${scenarios[@]}"; do
  name="${scenario%%|*}"
  for side in before after; do
    jq -r --arg name "$name" --arg side "$side" \
      '[$name, $side, .result, .path, .first_decoded_ms, .fps, .latency_ms_p50, .latency_ms_p95, .input_ms_p95, .longest_gap_ms, .video_kbps, .cpu_percent_of_one_core, .peak_memory_mb, .keyframes, .keyframe_requests]
       | map(if type == "number" then (. * 10 | round / 10) else . // "-" end) | @tsv' "$output/$name.$side.json"
  done
  done
} | column -t -s $'\t'
