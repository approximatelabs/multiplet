#!/usr/bin/env bash
# story: US-12 Lifetime, warnings, extend
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_model
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name life)}
spec:
  command: This is an automated test. Call your wait tool for 900 seconds, again whenever it returns. If you receive any notice about your remaining time or lifetime, publish it verbatim with kind "warning", then wait again.
  model: $STORY_MODEL
  lifetime: {seconds: 150, warnings: [100, 50]}
  agents:
    - {name: a, vm: none}
    - {name: b, vm: none}
YAML
launch_running "$TMP/f.yaml" life
F=$FLEET
wait_stopped "$F" 600 || fail "the fleet did not stop at the end of its lifetime (phase $PHASE)"
s=$(status_json "$F")
[[ $(jq -r .stop.reason <<<"$s") == lifetime ]] && ok "it stopped with reason lifetime" || bad "stop reason: $(jq -c .stop <<<"$s")"
[[ $(jq -r .state <<<"$s") == stopped ]] && ok "expiry reads as an ordinary stop (state stopped)" || bad "state after expiry: $(jq -r .state <<<"$s")"
alerts=$(mp logs "$F" | jq -r 'select((.kind | test("^(incident|alert)")) and (tostring | test("lifetime|expir"; "i"))) | .kind' | sort -u | tr '\n' ' ')
[[ -z $alerts ]] && ok "expiry raised no incident or alert" || bad "expiry raised: $alerts"
mp outbox "$F" >"$TMP/ob.jsonl" 2>/dev/null
for ag in a b; do
  n=$(jq -c --arg a $ag 'select(.agent == $a and (.kind == "warning" or (.text // "" | test("lifetime|remaining|stop"; "i"))))' "$TMP/ob.jsonl" | wc -l)
  ((n >= 1)) && ok "agent $ag was warned before the end (it published the notice)" || bad "agent $ag published no lifetime warning (none reached it, or it did not relay it)"
done
r=$(mp resume --yes "$F" 2>&1); rc=$?
((rc != 0)) && grep -q lifetime_spent <<<"$r" && ok "resume of an expired fleet is refused: lifetime_spent" || bad "resume of an expired fleet: exit $rc ${r:0:200}"
mp extend --yes "$F" 120 >/dev/null 2>&1 && ok "extend accepted on the stopped fleet" || bad "extend refused"
mp resume --yes "$F" >/dev/null 2>&1 && wait_running "$F" 300 && ok "after extend, resume runs again" || bad "resume after extend did not run (phase $PHASE)"
stop_fleet "$F"
# No lifetime: runs until stopped.
cat >"$TMP/m.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name nolife)}
spec:
  command: Wait.
  apps:
$(idle_app)
  agents:
    - {name: a, vm: none, app: idle}
YAML
launch "$TMP/m.yaml" nolife || fail "launch refused: $LAUNCH_ERR"
s=$(status_json "$FLEET")
jq -e '.lifetime_mode == "manual" or (.lifetime_s == null and .remaining_seconds == null)' <<<"$s" >/dev/null \
  && ok "a fleet file with no lifetime runs until stopped" || bad "a fleet file with no lifetime gets lifetime_mode $(jq -r .lifetime_mode <<<"$s"), lifetime_s $(jq -r .lifetime_s <<<"$s")"
finish
