#!/usr/bin/env bash
# story: US-04 Steer a live fleet
# scope: open
# timeout: 900
source "$(dirname "$0")/lib.sh"
need_model

cat >"$TMP/fleet.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name steer)}
spec:
  command: >-
    You are a relay in an automated test. Do nothing on your own. Whenever you receive a message
    that names a request id, immediately call publish with reply_to set to that request id and
    text "ack" followed by the message text. Between messages call your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 900}
  agents:
    - {name: a, vm: none}
    - {name: b, vm: none}
    - {name: c, vm: none}
EOF
launch_running "$TMP/fleet.yaml" steer
F=$FLEET
tok="t$RANDOM$RANDOM"

# Broadcast reaches every agent.
r=$(mp message --yes "$F" "all-$tok" 2>&1); rid_all=$(jq -r '.request_id // empty' <<<"$r" 2>/dev/null)
[[ -n $rid_all ]] || fail "message did not return a request id: ${r:0:200}"
# Targeted message reaches exactly a and b.
r=$(mp message --yes "$F" "ab-$tok" --to a b 2>&1); rid_ab=$(jq -r '.request_id // empty' <<<"$r" 2>/dev/null)
[[ -n $rid_ab ]] || fail "message --to did not return a request id: ${r:0:200}"

if wait_outbox "$F" "(.reply_to == \"$rid_all\")" 240; then
  timeout 240 "$MP" replies "$F" "$rid_all" --follow --timeout 200 >"$TMP/replies-all" 2>&1
  answered=$(mp replies "$F" "$rid_all" 2>/dev/null | jq -c '.answered // [] | if type == "array" then map(if type == "object" then .agent else . end) | sort else . end' 2>/dev/null)
  tgt=$(mp replies "$F" "$rid_all" 2>/dev/null | jq -r '.targets // empty' 2>/dev/null)
  [[ $answered == '["a","b","c"]' || $answered == 3 ]] && ok "a broadcast reached a, b and c (all replied)" || bad "broadcast replies: answered=$answered targets=$tgt"
else
  bad "no reply to the broadcast within 240 s"
fi
wait_outbox "$F" "(.reply_to == \"$rid_ab\")" 180 || bad "no reply to the targeted message"
sleep 45
mp outbox "$F" --reply-to "$rid_ab" >"$TMP/ab.jsonl" 2>/dev/null
who=$(jq -s -c 'map(.agent) | unique' "$TMP/ab.jsonl")
[[ $who == '["a","b"]' ]] && ok "message --to a b was answered by exactly a and b" || bad "message --to a b answered by $who"
req=$(mp outbox "$F" --kind request 2>/dev/null | jq -s -c --arg r "$rid_ab" 'map(select(.request_id == $r))[0].data.targets // [] | sort')
[[ $req == '["a","b"]' ]] && ok "the request entry records targets [a,b]" || bad "the request entry records targets $req"

# ask: replies as they arrive, then who has not answered.
timeout 300 "$MP" ask --yes "$F" "ask-$tok" --to a c --timeout 200 >"$TMP/ask.out" 2>&1; rc=$?
grep -q '"reply_to"' "$TMP/ask.out" && ok "ask printed replies" || bad "ask printed no reply (exit $rc): $(tail -c 200 "$TMP/ask.out")"
tail -1 "$TMP/ask.out" | jq -e 'has("pending") and has("answered")' >/dev/null 2>&1 && ok "ask ends with answered and pending" || bad "ask did not end with who has not answered"

# outbox --follow and replies read the same log.
timeout 20 "$MP" outbox "$F" --follow >"$TMP/follow.jsonl" 2>/dev/null
mp outbox "$F" >"$TMP/all.jsonl" 2>/dev/null
a=$(jq -c .seq "$TMP/all.jsonl" | sort -n | tr '\n' ,); b=$(jq -c .seq "$TMP/follow.jsonl" 2>/dev/null | sort -n | tr '\n' ,)
[[ -n $a && $b == "$a"* ]] && ok "outbox --follow prints the same entries" || bad "outbox --follow differs from outbox ($b vs $a)"
rep=$(mp replies "$F" "$rid_ab" 2>/dev/null | jq -c '.replies // empty' 2>/dev/null)
[[ -n $rep ]] && ok "replies reads the request's replies" || bad "replies printed nothing for $rid_ab"

gap "SIGKILL of the manager and harness right after acknowledgement needs root on the node (STORY_NODE_SHELL); see SR-09"
finish
