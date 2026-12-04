#!/usr/bin/env bash
# story: US-10 Guarantees and bursts
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_endpoint
probe_script probe.sh <<'P'
say nproc "$(nproc)"
say memtotal_mib "$(( $(awk '/MemTotal/ {print $2}' /proc/meminfo) / 1024 ))"
spin() { local n=0 end=$((SECONDS + 8)); while ((SECONDS < end)); do n=$((n + 1)); done; echo $n; }
one=$(spin)
spin >/tmp/s1 & spin >/tmp/s2 & wait
two=$(( $(cat /tmp/s1) + $(cat /tmp/s2) ))
say spin_one "$one"; say spin_two "$two"
( sleep 2; head -c 1000M /dev/zero | tail >/dev/null 2>&1 && echo ok >/shared/probe/alloc || echo failed >/shared/probe/alloc ) &
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name burst)}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
  vms:
    - {name: box, vcpu: 2, cpuQuota: 0.5, cpuLimit: 2, memoryMiB: 640, memoryLimitMiB: 1536, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
YAML
# The memory shape rule: a small guarantee under a large ceiling is refused.
sed 's/memoryMiB: 640, memoryLimitMiB: 1536/memoryMiB: 512, memoryLimitMiB: 32768/' "$TMP/f.yaml" >"$TMP/bad.yaml"
mp validate --local "$TMP/bad.yaml" >/dev/null 2>&1 && bad "512 MiB under a 32 GiB ceiling validated" || ok "a guarantee too small for its ceiling is refused"
if ! launch "$TMP/f.yaml" burst; then
  grep -qi 'unsupported\|not supported' <<<"$LAUNCH_ERR" && not_implemented "memory bursts on this target: $(tail -c 160 <<<"$LAUNCH_ERR")" || bad "launch refused: $(tail -c 200 <<<"$LAUNCH_ERR")"
  finish
fi
F=$FLEET
wait_running "$F" || fail "fleet did not run (phase $PHASE)"
probe_wait "$F" box 300 || fail "the probe did not finish"
[[ $(pv box nproc) == 2 ]] && ok "vcpu: the guest sees 2 vCPUs" || bad "the guest sees $(pv box nproc) vCPUs"
m=$(pv box memtotal_mib); ((m >= 1400 && m <= 1536)) && ok "memoryLimitMiB: the guest sees ${m} MiB" || bad "the guest sees ${m} MiB, ceiling 1536"
wait_file "$F" probe/alloc 120; a=$(fetch "$F" probe/alloc)
[[ $a == ok ]] && ok "the guest can use 1000 MiB above its 640 MiB guarantee" || bad "allocating 1000 MiB in the guest (ceiling 1536, guarantee 640): ${a:-the process was killed}"
one=$(pv box spin_one); two=$(pv box spin_two)
if [[ $one =~ ^[0-9]+$ && $two =~ ^[0-9]+$ ]] && ((one > 0)); then
  r=$(( two * 100 / one ))
  ((r >= 150)) && ok "cpuLimit: two busy threads did $((r))% of one thread's work (bursting past cpuQuota 0.5)" || bad "two busy threads did only $r% of one thread's work: no burst past cpuQuota"
else bad "CPU probe gave no numbers"; fi
vj=$(mp status "$F" | jq -c '.reservation')
[[ $vj == '{"cpu":0.5,"memory_mib":640,"vms":1}' ]] && ok "the reservation is the guarantee ($vj)" || bad "reservation: $vj"
out=$(mp capacity 2>&1)
if jq -e . <<<"$out" >/dev/null 2>&1; then
  jq -e 'tostring | test("free") and test("held|reserved")' <<<"$out" >/dev/null && ok "multiplet capacity shows budget, held and free" || bad "multiplet capacity lacks held/free"
elif is_hosted; then
  grep -qi 'self-hosted\|operator' <<<"$out" && ok "a hosted caller is told capacity is operator-only" || bad "capacity on hosted: ${out:0:160}"
  gap "multiplet capacity's budget, held and free need an operator endpoint"
else bad "multiplet capacity failed: ${out:0:200}"; fi
gap "a fleet waiting until its whole guarantee fits needs a fillable target (STORY_ALLOW_FILL)"
gap "reclaim and kill under host memory pressure need root on the node to create pressure (STORY_NODE_SHELL)"
finish
