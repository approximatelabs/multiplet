#!/usr/bin/env bash
# story: US-15 Datasets and mounts
# scope: open
# timeout: 1800
source "$(dirname "$0")/lib.sh"
need_endpoint
ds=$(fleet_name ds | cut -c1-60)
mkdir -p "$TMP/in/sub"; echo "dataset file $RANDOM" >"$TMP/in/a.txt"
for i in 1 2 3 4; do head -c 30000000 /dev/urandom >"$TMP/in/sub/part$i.bin"; done
(cd "$TMP/in" && find . -type f | sort | xargs sha256sum) >"$TMP/in.sha"

# push, interrupted then continued
"$MP" dataset push "$TMP/in" --name "$ds" >/dev/null 2>"$TMP/push1.err" & pp=$!
for i in $(seq 1 120); do grep -q "to upload" "$TMP/push1.err" 2>/dev/null && break; sleep 0.5; done
sleep 8; kill $pp 2>/dev/null; wait $pp 2>/dev/null
echo "$ds" >>"$TMP/datasets"
out=$(mp dataset push "$TMP/in" --name "$ds" --tag v1 2>/dev/null)
blobs=$(jq -r ".uploaded_bytes // empty" <<<"$out"); total=$(mp dataset show "$ds" 2>/dev/null | jq -r ".versions[0].bytes // empty")
jq -e '.use' <<<"$out" >/dev/null && ok "dataset push completes" || bad "dataset push failed: ${out:0:200}"
[[ $blobs =~ ^[0-9]+$ && $total =~ ^[0-9]+$ ]] && ((blobs < total)) && ok "an interrupted push continued ($blobs of $total bytes uploaded on the second run)" \
  || bad "the second push uploaded $blobs of $total bytes (an interrupted push did not continue where it stopped)"
mp dataset list | jq -e --arg n "$ds" '.items[] | select(.name == $n)' >/dev/null && ok "dataset list shows it" || bad "dataset list does not show it"
mp dataset tag "$ds" v2 v1 >/dev/null 2>&1 && mp dataset show "$ds" | jq -e '.tags.v2 == .tags.v1' >/dev/null && ok "dataset tag points v2 at v1" || bad "dataset tag failed"
timeout 4 "$MP" dataset pull "$ds@v1" "$TMP/out" >/dev/null 2>&1
mp dataset pull "$ds@v1" "$TMP/out" >"$TMP/pull.out" 2>&1
(cd "$TMP/out" 2>/dev/null && find . -type f | sort | xargs sha256sum) >"$TMP/out.sha"
cmp -s "$TMP/in.sha" "$TMP/out.sha" && ok "an interrupted pull continued and every file matches its hash" || bad "pulled files differ from the pushed ones"

# mounts as declared
probe_script probe.sh <<'P'
say data_a "$(cat /data/in/a.txt 2>/dev/null)"
touch /data/in/x 2>/dev/null && say data_write allowed || say data_write refused
echo r >/results/r-$VM && say results_write ok || say results_write failed
echo "$VM" >/scratch/mine-$VM; sleep 8
say scratch_seen "$(ls /scratch | tr '\n' ' ')"
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name mounts)}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
  storage:
    shared: {}
    input: {mount: /data/in, seed: {dataset: $ds@v1}, access: {read: all}}
    results: {}
    scratch: {scope: vm}
  vms:
    - {name: box, count: 2, memoryMiB: 512, startup: ./probe.sh}
  agents:
    - {name: a, vm: {group: box}, count: 2, app: idle}
YAML
launch_running "$TMP/f.yaml" mounts
F=$FLEET
probe_wait "$F" box-0000 300 || fail "probe did not finish on box-0000"
cp "$TMP/probe-box-0000.txt" "$TMP/p0"; probe_wait "$F" box-0001 300 || fail "probe did not finish on box-0001"
[[ $(grep ^data_a= "$TMP/p0" | cut -d= -f2-) == "$(cat "$TMP/in/a.txt")" ]] && ok "a dataset seed mounts at its mount path" || bad "/data/in/a.txt: $(grep ^data_a= "$TMP/p0")"
grep -q '^data_write=refused' "$TMP/p0" && ok "a read-only volume refuses writes" || bad "the read-only volume accepted a write"
grep -q '^results_write=ok' "$TMP/p0" && ok "a writable named volume mounts at /results" || bad "/results is not writable"
s0=$(grep ^scratch_seen= "$TMP/p0" | cut -d= -f2-)
[[ $s0 == "mine-box-0000 " ]] && ok "a scope: vm volume is private to each VM" || bad "box-0000 sees in /scratch: $s0"
stop_fleet "$F"

# a git or url seed is refused at validation: push a dataset instead
for seed in "{git: https://example.com/project.git}" "{url: https://example.com/data.tar.gz}"; do
  cat >"$TMP/src.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name source)}
spec:
  command: Wait.
  agents: [{name: a}]
  storage:
    shared: {seed: $seed}
YAML
  out=$(mp validate "$TMP/src.yaml" 2>&1); rc=$?
  ((rc != 0)) && grep -Fq "git and url seeds are not supported: push the directory as a dataset" <<<"$out" \
    && ok "a seed $seed is refused, naming dataset push" || bad "a seed $seed: exit $rc ${out:0:200}"
done

# no storage: one writable /shared
probe_script p2.sh <<'P'
echo w >/shared/w && say shared_write ok || say shared_write failed
say vols "$(tr ',' '\n' </fleet/volumes.json | grep -o '"name":"[^"]*"' | tr '\n' ' ')"
P
cat >"$TMP/g.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name nostorage)}
spec:
  command: Wait.
  lifetime: {seconds: 600}
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./p2.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
YAML
launch_running "$TMP/g.yaml" nostorage
probe_wait "$FLEET" box 300 || fail "probe did not finish (no storage)"
[[ $(pv box shared_write) == ok && $(pv box vols) == '"name":"shared" ' ]] && ok "no storage gives one writable /shared" || bad "no storage gave: write=$(pv box shared_write) volumes=$(pv box vols)"
wait_stopped "$F" || fail "the dependent fleet did not stop"
out=$(mp dataset rm "$ds@v1" --yes 2>&1); rc=$?
((rc != 0)) && grep -Fq "$F" <<<"$out" && ok "dataset rm names the stopped dependent fleet" || bad "dataset rm with a stopped dependent: exit $rc ${out:0:200}"
mp delete --yes "$F" >/dev/null 2>&1 || fail "could not delete the dependent fleet"
mp dataset rm "$ds" --yes >/dev/null 2>&1 && ok "dataset rm deletes it" || bad "dataset rm failed"
finish
