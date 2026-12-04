#!/usr/bin/env bash
# story: US-08 Any fleet shape in one file
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_model
ex=$REPO_ROOT/node/examples
[[ -r $ex/heterogeneous.yaml ]] || fail "node/examples/heterogeneous.yaml is missing"

# 1. The example launches as written (lifetime shortened, a probe on the shared worker VMs).
cp "$ex/setup.sh" "$TMP/setup.sh"
probe_script probe.sh <<'P'
cp /fleet/vms.json /fleet/agents.json /shared/probe/ 2>/dev/null
P
sed -e 's/seconds: 3600/seconds: 600/' \
    -e 's/- {name: worker, count: 2, vcpu: 1, cpuQuota: 0.5, memoryMiB: 1024}/- {name: worker, count: 2, vcpu: 1, cpuQuota: 0.5, memoryMiB: 1024, startup: .\/probe.sh}/' \
    "$ex/heterogeneous.yaml" >"$TMP/hetero.yaml"
grep -q 'startup: ./probe.sh' "$TMP/hetero.yaml" || fail "could not add the probe to the example's worker VMs (the example changed)"
launch_running "$TMP/hetero.yaml" hetero
F=$FLEET
probe_wait "$F" worker-0000 300 || fail "the probe did not run on worker-0000"
fetch "$F" probe/vms.json >"$TMP/vms.json"; fetch "$F" probe/agents.json >"$TMP/agents.json"
b=$(jq -c '.vms[] | select(.id == "builder-0000" or .id == "builder") | {vcpus, memoryMiB, img: (.image != "golden")}' "$TMP/vms.json")
[[ $b == '{"vcpus":4,"memoryMiB":8192,"img":true}' ]] && ok "the builder VM has 4 vCPUs, 8192 MiB and its own image" || bad "builder VM: $b"
w=$(jq -c '[.vms[] | select(.id | startswith("worker")) | {vcpus, cpuQuota, memoryMiB, image}] | unique' "$TMP/vms.json")
[[ $w == '[{"vcpus":1,"cpuQuota":0.5,"memoryMiB":1024,"image":"golden"}]' ]] && ok "two worker VMs of the declared size on golden" || bad "worker VMs: $w"
packed=$(jq -c '[.agents[] | select(.id | startswith("worker")) | .vm] | group_by(.) | map(length)' "$TMP/agents.json")
[[ $packed == '[2,2]' ]] && ok "four workers packed two per VM" || bad "worker packing: $packed"
lead=$(jq -r '.agents[] | select(.id | startswith("lead")) | .vm // "" | if . == "" then "null" else . end' "$TMP/agents.json")
if ! jq -e '.agents[] | select(.id | startswith("lead"))' "$TMP/agents.json" >/dev/null; then bad "/fleet/agents.json does not list the VM-less lead (ids: $(jq -c '[.agents[].id]' "$TMP/agents.json"))"
elif [[ $lead == null ]]; then ok "the lead has no VM"; else bad "the lead is bound to $lead"; fi
bvm=$(jq -r '.agents[] | select(.id | startswith("builder")) | .vm' "$TMP/agents.json")
[[ $bvm == builder* ]] && ok "the builder agent is on the builder VM" || bad "builder agent on $bvm"
stop_fleet "$F"

# 2. Ambiguous bindings fail validation.
amb() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: amb}
spec:
  command: x
  vms:
    - {name: worker, count: 2, memoryMiB: 512}
  agents:
    - {name: w, count: 5, vm: $1}
YAML
}
amb '{group: worker, agentsPerVm: 1}' >"$TMP/amb1.yaml"; amb '{group: worker, id: worker-0000}' >"$TMP/amb2.yaml"
mp validate --local "$TMP/amb1.yaml" >/dev/null 2>&1 && bad "5 agents at 1 per VM on 2 VMs validated" || ok "more agents than agentsPerVm x VMs fails validation"
mp validate --local "$TMP/amb2.yaml" >/dev/null 2>&1 && bad "a binding naming both group and id validated" || ok "a binding naming both group and id fails validation"

# 3. Naming modes, and the same names on every launch.
mkn() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: naming}
spec:
  command: Wait.
  lifetime: {seconds: 300}
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: ids, count: 2, vm: none, app: idle, naming: ids}
    - {name: common, count: 2, vm: none, app: idle, naming: common-names}
    - {name: famous, count: 2, vm: none, app: idle, naming: famous-names}
    - {name: readable, count: 2, vm: none, app: idle, naming: random-readable}
    - {name: hex, count: 2, vm: none, app: idle, naming: random-hex}
    - {name: any, count: 2, vm: none, app: idle, naming: random-any}
    - {name: listed, vm: none, app: idle, members: [ada, grace]}
    - {name: host, vm: {id: box}, app: idle}
YAML
}
mkn >"$TMP/naming.yaml"
names=()
for run in 1 2; do
  launch "$TMP/naming.yaml" "naming$run" || { bad "naming fleet refused: $(tail -c 200 <<<"$LAUNCH_ERR")"; break; }
  wait_running "$FLEET" || { bad "naming fleet did not run"; break; }
  probe_wait "$FLEET" box 300 || { bad "probe did not run on the naming fleet"; break; }
  names[$run]=$(fetch "$FLEET" probe/agents.json | jq -c '[.agents[].id]')
  stop_fleet "$FLEET"
done
if [[ -n ${names[1]:-} ]]; then
  n=${names[1]}
  jq -e 'index("ids-0000") and index("ids-0001")' <<<"$n" >/dev/null && ok "naming ids gives <group>-0000" || bad "ids names: $n"
  jq -e 'index("ada") and index("grace")' <<<"$n" >/dev/null && ok "an explicit name list (members) is used in order" || bad "listed names missing: $n"
  hexn=$(jq -r '.[]' <<<"$n" | grep -cE '^[0-9a-f]{6}$'); ((hexn >= 2)) && ok "random-hex gives hex names" || bad "random-hex names not hex: $n"
  ((10#$(jq 'length' <<<"$n") == 15 && $(jq 'unique | length' <<<"$n") == 15)) && ok "15 unique agent names" || bad "names not unique: $n"
  [[ ${names[1]} == "${names[2]:-}" ]] && ok "the same file names agents the same on every launch" || bad "names differ between launches: ${names[1]} vs ${names[2]:-}"
fi
finish
