#!/usr/bin/env bash
# story: US-46 With a local model, prompts stay on the machine
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
# Needs a single machine with only a local endpoint (STORY_LOCAL_MODEL) and root to record the
# host's outbound traffic (STORY_NODE_SHELL, with tcpdump on the node).
is_hosted && skip "needs a single machine with a local model endpoint; this endpoint is a hosted service"
node_root || skip "recording the host's outbound traffic needs root on the node (STORY_NODE_SHELL)"
[[ -n ${STORY_LOCAL_MODEL:-} ]] || skip "needs STORY_LOCAL_MODEL, a model served on this machine or network"
canary="mplocal$RANDOM$RANDOM"
on_node "timeout 300 tcpdump -i any -w /tmp/story-us46.pcap 'not net 10.0.0.0/8 and not net 127.0.0.0/8 and not net 100.64.0.0/10' >/dev/null 2>&1 &" || fail "could not start tcpdump"
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name local)}
spec:
  command: "Repeat this word in a publish: $canary. Then wait 600 seconds."
  model: $STORY_LOCAL_MODEL
  lifetime: {seconds: 400}
  network: {default: {egress: none}}
  agents:
    - {name: a, vm: none}
YAML
launch_running "$TMP/f.yaml" local
wait_outbox "$FLEET" "(.text // \"\" | test(\"$canary\"))" 240 && ok "the fleet ran on the local model" || bad "the local-model fleet did not publish"
sleep 60
hits=$(on_node "tcpdump -A -r /tmp/story-us46.pcap 2>/dev/null | grep -c $canary")
((hits == 0)) && ok "the canary is in no outbound packet" || bad "the canary appears in $hits outbound packets"
gap "listing every outbound destination against the configured endpoint is not scripted yet"
finish
