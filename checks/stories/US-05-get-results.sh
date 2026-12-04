#!/usr/bin/env bash
# story: US-05 Get the results
# scope: open
# timeout: 1200
source "$(dirname "$0")/lib.sh"
need_endpoint
probe_script p.sh <<'P'
mkdir -p /shared/out/sub
echo "hello $(date +%s%N)" >/shared/out/a.txt
head -c 300000 /dev/urandom >/shared/out/sub/b.bin
echo "on the vm disk $(date +%s%N)" >/home/agent/disk-only.txt
( cd /shared && sha256sum out/a.txt out/sub/b.bin ) >/shared/hashes.txt
sha256sum /home/agent/disk-only.txt | sed 's| /home/agent/| |' >>/shared/hashes.txt
P
cat >"$TMP/f.yaml" <<YAML
apiVersion: fleet/v1
kind: Fleet
metadata: {name: $(fleet_name results)}
spec:
  command: Wait.
  lifetime: {seconds: 900}
  apps:
$(idle_app)
  vms:
    - {name: box, memoryMiB: 512, startup: ./p.sh}
  agents:
    - {name: a, vm: {id: box}, app: idle}
YAML
launch_running "$TMP/f.yaml" results
F=$FLEET
probe_wait "$F" box 300 || fail "the guest probe did not finish"
fetch "$F" hashes.txt >"$TMP/hashes.txt"
h() { grep " $1\$" "$TMP/hashes.txt" | cut -d' ' -f1; }
check_set() { # LABEL
  local l=$1; local d=$TMP/$l
  mp files "$F" out | jq -e '.items | map(.name) | index("a.txt") and index("sub")' >/dev/null 2>&1 && ok "$l: files lists out/" || bad "$l: files does not list out/"
  [[ $(fetch "$F" out/sub/b.bin | sha256sum | cut -d' ' -f1) == "$(h out/sub/b.bin)" ]] && ok "$l: pull returns b.bin with its hash" || bad "$l: pull of b.bin does not match"
  rm -rf "$d"; mp download "$F" -o "$d" >"$TMP/dl-$l.out" 2>&1
  [[ $(sha256sum "$d/out/a.txt" 2>/dev/null | cut -d' ' -f1) == "$(h out/a.txt)" && $(sha256sum "$d/out/sub/b.bin" 2>/dev/null | cut -d' ' -f1) == "$(h out/sub/b.bin)" ]] \
    && ok "$l: download returns every volume file with its hash" || bad "$l: download did not return matching files ($(tail -c 160 "$TMP/dl-$l.out"))"
  mp download "$F" --tar -o "$TMP/$l.tar" >/dev/null 2>&1
  tar -tf "$TMP/$l.tar" 2>/dev/null | grep -q 'out/sub/b.bin' && ok "$l: download --tar bundles the files" || bad "$l: download --tar has no out/sub/b.bin"
  # The file on the VM's own disk.
  if mp files "$F" --help 2>&1 | grep -qi 'vm\b\|--vm'; then ok "$l: files can address a VM's disk"
  else fetch "$F" vms/box/home/agent/disk-only.txt >"$TMP/disk" 2>/dev/null
    [[ $(sha256sum <"$TMP/disk" | cut -d' ' -f1) == "$(h disk-only.txt)" ]] && ok "$l: a VM-disk file is downloadable" || bad "$l: files/pull/download cannot reach a file on a VM's own disk (outside any volume)"
  fi
}
check_set running
# A repeat download transfers only changes and verifies.
mp download "$F" -o "$TMP/running" >"$TMP/dl-repeat.out" 2>&1
grep -qiE '(^|[^0-9])0 (files|blobs|bytes)|nothing (to|changed)|up to date|unchanged' "$TMP/dl-repeat.out" && ok "a repeat download transfers only changes" \
  || bad "a repeat download does not say it fetched nothing new: $(tail -c 200 "$TMP/dl-repeat.out")"
grep -qiE 'verif|checked|sha256' "$TMP/dl-running.out" "$TMP/dl-repeat.out" && ok "download reports verification" || bad "download does not report checksum verification"
stop_fleet "$F"; wait_stopped "$F" || fail "stop did not finish"
check_set stopped
if has_command config set; then gap "waiting for the disks to leave the machine with a short hot-disk time is not scripted yet"
else not_implemented "multiplet config set (setting the hot-disk time short so the stopped fleet's disks leave the machine)"; fi
finish
