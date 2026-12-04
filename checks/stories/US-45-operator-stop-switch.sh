#!/usr/bin/env bash
# story: US-45 Operator stop switch
# scope: open
# timeout: 900
source "$(dirname "$0")/lib.sh"
need_endpoint
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name kill)}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
  agents:
    - {name: a, count: 2, vm: {memoryMiB: 512}, app: idle}
YAML
launch_running "$TMP/f.yaml" kill
F=$FLEET
t0=$SECONDS; mp stop --yes "$(fleet_name kill)" >/dev/null 2>&1 || bad "stop by name refused"
wait_stopped "$F" 120 && ok "one command stops a named fleet in $((SECONDS - t0)) s" || bad "the stop took longer than 120 s"
wait_saved "$F" 600 && ok "its run is saved (after $SAVED_AFTER s)" || bad "no saved run within 600 s of the stop"
not_implemented "a documented command that cuts a fleet off from its model endpoint (multiplet node inference-policy exists without help or docs)"
if node_root; then gap "freezing and unfreezing the queue with multiplet node hold is not scripted yet"
else gap "freezing the queue (multiplet node hold, undocumented) needs the node's admin token (STORY_NODE_SHELL)"; fi
finish
