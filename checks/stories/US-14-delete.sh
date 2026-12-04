#!/usr/bin/env bash
# story: US-14 Delete in one command
# scope: open
# timeout: 4500
source "$(dirname "$0")/lib.sh"
need_endpoint
canary="mpdel$(head -c 10 /dev/urandom | od -An -tx1 | tr -d ' \n')"
c1=${canary:0:9}; c2=${canary:9}
secret=$(fleet_name sec | cut -c1-60)
printf '%s' "$canary" | mp secret set "$secret" >/dev/null 2>&1 && echo "$secret" >>"$TMP/secrets" || bad "secret set failed"
probe_script probe.sh <<EOF2
C="$c1"; C="\${C}$c2"
echo "volume \$C" >/shared/canary.txt
echo "disk \$C" >/home/agent/canary.txt; sync
EOF2
nameA=$(fleet_name a)
cat >"$TMP/a.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $nameA}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  model: {url: https://example.com/v1, model: story-delete, context: 32768, key: {secret: $secret}}
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle, prompt: "prompt $canary"}
YAML
launch "$TMP/a.yaml" a || fail "launch refused: $(tail -c 300 <<<"$LAUNCH_ERR")"
A=$FLEET
wait_running "$A" || fail "fleet did not run"
probe_wait "$A" box 300 || fail "probe did not finish"
mp message --yes "$A" "message $canary" >/dev/null || bad "message failed"
sleep 5

# A running fleet is refused.
out=$(timeout 60 "$MP" delete --yes "$A" 2>&1); rc=$?
((rc != 0)) && grep -qi 'stop' <<<"$out" && ok "deleting a running fleet is refused ('stop it first')" || bad "delete of a running fleet: exit $rc ${out:0:200}"
stop_fleet "$A"; wait_stopped "$A" || fail "stop did not finish"

# A saved run another fleet depends on is refused, naming the dependent.
cat >"$TMP/b.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name b)}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
  storage:
    shared: {seed: {fleet: $nameA}}
  agents:
    - {name: a, vm: {memoryMiB: 512}, app: idle}
YAML
if launch "$TMP/b.yaml" b && wait_running "$FLEET"; then
  B=$FLEET
  out=$(timeout 120 "$MP" delete --yes "$A" 2>&1); rc=$?
  ((rc != 0)) && grep -q "$B\|$(fleet_name b)" <<<"$out" && ok "deleting a run another fleet depends on is refused, naming it" || bad "delete of a depended-on run: exit $rc ${out:0:200}"
  stop_fleet "$B"; wait_stopped "$B"
  timeout 1500 "$MP" delete --yes "$B" >/dev/null 2>&1 || bad "could not delete the dependent fleet first"
else
  bad "a fleet seeded from the stopped fleet did not run: $(tail -c 200 <<<"$LAUNCH_ERR")"
fi

# Dry run, then delete.
dry=$(mp delete --dry-run "$A" 2>&1)
if jq -e '.dry_run == true' <<<"$dry" >/dev/null 2>&1; then
  jq -e '.would_remove | length > 0' <<<"$dry" >/dev/null && ok "delete --dry-run lists what would go ($(jq -c '.would_remove | keys' <<<"$dry"))" || bad "the dry run lists nothing to remove"
  [[ $(phase_of "$A") == stopped ]] && ok "the dry run removed nothing" || bad "the dry run changed the fleet"
  extra=$(jq -r '.remains.tombstone // [] | map(select(. != "fleet_id" and . != "deleted_at" and . != "deleted")) | join(",")' <<<"$dry")
  [[ -z $extra ]] && ok "the tombstone holds only the fleet id and that it was deleted" || bad "the tombstone keeps more than fleet id and deletion: $extra"
  other=$(jq -r '.remains | keys | map(select(. != "tombstone" and . != "usage" and . != "backups" and . != "external_copies" and . != "shared_blobs")) | join(",")' <<<"$dry")
  [[ -z $other ]] && ok "nothing else is declared to remain" || bad "declared to remain: $other"
else
  bad "delete --dry-run refused: ${dry:0:200}"
fi
t0=$SECONDS
rec=$(timeout 2400 "$MP" delete --yes "$A" 2>/dev/null | tail -1)
if jq -e '.complete == true and .state == "deleted"' <<<"$rec" >/dev/null 2>&1; then
  ok "delete --yes returned a complete receipt in $((SECONDS - t0)) s"
  api GET "/fleets/$A" >"$TMP/after.json"
  [[ $API_CODE == 404 ]] && jq -e '.error.code == "deleted"' "$TMP/after.json" >/dev/null && ok "status is 404 deleted" || bad "status after delete: HTTP $API_CODE $(head -c 150 "$TMP/after.json")"
  served=
  for p in "/fleets/$A/files" "/fleets/$A/outbox" "/fleets/$A/events" "/fleets/$A/view" "/fleets/$A/agents/a/transcript"; do
    api GET "$p" >"$TMP/x"; grep -q -- "$canary" "$TMP/x" && served+=" $p(canary)"
    [[ $API_CODE == 404 || $API_CODE == 410 ]] || served+=" $p(HTTP $API_CODE)"
  done
  [[ -z $served ]] && ok "no fleet route serves the deleted fleet's data" || bad "routes still serving after delete:$served"
else
  bad "delete --yes did not complete within $((SECONDS - t0)) s: $(jq -c '{state, reason, pending}' <<<"$rec" 2>/dev/null || echo "${rec:0:200}")"
fi
api GET "/usage?fleet_id=$A" >"$TMP/u"; grep -q -- "$canary" "$TMP/u" && bad "usage records carry the canary" || ok "usage records are content-free"
gap "searching the machine's Multiplet storage for the canary needs root on the node (STORY_NODE_SHELL)"
finish
