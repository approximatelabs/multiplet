#!/usr/bin/env bash
# story: US-37 Know the fleet
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_model

goal="goal$RANDOM$RANDOM"; pa="alpharole$RANDOM$RANDOM"; pb="betarole$RANDOM$RANDOM"
probe_script probe.sh <<'EOF'
for f in fleet.json agents.json vms.json volumes.json README.md; do
  [ -s /fleet/$f ] && say "has_$f" yes || say "has_$f" no
  touch /fleet/$f 2>/dev/null && say "write_$f" allowed || say "write_$f" refused
  sudo -n sh -c "echo x >> /fleet/$f" 2>/dev/null && say "sudowrite_$f" allowed || say "sudowrite_$f" refused
done
sudo -n touch /fleet/story-new 2>/dev/null && say create allowed || say create refused
mkdir -p /shared/probe/fleet-b$BOOT && cp /fleet/*.json /fleet/README.md /shared/probe/fleet-b$BOOT/ 2>/dev/null
EOF
cat >"$TMP/fleet.yaml" <<EOF
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name know)}
spec:
  command: "Shared goal $goal. This is an automated test: call your wait tool for 900 seconds and do nothing else."
  model: $STORY_MODEL
  lifetime: {seconds: 1200}
  vms:
    - {name: box, vcpu: 1, cpuQuota: 0.5, memoryMiB: 768, startup: ./probe.sh}
  agents:
    - {name: alpha, vm: {id: box}, prompt: "Your role marker is $pa."}
    - {name: beta, count: 2, vm: none, prompt: "Your role marker is $pb."}
  storage:
    shared: {}
    notes: {mount: /data/notes}
EOF
launch_running "$TMP/fleet.yaml" know
F=$FLEET
probe_wait "$F" box 300 "" 1 || fail "the guest probe did not finish"
for f in fleet.json agents.json vms.json volumes.json README.md; do
  [[ $(pv box "has_$f") == yes ]] && ok "/fleet/$f exists" || bad "/fleet/$f is missing"
  [[ $(pv box "write_$f") == refused && $(pv box "sudowrite_$f") == refused ]] && ok "/fleet/$f refuses writes (also as root)" || bad "/fleet/$f accepts writes"
done
[[ $(pv box create) == refused ]] && ok "/fleet refuses new files" || bad "/fleet accepts new files"

d=probe/fleet-b1
agents=$(fetch "$F" $d/agents.json | jq -c '[.agents[].id] | sort' 2>/dev/null)
[[ $agents == '["alpha","beta-0000","beta-0001"]' ]] && ok "agents.json lists every agent as declared" || bad "agents.json ids: $agents"
alpha_vm=$(fetch "$F" $d/agents.json | jq -r '.agents[] | select(.id == "alpha") | .vm' 2>/dev/null)
[[ $alpha_vm == box ]] && ok "agents.json binds alpha to box" || bad "agents.json binds alpha to '$alpha_vm'"
vm=$(fetch "$F" $d/vms.json | jq -c '.vms[] | select(.id == "box") | {vcpus, cpuQuota, memoryMiB}' 2>/dev/null)
[[ $vm == '{"vcpus":1,"cpuQuota":0.5,"memoryMiB":768}' ]] && ok "vms.json gives box's declared size" || bad "vms.json box: $vm"
vols=$(fetch "$F" $d/volumes.json | jq -c '[(.volumes // .)[] | objects | (.name // empty)] | sort' 2>/dev/null)
[[ $vols == '["notes","shared"]' ]] && ok "volumes.json lists shared and notes" || bad "volumes.json volumes: $vols"
fetch "$F" $d/fleet.json | jq -e '(tostring | test("3")) and has("sequence")' >/dev/null 2>&1 && ok "fleet.json carries counts and a sequence" || bad "fleet.json lacks counts or sequence"
seq1=$(fetch "$F" $d/fleet.json | jq -r '.sequence' 2>/dev/null)

# The first prompt: the shared goal and the agent's own group prompt only.
prompt_of() { run_transcript "$F" "$1" >"$TMP/rt"; jq -r '[.[]? | .prompt.messages[]? | tostring] | join("\n")' "$TMP/rt" 2>/dev/null; }
for try in 1 2 3 4 5 6 7 8; do p=$(prompt_of alpha); [[ -n $p ]] && break; sleep 10; done
if [[ -z $p ]]; then
  bad "alpha's first prompt is not readable through the run view (map/transcript has no prompt messages; HTTP $API_CODE)"
else
  grep -q "$goal" <<<"$p" && ok "alpha's prompt contains the shared goal" || bad "alpha's prompt lacks the shared goal"
  grep -q "$pa" <<<"$p" && ok "alpha's prompt contains its own role" || bad "alpha's prompt lacks its group prompt"
  grep -q "$pb" <<<"$p" && bad "alpha's prompt contains the other group's prompt" || ok "alpha's prompt has no other group's prompt"
  p=$(prompt_of beta-0000)
  grep -q "$pb" <<<"$p" && ! grep -q "$pa" <<<"$p" && ok "beta's prompt has its own role and not alpha's" || bad "beta's prompt roles wrong"
fi

# Refreshed on every start.
stop_fleet "$F"; wait_stopped "$F" || bad "stop did not finish"
r=$(mp resume --yes "$F" 2>&1) || bad "resume refused: ${r:0:200}"
wait_running "$F" || bad "resume did not reach running"
if probe_wait "$F" box 300 "" 2; then
  seq2=$(fetch "$F" probe/fleet-b2/fleet.json | jq -r '.sequence' 2>/dev/null)
  [[ $seq2 =~ ^[0-9]+$ && $seq1 =~ ^[0-9]+$ ]] && ((seq2 > seq1)) && ok "the registry was rewritten on restart (sequence $seq1 -> $seq2)" \
    || bad "the registry sequence did not rise on restart ($seq1 -> $seq2)"
else
  bad "the probe did not run again after resume"
fi
finish
