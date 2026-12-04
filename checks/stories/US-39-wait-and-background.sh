#!/usr/bin/env bash
# story: US-39 Wait and work in the background
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_model
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name wait)}
spec:
  command: >-
    Automated test; follow the operator's messages exactly and answer each with publish, reply_to
    set to its request id, unless it says otherwise. Between messages call your wait tool for 1200 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 2000}
  agents:
    - {name: a, vm: {memoryMiB: 1024}}
YAML
launch_running "$TMP/f.yaml" wait
F=$FLEET
ask_wait() { # TEXT TIMEOUT -> reply text in REPLY, seconds in TOOK
  local t0=$SECONDS r; r=$(mp message --yes "$F" "$1" | jq -r .request_id)
  REPLY=; wait_outbox "$F" "(.reply_to == \"$r\")" "$2" && REPLY=$(jq -r "select(.reply_to == \"$r\") | .text" "$TMP/outbox.jsonl" | tail -1)
  TOOK=$((SECONDS - t0)); LAST_REQ=$r
}
ask_wait "What is the longest a single shell command of yours may run before it is cut off? Reply with just the number of seconds." 180
grep -qw 60 <<<"$REPLY" && ok "the agent knows the 60 s command cap ($REPLY)" || bad "the agent states the command cap as '$REPLY'"
ask_wait "Run exactly this shell command: nohup sh -c 'sleep 75; echo done > /tmp/bg-done' >/dev/null 2>&1 & — then use your wait tool to wait for the file /tmp/bg-done to appear, then reply with the file's content." 420
[[ $REPLY == *done* ]] && ((TOOK >= 70)) && ok "a background process outlived the command cap and a file wait returned on it (${TOOK} s)" || bad "background/file wait: reply '$REPLY' after ${TOOK} s"
ask_wait "Run exactly: sleep 40 & — then wait on that process id with your wait tool, then reply 'pid done'." 300
[[ $REPLY == *pid* ]] && ((TOOK >= 35 && TOOK <= 120)) && ok "a PID wait returned when the process ended (${TOOK} s)" || bad "PID wait: reply '$REPLY' after ${TOOK} s"
# A message ends a wait and arrives as the next turn.
r=$(mp message --yes "$F" "Call your wait tool for 1200 seconds now. When it returns, reply with the text of the message that woke you." | jq -r .request_id)
for i in $(seq 1 30); do [[ $(mp status --live "$F" | jq -r '.agent_states.states[0]') == waiting ]] && break; sleep 3; done
sleep 10; t0=$SECONDS; wk="wake$RANDOM"
mp message --yes "$F" "$wk" >/dev/null
if wait_outbox "$F" "(.text // \"\" | test(\"$wk\"))" 180; then ok "a message ended a 1200 s wait after $((SECONDS - t0)) s"
else bad "a message did not end the wait within 180 s"; fi
# A message during a long tool call is delivered after the call returns.
r=$(mp message --yes "$F" "Run the shell command: sleep 45; echo finished-call — then reply with its output and the text of every message you received meanwhile." | jq -r .request_id)
sleep 15; mid="mid$RANDOM"; mp message --yes "$F" "$mid" >/dev/null
if wait_outbox "$F" "(.reply_to == \"$r\")" 300; then
  t=$(jq -r "select(.reply_to == \"$r\") | .text" "$TMP/outbox.jsonl" | tail -1)
  [[ $t == *finished-call* ]] && ok "a message did not interrupt the running tool call" || bad "the tool call did not finish normally: $t"
  [[ $t == *$mid* ]] && ok "the message sent during the call arrived with the next turn" || bad "the message sent during the call is not in the next turn: $t"
else bad "no reply after the long tool call"; fi
# A timer set before a stop fires after resume at its remaining time.
r=$(mp message --yes "$F" "Use your wait tool as a timer for exactly 240 seconds (no other wake-up), then publish the text 'timer fired' with no reply_to." | jq -r .request_id)
sleep 60; stop_fleet "$F"; wait_stopped "$F" || bad "stop failed"; sleep 30
early=$(mp outbox "$F" | jq -c 'select(.text // "" | test("timer fired"))' | wc -l)
((early == 0)) || bad "the timer fired before the stop, $((60)) s into a 240 s timer"
seq0=$(mp outbox "$F" | jq -s 'map(.seq) | max // 0')
mp resume --yes "$F" >/dev/null 2>&1; wait_running "$F" || bad "resume failed"
t0=$SECONDS
if wait_outbox "$F" "(.seq > $seq0 and (.text // \"\" | test(\"timer fired\")))" 420; then
  dt=$((SECONDS - t0)); ((dt >= 120)) && ok "the timer fired ${dt} s after resume, not early" || bad "the timer fired ${dt} s after resume (early; about 180 s remained)"
else bad "the timer never fired after resume"; fi
gap "every wait being bounded at 30 minutes (a 30-minute run)"
finish
