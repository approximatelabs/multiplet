#!/usr/bin/env bash
# story: US-44 Every tool call in a turn runs
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_model
# The full check drives the agent from a scripted endpoint (STORY_SCRIPTED_MODEL, a model name
# whose server answers with several tool calls in one reply). Without one, the default model is
# asked to batch calls, which shows whether batched calls run and are recorded.
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name batch)}
spec:
  command: >-
    Automated test. In your very first reply, make three tool calls at once, in this order:
    publish with text "batch-1", publish with text "batch-2", publish with text "batch-3".
    Then call your wait tool for 900 seconds.
  model: ${STORY_SCRIPTED_MODEL:-$STORY_MODEL}
  lifetime: {seconds: 600}
  agents:
    - {name: a, vm: none}
YAML
launch_running "$TMP/f.yaml" batch
F=$FLEET
wait_outbox "$F" '.text == "batch-3"' 240 || true
order=$(mp outbox "$F" | jq -r 'select(.text // "" | startswith("batch-")) | .text' | tr '\n' ' ')
[[ $order == "batch-1 batch-2 batch-3 " ]] && ok "all three calls ran, in order" || bad "published in order: '$order'"
run_transcript "$F" a >"$TMP/t"
multi=$(jq 'if type == "array" then ([.[] | (.reply.tool_calls // []) | length] | max // 0) else 0 end' "$TMP/t" 2>/dev/null || echo 0)
dsml=$(jq -r '[.[] | .reply.text // ""] | join(" ")' "$TMP/t" 2>/dev/null | grep -c 'invoke name=')
((multi >= 3)) && ok "the transcript shows one reply with $multi tool calls" || bad "the transcript records no reply with several tool calls (max tool_calls $multi; $dsml replies carry raw tool-call markup in their text)"
api GET "/usage?fleet_id=$F" >"$TMP/u"; grep -q '"tool_calls"\|"tools"' "$TMP/u" && ok "usage records show the tool calls" || bad "usage records do not show tool calls"
[[ -n ${STORY_SCRIPTED_MODEL:-} ]] || gap "a scripted endpoint (STORY_SCRIPTED_MODEL) to check that every result returns in the next request, in order"
finish
