#!/usr/bin/env bash
# story: SR-09 Durability and visible failure
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_model
# Missing or corrupt state: the manager exits non-zero with an explicit error and creates nothing.
if has_command node; then
  d=$TMP/state
  out=$(timeout 30 "$MP" node --state "$d/missing" list 2>&1); rc=$?
  ((rc != 0)) && [[ ! -e $d/missing ]] && ok "a missing state path: exit $rc, '$(head -c 80 <<<"$out")', nothing created" || bad "a missing state path: exit $rc, created: $(ls "$d/missing" 2>/dev/null)"
  mkdir -p "$d/corrupt"; head -c 8192 /dev/urandom >"$d/corrupt/control.sqlite"
  out=$(timeout 30 "$MP" node --state "$d/corrupt" list 2>&1); rc=$?
  ((rc != 0)) && [[ $(ls "$d/corrupt") == control.sqlite ]] && ok "a corrupt state: exit $rc, '$(head -c 80 <<<"$out")'" || bad "a corrupt state: exit $rc, files: $(ls "$d/corrupt" | tr '\n' ' ')"
else
  bad "no multiplet node command to start the manager with"
fi
# An acknowledged message to a stopped fleet is delivered after resume, never dropped.
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name durable)}
spec:
  command: Whenever you receive a message, publish its exact text as a result. Otherwise wait 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 1200}
  agents:
    - {name: a, vm: none}
YAML
launch_running "$TMP/f.yaml" durable
F=$FLEET
stop_fleet "$F"; wait_stopped "$F" || fail "stop failed"
tok="kept$RANDOM$RANDOM"
r=$(mp message --yes "$F" "$tok" 2>&1)
if jq -e .request_id <<<"$r" >/dev/null 2>&1; then
  ok "a message to a stopped fleet is acknowledged"
  mp resume --yes "$F" >/dev/null 2>&1; wait_running "$F" || bad "resume failed"
  wait_outbox "$F" "(.text // \"\" | test(\"$tok\"))" 300 && ok "the acknowledged message was delivered after resume" || bad "the acknowledged message was never delivered"
else
  grep -qi 'stopped\|not running\|resume' <<<"$r" && ok "a message to a stopped fleet is refused visibly (${r:0:100})" || bad "message to a stopped fleet: ${r:0:200}"
fi
gap "SIGKILL of every service (or power-off) during a save and right after a message acknowledgement needs root on the node (STORY_NODE_SHELL)"
gap "filling the journal disk needs root on the node"
finish
