#!/usr/bin/env bash
# story: US-06 Know why it waits
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_endpoint
# Filling the machine is only allowed on a dedicated test target: set STORY_ALLOW_FILL=1.
q=$(mp queue 2>&1) && jq -e '.items | type == "array"' <<<"$q" >/dev/null && ok "multiplet queue answers" || bad "multiplet queue failed: ${q:0:200}"
if [[ ${STORY_ALLOW_FILL:-0} != 1 ]]; then
  gap "filling the target so a fleet queues (set STORY_ALLOW_FILL=1 on a dedicated test target)"
  finish
fi
avail=$(jq -r '.available.memory_mib // empty' "$TMP/limits.json")
[[ $avail =~ ^[0-9]+$ ]] || fail "limits.available.memory_mib is not reported, so the check cannot size a filling fleet"
maxvm=$(jq -r '.limits.max_vm_memory_mib' "$TMP/limits.json")
n=$(( (avail + maxvm - 1) / maxvm ))
mkf() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $1}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
  agents:
    - {name: a, count: $2, vm: {memoryMiB: $3, cpuQuota: 0.1}, app: idle}
YAML
}
mkf "$(fleet_name fill)" "$n" "$maxvm" >"$TMP/fill.yaml"
launch "$TMP/fill.yaml" fill || fail "filling fleet refused: $LAUNCH_ERR"; FILL=$FLEET
wait_phase "$FILL" 'running|queued' 600
mkf x 1 1024 >"$TMP/w1.yaml"; mkf x 1 1024 >"$TMP/w2.yaml"
launch "$TMP/w1.yaml" w1 || fail "launch refused: $LAUNCH_ERR"; W1=$FLEET
launch "$TMP/w2.yaml" w2 || fail "launch refused: $LAUNCH_ERR"; W2=$FLEET
sleep 15
mp queue >"$TMP/q.json"
order=$(jq -r '[.items[].fleet_id] | join(" ")' "$TMP/q.json")
[[ $order == *"$W1"*"$W2"* ]] && ok "queue lists the waiting fleets in start order" || bad "queue order: $order"
jq -e '.items | all(.reason != null and .reason != "")' "$TMP/q.json" >/dev/null && ok "each waiting fleet has a reason" || bad "a queued fleet has no reason"
jq -e '.items | all(has("eta") or has("eta_s") or has("estimated_start"))' "$TMP/q.json" >/dev/null && ok "each waiting fleet has an ETA" || not_implemented "an ETA in multiplet queue"
mp prioritize --yes "$W2" 10 >/dev/null 2>&1 && ok "prioritize accepted" || bad "prioritize refused"
sleep 5
order=$(mp queue | jq -r '[.items[].fleet_id] | join(" ")')
[[ $order == *"$W2"*"$W1"* ]] && ok "prioritize reorders the queue" || bad "queue order after prioritize: $order"
stop_fleet "$FILL"
wait_running "$W2" 600 && ok "the prioritized fleet starts once room frees" || bad "the prioritized fleet did not start"
finish
