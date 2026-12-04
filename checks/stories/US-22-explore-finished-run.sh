#!/usr/bin/env bash
# story: US-22 Explore a finished run
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_model
plant="plant$RANDOM$RANDOM"
probe_script probe.sh <<P
echo "searchable $plant" >/shared/planted.txt
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name replay)}
spec:
  command: >-
    Automated test. agent-0000: send a direct message "dm $plant" to agent-0001. Every agent: publish
    a metric with kind "metric" and data {"metric": "score", "value": 3}, then call your wait tool for 600 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 900}
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: agent, count: 2, vm: {id: box}}
YAML
launch_running "$TMP/f.yaml" replay
F=$FLEET
probe_wait "$F" box 300 || bad "probe did not run"
wait_outbox "$F" '.kind == "metric"' 300 || bad "no metric published"
sleep 30
stop_fleet "$F"; wait_stopped "$F" || fail "stop did not finish"
src=; for i in $(seq 1 100); do api GET "/fleets/$F/view" >"$TMP/v"; src=$(jq -r '.sources[]? | select(.kind == "archive" and .state == "saved") | .source' "$TMP/v" | head -1); [[ -n $src ]] && break; sleep 6; done
[[ -n $src ]] && ok "the stop is a saved run source ($src)" || fail "no saved run source after the stop: $(head -c 200 "$TMP/v")"
v() { api GET "/fleets/$F/view/$src/api/$1" >"$TMP/$2"; }
v map/summary sum; [[ $API_CODE == 200 ]] && ok "the run story (summary) opens" || bad "map/summary: HTTP $API_CODE"
v "map/lines" lines; sz=$(stat -c%s "$TMP/lines"); [[ $API_CODE == 200 ]] && ((sz > 16)) && ok "message lines are served ($sz bytes)" || bad "no message lines (HTTP $API_CODE, $sz bytes)"
v "map/messages?scope=direct&q=$plant" dm; grep -q "$plant" "$TMP/dm" && ok "message search finds the planted DM" || bad "message search did not find the planted DM (HTTP $API_CODE)"
v "search?q=$plant" fs; grep -q 'planted.txt' "$TMP/fs" && ok "file search finds the planted file" || bad "file search did not find planted.txt (HTTP $API_CODE: $(head -c 100 "$TMP/fs"))"
v "metrics/series?metric=score" ms; grep -q 'score\|"value"' "$TMP/ms" && ok "agent-published metrics chart" || bad "metrics/series: HTTP $API_CODE $(head -c 100 "$TMP/ms")"
calls=$(jq -r '.T.calls' "$TMP/sum"); n=$(for a in agent-0000 agent-0001; do run_transcript "$F" $a "$src" >"$TMP/t"; jq length "$TMP/t"; done | paste -sd+ | bc)
[[ $calls == "$n" ]] && ok "the summary's call count equals the transcripts' ($calls)" || bad "summary calls $calls vs transcript entries $n"
# multiplet view on the saved run, fetched locally.
if pull_run "$F" "$src" "$TMP/run"; then
  port=$((20000 + RANDOM % 20000))
  mp view "$TMP/run" --port $port >"$TMP/view.log" 2>&1 & vp=$!
  for i in $(seq 1 30); do curl -sf -o /dev/null "http://127.0.0.1:$port/" && break; sleep 1; done
  t0=$(date +%s%N); code=$(curl -s -o "$TMP/lsum" -w '%{http_code}' "http://127.0.0.1:$port/api/map/summary"); ms=$((($(date +%s%N) - t0) / 1000000))
  [[ $code == 200 ]] && ok "multiplet view serves the saved run (summary in ${ms} ms)" || bad "multiplet view: /api/map/summary HTTP $code ($(tail -c 160 "$TMP/view.log"))"
  [[ $(jq -r .T.calls "$TMP/lsum" 2>/dev/null) == "$calls" ]] && ok "multiplet view and the API agree on the counts" || bad "multiplet view calls $(jq -r .T.calls "$TMP/lsum" 2>/dev/null) vs API $calls"
  if [[ -n ${STORY_BROWSER:-} ]] && browser_dom "http://127.0.0.1:$port/" "$TMP/dom"; then
    e=$(browser_console_errors "$TMP/dom"); ((e == 0)) && ok "no browser console errors (${BROWSER_MS} ms)" || bad "$e browser console errors"
  fi
  kill $vp 2>/dev/null
else
  bad "could not fetch the saved run for multiplet view"
fi
gap "replay canvas drag, two-axis wheel zoom, speed control and per-agent lanes need a browser driver (CDP), not yet scripted"
gap "the 2,048-agent saved run (not scripted yet)"
finish
