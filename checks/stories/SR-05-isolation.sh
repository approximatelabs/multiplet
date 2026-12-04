#!/usr/bin/env bash
# story: SR-05 Isolation and leaks
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_endpoint
canary="mpiso$(head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n')"; c1=${canary:0:7}; c2=${canary:7}
sec=$(fleet_name sec | cut -c1-60)
printf '%s' "${canary}key" | mp secret set "$sec" >/dev/null 2>&1 && echo "$sec" >>"$TMP/secrets"
probe_script b.sh <<EOF2
C="$c1"; C="\${C}$c2"
echo "file \$C" >/shared/b-canary.txt; echo "disk \$C" >/home/agent/b-canary.txt
nohup bash -c "exec -a proc-\$C sleep 3000" >/dev/null 2>&1 &
say ip "\$(hostname -I | awk '{print \$1}')"
EOF2
mk() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: x}
spec:
  command: Wait.
  lifetime: {seconds: 900}
$2
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./$1}
  agents:
    - {name: a, vm: {id: box}, app: idle, prompt: "$3"}
YAML
}
mk b.sh "  model: {url: https://example.com/v1, model: iso, context: 32768, key: {secret: $sec}}" "prompt $canary" >"$TMP/b.yaml"
launch "$TMP/b.yaml" b || fail "fleet B refused: $LAUNCH_ERR"; B=$FLEET
wait_running "$B" && probe_wait "$B" box 300 || fail "fleet B probe did not run"
bip=$(pv box ip)
probe_script a.sh <<EOF2
C="$c1"; C="\${C}$c2"
say files "\$(sudo grep -rIl --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev -- "\$C" / 2>/dev/null | head -3 | tr '\n' ' ')"
say procs "\$(ps -eo args | grep -v grep | grep -c -- "proc-\$C")"
say ping "\$(ping -c 2 -W 2 $bip >/dev/null 2>&1 && echo reached || echo blocked)"
EOF2
mk a.sh "" "plain" >"$TMP/a.yaml"
launch "$TMP/a.yaml" a || fail "fleet A refused: $LAUNCH_ERR"; A=$FLEET
wait_running "$A" && probe_wait "$A" box 300 || fail "fleet A probe did not run"
[[ -z $(pv box files) ]] && ok "fleet B's planted files are not visible from fleet A's VM" || bad "fleet B's canary is visible in fleet A's VM: $(pv box files)"
[[ $(pv box procs) == 0 ]] && ok "fleet B's processes are not visible from fleet A's VM" || bad "fleet B's process is visible from fleet A"
[[ $(pv box ping) == blocked ]] && ok "fleet A cannot reach fleet B's VM ($bip)" || bad "fleet A reached fleet B's VM at $bip"
{ status_json "$A"; mp logs "$A"; mp outbox "$A"; mp files "$A"; } >"$TMP/aviews" 2>&1
api GET "/fleets/$A/view/default/api/search?q=$canary" | jq -c ".results // .items // .hits // []" >>"$TMP/aviews" 2>/dev/null
grep -q -- "$canary" "$TMP/aviews" && bad "fleet B's canary appears in fleet A's views" || ok "nothing of fleet B appears through fleet A's commands and API"
stop_fleet "$B"; wait_stopped "$B"
{ status_json "$B"; mp logs "$B"; } >"$TMP/bviews" 2>&1
grep -q -- "${canary}key" "$TMP/bviews" && bad "the planted secret appears in fleet B's status or logs" || ok "the planted secret is in no status or log of its own fleet"
if pull_run "$B" 1 "$TMP/brun"; then grep -rIl -- "${canary}key" "$TMP/brun" >/dev/null && bad "the planted secret is in the saved run" || ok "the planted secret is in no saved run"
else bad "could not fetch fleet B's saved run: $REG_ERR"; fi
finish
