#!/usr/bin/env bash
# story: US-21 Local dashboard
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_model
# The browser half needs STORY_BROWSER (headless Chromium) and STORY_DASHBOARD_URL (the local
# dashboard, or the console with a session). The data half reads the same views through the API.
# --heavy runs it on 2,048 agents; otherwise on 4.
n=4; [[ $STORY_HEAVY == 1 ]] && n=2048
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name dash)}
spec:
  command: >-
    Automated test. Read /fleet/agents.json is not needed: the agents are agent-0000 to agent-$(printf %04d $((n - 1))).
    Send one direct message saying "hello dashboard" to the agent whose number is yours plus one
    (the last one sends to agent-0000). Publish a metric: kind "metric", data {"metric": "greetings",
    "value": 1}. Then call your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 1200}
  agents:
    - {name: agent, count: $n, vm: none}
YAML
launch_running "$TMP/f.yaml" dash
F=$FLEET
wait_outbox "$F" '.kind == "metric"' 300 || bad "no agent published a metric"
sleep 20
live=$(mp status --live "$F")
ids=$(jq '.agent_states.ids | length' <<<"$live")
((ids == n)) && ok "per-agent state for all $n agents" || bad "the live view lists $ids agent states for $n agents"
states=$(jq -c '.agent_states.states | unique' <<<"$live"); ok "agent states seen: $states"
total=$(jq '[.metrics.agents | to_entries[] | select(.value | type == "number") | .value] | add' <<<"$live")
((total == n)) && ok "the agent state counts add up to $n" || bad "metrics.agents counts add up to $total for $n agents ($(jq -c .metrics.agents <<<"$live"))"
jq -e '.metrics.model | has("output_tokens_per_s")' <<<"$live" >/dev/null && ok "tokens/s is reported" || bad "no tokens/s"
api GET "/fleets/$F/view/default/api/map/lines" >"$TMP/lines"; sz=$(stat -c%s "$TMP/lines")
[[ $API_CODE == 200 ]] && ((sz > 16)) && ok "the live map serves message lines ($sz bytes)" || bad "map/lines: HTTP $API_CODE, $sz bytes"
api GET "/fleets/$F/view/default/api/map/messages?scope=direct" >"$TMP/all"
api GET "/fleets/$F/view/default/api/map/messages?q=dashboard" >"$TMP/msgs"
if ! grep -q "hello dashboard" "$TMP/all"; then bad "no direct message is recorded in the run (the agents were asked to send one)"
elif grep -q "hello dashboard" "$TMP/msgs"; then ok "direct messages are searchable"; else bad "message search does not find a recorded direct message"; fi
run_transcript "$F" agent-0000 >"$TMP/tr"; jq -e 'length > 0' "$TMP/tr" >/dev/null 2>&1 && ok "transcripts are readable" || bad "no transcript for agent-0000 (HTTP $API_CODE)"
api GET "/fleets/$F/events" >"$TMP/ev"; [[ $API_CODE == 200 ]] && ok "events are readable" || bad "events: HTTP $API_CODE"
api GET "/fleets/$F/metrics?window_s=300" >"$TMP/m"; jq -e '.vms | has("utilization")' "$TMP/m" >/dev/null 2>&1 && ok "VM CPU/RAM against reservation is reported" || bad "no vms.utilization in metrics"
s=$(status_json "$F")
jq -e 'has("multiplet_seconds") and has("active_seconds")' <<<"$s" >/dev/null && ok "Multiplet time and active time are reported" || bad "no overhead split in status"
jq -e 'tostring | test("model_wait|model_seconds|waiting_for_model")' <<<"$s$(cat "$TMP/m")" >/dev/null && ok "model wait time is reported" || bad "no workload / model wait / overhead time split (model wait missing)"
# Counts equal the usage and outbox APIs.
api GET "/fleets/$F/view/default/api/map/summary" >"$TMP/sum"
calls=$(jq -r '.T.calls // empty' "$TMP/sum"); api GET "/usage?fleet_id=$F" >"$TMP/u"
ucalls=$(jq -r '[.. | objects | (.calls? // .requests? // empty) | numbers] | max // empty' "$TMP/u")
if [[ -z $ucalls ]]; then bad "the usage API has no call counts to check the view against"
elif [[ $calls == "$ucalls" ]]; then ok "the view's call count equals the usage API ($calls)"; else bad "view calls $calls vs usage API $ucalls"; fi
metrics=$(mp outbox "$F" --kind metric | wc -l); vm=$(jq -r '.T.metrics // .totals.metrics // empty' "$TMP/sum")
[[ -z $vm || $vm == "$metrics" ]] && ok "metric counts agree with the outbox ($metrics)" || bad "view metric count $vm vs outbox $metrics"
# Actions take effect.
mp extend --yes "$F" 60 >/dev/null 2>&1 && ok "extend takes effect" || bad "extend failed"
r=$(mp message --yes "$F" "ping" --to agent-0000 | jq -r .request_id); [[ -n $r && $r != null ]] && ok "message takes effect" || bad "message failed"
# The browser.
if [[ -n ${STORY_DASHBOARD_URL:-} ]] && browser_dom "$STORY_DASHBOARD_URL" "$TMP/dom"; then
  ((BROWSER_MS < 2000)) && ok "first render in ${BROWSER_MS} ms" || bad "first render took ${BROWSER_MS} ms"
  e=$(browser_console_errors "$TMP/dom"); ((e == 0)) && ok "no browser console errors" || bad "$e browser console errors"
  grep -q "$(fleet_name dash)" "$TMP/dom" && ok "the dashboard lists the fleet" || bad "the dashboard does not list the fleet"
  gap "paste-to-launch, filter, search, pan and zoom timings need a browser driver (CDP), not yet scripted"
else
  gap "the browser half (STORY_BROWSER and STORY_DASHBOARD_URL): first render under 2 s, interactions under 1 s, no console errors, paste-to-launch"
fi
[[ $n == 2048 ]] || gap "the 2,048-agent scale (run with --heavy)"
finish
