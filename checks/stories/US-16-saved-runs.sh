#!/usr/bin/env bash
# story: US-16 Every stop is a complete saved run
# scope: open
# timeout: 2400
source "$(dirname "$0")/lib.sh"
need_model
probe_script probe.sh <<'P'
if [ "$BOOT" = 1 ]; then echo "first version" >/shared/changed.txt; echo "never changes" >/shared/same.txt; fi
if [ "$BOOT" = 2 ]; then echo "second version" >/shared/changed.txt; fi
echo "disk marker" >/home/agent/disk-marker.txt; sync
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name saved)}
spec:
  command: Publish one result with the text "saved-run check", then call your wait tool for 900 seconds.
  model: $STORY_MODEL
  lifetime: {seconds: 1500}
  vms:
    - {name: box, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {id: box}}
YAML
launch_running "$TMP/f.yaml" saved
F=$FLEET
probe_wait "$F" box 300 "" 1 || fail "probe did not run"
wait_outbox "$F" '.text == "saved-run check"' 240 || bad "the agent made no model call"
stop_fleet "$F"; wait_stopped "$F" || fail "first stop did not finish"
mp resume --yes "$F" >/dev/null 2>&1 && wait_running "$F" || fail "resume failed"
probe_wait "$F" box 300 "" 2 || fail "probe did not run after resume"
stop_fleet "$F"; wait_stopped "$F" || fail "second stop did not finish"

# Each stop is a run version; fetch both as datasets, then read them with multiplet archive.
for n in 1 2; do pull_run "$F" $n "$TMP/run$n" || bad "fetching saved run $n failed: $REG_ERR"; done
[[ -d $TMP/run1 && -d $TMP/run2 ]] || fail "could not fetch both saved runs"
A=$TMP/run1; B=$TMP/run2
for c in ls tree du; do mp archive $c "$A" >"$TMP/$c.out" 2>&1 && [[ -s $TMP/$c.out ]] && ok "archive $c reads a saved run" || bad "archive $c failed: $(head -c 160 "$TMP/$c.out")"; done
path=$(mp archive ls --json "$A" "" 2>/dev/null | grep -o '"[^"]*volumes[^"]*"' | head -1 | tr -d '"')
vol=$(mp archive tree "$A" 2>/dev/null | grep -m1 -o '[^ ]*changed.txt' || true)
mp archive grep "$A" 'first version' >"$TMP/grep.out" 2>&1 && grep -q changed.txt "$TMP/grep.out" && ok "archive grep finds a volume file's text" || bad "archive grep did not find changed.txt: $(head -c 160 "$TMP/grep.out")"
f=$(grep -m1 -o '[^ :]*changed.txt' "$TMP/grep.out")
[[ -n $f ]] && mp archive cat "$A" "$f" 2>/dev/null | grep -q 'first version' && ok "archive cat prints the file at stop 1" || bad "archive cat of $f failed"
[[ -n $f ]] && mp archive cat "$B" "$f" 2>/dev/null | grep -q 'second version' && ok "stop 2 has the changed file" || bad "stop 2 lacks the changed file"
mp archive calls "$A" >"$TMP/calls.out" 2>&1 && grep -qiE 'token|tok' "$TMP/calls.out" && ok "archive calls lists model requests with tokens" || bad "archive calls: $(head -c 160 "$TMP/calls.out")"
mp archive diff "$B" "$(dirname "$f")" --against "$A" >"$TMP/diff.out" 2>&1
grep -q changed.txt "$TMP/diff.out" && ! grep -q same.txt "$TMP/diff.out" && ok "archive diff between the stops shows only the changed file" || bad "archive diff: $(head -c 200 "$TMP/diff.out")"
mp archive pull "$A" "$f" "$TMP/pulled.txt" >/dev/null 2>&1 || mp archive pull "$A" "$f" -o "$TMP/pulled.txt" >/dev/null 2>&1
grep -q 'first version' "$TMP/pulled.txt" 2>/dev/null && ok "archive pull extracts a file" || bad "archive pull did not extract $f"
mp archive verify "$A" >"$TMP/verify.out" 2>&1 && ok "archive verify passes on stop 1" || bad "archive verify: $(tail -c 160 "$TMP/verify.out")"
mp archive verify "$B" >/dev/null 2>&1 && ok "archive verify passes on stop 2" || bad "archive verify failed on stop 2"
mp archive grep "$A" 'disk marker' >"$TMP/g2" 2>&1 && grep -q disk-marker "$TMP/g2" && ok "the saved run holds the VM's own filesystem" || bad "the saved run does not hold the VM's filesystem (no disk-marker.txt from /home/agent)"
has_command config set && gap "reading the runs after the machine copy is gone is not scripted yet" || not_implemented "multiplet config set (hot-disk time short, to read the runs after the machine copy is gone; saved-run retention)"
finish
