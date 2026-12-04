#!/bin/sh
# Read-only: where does multiplet.slice's memory live, and how much of it sits in
# removed (dying) cgroups that no live group shows?
#
#   sudo node/ops/memory_attribution.sh [CONTROL_ROOT] > memory-attribution.txt
#
# CONTROL_ROOT defaults to /data/multiplet/control. Root is needed only to read
# other users' files for fincore; everything here reads, nothing writes (no
# memory.reclaim, no drop_caches, no systemctl set-property). Runs at idle priority.
#
# Sections:
#  1. kernel and cgroup2 mount options (memory_recursiveprot changes protection)
#  2. limits, protection and memory.stat of the slice, multiplet-host.service and
#     each live child, plus their live and dying descendant counts
#  3. UNATTRIBUTED: multiplet-host.service minus the sum of its live children, per
#     memory.stat key, and the dying groups directly under it (no live parent).
#     This is the memory charged to removed groups at that level.
#  4. the same split one level down in vm-pool (domains, fleets)
#  5. what removes groups at the service level: multiplet-host restarts (a new
#     DelegateSubgroup daemon) and the children's creation times
#  6. page cache per file (fincore) of the big files, by kind: VM disks and
#     upper layers, images, run archives, shared folders, logs, journals
#
# Read 3 against 6: cache of files whose owning group is gone (e.g. archives packed
# by a removed group, disks of stopped fleets) is what the dying groups hold.
set -u
CONTROL_ROOT=${1:-/data/multiplet/control}
SLICE=${MULTIPLET_SLICE:-/sys/fs/cgroup/multiplet.slice}  # override: tests
ROOT=$SLICE/multiplet-host.service
KEYS="anon file active_file inactive_file file_dirty file_writeback shmem kernel slab_reclaimable slab_unreclaimable percpu sock"
renice -n 19 $$ >/dev/null 2>&1; ionice -c3 -p $$ >/dev/null 2>&1

gib() { awk -v b="$1" 'BEGIN{printf "%.1f", b/1073741824}'; }
val() { cat "$1" 2>/dev/null || echo "?"; }
stat_key() { awk -v k="$2" '$1==k{print $2; f=1} END{if(!f) print 0}' "$1/memory.stat" 2>/dev/null || echo 0; }
cg_stat() { awk -v k="$2" '$1==k{print $2}' "$1/cgroup.stat" 2>/dev/null; }

describe() {
  g=$1
  [ -d "$g" ] || return
  printf '%-48s current=%sG min=%s low=%s high=%s max=%s descendants=%s dying=%s\n' \
    "${g#/sys/fs/cgroup/}" "$(gib "$(val "$g/memory.current")")" "$(val "$g/memory.min")" "$(val "$g/memory.low")" \
    "$(val "$g/memory.high")" "$(val "$g/memory.max")" "$(cg_stat "$g" nr_descendants)" "$(cg_stat "$g" nr_dying_descendants)"
  line="    "
  for k in $KEYS; do line="$line $k=$(gib "$(stat_key "$g" "$k")")G"; done
  echo "$line"
  echo "    events.local: $(tr '\n' ' ' < "$g/memory.events.local" 2>/dev/null)"
}

split() {  # $1 parent: parent minus the sum of its live children, per key
  p=$1
  echo "== ${p#/sys/fs/cgroup/}: parent minus live children"
  for k in current $KEYS; do
    if [ "$k" = current ]; then total=$(val "$p/memory.current"); else total=$(stat_key "$p" "$k"); fi
    sum=0
    for c in "$p"/*/; do
      c=${c%/}
      [ -f "$c/memory.current" ] || continue
      if [ "$k" = current ]; then v=$(val "$c/memory.current"); else v=$(stat_key "$c" "$k"); fi
      sum=$((sum + ${v:-0}))
    done
    printf '    %-20s parent=%8sG children=%8sG unattributed=%8sG\n' "$k" "$(gib "$total")" "$(gib "$sum")" "$(gib $((total - sum)))"
  done
  dying_total=$(cg_stat "$p" nr_dying_descendants); dying_children=0
  for c in "$p"/*/; do
    c=${c%/}; d=$(cg_stat "$c" nr_dying_descendants); dying_children=$((dying_children + ${d:-0}))
  done
  echo "    dying descendants: total=$dying_total under live children=$dying_children" \
       "removed directly under ${p##*/} (with their subtrees)=$(( ${dying_total:-0} - dying_children ))"
}

echo "# memory attribution $(hostname) $(date -u +%FT%TZ)"
echo "== 1. kernel"; uname -r; grep cgroup2 /proc/mounts
grep -E '^(MemTotal|MemAvailable|Cached|Dirty|Writeback|Shmem|Slab|SReclaimable|SUnreclaim|Percpu):' /proc/meminfo

echo "== 2. groups"
describe "$SLICE"
for u in "$SLICE"/*/; do describe "${u%/}"; done
for c in "$ROOT"/*/; do describe "${c%/}"; done

echo "== 3. removed groups at the service level"
split "$ROOT"
split "$SLICE"

echo "== 4. vm-pool"
split "$ROOT/vm-pool"
echo "    top domains/fleets by dying groups:"
for g in "$ROOT"/vm-pool/*/ "$ROOT"/vm-pool/*/*/; do
  g=${g%/}; echo "$(cg_stat "$g" nr_dying_descendants) $(gib "$(val "$g/memory.current")")G ${g#$ROOT/}"
done 2>/dev/null | sort -rn | head -20 | sed 's/^/    /'

echo "== 5. what removes groups at the service level"
systemctl show multiplet-host.service -p ActiveEnterTimestamp -p NRestarts -p ExecMainStartTimestamp 2>/dev/null
journalctl -u multiplet-host.service --since -2d --no-pager 2>/dev/null | grep -cE 'Started|Stopped' | sed 's/^/    start\/stop lines in 2 days: /'
for c in "$ROOT"/*/; do echo "    born $(stat -c %w "${c%/}" 2>/dev/null) ${c%/}"; done

echo "== 6. page cache per file (fincore), largest first"
if command -v fincore >/dev/null; then
  HOST_ROOT=${HOST_ROOT:-${CONTROL_ROOT%/control}/host}
  for kind in "vm-disks:$CONTROL_ROOT/projects/*/vms" "images:$CONTROL_ROOT/images" \
              "archives:$CONTROL_ROOT/run-archives" "volumes:$CONTROL_ROOT/projects/*/volumes" \
              "agents:$CONTROL_ROOT/projects/*/agents" "host-root:$HOST_ROOT"; do
    name=${kind%%:*}; pattern=${kind#*:}
    # shellcheck disable=SC2086
    files=$(timeout 300 find $pattern -xdev -type f -size +16M 2>/dev/null | head -20000)
    [ -n "$files" ] || { echo "    $name: no files"; continue; }
    total=$(echo "$files" | tr '\n' '\0' | timeout 600 xargs -0 -n 200 fincore --bytes --noheadings --output RES 2>/dev/null \
            | awk '{s+=$1} END{print s+0}')
    echo "    $name: $(echo "$files" | wc -l) files, $(gib "$total")G cached"
    echo "$files" | tr '\n' '\0' | timeout 600 xargs -0 -n 200 fincore --bytes --noheadings --output RES,FILE 2>/dev/null \
      | sort -rn | head -5 | awk '{printf "        %.2fG %s\n", $1/1073741824, $2}'
  done
else
  echo "    fincore (util-linux) not installed"
fi
echo "# done"
