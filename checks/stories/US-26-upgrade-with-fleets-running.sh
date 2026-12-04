#!/usr/bin/env bash
# story: US-26 Upgrade with fleets running
# scope: open
# timeout: 3600
source "$(dirname "$0")/lib.sh"
# Needs STORY_UPGRADE_CMD: a command that installs a new version on the node that runs this
# target's fleets (for example `./install.sh --yes` from a newer checkout on that machine).
[[ -n ${STORY_UPGRADE_CMD:-} ]] || skip "needs STORY_UPGRADE_CMD, the command that installs a new version on the node"
need_model
cat >"$TMP/fleet.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name upgrade)}
spec:
  command: Every time you receive a message that names a request id, publish a reply with reply_to set to it and the text "alive". Otherwise wait 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 3000}
  agents:
    - {name: a, vm: {memoryMiB: 512}}
YAML
launch_running "$TMP/fleet.yaml" upgrade
F=$FLEET
r=$(mp message --yes "$F" before | jq -r .request_id)
wait_outbox "$F" "(.reply_to == \"$r\")" 180 && ok "the agent answers before the upgrade" || bad "no answer before the upgrade"
t0=$SECONDS
bash -c "$STORY_UPGRADE_CMD" >"$TMP/upgrade.log" 2>&1 && ok "upgrade finished in $((SECONDS - t0)) s" || bad "upgrade command failed: $(tail -c 200 "$TMP/upgrade.log")"
p=$(phase_of "$F")
[[ $p == running ]] && ok "the fleet is still running after the upgrade" || {
  r2=$(mp resume --yes "$F" 2>&1); wait_running "$F" 300 && ok "the fleet resumed after a runtime change" || bad "fleet phase $p after the upgrade; resume: ${r2:0:200}"; }
r=$(mp message --yes "$F" after | jq -r .request_id)
wait_outbox "$F" "(.reply_to == \"$r\")" 300 && ok "the agent takes turns after the upgrade" || bad "no turn after the upgrade"
finish
