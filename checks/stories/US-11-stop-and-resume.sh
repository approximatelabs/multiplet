#!/usr/bin/env bash
# story: US-11 Stop, and resume while the run is on its machine
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_cli
help=$(mp stop --help) || fail "stop help failed"
if grep -q -- '--mode' <<<"$help"; then
  fail "stop still exposes --mode"
fi
ok "stop has no modes"
prerequisite=$(need_model) || skip "partial: stop has no modes; ${prerequisite#SKIP: }"
probe_script probe.sh <<'P'
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name resume)}
spec:
  command: >-
    This is an automated test. Whenever you receive a message that names a request id, follow
    its instruction and answer with publish, reply_to set to that request id. Otherwise call
    your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 1500}
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}}
    - {name: b, vm: none}
YAML
launch_running "$TMP/f.yaml" resume
F=$FLEET
probe_wait "$F" box 300 "" 1 || fail "the probe did not run"
ids1=$(mp status "$F" --live | jq -c '.agent_states.ids | sort')
word="code$RANDOM$RANDOM"
r=$(mp message --yes "$F" "Remember the codeword $word. Reply with the text noted." --to a | jq -r .request_id)
wait_outbox "$F" "(.reply_to == \"$r\")" 240 || bad "the agent did not acknowledge the codeword"

states=()
t0=$SECONDS; mp stop --yes "$F" >/dev/null || bad "stop refused"
end=$((SECONDS + 300)); while ((SECONDS < end)); do s=$(status_json "$F"); states+=("$(jq -r .state <<<"$s")"); [[ $(jq -r .phase <<<"$s") == stopped ]] && break; sleep 2; done
[[ $(jq -r .phase <<<"$s") == stopped ]] && ok "stop ends stopped in $((SECONDS - t0)) s" || bad "stop did not end stopped"
jq -e '.storage_tier == "hot" or .storage.tier == "hot" or (.stop != null)' <<<"$s" >/dev/null && ok "the stopped fleet records its stop ($(jq -c .stop <<<"$s"))" || bad "no stop record"
t0=$SECONDS; r2=$(mp resume --yes "$F" 2>&1) || bad "resume refused: ${r2:0:200}"
end=$((SECONDS + 400)); while ((SECONDS < end)); do s=$(status_json "$F"); states+=("$(jq -r .state <<<"$s")"); [[ $(jq -r .phase <<<"$s") == running ]] && break; sleep 2; done
[[ $(jq -r .phase <<<"$s") == running ]] && ok "resume (disks local) reached running in $((SECONDS - t0)) s" || bad "resume did not reach running"
u=$(printf '%s\n' "${states[@]}" | sort -u | tr '\n' ' ')
[[ $u == "running stopped " || $u == "stopped " || $u == "running " ]] && ok "users see only running and stopped ($u)" || bad "states seen: $u"
ids2=$(mp status "$F" --live | jq -c '.agent_states.ids | sort')
[[ $ids1 == "$ids2" ]] && ok "the same agent ids came back $ids2" || bad "agent ids changed: $ids1 -> $ids2"
probe_wait "$F" box 300 "" 2 && ok "the VM disk kept its sentinel (boot counter 2)" || bad "the VM's disk sentinel did not survive (no boot 2 record)"
r=$(mp message --yes "$F" "What codeword did I give you before? Reply with just the codeword." --to a | jq -r .request_id)
if wait_outbox "$F" "(.reply_to == \"$r\")" 240; then
  jq -r "select(.reply_to == \"$r\") | .text" "$TMP/outbox.jsonl" | grep -q "$word" && ok "the agent recalls its earlier turns after resume" || bad "the agent's answer lacks the codeword"
else bad "no answer after resume"; fi
has_command config set && gap "the refusal of a resume after the disks left the machine (run_archived) is not scripted yet" || not_implemented "multiplet config set (a short hot-disk time, to resume once after the disks left the machine)"
gap "resume time for a run with ten times the turns (a long reference run)"
gap "resume after a runtime change needs an upgrade (STORY_UPGRADE_CMD)"
finish
