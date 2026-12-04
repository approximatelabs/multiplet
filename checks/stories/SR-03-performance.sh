#!/usr/bin/env bash
# story: SR-03 Performance
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_model
# Gates measured here: submission to fully running for the first-fleet example (< 60 s), a stop
# saved (< 60 s), routine API responses (< 1 s). With --heavy: 1,000 agents up and down (< 2 min
# each). 4,000 VMs on one host is SR-06.
sed -e "s/model: my-model/model: $STORY_MODEL/" -e 's/seconds: 900/seconds: 600/' "$REPO_ROOT/examples/first-fleet.yaml" >"$TMP/first.yaml"
t0=$(date +%s%N)
launch "$TMP/first.yaml" first || fail "launch refused: $LAUNCH_ERR"
F=$FLEET
wait_running "$F" 300 || fail "the first fleet did not reach running"
up=$((($(date +%s%N) - t0) / 1000000))
((up < 60000)) && ok "submission to running: $((up / 1000)).$((up % 1000 / 100)) s (gate 60 s; direction 20 s)" || bad "submission to running took $((up / 1000)) s (gate 60 s)"
st=$(status_json "$F"); ok "stages: $(jq -c '.timings.stages | map_values(.since_submitted_s)' <<<"$st")"
lat() { local best=999999 i t; for i in 1 2 3; do t=$(date +%s%N); "$@" >/dev/null 2>&1; t=$((($(date +%s%N) - t) / 1000000)); ((t < best)) && best=$t; done; echo $best; }
slow=
for c in "status $F" "list --name $(fleet_name first)" "limits" "outbox $F" "logs $F" "queue"; do
  ms=$(lat mp $c); ((ms < 1000)) || slow+=" $c=${ms}ms"
  log "latency: $c ${ms} ms"
done
[[ -z $slow ]] && ok "routine CLI/API calls answer under 1 s" || bad "routine calls over 1 s:$slow"
api GET "/fleets/$F/live" >/dev/null; t=$(date +%s%N); api GET "/fleets/$F/live" >/dev/null; ms=$((($(date +%s%N) - t) / 1000000))
((ms < 1000)) && ok "the live view answers in ${ms} ms" || bad "the live view took ${ms} ms"
t0=$SECONDS; mp stop --yes "$F" >/dev/null
saved=
while ((SECONDS - t0 < 300)); do
  api GET "/fleets/$F/view" >"$TMP/v"; jq -e '.sources[]? | select(.kind == "archive" and .state == "saved")' "$TMP/v" >/dev/null && { saved=$((SECONDS - t0)); break; }
  sleep 2
done
[[ -n $saved ]] && ((saved < 60)) && ok "the stop was saved in ${saved} s (gate 60 s)" || bad "the stop was saved in ${saved:-more than 300} s (gate 60 s)"
if [[ $STORY_HEAVY == 1 ]]; then
  cat >"$TMP/k.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: x}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
  vms:
    - {name: pool, count: 125, vcpu: 1, cpuQuota: 0.25, memoryMiB: 1024}
  agents:
    - {name: agent, count: 1000, vm: {group: pool, agentsPerVm: 8}, app: idle}
YAML
  t0=$SECONDS; launch "$TMP/k.yaml" thousand || fail "1,000-agent launch refused: $LAUNCH_ERR"
  wait_running "$FLEET" 600 && { u=$((SECONDS - t0)); ((u < 120)) && ok "1,000 agents up in $u s" || bad "1,000 agents up in $u s (gate 120 s)"; } || bad "1,000 agents never reached running"
  t0=$SECONDS; stop_fleet "$FLEET"; wait_stopped "$FLEET" 600 && { d=$((SECONDS - t0)); ((d < 120)) && ok "1,000 agents down in $d s" || bad "1,000 agents down in $d s (gate 120 s)"; } || bad "1,000 agents never stopped"
else
  gap "1,000 agents up and down (run with --heavy)"
fi
finish
