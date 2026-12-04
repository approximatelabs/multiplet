#!/usr/bin/env bash
# story: SR-06 VMs, cgroups, memory, network capacity
# scope: open
# heavy: yes
# timeout: 5400
source "$(dirname "$0")/lib.sh"
need_endpoint
# 4,000 tiny VMs on one host, in eight fleets of 500 (8 fleet networks); the memory-pressure,
# address-allocation and orphan-VM tests need root on the node.
[[ ${STORY_ALLOW_FILL:-0} == 1 ]] || skip "a 4,000-VM run needs a dedicated test host (STORY_ALLOW_FILL=1)"
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: x}
spec:
  command: Wait.
  lifetime: {seconds: 1800}
  apps:
$(idle_app)
  vms:
    - {name: tiny, count: 500, vcpu: 1, cpuQuota: 0.05, memoryMiB: 512}
  agents:
    - {name: agent, count: 500, vm: {group: tiny}, app: idle}
YAML
ids=()
for i in 1 2 3 4 5 6 7 8; do launch "$TMP/f.yaml" "tiny$i" || fail "fleet $i refused: $LAUNCH_ERR"; ids+=("$FLEET"); done
t0=$SECONDS; up=0
for f in "${ids[@]}"; do wait_running "$f" 2400 && up=$((up + 1)); done
((up == 8)) && ok "4,000 tiny VMs running on one host in $((SECONDS - t0)) s" || bad "only $up of 8 fleets of 500 VMs reached running"
for f in "${ids[@]}"; do stop_fleet "$f"; done
if node_root; then gap "memory pressure, address allocation and orphan VM tests are not scripted yet"
else gap "memory pressure, remote-login responsiveness, address allocation and orphan VM removal need root on the node (STORY_NODE_SHELL)"; fi
finish
