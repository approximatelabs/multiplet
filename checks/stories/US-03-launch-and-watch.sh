#!/usr/bin/env bash
# story: US-03 Launch and watch
# scope: open
# timeout: 900
source "$(dirname "$0")/lib.sh"
need_model

name=$(fleet_name watch)
cat >"$TMP/fleet.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $name}
spec:
  command: Use your publish tool once with the text "hello from the watch check". Then call your wait tool for 600 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 150}
  agents:
    - {name: a, vm: {memoryMiB: 512}}
EOF

# 1. run --watch: an id, then phase, agents up and stage times, until the fleet stops.
timeout 600 "$MP" run --yes --watch --name "$name" "$TMP/fleet.yaml" >"$TMP/watch.out" 2>&1; rc=$?
FLEET=$(grep -o '"fleet_id": *"[^"]*"' "$TMP/watch.out" | head -1 | sed 's/.*"\([^"]*\)"$/\1/')
[[ -n $FLEET ]] || fail "run --watch printed no fleet id (exit $rc): $(head -c 300 "$TMP/watch.out")"
track_fleet "$FLEET" "$name"
ok "run --watch returned fleet id $FLEET"
((rc == 0)) && ok "watch exited 0 after a normal (lifetime) stop" || bad "watch exited $rc after a normal lifetime stop"
grep -Eq 'running .*agents=1' "$TMP/watch.out" && ok "watch shows phase and agents" || bad "watch output lacks phase/agents: $(tail -c 200 "$TMP/watch.out")"
missing=()
for stage in submitted built admitted booted 'first.model'; do grep -Eqi "$stage" "$TMP/watch.out" || missing+=("$stage"); done
((${#missing[@]} == 0)) && ok "watch shows stage times" || bad "watch output does not show stage times: ${missing[*]}"
st=$(status_json "$FLEET")
smiss=()
for stage in submitted built admitted booted; do jq -e --arg s "$stage" '.timings.stages[$s].at' <<<"$st" >/dev/null || smiss+=("$stage"); done
jq -e '.timings.stages | keys | map(select(test("model"))) | length > 0' <<<"$st" >/dev/null || smiss+=("first model call")
((${#smiss[@]} == 0)) && ok "status carries every stage time" || bad "status timings.stages lacks: ${smiss[*]}"

# 2. list, status, logs by id and by display name.
mp list 2>/dev/null | jq -e --arg f "$FLEET" '.items[] | select(.fleet_id == $f)' >/dev/null \
  && ok "the new fleet appears in multiplet list" || bad "multiplet list (no filter) does not show the new fleet (it pages oldest first without following next_cursor)"
mp list --name "$name" | jq -e --arg f "$FLEET" '.items[0].fleet_id == $f' >/dev/null && ok "list --name finds it" || bad "list --name does not find it"
[[ $(mp status "$name" | jq -r .fleet_id) == "$FLEET" ]] && ok "status by display name" || bad "status by display name failed"
[[ $(mp status "$FLEET" | jq -r .display_name) == "$name" ]] && ok "status by id" || bad "status by id failed"
n=$(timeout 15 "$MP" logs --follow "$name" 2>/dev/null | wc -l)
((n > 0)) && ok "logs --follow by name prints events ($n)" || bad "logs --follow by name printed nothing"
n=$(mp logs "$FLEET" 2>/dev/null | jq -c . 2>/dev/null | wc -l)
((n > 0)) && ok "logs by id" || bad "logs by id printed nothing"
timeout 60 "$MP" watch "$name" >/dev/null 2>&1; rc=$?
((rc == 0)) && ok "watch by name on a normally stopped fleet exits 0" || bad "watch by name exited $rc on a normally stopped fleet"

# 3. watch exits non-zero on a failure stop: a setup script that fails stops the fleet (build_failed).
printf '#!/bin/sh\necho "story check: failing on purpose" >&2\nexit 7\n' >"$TMP/fail-setup.sh"
cat >"$TMP/failing.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name failing)}
spec:
  command: Never runs.
  lifetime: {seconds: 120}
  images:
    broken: {setup: ./fail-setup.sh}
  apps:
$(idle_app)
  agents:
    - {name: a, vm: {image: broken, memoryMiB: 512}, app: idle}
EOF
launch "$TMP/failing.yaml" failing || fail "launch of the failing fleet refused: $LAUNCH_ERR"
timeout 600 "$MP" watch "$FLEET" >"$TMP/watch2.out" 2>&1; rc=$?
reason=$(status_json "$FLEET" | jq -r '.stop.reason // .phase')
if ((rc != 0 && rc != 124)); then ok "watch exits $rc on a failure stop ($reason)"
else bad "watch exited $rc on a failure stop (stop reason: $reason)"; fi
finish
