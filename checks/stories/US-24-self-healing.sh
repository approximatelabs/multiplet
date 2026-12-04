#!/usr/bin/env bash
# story: US-24 Self-healing
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_endpoint
probe_script crash.sh <<'P'
if [ "$BOOT" = 1 ]; then
  echo "before crash" >/home/agent/disk-sentinel.txt; sync
  ( sleep 25; sudo sh -c 'echo 1 > /proc/sys/kernel/sysrq; echo c > /proc/sysrq-trigger' ) >/dev/null 2>&1 &
fi
say sentinel "$(cat /home/agent/disk-sentinel.txt 2>/dev/null || echo none)"
P
probe_script steady.sh <<'P'
P
printf '\ni=0; while :; do i=$((i+1)); echo "$i $(cut -d. -f1 /proc/uptime)" >/shared/hb-$VM.tmp; mv /shared/hb-$VM.tmp /shared/hb-$VM; sleep 2; done\n' >>"$TMP/steady.sh"
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name heal)}
spec:
  command: Wait.
  lifetime: {seconds: 1200}
  apps:
$(idle_app)
    crasher:
      kind: agent
      entry: Main
      code: |
        export function Main() {
          throw new Error("story check: this agent crashes on purpose");
        }
  vms:
    - {name: victim, memoryMiB: 512, startup: ./crash.sh}
    - {name: steady, memoryMiB: 512, startup: ./steady.sh}
  agents:
    - {name: a, vm: {id: victim}, app: idle}
    - {name: b, vm: {id: steady}, app: idle}
    - {name: crashy, vm: none, app: crasher}
YAML
launch_running "$TMP/f.yaml" heal
F=$FLEET
probe_wait "$F" victim 300 "" 1 || fail "victim probe did not run"
ids1=$(mp status --live "$F" | jq -c '.agent_states.ids | sort')
hb1=$(fetch "$F" hb-steady)
if probe_wait "$F" victim 420 "" 2; then
  ok "the crashed VM came back (boot 2)"
  [[ $(pv victim sentinel) == "before crash" ]] && ok "with the same disk (sentinel kept)" || bad "the restarted VM lost its disk sentinel"
else
  bad "the crashed VM did not come back within 7 minutes (phase $(phase_of "$F"))"
fi
hb2=$(fetch "$F" hb-steady)
c1=${hb1%% *}; c2=${hb2%% *}; u1=${hb1##* }; u2=${hb2##* }
[[ $c1 =~ ^[0-9]+$ && $c2 =~ ^[0-9]+$ ]] && ((c2 > c1 && u2 > u1)) && ok "the other VM kept running without a restart (heartbeat $c1 -> $c2, uptime $u1 -> $u2 s)" || bad "the other VM's heartbeat: '$hb1' -> '$hb2'"
ids2=$(mp status --live "$F" | jq -c '.agent_states.ids | sort')
[[ $(jq -c 'map(select(startswith("a") or startswith("b")))' <<<"$ids1") == "$(jq -c 'map(select(startswith("a") or startswith("b")))' <<<"$ids2")" ]] && ok "the same agents remain" || bad "agents changed: $ids1 -> $ids2"
ev=$(mp logs "$F" 2>/dev/null)
jq -e 'select(.kind | test("incident"))' <<<"$ev" >/dev/null 2>&1 && ok "an incident is recorded for the crashing agent" || bad "no incident for the crashing agent"
jq -e 'select(.kind | test("replac|fresh"; "i")) ' <<<"$ev" >/dev/null 2>&1 || grep -q 'crashy-\|replacement' <<<"$ids2" \
  && ok "the repeatedly crashing agent was replaced by a fresh one" || bad "the repeatedly crashing agent was not replaced (events: $(jq -r .kind <<<"$ev" | sort | uniq -c | sort -rn | head -4 | tr -s ' \n' ' '))"
stop_fleet "$F"; wait_stopped "$F"
api GET "/fleets/$F/view" >"$TMP/v"; jq -e '.sources | length > 0' "$TMP/v" >/dev/null && ok "the run is saved after the incidents" || bad "no saved run"
finish
