#!/usr/bin/env bash
# story: US-17 Old runs stay usable
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_endpoint
# STORY_OLD_RUN: a run archive directory saved by an older release (a fixture).
if [[ -n ${STORY_OLD_RUN:-} && -d ${STORY_OLD_RUN:-} ]]; then
  port=$((20000 + RANDOM % 20000))
  mp view "$STORY_OLD_RUN" --port $port >"$TMP/view.log" 2>&1 & vp=$!
  for i in $(seq 1 30); do curl -sf "http://127.0.0.1:$port/" >/dev/null && break; sleep 1; done
  code=$(curl -s -o "$TMP/sum" -w '%{http_code}' "http://127.0.0.1:$port/api/map/summary")
  [[ $code == 200 ]] && ok "an older release's run opens in multiplet view" || bad "multiplet view of the old run: /api/map/summary HTTP $code"
  kill $vp 2>/dev/null
else
  gap "a run saved by an older release (STORY_OLD_RUN fixture) for multiplet view and the run API"
fi
probe_script probe.sh <<'P'
if [ "$BOOT" = 1 ] && [ ! -e /shared/x.bin ]; then head -c 100000 /dev/urandom >/shared/x.bin; sha256sum /shared/x.bin | cut -d' ' -f1 >/shared/x.sha; fi
for d in /old /prev; do
  f=$(find $d -name x.bin 2>/dev/null | head -1)
  [ -n "$f" ] && say "sha_$d" "$(sha256sum "$f" | cut -d' ' -f1)"
done
P
mk() { cat <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: x}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
$1
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
YAML
}
mk "" >"$TMP/a.yaml"
launch_running "$TMP/a.yaml" src
S=$FLEET
probe_wait "$S" box 300 || fail "probe did not run"
want=$(fetch "$S" x.sha)
vname=$(fleet_name vol | cut -c1-60); rname=$(fleet_name run | cut -c1-60)
out=$(timeout 600 "$MP" dataset from-fleet "$S" --name "$vname" 2>"$TMP/e1")
jq -e '.digest // .use' <<<"$out" >/dev/null 2>&1 && { ok "dataset from-fleet registers a running fleet's volume"; echo "$vname" >>"$TMP/datasets"; } || bad "dataset from-fleet failed: $(tail -c 200 "$TMP/e1")"
stop_fleet "$S"; wait_stopped "$S" || fail "stop failed"
register_run "$S" 1 "$rname" && ok "dataset from-fleet --run registers a saved run" || bad "dataset from-fleet --run 1 failed: $REG_ERR"
mk "  storage:
    shared: {}
    old: {seed: {dataset: $rname@latest}, access: {read: all}}
    prev: {seed: {dataset: $vname@latest}, access: {read: all}}" >"$TMP/b.yaml"
if launch "$TMP/b.yaml" mount && wait_running "$FLEET"; then
  probe_wait "$FLEET" box 300 || fail "probe did not run in the new fleet"
  [[ $(pv box sha_/old) == "$want" && -n $want ]] && ok "a saved run mounted in a new fleet has its files with matching hashes" || bad "the saved run's x.bin in the new fleet: '$(pv box sha_/old)' vs '$want'"
  [[ $(pv box sha_/prev) == "$want" ]] && ok "a registered volume mounts with matching hashes" || bad "the registered volume's x.bin: '$(pv box sha_/prev)'"
else
  bad "a fleet seeded from the saved run did not start: $(tail -c 240 <<<"$LAUNCH_ERR")"
fi
finish
