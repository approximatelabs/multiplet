#!/usr/bin/env bash
# story: US-41 Publish results
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_model
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name publish)}
spec:
  command: >-
    Automated test; follow exactly. Write the text "report body" to /shared/results/a/report.txt
    with your shell. Then call publish once with kind "result", text "story publish", data
    {"n": 7} and files ["/shared/results/a/report.txt"]. Then, whenever an operator message names
    a request id, answer with publish, reply_to set to that id. Otherwise call your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 900}
  agents:
    - {name: a, vm: {memoryMiB: 512}}
YAML
launch_running "$TMP/f.yaml" publish
F=$FLEET
if wait_outbox "$F" '.text == "story publish"' 300; then
  e=$(jq -c 'select(.text == "story publish")' "$TMP/outbox.jsonl" | head -1)
  [[ $(jq -r .agent <<<"$e") == a ]] && ok "the entry's author is stamped as a" || bad "author: $(jq -r .agent <<<"$e")"
  [[ $(jq -r .kind <<<"$e") == result ]] && ok "kind result" || bad "kind: $(jq -r .kind <<<"$e")"
  [[ $(jq -c .data <<<"$e") == '{"n":7}' ]] && ok "data kept" || bad "data: $(jq -c .data <<<"$e")"
  jq -e '.files | tostring | test("report.txt")' <<<"$e" >/dev/null && ok "file paths kept" || bad "files: $(jq -c .files <<<"$e")"
  jq -e 'has("seq") and has("at")' <<<"$e" >/dev/null && ok "seq and time stamped" || bad "no seq/at"
  fetch "$F" results/a/report.txt | grep -q 'report body' && ok "the published file is readable" || bad "the published file is not readable"
else
  bad "the agent's publish never appeared"
fi
r=$(mp message --yes "$F" "Reply with the text 'replied'." | jq -r .request_id)
timeout 300 "$MP" replies "$F" "$r" --follow --timeout 240 >"$TMP/rep" 2>&1
mp replies "$F" "$r" | jq -e '((.answered | if type == "array" then length else . end) >= 1) and (.pending | length == 0)' >/dev/null 2>&1 && ok "a reply_to reply shows in multiplet replies" || bad "multiplet replies: $(mp replies "$F" "$r" 2>&1 | head -c 200)"
dups=$(mp outbox "$F" | jq -r 'select(.text == "story publish") | .seq' | wc -l)
((dups == 1)) && ok "the entry appears exactly once" || bad "the entry appears $dups times"
stop_fleet "$F"
sed -e 's/name: st-.*-publish}/name: '"$(fleet_name nopublish)"'}/' -e 's/^  agents:/  tools: {publish: false}\n  agents:/' "$TMP/f.yaml" >"$TMP/g.yaml"
launch_running "$TMP/g.yaml" nopublish
G=$FLEET
sleep 90
n=$(mp outbox "$G" | jq -r 'select(.agent != "operator") | .seq' | wc -l)
((n == 0)) && ok "tools.publish: false: the agent cannot publish" || bad "tools.publish: false, yet $n entries were published"
gap "killing the harness during a burst of publishes needs root on the node (STORY_NODE_SHELL)"
finish
