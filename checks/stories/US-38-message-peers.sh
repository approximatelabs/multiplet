#!/usr/bin/env bash
# story: US-38 Message peers
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_model
tok="dm$RANDOM$RANDOM"
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name peers)}
spec:
  command: >-
    Automated test; follow exactly. If you are agent-0000, send one direct message with the text
    "$tok" to agent-0001. Whenever you receive a direct message from another agent, publish a result
    with text "got <the text> from <the sender id>". Whenever you receive an operator message that
    names a request id, follow it and answer with publish, reply_to set to that id. Otherwise call
    your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 1200}
  apps:
    channels:
      config:
        channels:
          - {name: squad, size: 2}
          - {name: ring, modulo: 2}
          - {name: pair, members: [agent-0000, agent-0003]}
  agents:
    - {name: agent, count: 4, vm: none}
YAML
launch_running "$TMP/f.yaml" peers
F=$FLEET
if wait_outbox "$F" "(.agent == \"agent-0001\" and (.text // \"\" | test(\"$tok\")))" 300; then
  t=$(jq -r "select(.agent == \"agent-0001\" and (.text // \"\" | test(\"$tok\"))) | .text" "$TMP/outbox.jsonl" | head -1)
  grep -q 'agent-0000' <<<"$t" && ok "the DM arrived, stamped from agent-0000 ($t)" || bad "the DM arrived without the sender: $t"
else
  bad "agent-0001 never reported the DM"
fi
api GET "/fleets/$F/view/default/api/map/messages?q=$tok" >"$TMP/dm"
grep -q "$tok" "$TMP/dm" && grep -q 'agent-0000' "$TMP/dm" && ok "the run records the DM with its runtime sender" || bad "the DM is not in map/messages (HTTP $API_CODE)"
r=$(mp message --yes "$F" "List the channels you belong to with your channel tools, then publish their names, comma-separated, as the reply text." | jq -r .request_id)
sleep 5; timeout 300 "$MP" replies "$F" "$r" --follow --timeout 240 >/dev/null 2>&1
mp outbox "$F" --reply-to "$r" >"$TMP/ch.jsonl"
want_of() { case $1 in agent-0000) echo "squad-1 ring-0 pair";; agent-0001) echo "squad-1 ring-1";; agent-0002) echo "squad-2 ring-0";; agent-0003) echo "squad-2 ring-1 pair";; esac; }
for a in agent-0000 agent-0001 agent-0002 agent-0003; do
  got=$(jq -r --arg a $a 'select(.agent == $a) | .text' "$TMP/ch.jsonl" | head -1)
  [[ -z $got ]] && { bad "$a did not report its channels"; continue; }
  miss=; for c in full_fleet $(want_of $a); do grep -q "$c" <<<"$got" || miss+=" $c"; done
  extra=; for c in squad-1 squad-2 ring-0 ring-1 pair; do grep -qw -- "$c" <<<"$got" && ! grep -qw -- "$c" <<<"$(want_of $a)" && extra+=" $c"; done
  [[ -z $miss$extra ]] && ok "$a is in full_fleet and exactly its declared channels" || bad "$a channels '$got' (missing:$miss extra:$extra)"
done
stop_fleet "$F"
cat >"$TMP/g.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name alone)}
spec:
  command: >-
    Automated test. When you receive an operator message that names a request id, answer it with
    publish, reply_to set to that id. Otherwise call your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 900}
  permissions:
    default: {message: none}
  agents:
    - {name: agent, count: 2, vm: none}
YAML
launch_running "$TMP/g.yaml" alone
G=$FLEET
r=$(mp message --yes "$G" "Publish, as the reply text, the exact names of all tools you have, comma-separated." | jq -r .request_id)
sleep 5; timeout 300 "$MP" replies "$G" "$r" --follow --timeout 240 >/dev/null 2>&1
tools=$(mp outbox "$G" --reply-to "$r" | jq -r .text | head -1)
if [[ -z $tools ]]; then bad "no tool list reported under message: none"
elif grep -qiE 'send_message|channel' <<<"$tools"; then bad "message: none still offers messaging tools: $tools"
else ok "message: none removes messaging and channel tools ($tools)"; fi
finish
