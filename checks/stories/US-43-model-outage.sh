#!/usr/bin/env bash
# story: US-43 Model outages do not stop fleets
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
# Needs a model endpoint the check may stop and start: STORY_OUTAGE_MODEL (its name in
# multiplet limits / model list), STORY_OUTAGE_STOP_CMD and STORY_OUTAGE_START_CMD.
[[ -n ${STORY_OUTAGE_MODEL:-} && -n ${STORY_OUTAGE_STOP_CMD:-} && -n ${STORY_OUTAGE_START_CMD:-} ]] \
  || skip "needs a model endpoint the check may stop and restart (STORY_OUTAGE_MODEL, STORY_OUTAGE_STOP_CMD, STORY_OUTAGE_START_CMD)"
STORY_MODEL=$STORY_OUTAGE_MODEL need_model
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name outage)}
spec:
  command: Every time you receive a message naming a request id, reply with publish (reply_to set) and the text "up". Otherwise wait 900 seconds.
  model: $STORY_OUTAGE_MODEL
  lifetime: {seconds: 2000}
  agents:
    - {name: a, count: 2, vm: none}
YAML
launch_running "$TMP/f.yaml" outage
F=$FLEET
ids1=$(mp status --live "$F" | jq -c '.agent_states.ids')
bash -c "$STORY_OUTAGE_STOP_CMD" || fail "could not stop the endpoint"
mp message --yes "$F" "during outage" >/dev/null
sleep 240
s=$(mp status --live "$F")
[[ $(jq -r .phase <<<"$s") == running ]] && ok "the fleet stays running through a 4-minute outage" || bad "fleet phase during the outage: $(jq -r .phase <<<"$s")"
jq -e '.agent_states.states | any(test("back"))' <<<"$s" >/dev/null && ok "agents show as backing off" || bad "agent states during the outage: $(jq -c .agent_states.states <<<"$s")"
bash -c "$STORY_OUTAGE_START_CMD" || fail "could not restart the endpoint"
r=$(mp message --yes "$F" "after outage" | jq -r .request_id)
timeout 400 "$MP" replies "$F" "$r" --follow --timeout 360 >/dev/null 2>&1
mp replies "$F" "$r" | jq -e '.pending | length == 0' >/dev/null && ok "every agent took its next turn after the endpoint returned, with no command" || bad "agents did not all answer after the outage"
[[ $(mp status --live "$F" | jq -c '.agent_states.ids') == "$ids1" ]] && ok "no agent was replaced" || bad "agents were replaced"
mp logs "$F" | jq -e 'select(.kind == "fleet.stopped")' >/dev/null && bad "the fleet stopped during the outage" || ok "nothing was stopped"
finish
