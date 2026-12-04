#!/usr/bin/env bash
# story: US-23 Accurate usage records
# scope: open
# timeout: 1500
source "$(dirname "$0")/lib.sh"
need_model
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name usage)}
spec:
  command: Run the shell command "uname -a", publish its output as a result, then call your wait tool for 600 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 900}
  agents:
    - {name: a, count: 2, vm: {memoryMiB: 512, cpuQuota: 0.5}}
YAML
launch_running "$TMP/f.yaml" usage
F=$FLEET
wait_outbox "$F" '.kind == "result"' 300 || bad "no agent published"
sleep 30
stop_fleet "$F"; wait_stopped "$F" || fail "stop did not finish"
for i in $(seq 1 36); do api GET "/usage?fleet_id=$F" >"$TMP/u.json"; jq -e '[.items[]? | select(.kind == "stop" or .stop_reason != null)] | length > 0' "$TMP/u.json" >/dev/null 2>&1 && break; sleep 5; done
[[ $API_CODE == 200 ]] && ok "the usage API answers" || fail "usage API: HTTP $API_CODE"
txt=$(jq -c . "$TMP/u.json")
need() { # LABEL REGEX
  grep -qE "$2" <<<"$txt" && ok "usage records carry $1" || bad "usage records lack $1"
}
need "model requests with input/cached/output tokens" '"(input_tokens|cached_tokens|output_tokens)"'
need "per-request latency" '"latency'
need "tool calls" '"tool_calls"|"tools"'
need "measured CPU-seconds per VM" '"cpu_seconds"'
need "RAM over time per VM" '"(memory|ram)_(mib|bytes)_(samples|series|max|p95)'
need "VM sizes and reservations" '"reservation"|"memoryMiB"|"memory_mib"'
need "each start and stop with its cause" '"stop_reason":"[a-z]'
need "Multiplet overhead" '"multiplet_seconds"|"overhead'
# Totals re-derive from raw records: the saved run's per-call tokens sum to its totals.
for i in $(seq 1 100); do api GET "/fleets/$F/view" >"$TMP/v"; src=$(jq -r '.sources[]? | select(.kind == "archive" and .state == "saved") | .source' "$TMP/v" | head -1); [[ -n $src ]] && break; sleep 6; done
if [[ -n $src ]]; then
  api GET "/fleets/$F/view/$src/api/map/summary" >"$TMP/s"
  want=$(jq -r '.T.output' "$TMP/s"); got=0
  for a in a-0000 a-0001; do run_transcript "$F" $a "$src" >"$TMP/t"; got=$((got + $(jq '[.[].tokens.output // 0] | add // 0' "$TMP/t"))); done
  [[ $want == "$got" && $got -gt 0 ]] && ok "summing the raw calls reproduces the output-token total ($got)" || bad "raw calls sum to $got output tokens, the total says $want"
else
  bad "no saved run to re-derive totals from"
fi
if ! is_hosted && grep -qiE '"(credits|cost_credits|price)"' <<<"$txt"; then bad "usage is converted to credits on a single machine"; else ok "usage is not converted to credits here"; fi
finish
