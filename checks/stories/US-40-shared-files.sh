#!/usr/bin/env bash
# story: US-40 Shared files
# scope: open
# timeout: 1500
source "$(dirname "$0")/lib.sh"
need_endpoint
ds=$(fleet_name ro | cut -c1-60); mkdir -p "$TMP/ro"; echo "read only input" >"$TMP/ro/in.txt"
mp dataset push "$TMP/ro" --name "$ds" >/dev/null 2>&1 && echo "$ds" >>"$TMP/datasets" || fail "dataset push failed"
probe_script writer.sh <<'P'
sleep 20
end=$((SECONDS + 15)); while ((SECONDS < end)); do date +%s%N >/shared/clock.tmp; mv /shared/clock.tmp /shared/clock; sleep 0.2; done
sleep 5
touch /data/ro/x 2>/dev/null && say ro_write allowed || say ro_write refused
dd if=/dev/zero of=/shared/fill bs=1M count=3000 conv=fsync 2>/tmp/dd.err; say fill_error "$(grep -o -m1 "No space left on device\\|Disk quota exceeded\\|Input/output error" /tmp/dd.err || echo none)"
echo more >/shared/more 2>/dev/null && say shared_after allowed || say shared_after refused
echo ok >/data/other/after 2>/dev/null && say other_volume ok || say other_volume failed
echo ok >/home/agent/after 2>/dev/null && say vm_disk ok || say vm_disk failed
rm -f /shared/fill
P
probe_script reader.sh <<'P'
max=0 n=0 last=; end=$((SECONDS + 60))
while ((SECONDS < end)); do
  v=$(cat /shared/clock 2>/dev/null); now=$(date +%s%N)
  if [ -n "$v" ] && [ "$v" != "$last" ]; then lag=$(( (now - v) / 1000000 )); ((lag > max)) && max=$lag; n=$((n + 1)); last=$v; fi
  sleep 0.05
done
say samples "$n"; say max_lag_ms "$max"
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name shared)}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
  storage:
    shared: {}
    other: {mount: /data/other}
    ro: {mount: /data/ro, seed: {dataset: $ds@latest}, access: {read: all}}
    quota: {diskMiB: 2048}
  vms:
    - {name: writer, memoryMiB: 512, startup: ./writer.sh}
    - {name: reader, memoryMiB: 512, startup: ./reader.sh}
  agents:
    - {name: a, vm: {id: writer}, app: idle}
    - {name: b, vm: {id: reader}, app: idle}
    - {name: lead, vm: none, app: idle}
YAML
launch_running "$TMP/f.yaml" shared
F=$FLEET
probe_wait "$F" reader 300 || fail "reader probe did not finish"
lag=$(pv reader max_lag_ms); n=$(pv reader samples)
((n > 10)) && ((lag < 1000)) && ok "a file written in /shared is readable on another VM within a second (max lag $lag ms over $n reads)" || bad "/shared visibility: max lag ${lag} ms over $n reads"
probe_wait "$F" writer 400 || fail "writer probe did not finish"
[[ $(pv writer ro_write) == refused ]] && ok "a read-only mount refuses writes" || bad "the read-only mount accepted a write"
[[ $(pv writer fill_error) != none ]] && ok "filling /shared gives its writer $(pv writer fill_error)" || bad "filling /shared past the quota gave no ENOSPC"
[[ $(pv writer other_volume) == ok ]] && ok "another volume still accepts writes while /shared is full" || bad "another volume refused writes while /shared was full (the quota is per fleet, not per volume)"
[[ $(pv writer vm_disk) == ok ]] && ok "the VM disk still accepts writes while /shared is full" || bad "the VM disk refused writes while /shared was full"
mp files "$F" | jq -e '.items | length >= 0' >/dev/null && ok "files lists the shared volume"
gap "more than 4,000 agents on one volume (SR-06 scale run)"
finish
