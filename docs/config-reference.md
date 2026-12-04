# Configuration reference

Generated from `crates/config/src/table.rs` by `cargo test -p multiplet-config`; do not edit.

Every tunable is a key of the node's configuration store. `multiplet config list` shows each key's value; `multiplet config set KEY VALUE --dry-run` shows which fleets a change would make wait, stop or be refused, and without `--dry-run` commits it as a new version. `multiplet config history` and `multiplet config rollback VERSION` undo a change. A value in a node's platform.json under a key's old name is imported into the store once (shown below as *imported from*); platform.json otherwise holds only paths, names, capacity, models and addresses.

*Applies*: **live** at the next read in every service; **next start** for fleets and VMs started afterwards; **restart** when the reading service restarts (`config list` marks it pending). *Set by*: **node** (the operator), **org** (an organization's limits on a control plane), **fixed** (no layer; documented only).

## `resources`

### `resources.host_reserve_mib`

RAM kept outside the VM pool for Multiplet's services, daemons and bulk I/O; half of it caps the services and, unless reclaim.floor_mib is set, half of it (at least 2048) is the free-RAM floor the reclaimer defends.

- When to change: Raise when host services run short of memory or the host swaps; lower on a small machine to fit more VMs.
- Type `u64`, default `16384`, range `0..=1048576` MiB; set by node; applies next start.
- Imported from platform.json `hostReserveMiB`.

### `resources.vm_overhead_mib`

Memory charged per VM on top of its guarantee for the VMM process (Firecracker) and its kernel structures.

- When to change: Raise if VM cgroups hit their limit while the guest is under its guarantee; lower only with measurements.
- Type `u64`, default `64`, range `0..=4096` MiB; set by node; applies next start.
- Imported from platform.json `vmOverheadMiB`.

### `resources.harness_base_mib`

Memory reserved for every fleet's agent harness before any per-agent share; agent history lives on this heap.

- When to change: Raise when small fleets' harnesses near their cgroup cap late in long runs.
- Type `u64`, default `1024`, range `0..=65536` MiB; set by node; applies next start.
- Imported from platform.json `harnessBaseMiB`.

### `resources.harness_floor_mib`

The least per-agent share of a harness reservation, whatever the agent count.

- When to change: Raise if harnesses of fleets with few agents run out of memory.
- Type `u64`, default `512`, range `0..=65536` MiB; set by node; applies next start.
- Imported from platform.json `harnessFloorMiB`.

### `resources.agent_overhead_mib`

Harness memory reserved per agent, above the floor.

- When to change: Raise when large fleets' harnesses approach their cap; lower to admit more agents per node.
- Type `u64`, default `16`, range `0..=4096` MiB; set by node; applies next start.
- Imported from platform.json `agentOverheadMiB`.

### `resources.tool_transport_mib`

Harness memory reserved per concurrent VM command (its vm_exec and ssh); 0 reserves none.

- When to change: Raise if harness memory peaks track concurrent tool calls; lower when commands are small.
- Type `u64`, default `32`, range `0..=4096` MiB; set by node; applies next start.
- Imported from platform.json `toolTransportMiB`.

### `resources.burst_headroom_mib`

Pool memory kept free of burst grants for guarantees and the reclaimer's reaction time; null means resources.burst_headroom_fraction of the pool.

- When to change: Set when bursting VMs are reclaimed too often; leave null to scale with the pool.
- Type `Option<u64>`, default `null`, range `0..=1048576` MiB; set by node; applies live.
- Imported from platform.json `memoryAdmission.headroomMiB`.

### `resources.burst_headroom_fraction`

Share of the pool kept free of burst when resources.burst_headroom_mib is null.

- When to change: Raise if burst grants starve new guarantees.
- Type `f64`, default `0.02`, range `0.0..=1.0` fraction; set by node; applies live.
- Imported from platform.json `memoryAdmission.headroomFraction`.

### `resources.default_burst_fraction`

Expected burst of a new VM, as a share of its ceiling above its guarantee, until the node has measured its own VMs.

- When to change: Raise if newly admitted bursting fleets get reclaimed; lower to admit more bursting VMs.
- Type `f64`, default `0.25`, range `0.0..=1.0` fraction; set by node; applies live.
- Imported from platform.json `memoryAdmission.defaultBurstFraction`.

### `resources.min_burst_samples`

Bursting VMs measured before their mean burst replaces resources.default_burst_fraction.

- When to change: Raise on nodes whose workloads vary a lot between fleets.
- Type `u64`, default `16`, range `1..=100000` VMs; set by node; applies live.
- Imported from platform.json `memoryAdmission.minBurstSamples`.

### `resources.limit_write_timeout_s`

Deadline of one write of a VM or fleet memory limit (memory.max, memory.high); a write that could make the kernel reclaim runs in a child that is killed at this deadline.

- When to change: Raise only if limit writes are reported as timing out while the host has memory to spare.
- Type `f64`, default `0.15`, range `0.01..=60.0` s; set by node; applies live.

### `resources.reclaim_write_s`

The longest one request to the kernel to reclaim a group's memory (memory.reclaim) runs when a limit is lowered below what the group holds.

- When to change: Raise if lowering limits leaves groups above them on a host with slow swap; lower to bound the time a limit change takes.
- Type `f64`, default `5.0`, range `0.1..=600.0` s; set by node; applies live.

### `resources.release_reclaim_s`

The longest the page cache a stopped fleet's harness left in its slot is reclaimed for before the slot is given to the next fleet.

- When to change: Raise if new fleets start charged with the previous fleet's cache.
- Type `f64`, default `2.0`, range `0.0..=600.0` s; set by node; applies live.

### `resources.ledger_busy_timeout_s`

How long a write to the host's resource ledger waits for another process's transaction before it fails (database is locked).

- When to change: Raise if VM starts or reclaim passes fail with database is locked while the host is under memory pressure.
- Type `u64`, default `30`, range `1..=600` s; set by node; applies live.

## `admission`

### `admission.period_s`

How often the per-endpoint admission daemon recomputes each fleet's agent and in-flight model-call caps.

- When to change: Lower for faster reaction to model load; raise to reduce work on very large nodes.
- Type `f64`, default `10.0`, range `0.1..=3600.0` s; set by node; applies live.

### `admission.grant_poll_s`

How often the admission daemon checks the control plane for a new grant of the endpoint's model budget.

- When to change: Raise to reduce control-plane traffic; lower for faster grant changes.
- Type `f64`, default `1.0`, range `0.1..=600.0` s; set by node; applies live.

### `admission.cache_observe_s`

How often each agent's last prompt is re-read to estimate its model-cache footprint.

- When to change: Lower for tighter KV-cache admission; raise to save I/O.
- Type `f64`, default `60.0`, range `1.0..=3600.0` s; set by node; applies live.

## `reclaim`

### `reclaim.enabled`

Whether the reclaimer lends burst memory and takes it back when the host is short; off, nothing does, and VMs stay at their guarantees.

- When to change: Leave on wherever VMs burst (memoryLimitMiB above memoryMiB).
- Type `bool`, default `true`, range `-` ; set by node; applies live.
- Imported from platform.json `memoryReclaim.enabled`.

### `reclaim.interval_s`

How often a reclaimer pass runs: how long before a shortfall is acted on or a VM is lent more.

- When to change: Lower for faster reaction; raise to cut work on very large nodes.
- Type `u64`, default `2`, range `1..=300` s; set by node; applies live.
- Imported from platform.json `memoryReclaim.intervalS`.

### `reclaim.floor_mib`

Free host RAM the reclaimer defends and admission keeps; below it, burst memory is taken back. Null means half of resources.host_reserve_mib, at least 2048.

- When to change: Set when the default floor is wrong for this machine's services.
- Type `Option<u64>`, default `null`, range `0..=1048576` MiB; set by node; applies live.
- Imported from platform.json `memoryReclaim.floorMiB`.

### `reclaim.hysteresis_mib`

How far above the floor a reclaim restores free RAM, and how far above it free RAM must be before burst is lent again; null means a quarter of the floor, at least 1024.

- When to change: Raise if the reclaimer flaps between taking and lending.
- Type `Option<u64>`, default `null`, range `0..=1048576` MiB; set by node; applies live.
- Imported from platform.json `memoryReclaim.hysteresisMiB`.

### `reclaim.deadline_s`

How long a VM has to give burst memory back once asked; a VM that has not, while the host is still short, is killed and restarted at its guarantee.

- When to change: Raise for guests that free memory slowly; it may not exceed 30 s.
- Type `u64`, default `20`, range `1..=30` s; set by node; applies live.

### `reclaim.restart_limit`

Memory kills after which a VM stays at its guarantee: it is lent no more burst, so the same work cannot be killed again and again.

- When to change: Raise to let a VM that was killed burst again.
- Type `u64`, default `1`, range `1..=100` kills; set by node; applies live.

### `reclaim.stats_interval_s`

Balloon statistics interval of each new VM: how often its balloon position and guest out-of-memory count are refreshed.

- When to change: Raise to cut guest wakeups; 0 turns balloon statistics off (reclaims are then judged by resident memory alone).
- Type `u64`, default `1`, range `0..=60` s; set by node; applies next start.
- Imported from platform.json `memoryReclaim.statsIntervalS`.

### `reclaim.free_page_reporting`

Whether new VMs report freed pages to the host, which takes them back at once.

- When to change: Leave on unless a guest kernel misbehaves with it.
- Type `bool`, default `true`, range `-` ; set by node; applies next start.
- Imported from platform.json `memoryReclaim.freePageReporting`.

### `reclaim.balloon_patch_timeout_s`

How long the reclaimer waits for a VM's VMM to accept a new balloon target; a call that times out is tried again at the next pass.

- When to change: Raise if balloon changes time out on a heavily loaded host (its VMM answers slowly exactly when memory is short).
- Type `f64`, default `10.0`, range `0.5..=300.0` s; set by node; applies live.

### `reclaim.balloon_stats_timeout_s`

How long the reclaimer waits for one VM's balloon statistics; that pass then goes without the VM's balloon figures.

- When to change: Raise if statistics reads time out on a loaded host; keep it below reclaim.interval_s.
- Type `f64`, default `2.0`, range `0.1..=60.0` s; set by node; applies live.

### `reclaim.restart_ready_timeout_s`

How long a VM the reclaimer restarted at its guarantee has to become ready again.

- When to change: Raise for images that boot slowly.
- Type `f64`, default `180.0`, range `10.0..=3600.0` s; set by node; applies live.

### `reclaim.restart_marker_s`

The longest a VM the reclaimer is restarting is marked as being restarted (and left alone); the mark is cleared when the restart ends, so this only bounds a mark a crashed reclaimer left behind.

- When to change: Keep above a VM's stop plus reclaim.restart_ready_timeout_s.
- Type `f64`, default `300.0`, range `10.0..=3600.0` s; set by node; applies live.

### `reclaim.health_stale_min_s`

The node's health reports the memory reclaimer as not running when its last pass is older than three of its intervals (reclaim.interval_s), and at least this.

- When to change: Leave.
- Type `f64`, default `30.0`, range `1.0..=86400.0` s; set by node; applies live.

## `quota`

### `quota.stop_headroom_mib`

Free space a stopping fleet may still use above its quota to write its final records.

- When to change: Raise if stops fail with ENOSPC on full fleets.
- Type `u64`, default `1024`, range `0..=1073741824` MiB; set by node; applies live.
- Imported from platform.json `diskQuota.stopHeadroomMiB`.

### `quota.stop_headroom_inodes`

Inodes a stopping fleet may still use above its quota.

- When to change: Raise if stops fail for want of inodes.
- Type `u64`, default `10000`, range `0..=4294967295` inodes; set by node; applies live.
- Imported from platform.json `diskQuota.stopHeadroomInodes`.

### `quota.journal_mib`

Disk admission keeps for a running fleet's journals and resume records, plus quota.journal_agent_mib per agent.

- When to change: Raise if fleets' journals outgrow it; measured use is far below.
- Type `u64`, default `1024`, range `0..=1073741824` MiB; set by node; applies next start.
- Imported from platform.json `diskQuota.journalMiB`.

### `quota.journal_agent_mib`

Journal disk kept per agent (nine times the most measured).

- When to change: Raise for agents with very long histories.
- Type `u64`, default `64`, range `0..=1048576` MiB; set by node; applies next start.
- Imported from platform.json `diskQuota.journalAgentMiB`.

### `quota.growth_incident_gb`

Each step of a fleet's disk overhead that raises an incident.

- When to change: Lower to hear about growing fleets sooner.
- Type `u64`, default `1000`, range `1..=1000000` GB; set by node; applies live.
- Imported from platform.json `diskQuota.growthIncidentGB`.

### `quota.build_mib`

Disk bound of an image build beyond its disks; null means limits.default_fleet_disk_mib.

- When to change: Set when image builds need more scratch space than a default fleet.
- Type `Option<u64>`, default `null`, range `0..=1073741824` MiB; set by node; applies next start.
- Imported from platform.json `diskQuota.buildMiB`.

### `quota.build_inodes`

Inode bound of an image build; null means limits.default_fleet_inodes.

- When to change: Set for builds that unpack many files.
- Type `Option<u64>`, default `null`, range `0..=4294967295` inodes; set by node; applies next start.
- Imported from platform.json `diskQuota.buildInodes`.

### `quota.reserve_mib`

Data-filesystem space no fleet quota may promise; null means 5% of the filesystem.

- When to change: Set on very large or very small data disks where 5% is wrong.
- Type `Option<u64>`, default `null`, range `0..=1073741824` MiB; set by node; applies live.
- Imported from platform.json `diskQuota.reserveMiB`.

### `quota.tool_timeout_s`

Deadline of each xfs_quota run that sets or reads a fleet's project quota.

- When to change: Raise if quota changes time out on a slow or very full data filesystem.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `quota.usage_refresh_s`

How old the node's published disk usage of fleets (status and usage reporting) may get before an observation publishes it again.

- When to change: Lower for fresher disk usage figures; raise to read quotas less often on nodes with many fleets.
- Type `u64`, default `30`, range `1..=86400` s; set by node; applies live.

## `storage`

### `storage.release_enabled`

Whether stopped fleets' disks are packed and released from the machine, and fleets stopped when the data disk fills.

- When to change: Leave on; off, stopped fleets keep their disks until deleted.
- Type `bool`, default `true`, range `-` ; set by node; applies live.
- Imported from platform.json `storage.cold.enabled`.

### `storage.hot_disk_retention_s`

How long a stopped fleet's disks stay on the machine before they are removed locally (the fleet can be resumed until then; afterwards its saved run is a dataset a new fleet mounts).

- When to change: Lower on a small data disk; raise when fleets are often resumed hours after they stop.
- Type `u64`, default `28800`, range `0..=31536000` s; set by node; applies live.
- Imported from platform.json `storage.cold.releaseHours` (times 3600).

### `storage.read_mounts_linger_s`

How long a stopped fleet's volumes stay mounted after the last read of its files, so the next read finds them mounted (0: unmounted at once, and mounted again for each read).

- When to change: Raise when stopped fleets' files are browsed or pulled over a long time; lower to give a stopped fleet's mounts back sooner.
- Type `u64`, default `10`, range `0..=3600` s; set by node; applies live.

### `storage.job_workers`

How many fleets' runs are saved at once: one fleet's long pack does not hold up another's.

- When to change: Raise on a machine with many fleets stopping together and disk throughput to spare; lower if saves slow running fleets.
- Type `u64`, default `4`, range `1..=32` jobs; set by node; applies restart.

### `storage.idle_check_s`

How long a storage runner with nothing due sleeps before it looks again (it wakes at once for a new job, and at a waiting job's due time).

- When to change: Lower for disk pressure to release stopped fleets sooner; raise on a node with very many stopped fleets.
- Type `u64`, default `30`, range `1..=3600` s; set by node; applies live.

### `storage.keep_local_archive`

Whether the local packed archive of a released fleet is kept beside its copy in object storage.

- When to change: Turn on when object storage is slow or absent and the data disk has room.
- Type `bool`, default `false`, range `-` ; set by node; applies live.
- Imported from platform.json `storage.cold.keepLocalArchive`.

### `storage.admission_watermark_pct`

Data filesystem use at which no fleet starts.

- When to change: Lower to keep more room for running fleets to grow.
- Type `f64`, default `85.0`, range `1.0..=100.0` % used; set by node; applies live.
- Imported from platform.json `storage.cold.watermarks.admission`.

### `storage.reclaim_watermark_pct`

Data filesystem use at which stopped fleets are released early, oldest stop first, until use is below it.

- When to change: Lower to release sooner under disk pressure.
- Type `f64`, default `92.0`, range `1.0..=100.0` % used; set by node; applies live.
- Imported from platform.json `storage.cold.watermarks.reclaim`.

### `storage.stop_watermark_pct`

Data filesystem use at which the running fleet whose disk grew most is stopped (disk_full).

- When to change: Lower for more safety margin; a dry run names the fleet that would stop.
- Type `f64`, default `97.0`, range `1.0..=100.0` % used; set by node; applies live.
- Imported from platform.json `storage.cold.watermarks.stop`.

### `storage.check_interval_s`

How often the release policy and the watermarks are checked.

- When to change: Lower on disks that fill fast.
- Type `f64`, default `30.0`, range `0.0..=3600.0` s; set by node; applies live.
- Imported from platform.json `storage.cold.checkSeconds`.

### `storage.pack_stall_s`

How long a stopped fleet's run pack may show no progress before it is stopped and tried again later (a large disk image is packed in pieces, each one progress).

- When to change: Raise if packs on slow storage are stopped while they still work.
- Type `f64`, default `600.0`, range `10.0..=86400.0` s; set by node; applies live.

### `storage.pack_progress_log_s`

How often a running pack logs its progress in the host service's journal.

- When to change: Raise to log less.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

### `storage.pack_poll_s`

How often a pack's supervisor checks its packer.

- When to change: Leave; keep well below storage.pack_stall_s.
- Type `f64`, default `0.5`, range `0.01..=60.0` s; set by node; applies live.

### `storage.snapshot_wait_s`

How long a fleet's start waits for the snapshot of its last stopped run being taken; past it the start waits as waiting_archive and is tried again.

- When to change: Raise if starts of fleets with very large run folders keep waiting on their snapshot.
- Type `f64`, default `60.0`, range `0.0..=3600.0` s; set by node; applies live.

### `storage.snapshot_copy_workers`

Copy processes that clone a stopped run folder into its snapshot at once.

- When to change: Lower if snapshots slow running fleets' disk access; raise on fast storage with many small files.
- Type `u64`, default `64`, range `1..=1024` processes; set by node; applies live.

### `storage.snapshot_batch_paths`

Paths each snapshot copy process is given.

- When to change: Leave; measured fastest on XFS.
- Type `u64`, default `256`, range `1..=65536` paths; set by node; applies live.

### `storage.host_job_keep_s`

How long a finished host job's directory (its log and result) is kept after its last write (7 days).

- When to change: Lower on a small state disk; raise to keep job logs longer for diagnosis.
- Type `f64`, default `604800.0`, range `3600.0..=31536000.0` s; set by node; applies live.

### `storage.host_job_pass_s`

How often the host service looks for finished host job directories to remove.

- When to change: Leave.
- Type `f64`, default `3600.0`, range `60.0..=86400.0` s; set by node; applies restart.

### `storage.pack_limit_s`

The longest packing a stopped fleet's run may take before the pack is stopped and fails (storage.pack_stall_s stops a wedged pack sooner).

- When to change: Raise only for runs so large that healthy packs take longer.
- Type `u64`, default `21600`, range `60..=604800` s; set by node; applies live.
- Imported from platform.json `archive.limitSeconds`.

### `storage.pack_memory_mib`

Memory cap of one pack of a run; it also sets how many workers the pack uses (2048 MiB for the packer, then one worker per 768 MiB, 1 to 64).

- When to change: Lower on a small host; raise to pack large runs with more workers.
- Type `u64`, default `16384`, range `512..=1048576` MiB; set by node; applies live.
- Imported from platform.json `archive.memoryMiB`.

### `storage.seal_retry_s`

How long after a failed seal of a copied run archive (an I/O error, not a mismatch) it is tried again.

- When to change: Lower to recover sooner from short storage faults; raise to retry less often.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `storage.job_attempts`

Attempts of a fleet's save or restore job after which any failure parks it until the fleet's next stop, start or delete.

- When to change: Raise on a node whose object storage has long outages.
- Type `u64`, default `6`, range `1..=100` attempts; set by node; applies live.

### `storage.job_backoff_s`

The wait before a failed save or restore job's first retry; it quadruples with each attempt, up to storage.job_backoff_max_s.

- When to change: Lower to retry sooner after short faults.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

### `storage.job_backoff_max_s`

The longest wait between two attempts of a save or restore job.

- When to change: Lower so jobs recover sooner after a long outage ends; keep at least storage.job_backoff_s.
- Type `f64`, default `3600.0`, range `1.0..=604800.0` s; set by node; applies live.

## `images`

### `images.store_bytes`

Bytes of built images the node keeps; over it, the least recently used unheld images are evicted. null means 15% of the state filesystem.

- When to change: Raise when fleets rebuild images they used recently; lower on a small state disk.
- Type `Option<u64>`, default `null`, range `1..=1152921504606846976` bytes; set by node; applies live.
- Imported from platform.json `imageStoreBytes`.

### `images.idle_s`

An unheld image nothing used for this long is evicted even under the budget (30 days); 0 evicts for the budget alone.

- When to change: Lower when platform changes leave many stale images; 0 to keep images until the budget is reached.
- Type `u64`, default `2592000`, range `0..=315360000` s; set by node; applies live.
- Imported from platform.json `imageStoreIdleDays` (times 86400).

### `images.prebuilt_keep_s`

How long an image a build request named is held after its last use (30 days); a fleet that names an evicted tag is refused.

- When to change: Raise when tenants reference prebuilt tags rarely but expect them to stay.
- Type `u64`, default `2592000`, range `0..=315360000` s; set by node; applies live.
- Imported from platform.json `imageStorePrebuiltDays` (times 86400).

### `images.golden_copy_timeout_s`

Deadline of the reflink copy of the golden disk that begins an image build.

- When to change: Raise if builds fail copying the golden disk on storage without fast reflinks.
- Type `f64`, default `120.0`, range `1.0..=86400.0` s; set by node; applies live.

### `images.copy_timeout_s`

Deadline of copying a built image into the image store, and a stored image into a fleet.

- When to change: Raise if copies of large images time out on storage without reflinks.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `images.grow_timeout_s`

Deadline of each of the check (e2fsck) and the resize (resize2fs) that grow a disk image to its requested size.

- When to change: Raise if growing large disks times out on slow storage.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `images.stale_partial_s`

Age past which a half-written image copy (a hidden .partial file beside its target) is removed by the next copy to that target.

- When to change: Keep above images.copy_timeout_s, so a copy still running is never removed.
- Type `f64`, default `7200.0`, range `60.0..=2592000.0` s; set by node; applies live.

### `images.guest_tool_timeout_s`

Deadline, and CPU-time limit, of each confined e2fsprogs run (journal replay, key edit) on a disk a guest has written.

- When to change: Raise if key edits or journal replays of very large disks time out.
- Type `f64`, default `300.0`, range `1.0..=86400.0` s; set by node; applies live.

### `images.guest_tool_memory_mib`

Address space of each confined e2fsprogs run on a disk a guest has written; an edit or journal replay needs far less.

- When to change: Raise only if those runs fail for memory on very large disks.
- Type `u64`, default `2048`, range `64..=65536` MiB; set by node; applies live.

### `images.build_redrive_attempts`

Times an image build that failed for want of capacity (a starved setup VM) is tried again; a build that waits for placement does not spend these.

- When to change: Raise on busy nodes where builds often fail under load; lower to fail them sooner.
- Type `u64`, default `5`, range `0..=100` attempts; set by node; applies live.

### `images.build_infra_redrive_attempts`

Times an image build that failed on an infrastructure or network fault (an internal SSH timeout, a reset download, a busy database) is tried again.

- When to change: Raise if builds fail on blips that clear in minutes; lower so a setup that downloads from a dead mirror stops sooner.
- Type `u64`, default `3`, range `0..=100` attempts; set by node; applies live.

### `images.build_redrive_backoff_s`

The wait before a failed build is tried again, doubling with each attempt (30 s to 8 min); also how often a build waiting for placement is tried.

- When to change: Raise if host load that starved a setup VM takes longer to clear.
- Type `u64`, default `30`, range `1..=86400` s; set by node; applies live.

### `images.store_check_s`

How often the image store is measured and images past images.idle_s or over images.store_bytes are evicted.

- When to change: Lower on a small state disk; raise to measure less often.
- Type `f64`, default `300.0`, range `1.0..=86400.0` s; set by node; applies live.

### `images.store_retry_s`

How long after an eviction that could not finish (its image still held) it is tried again.

- When to change: Lower to free space sooner once images are released.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

## `datasets`

### `datasets.cache_bytes`

Bytes of dataset versions the node caches; a pull evicts the least recently used unpinned ones to fit. null means 20% of the state filesystem.

- When to change: Raise when fleets wait on pulls of versions they used recently; a version larger than this cannot be pulled.
- Type `Option<u64>`, default `null`, range `1..=1152921504606846976` bytes; set by node; applies live.
- Imported from platform.json `datasetCacheBytes`.

### `datasets.unclaimed_upload_keep_s`

How long an uploaded dataset blob no version names is kept (an asset a fleet file may still name), 7 days.

- When to change: Lower on a small state disk.
- Type `f64`, default `604800.0`, range `0.0..=31536000.0` s; set by node; applies live.

## `database`

### `database.retention_enabled`

Whether old rows of deleted fleets are removed from the node database.

- When to change: Leave on; off, the database grows without bound.
- Type `bool`, default `true`, range `-` ; set by node; applies live.
- Imported from platform.json `storage.database.enabled`.

### `database.retention_after_s`

How long rows of a fleet stay after it is gone before they are deleted.

- When to change: Raise to keep history of deleted fleets longer.
- Type `u64`, default `86400`, range `0..=31536000` s; set by node; applies live.
- Imported from platform.json `storage.database.afterHours` (times 3600).

### `database.batch_rows`

Rows deleted per batch; each batch holds the writer lock once.

- When to change: Lower if live fleets' writes wait on retention.
- Type `u64`, default `2000`, range `1..=10000` rows; set by node; applies live.
- Imported from platform.json `storage.database.batchRows`.

### `database.budget_s`

Time one reconciler tick may spend deleting.

- When to change: Raise to catch up on a backlog faster.
- Type `f64`, default `0.5`, range `0.01..=60.0` s; set by node; applies live.
- Imported from platform.json `storage.database.budgetSeconds`.

### `database.check_interval_s`

How often newly eligible fleets are looked for.

- When to change: Raise to look less often.
- Type `f64`, default `60.0`, range `0.0..=86400.0` s; set by node; applies live.
- Imported from platform.json `storage.database.checkSeconds`.

### `database.batch_thread_idle_s`

How long a thread that batches writes (group fsync of logs, the message intake and delivery) waits idle for more before it exits; the next write starts a new one.

- When to change: Leave.
- Type `f64`, default `30.0`, range `0.1..=3600.0` s; set by node; applies live.

## `usage`

### `usage.sample_window_s`

Window over which each VM's CPU and memory readings are summarized into one record of the effects log (its CPU counter and memory at the end, its peak and mean memory).

- When to change: Lower for finer usage-over-time; raise to grow the effects log more slowly (one record per VM per window).
- Type `f64`, default `60.0`, range `5.0..=3600.0` s; set by node; applies live.

### `usage.frame_records`

Most records (model calls, trace chunks, VM samples) one append to the effects log carries; more are written as several appends.

- When to change: Lower if appends of large nodes hold the log's writer lock too long; raise to append fewer, larger frames.
- Type `u64`, default `512`, range `16..=65536` records; set by node; applies live.

### `usage.heartbeat_s`

How often the host service writes a heartbeat into the effects log of every fleet with open usage; after a host crash, usage is closed at the last record, so this bounds what is lost.

- When to change: Lower to lose less usage in a crash; raise to write the effects logs less often.
- Type `f64`, default `15.0`, range `1.0..=3600.0` s; set by node; applies live.

### `usage.utilization_window_s`

Length of one segment of a fleet's VM utilization samples; two are kept, so 1 to 2 times this is shown.

- When to change: Raise to see utilization over longer; each segment is also bounded to 32 MiB.
- Type `f64`, default `1800.0`, range `60.0..=86400.0` s; set by node; applies live.

## `viewer`

### `viewer.outbox_poll_s`

How often a long poll of a fleet's outbox (wait_s) looks for a new matching entry.

- When to change: Raise to cut CPU on nodes with many waiting polls; lower for faster answers.
- Type `f64`, default `0.05`, range `0.01..=5.0` s; set by node; applies live.

### `viewer.live_full_scan_s`

How often the live view of a running fleet lists every agent again, not only those whose files changed. The local viewer of the command-line tool, which has no config store, uses the default.

- When to change: Raise to cut file listing on nodes watching very large fleets; lower if agents added to a run show late.
- Type `f64`, default `30.0`, range `1.0..=3600.0` s; set by node; applies live.

### `viewer.live_index_budget_mib`

Bytes of model-call captures one pass of the live view reads to index calls for search; the rest wait for later passes. The local viewer of the command-line tool, which has no config store, uses the default.

- When to change: Raise so calls of busy fleets become searchable sooner; lower to keep each pass short.
- Type `u64`, default `64`, range `1..=65536` MiB; set by node; applies live.

### `viewer.archive_idle_s`

How long an archived run the viewer opened stays open unused before it is let go.

- When to change: Raise if reopening large archived runs is slow and memory allows; lower to free memory sooner.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `viewer.live_idle_s`

How long the view of a stopped fleet's run folder stays open unused before it is let go (a running fleet's view stays).

- When to change: Lower to free memory sooner on nodes viewing many stopped fleets.
- Type `f64`, default `1800.0`, range `1.0..=86400.0` s; set by node; applies live.

### `viewer.cache_sweep_s`

How often the viewer's open runs are checked for ones idle past viewer.archive_idle_s or viewer.live_idle_s.

- When to change: Leave; keep well below the idle times.
- Type `f64`, default `60.0`, range `1.0..=3600.0` s; set by node; applies live.

### `viewer.download_max_bytes`

Largest file the viewer's node API sends whole (a full download, 64 MiB); a larger one is refused.

- When to change: Raise to download larger files of a run through the node API.
- Type `u64`, default `67108864`, range `1..=1099511627776` bytes; set by node; applies live.

## `network`

### `network.egress_source_ip`

Source address fleets' egress proxies bind for upstream connections, so a policy route sends fleet traffic out a dedicated NIC; null or blank leaves binding off.

- When to change: Set on a host with a secondary egress NIC configured with source-based policy routing; an address the host does not have breaks egress.
- Type `Option<String>`, default `null`, range `-` IP address; set by node; applies next start.
- Imported from platform.json `egressSourceIp`.

### `network.wireguard_dir`

Directory of WireGuard client configs (*.conf) for fleet egress: each fleet with internet brings up network.wireguard_per_fleet of them, chosen at random, and each VM leaves through one; fleet traffic never leaves by the node's own address (fail closed). Null turns it off.

- When to change: Set to send fleet traffic out through a pool of tunnels; unusable files are logged and skipped (docs/wireguard.md).
- Type `Option<std::path::PathBuf>`, default `null`, range `-` directory; set by node; applies next start.

### `network.wireguard_per_fleet`

How many tunnels of network.wireguard_dir each fleet brings up (fewer when the directory has fewer).

- When to change: Raise for more distinct exit addresses per fleet; lower to use fewer tunnels per fleet.
- Type `u64`, default `16`, range `1..=250` tunnels; set by node; applies next start.

### `network.wireguard_handshake_s`

How long a fleet's start waits for its tunnels' first handshakes; a tunnel without one is dropped, and a fleet with none is refused.

- When to change: Raise when healthy tunnels are dropped at start because their servers answer slowly.
- Type `f64`, default `5.0`, range `1.0..=120.0` s; set by node; applies next start.

### `network.wireguard_connect_s`

How long the egress proxy waits for an upstream connection (and a name lookup) through a VM's tunnel before it moves the VM to another of the fleet's tunnels and retries there once; also the timeout of each tunnel's health probe on the periodic observation, after which an unanswered tunnel is replaced.

- When to change: Raise when tunnels with slow servers are replaced while healthy; lower for faster failover.
- Type `f64`, default `2.0`, range `0.5..=30.0` s; set by node; applies next start.

### `network.wireguard_route_table`

Routing table (a number) by which the WireGuard tunnels' own encrypted packets leave the node: each tunnel marks them (fwmark 0x6d000001) and one node rule sends that mark to this table, with an unreachable rule after it so a table without a default route drops them; a start is refused when the table has no default route. Null leaves them on the default route.

- When to change: Set to a table whose default route is the interface the tunnels should use (e.g. a second, slower uplink with its own policy table).
- Type `Option<u64>`, default `null`, range `1..=4294967295` table; set by node; applies next start.

### `network.wireguard_handshakes_per_min`

Maximum WireGuard bring-ups across all fleets in a sliding minute. A burst against different servers can cause the provider to block the node's shared key for every fleet.

- When to change: Set to the attempt rate the provider allows for one node key.
- Type `u64`, default `40`, range `1..=10000` links; set by node; applies live.

### `network.wireguard_allowance_wait_s`

How long any fleet start may wait for WireGuard handshake allowance before proceeding with what the ceiling allows. During recover or reconcile, a running fleet keeps its tunnels while it waits. Repairs never wait.

- When to change: Increase for larger bursts of starts. Set to zero to skip the wait and take whatever the ceiling allows immediately (all, some, or none of the requested tunnels).
- Type `f64`, default `90.0`, range `0.0..=600.0` s; set by node; applies next start.

### `network.wireguard_handshake_poll_s`

How often a fleet's start looks for its new tunnels' first handshakes while it waits for them (network.wireguard_handshake_s).

- When to change: Leave; keep well below network.wireguard_handshake_s.
- Type `f64`, default `0.5`, range `0.05..=10.0` s; set by node; applies live.

### `network.wireguard_start_spare_fraction`

Share of a fleet's requested tunnels that its start may bring up once more to replace those without a handshake (at least one, at most network.wireguard_start_spare_max); one round only.

- When to change: Raise if fleets often start with fewer tunnels than requested; lower to make fewer attempts against the provider.
- Type `f64`, default `0.25`, range `0.0..=1.0` fraction; set by node; applies live.

### `network.wireguard_start_spare_max`

Most replacement tunnels one fleet's start brings up for tunnels without a handshake.

- When to change: Lower if the provider limits connection attempts.
- Type `u64`, default `16`, range `1..=256` tunnels; set by node; applies live.

### `network.wireguard_replace_max`

Most tunnels one check of a running fleet brings up to replace dead ones.

- When to change: Raise to restore a fleet's tunnels faster after many die at once; lower to churn less against the provider.
- Type `u64`, default `4`, range `1..=256` tunnels; set by node; applies live.

### `network.wireguard_replace_interval_s`

The least time between two checks of one running fleet that bring tunnels up.

- When to change: Lower to replace dead tunnels sooner; raise to churn less against the provider.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

### `network.wireguard_stale_s`

A tunnel whose newest handshake is older than this counts as dead and is replaced. Keepalives every 25 s make WireGuard handshake again every 2 minutes, so a live tunnel's handshake never gets this old.

- When to change: Leave above 120 s (WireGuard's own rekey interval), or live tunnels are replaced.
- Type `f64`, default `180.0`, range `30.0..=86400.0` s; set by node; applies live.

### `network.link_quiet_s`

Pause after each batch of network link changes, holding the node's link lock, so that other processes' address and route dumps get through between batches.

- When to change: Raise if logins or sudo on the host stall while many fleets start; lower to start large fleets faster.
- Type `f64`, default `0.25`, range `0.0..=10.0` s; set by node; applies live.

### `network.link_create_batch`

VM network links (taps) set up per batch, one ip process each, before the quiet pause.

- When to change: Lower if address and route dumps on the host stall during large starts; raise to start large fleets faster.
- Type `u64`, default `128`, range `1..=4096` links; set by node; applies live.

### `network.link_delete_batch`

VM links removed at once in a teardown, for those a group delete left behind.

- When to change: Lower if teardowns load the host too much; raise if stops of very large fleets take long.
- Type `u64`, default `128`, range `1..=4096` threads; set by node; applies live.

### `network.link_group_delete_batch`

VM links removed by one group delete in a teardown, before the quiet pause.

- When to change: Lower if a stop of a large fleet stalls the host's address and route dumps.
- Type `u64`, default `256`, range `1..=4096` links; set by node; applies live.

### `network.tap_attempts`

Times a batch of VM links is tried before a start fails.

- When to change: Raise if starts fail on transient link errors.
- Type `u64`, default `4`, range `1..=20` attempts; set by node; applies live.

### `network.netns_workers`

VM network namespaces created and wired at once during a start.

- When to change: Raise to start large fleets faster on a host with many CPUs; lower if starts load the host too much.
- Type `u64`, default `32`, range `1..=1024` threads; set by node; applies live.

### `network.vm_connections_max`

Most connections one VM may hold in the host's connection-tracking table; the first packet of another is dropped until some end. The table is shared by every fleet, so the host's nf_conntrack_max must hold this times the VMs it runs.

- When to change: Raise for workloads that open very many connections at once (and nf_conntrack_max with it); lower on a host with a small table.
- Type `u64`, default `16384`, range `16..=4194304` connections; set by node; applies next start.

### `network.proxy_start_check_s`

How long a fleet's start watches its new egress proxy for an immediate exit (port in use, bad certificate) before it goes on; every start that has a proxy waits this long.

- When to change: Raise if proxies that fail at launch are not caught at start; lower to start fleets sooner.
- Type `f64`, default `0.5`, range `0.0..=60.0` s; set by node; applies live.

### `network.wireguard_keepalive_s`

PersistentKeepalive of each fleet tunnel: the tunnel handshakes as soon as it is up and keeps NAT state fresh.

- When to change: Leave; lower only behind NATs that forget idle UDP flows within 25 s.
- Type `u64`, default `25`, range `1..=65535` s; set by node; applies next start.

### `network.bandwidth_queue_s`

Traffic at a VM's bandwidth cap absorbed above the cap, in seconds at the cap: the download shaper's queue (tc tbf latency) and the upload policer's burst.

- When to change: Raise if capped VMs lose throughput to drops on bursty transfers; lower to cut the delay a full queue adds.
- Type `f64`, default `0.05`, range `0.001..=5.0` s; set by node; applies next start.

## `driver`

### `driver.setup_poll_s`

How often an image build's setup script is checked for completion.

- When to change: Lower for faster builds of short setups; raise to cut SSH traffic on nodes building many images.
- Type `f64`, default `15.0`, range `0.0..=600.0` s; set by node; applies live.

### `driver.rebind_drain_s`

How long commands already running on a VM an agent is moved off may finish before that VM stops (vm_exec bounds each at 60 s, then 2 s to kill).

- When to change: Keep above the longest command bound plus its kill time.
- Type `f64`, default `65.0`, range `0.0..=3600.0` s; set by node; applies live.

### `driver.reclaim_wait_s`

How long a start that fits once the reclaimer hands back other fleets' memory waits for it in place, while the shortfall keeps shrinking; sent back to the controller's queue, each attempt waited a reconciler tick instead (7-29 s).

- When to change: Raise when starts give up while the reclaimer is still returning memory.
- Type `f64`, default `30.0`, range `0.0..=3600.0` s; set by node; applies live.

### `driver.reclaim_stall_s`

How long that wait continues without the shortfall shrinking (a reclaim pass is 2 s; an unused 4 GiB grant comes back in one).

- When to change: Raise if starts give up between slow reclaim passes.
- Type `f64`, default `10.0`, range `0.0..=3600.0` s; set by node; applies live.

### `driver.reclaim_poll_s`

How often that waiting start re-tries its reservation.

- When to change: Leave at about half the reclaimer's pass.
- Type `f64`, default `1.0`, range `0.01..=60.0` s; set by node; applies live.

### `driver.quick_result_s`

How long a dispatch that launched a job waits for it before answering pending (the controller then waits on the job and collects it when it ends).

- When to change: Raise to answer more short jobs in one round trip; lower to free the controller sooner.
- Type `f64`, default `1.0`, range `0.0..=60.0` s; set by node; applies live.

### `driver.quick_result_poll_s`

How often that dispatch checks the job within driver.quick_result_s.

- When to change: Leave.
- Type `f64`, default `0.02`, range `0.001..=10.0` s; set by node; applies live.

### `driver.request_workers`

Requests the host service serves at once, each on a thread of its own; a further connection waits until one ends.

- When to change: Raise if node requests wait behind long guest-file reads; lower to bound the host service's threads.
- Type `u64`, default `512`, range `8..=65536` requests; set by node; applies live.

### `driver.guest_reads`

Guest-file requests (a listing, a read or a download of a fleet's files) the host service serves at once; a further one waits for a turn, up to 20 s.

- When to change: Raise if reads of fleets' files wait behind each other (the node's log names them as slow requests); lower to bound what the privileged reader does at once.
- Type `u64`, default `32`, range `1..=4096` requests; set by node; applies live.

### `driver.observation_stale_s`

How old a live harness's status snapshot (agents/observed.json) may be before it counts as stuck and the fleet is recovered. A slow disk ages the file while every agent works (the runtime skips a snapshot while earlier journal lines wait for fsync): a shorter bound restarts healthy harnesses. An older snapshot also says nothing to the stuck-agent and model-stall checks.

- When to change: Raise if busy harnesses on slow disks are restarted while they work; a really stuck harness is still restarted this long after its last snapshot.
- Type `f64`, default `120.0`, range `1.0..=86400.0` s; set by node; applies live.

### `driver.model_stall_s`

How long a running fleet's model calls may be outstanding with none completing (no agent's turns or generated tokens moving) before the fleet records one model.stalled event and shows the stall in its status; the first completion records model.recovered. A server that answers its status endpoints but has stopped generating looks exactly like this.

- When to change: Raise for models whose single calls legitimately run longer than this with nothing else completing; a busy server that completes any call is never a stall.
- Type `f64`, default `60.0`, range `5.0..=86400.0` s; set by node; applies live.

### `driver.lock_wait_s`

The longest any operation waits for a lock another holds (a fleet's authority gate, its lifecycle and launch locks, the allocation lock, the database writer lock); then it fails naming the lock and, when the kernel shows it, the holder's pid and command.

- When to change: Leave; a holder that keeps a lock longer is the fault to fix.
- Type `f64`, default `60.0`, range `1.0..=60.0` s; set by node; applies live.

### `driver.host_request_timeout_s`

Read and write timeout of each request on the host service's socket.

- When to change: Raise if node requests to the host service time out while the host is loaded.
- Type `f64`, default `15.0`, range `1.0..=600.0` s; set by node; applies live.

### `driver.capabilities_ttl_s`

How long the driver's capabilities, asked once, are reused before it is asked again.

- When to change: Leave; capabilities change only with a deploy, which restarts the node.
- Type `f64`, default `60.0`, range `0.0..=86400.0` s; set by node; applies live.

## `vm`

### `vm.ready_limit_s`

The longest a VM may take to boot and report ready, however much its console or balloon still shows progress; then its start fails.

- When to change: Raise for images whose boot legitimately takes longer than this.
- Type `f64`, default `900.0`, range `60.0..=86400.0` s; set by node; applies live.

### `vm.ready_marker_grace_s`

How long a VM's console may stay silent before its ready marker is given up on and readiness is checked over SSH instead.

- When to change: Raise for guests that print their marker late after a quiet stretch; keep above vm.ready_marker_poll_s.
- Type `f64`, default `45.0`, range `0.0..=3600.0` s; set by node; applies live.

### `vm.ready_marker_poll_s`

How often a booting VM's console is read for its ready marker.

- When to change: Leave; keep below vm.ready_marker_grace_s.
- Type `f64`, default `1.0`, range `0.01..=60.0` s; set by node; applies live.

### `vm.boot_memory_stall_s`

Memory stall time a booting VM at its own memory limit may accumulate before its start fails as too small for its memory.

- When to change: Raise if VMs that would boot are failed as out of memory on a slow host.
- Type `f64`, default `30.0`, range `1.0..=3600.0` s; set by node; applies live.

### `vm.balloon_poll_s`

How often a booting VM's balloon is read while its start waits for it to inflate to its starting size.

- When to change: Leave; it must stay well below the start's progress timeout.
- Type `f64`, default `1.0`, range `0.01..=60.0` s; set by node; applies live.

### `vm.slot_wait_s`

How long a short VM operation (a readiness check, an image or disk preparation) waits for a host or disk slot before it fails.

- When to change: Raise if starts fail waiting for slots during large launches.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `vm.source_wait_s`

How long an operation waits for its turn on a source image before it fails.

- When to change: Raise if large images are prepared for many fleets at once.
- Type `f64`, default `1800.0`, range `1.0..=86400.0` s; set by node; applies live.

### `vm.slot_poll_s`

How often a waiting operation tries for a slot again.

- When to change: Leave; keep below vm.slot_wait_s.
- Type `f64`, default `0.1`, range `0.001..=10.0` s; set by node; applies live.

### `vm.clone_timeout_s`

The fixed part of the time a VM disk clone may take; vm.clone_timeout_per_gib_s is added per GiB of the source.

- When to change: Raise on slow storage where clones of small images time out.
- Type `f64`, default `120.0`, range `1.0..=86400.0` s; set by node; applies live.

### `vm.clone_timeout_per_gib_s`

Time a VM disk clone may take per GiB of its source, above vm.clone_timeout_s.

- When to change: Raise on slow storage where clones of large images time out.
- Type `f64`, default `15.0`, range `0.0..=3600.0` s per GiB; set by node; applies live.

### `vm.sync_timeout_s`

How long a stopping VM's guest has to flush its filesystems before it is killed anyway (a guest with a startup unit to stop has 60 s).

- When to change: Raise if guests with slow disks lose writes at stop.
- Type `u64`, default `8`, range `1..=600` s; set by node; applies live.

### `vm.stop_kill_wait_s`

How long a stop waits for a killed VM process to exit before it fails and keeps the VM's allocation for inspection.

- When to change: Leave; a VMM that outlives this is a host fault to inspect.
- Type `f64`, default `30.0`, range `1.0..=3600.0` s; set by node; applies live.

### `vm.handoff_timeout_s`

How long the jailer has to hand a starting VM's process over before the start fails.

- When to change: Raise if VM starts fail at the handoff on a heavily loaded host.
- Type `f64`, default `120.0`, range `1.0..=3600.0` s; set by node; applies live.

### `vm.cgroup_sweep_age_s`

How old an unused VM or harness cgroup must be before the host service removes it.

- When to change: Raise if cgroups of VMs that are still starting are removed; lower to clean up sooner.
- Type `f64`, default `600.0`, range `0.0..=86400.0` s; set by node; applies live.

### `vm.guest_file_timeout_s`

Deadline of one read of a guest's files through the host service (listing or reading a VM's files for the viewer and exports).

- When to change: Raise if reads of large guest trees time out.
- Type `u64`, default `30`, range `1..=3600` s; set by node; applies live.

### `vm.exec_output_max_bytes`

Output of one agent command in a VM the node keeps (16 MiB); more is cut off.

- When to change: Raise if agents need longer command output; each running command may hold this much in the host service.
- Type `u64`, default `16777216`, range `1024..=1073741824` bytes; set by node; applies live.

### `vm.exec_connect_wait_s`

How long an agent's command is retried while it cannot reach its VM (the connection fails before the remote shell runs), after the VM was confirmed ready.

- When to change: Raise if first commands on slowly booting VMs fail with connection errors.
- Type `f64`, default `120.0`, range `0.0..=3600.0` s; set by node; applies live.

### `vm.host_operation_slots`

Short VM operations (a readiness check, an image or disk preparation) the host runs at once; more wait up to vm.slot_wait_s.

- When to change: Lower if bursts of VM operations overload the host; raise on large hosts whose launches wait for slots.
- Type `u64`, default `128`, range `1..=4096` operations; set by node; applies live.

### `vm.disk_operation_slots`

VM disk operations the host runs at once; more wait up to vm.slot_wait_s.

- When to change: Lower if disk preparation saturates the storage; raise on fast storage.
- Type `u64`, default `96`, range `1..=4096` operations; set by node; applies live.

### `vm.source_operation_slots`

Operations on one source image at once; more wait up to vm.source_wait_s.

- When to change: Leave.
- Type `u64`, default `2`, range `1..=256` operations; set by node; applies live.

### `vm.guest_output_max_bytes`

Output of one of the node's own commands on a guest (over SSH) the node keeps (1 MiB); more is cut off, so one guest cannot stream gigabytes into the service.

- When to change: Leave.
- Type `u64`, default `1048576`, range `1024..=1073741824` bytes; set by node; applies live.

### `vm.exec_control_persist_s`

How long an idle SSH ControlMaster connection for agent commands stays warm before closing (0 disables persistence).

- When to change: Raise for workloads with sparse commands; lower to release idle SSH masters sooner.
- Type `u64`, default `120`, range `0..=3600` s; set by node; applies live.

### `vm.exec_server_alive_interval_s`

How often an agent command's SSH connection checks that the guest sshd still answers.

- When to change: Lower to notice dead guest connections sooner; raise on heavily loaded hosts.
- Type `u64`, default `15`, range `1..=300` s; set by node; applies live.

### `vm.exec_server_alive_count_max`

Missed keep-alive probes before an agent command's SSH connection is closed.

- When to change: Raise if transient scheduling stalls drop healthy SSH sessions.
- Type `u64`, default `2`, range `1..=20` probes; set by node; applies live.

### `vm.exec_wake_wait_s`

How long an agent command waits for a sleeping VM to wake before proceeding.

- When to change: Raise if wakes on contended hosts take longer than this.
- Type `f64`, default `25.0`, range `1.0..=300.0` s; set by node; applies live.

## `sleep`

### `sleep.wake_headroom_mib`

Free host memory kept above a waking VM's guarantee before the wake is admitted, so waking a sleeping fleet does not exhaust active fleets.

- When to change: Raise on heavily loaded hosts where waking VMs trigger memory pressure; lower on small machines.
- Type `u64`, default `512`, range `0..=1048576` MiB; set by node; applies live.

### `sleep.wake_admission_wait_s`

How long a waking VM waits for host memory headroom before failing with a capacity error.

- When to change: Raise if wakes fail while the host reclaims burst memory; lower for faster fail-over.
- Type `f64`, default `15.0`, range `0.5..=600.0` s; set by node; applies live.

### `sleep.net_idle_bytes_per_s`

Combined receive and transmit rate below which a VM's network counts as idle for idle sleep.

- When to change: Raise for guests with noisy background heartbeats that should still sleep.
- Type `f64`, default `4096.0`, range `0.0..=1073741824.0` bytes per s; set by node; applies live.

### `sleep.idle_tick_s`

How often the host idle-sleep watcher evaluates running VMs whose sleep mode is idle.

- When to change: Lower for tighter idle detection; raise to cut background work on very large hosts.
- Type `f64`, default `5.0`, range `1.0..=300.0` s; set by node; applies live.

### `sleep.rpc_timeout_s`

Deadline of a node request to the host service to sleep or wake a VM.

- When to change: Raise on hosts where wakes wait longer for memory headroom or slow cold-boot fallback.
- Type `f64`, default `25.0`, range `1.0..=300.0` s; set by node; applies live.

### `sleep.inhibit_max_ttl_s`

Longest sleep-inhibit lease a VM may hold through fleet.internal before it must renew.

- When to change: Raise for long unattended guest tasks that must stay awake; lower to cap stale leases.
- Type `u64`, default `3600`, range `1..=86400` s; set by node; applies live.

### `sleep.vsock_control_port`

Guest virtio-vsock port where the guest sleep-safety probe agent listens.

- When to change: Leave unless the guest image binds the control daemon to another port.
- Type `u64`, default `5252`, range `1024..=65535` port; set by node; applies next start.

### `sleep.self_sleep_max_threads`

Concurrent asynchronous self-sleep requests admitted at once on fleet.internal.

- When to change: Raise on hosts where many VMs request self-sleep simultaneously.
- Type `u64`, default `16`, range `1..=256` requests; set by node; applies live.

## `volumes`

### `volumes.nfs_lease_s`

NFSv4 lease of a fleet's file server: how long a VM that stopped renewing keeps its locks and open files.

- When to change: Lower so that locks of a VM that vanished free sooner; keep volumes.nfs_grace_s at least this.
- Type `u64`, default `60`, range `10..=3600` s; set by node; applies next start.

### `volumes.nfs_grace_s`

NFSv4 grace period of a fleet's file server after it restarts, while VMs reclaim their locks and new locks wait.

- When to change: Leave at or above volumes.nfs_lease_s; lower only if restarts of file servers hold VMs up too long.
- Type `u64`, default `90`, range `10..=3600` s; set by node; applies next start.

### `volumes.nfs_listen_timeout_s`

How long a fleet's start waits for its file server to answer before it fails.

- When to change: Raise if file servers start slowly on a loaded host.
- Type `f64`, default `30.0`, range `1.0..=600.0` s; set by node; applies live.

### `volumes.nfs_stop_timeout_s`

How long a fleet's file server has to exit after it is asked to stop, before it is killed.

- When to change: Raise if file servers are killed while they still flush.
- Type `f64`, default `10.0`, range `0.1..=600.0` s; set by node; applies restart.

### `volumes.nfs_kill_timeout_s`

How long a stop waits for a killed file server to exit before it fails.

- When to change: Leave; a server that outlives a kill is a host fault.
- Type `f64`, default `5.0`, range `0.1..=600.0` s; set by node; applies restart.

### `volumes.tool_timeout_s`

Deadline of each system tool run on volume images (losetup, mount, mkfs, xfs_quota, a reflink copy).

- When to change: Raise if these fail by timeout on slow storage.
- Type `f64`, default `120.0`, range `1.0..=86400.0` s; set by node; applies live.

### `volumes.remove_timeout_s`

Deadline of removing a volume's or image's directory tree.

- When to change: Raise if removals of very large trees time out.
- Type `f64`, default `3600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `volumes.busy_unmount_wait_s`

How long an unmount the node needs (moving or removing a volume image) waits for a busy mount.

- When to change: Raise if such operations fail on mounts that are briefly busy.
- Type `f64`, default `30.0`, range `0.0..=3600.0` s; set by node; applies restart.

### `volumes.release_unmount_wait_s`

How long releasing an image mount waits for it while busy (a reader's open file); one still busy fails and is tried again later.

- When to change: Leave short: a release is retried.
- Type `f64`, default `2.0`, range `0.0..=3600.0` s; set by node; applies restart.

### `volumes.unmount_timeout_s`

How long a caller waits for one unmount's child process; past it the caller stops waiting and the child keeps running under its marker.

- When to change: Raise if unmounts of busy filesystems time out while they still progress. A fleet file server's sealed start, which does not read the store, always uses the default.
- Type `u64`, default `120`, range `1..=86400` s; set by node; applies live.

### `volumes.unmount_stuck_s`

How long an unmount (or a task asleep in an unmount path) may run before it counts as stuck and new unmounts are refused.

- When to change: Raise if slow but healthy unmounts are reported stuck. A fleet file server's sealed start, which does not read the store, always uses the default.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies restart.

### `volumes.unmount_confirm_s`

How long after a task is first seen in an unmount path it is looked at again before it counts.

- When to change: Leave; keep well below volumes.unmount_stuck_s.
- Type `f64`, default `1.0`, range `0.0..=60.0` s; set by node; applies restart.

### `volumes.unmount_clean_s`

How long a look at every task that found none stuck is trusted before the next unmount looks again.

- When to change: Lower for stricter checks; raise when releases of many images spend time looking.
- Type `f64`, default `5.0`, range `0.0..=600.0` s; set by node; applies restart.

## `controller`

### `controller.pass_interval_s`

Pause between the controller's full passes: accounting, observation, storage upkeep, and every fleet's lifecycle as a safety net. A command, or a host job that ends, is acted on at once, not at the next pass.

- When to change: Raise to cut background work on a node with many fleets; lower so that lifetime limits and host-side changes are noticed sooner.
- Type `f64`, default `1.0`, range `0.01..=3600.0` s; set by node; applies live.

### `controller.result_wait_s`

How long the controller's one wait on the host's ended jobs lasts before it asks again; a job that ends is collected at once either way.

- When to change: Leave.
- Type `f64`, default `20.0`, range `1.0..=25.0` s; set by node; applies live.

### `controller.start_timeout_s`

How long a start may stay starting before the controller stops the fleet (reason start_failed; resume starts it again). A start waiting in the queue for room is not starting.

- When to change: Raise for fleets whose images or VMs take longer than this to come up.
- Type `f64`, default `1800.0`, range `60.0..=86400.0` s; set by node; applies live.
- Imported from platform.json `executionStartupTimeoutS`.

### `controller.operation_attempts`

How many times a start, a stop or another fleet operation is tried before it fails for good. An error that needs the customer (a refusal, a fleet too large for its model endpoint, a model server that does not answer) fails at once; the others are retried with a growing pause, at most 60 s apart.

- When to change: Lower to fail sooner on a node whose faults do not clear by themselves; raise on a node with long infrastructure blips.
- Type `u64`, default `6`, range `1..=20` attempts; set by node; applies live.

### `controller.projection_budget_s`

Time one controller pass may spend writing fleets' journals and state to their workspaces; fleets left over are done in the next pass.

- When to change: Raise to catch up faster after a restart with many fleets; lower to keep passes short.
- Type `f64`, default `1.0`, range `0.01..=60.0` s; set by node; applies live.

### `controller.projection_full_compare_s`

How often the controller compares every fleet with what it last wrote to its workspace, not only fleets that may have changed.

- When to change: Lower if a fleet's workspace state is seen lagging; raise to cut idle work on nodes with thousands of stopped fleets.
- Type `f64`, default `600.0`, range `1.0..=86400.0` s; set by node; applies live.

### `controller.provider_refusal_clear_s`

How long a platform model profile whose provider refused requests may go unused by any running fleet before its refusal is forgotten and its incident cleared.

- When to change: Raise to keep a refused profile marked longer after fleets stop using it; lower to clear it sooner.
- Type `f64`, default `300.0`, range `0.0..=86400.0` s; set by node; applies live.

### `controller.provider_incident_reopen_s`

The least time between two openings of one platform model profile's provider incident, so repeated refusals do not alert again and again.

- When to change: Raise if operators are alerted too often for the same provider fault; lower to hear of a recurrence sooner.
- Type `f64`, default `600.0`, range `0.0..=86400.0` s; set by node; applies live.

### `controller.unclaimed_secret_keep_s`

How long a secret value put for a fleet the node does not know yet (its create follows) is kept before it is removed.

- When to change: Raise if creates arrive long after their secrets on a slow control-plane link.
- Type `f64`, default `3600.0`, range `60.0..=604800.0` s; set by node; applies live.

### `controller.effect_admit_wait_s`

How long a queued effect on a fleet waits to start before it is withdrawn and refused; one already running is waited for under its own bounds.

- When to change: Raise if commands are refused while the fleet is busy with long work; lower to answer sooner.
- Type `u64`, default `600`, range `1..=86400` s; set by node; applies live.

### `controller.lifecycle_move_wait_s`

How long moving a fleet's lifecycle authority (join, unlink) waits for commands already admitted to be recorded.

- When to change: Raise if moves fail while many commands are in flight.
- Type `f64`, default `120.0`, range `1.0..=3600.0` s; set by node; applies live.

### `controller.exposure_incident_s`

The least time between two incidents for one fleet's refused exposed route (a console that keeps polling would raise one per request).

- When to change: Raise to be alerted less often; lower to hear of a repeat sooner.
- Type `f64`, default `3600.0`, range `0.0..=604800.0` s; set by node; applies live.

### `controller.secrets_check_s`

How often the controller drops the secret values of fleets whose run data was released (the control plane sends them again at a resume).

- When to change: Raise to look less often on nodes with many fleets.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

### `controller.recent_stops_s`

How often the fleets whose stop has not settled are shown to their storage record, which archives a stop whose notification was lost.

- When to change: Lower so a lost stop notification is caught sooner; raise to cut work.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

### `controller.queue_max_bypass`

Times a waiting fleet may be passed by younger fleets that fit before it is protected: no younger fleet starts before it.

- When to change: Lower so large fleets wait less behind small ones; raise to fill the node more eagerly.
- Type `u64`, default `8`, range `1..=10000` starts; set by node; applies live.

### `controller.queue_max_wait_s`

How long a fleet may wait for room before it is protected: no younger fleet starts before it.

- When to change: Lower so large fleets wait less behind small ones; raise to fill the node more eagerly.
- Type `f64`, default `60.0`, range `1.0..=86400.0` s; set by node; applies live.

### `controller.stop_settle_s`

How long after its stop a stopped fleet is still looked at by every pass; its stop's last records (usage, the host's stop receipt) land by then.

- When to change: Raise if a stopped fleet's last usage or stop receipt is recorded late; lower to make passes over many stopped fleets cheaper.
- Type `f64`, default `600.0`, range `0.0..=86400.0` s; set by node; applies live.

## `harness`

### `harness.capped_wait_s`

The longest a session agent may wait on a timer, a VM process or a file (wait with seconds, wait_process, wait_file); a peer message still wakes it.

- When to change: Raise for workloads whose agents babysit long jobs; lower to make idle agents look again sooner.
- Type `u64`, default `1800`, range `0..=86400` s; set by node; applies next start.

### `harness.event_wait_s`

The longest a session agent may wait for a message, webhook or human alone (wait without seconds); null waits until one arrives.

- When to change: Set to wake idle agents periodically even when nothing arrives.
- Type `Option<u64>`, default `null`, range `0..=31536000` s; set by node; applies next start.

### `harness.model_answer_s`

How long a configured model server has to answer a start's read of its cache size (/get_server_info), which then fails at once naming the server.

- When to change: Leave; a server that needs longer to answer a status request is not serving.
- Type `f64`, default `5.0`, range `0.5..=5.0` s; set by node; applies live.

### `harness.max_default_workers`

The most concurrent agent workers a fleet's harness gets when the fleet states none (fewer on a host with fewer CPUs, fewer for a fleet with fewer agents).

- When to change: Raise for large fleets on hosts with many CPUs; lower to cut harness CPU use.
- Type `u64`, default `256`, range `1..=4096` workers; set by node; applies next start.

### `harness.checkpoint_wait_s`

How long a checkpoint of a fleet's run waits for the agent runtime to exit once asked to stop, before its process is killed.

- When to change: Keep above harness.close_grace_s, the time the runtime gives running calls.
- Type `f64`, default `180.0`, range `1.0..=86400.0` s; set by node; applies live.

### `harness.close_grace_s`

How long a run asked to stop gives its running calls to finish before it cancels them and exits.

- When to change: Raise for workloads whose calls run long and should finish; keep below harness.checkpoint_wait_s.
- Type `f64`, default `150.0`, range `0.0..=86400.0` s; set by node; applies live.

### `harness.serving_probe_s`

How long a start's one-token completion may take on each rank of a model server before the server's own counters decide between busy and not serving.

- When to change: Raise for model servers whose first token is slow even when idle.
- Type `f64`, default `20.0`, range `1.0..=600.0` s; set by node; applies live.

### `harness.model_server_info_ttl_s`

How long a model server's cache size, read at a start, is reused by later starts before it is read again.

- When to change: Lower if model servers are reconfigured often; raise to cut status requests.
- Type `f64`, default `60.0`, range `0.0..=86400.0` s; set by node; applies live.

### `harness.model_cache_reservation_s`

The longest a starting fleet's share of a model server's cache is held for it while its start runs (the hold ends earlier if the starting process exits).

- When to change: Raise if starts take longer than this and other fleets are admitted into their share.
- Type `f64`, default `1800.0`, range `60.0..=86400.0` s; set by node; applies live.

### `harness.agent_stuck_s`

How long an agent in a model call or a tool may show no progress, while its harness reports, before it counts as stuck. Calls and tools run for minutes, not half an hour.

- When to change: Raise for workloads whose single tool calls legitimately run longer.
- Type `f64`, default `1800.0`, range `60.0..=86400.0` s; set by node; applies live.

### `harness.overview_stale_s`

How old a harness's status snapshot may be for the fleet's agent overview to still flag agents from it; older, nothing is flagged.

- When to change: Raise if harnesses on slow disks write their snapshot less often and the overview stops flagging.
- Type `f64`, default `15.0`, range `1.0..=3600.0` s; set by node; applies live.

### `harness.agent_idle_s`

How long a VM agent may complete no model or tool activity before the agent overview flags it for attention.

- When to change: Raise for workloads whose agents legitimately work for minutes between completed calls.
- Type `f64`, default `120.0`, range `10.0..=86400.0` s; set by node; applies live.

### `harness.model_endpoint_probe_s`

Deadline of the request that asks a registered model endpoint (URL/models) for its context window.

- When to change: Raise for slow or distant model endpoints whose window is reported as unknown.
- Type `f64`, default `5.0`, range `0.1..=120.0` s; set by node; applies live.

## `api`

### `api.retry_after_s`

How long the node API tells a client to wait before it retries a request refused because the node is busy (Retry-After and the error's retry_after_s).

- When to change: Raise if busy nodes see retries arrive faster than they drain.
- Type `u64`, default `5`, range `1..=3600` s; set by node; applies live.

### `api.model_health_cache_s`

How long the health of the models this node provides (each probed at its endpoint) is reused before they are probed again.

- When to change: Raise if frequent health requests load the model servers with probes.
- Type `f64`, default `10.0`, range `0.0..=3600.0` s; set by node; applies live.

### `api.metrics_cache_s`

How long a fleet's metrics answer (per window) is reused before it is computed again.

- When to change: Raise if dashboards polling many fleets' metrics load the node.
- Type `f64`, default `15.0`, range `0.0..=3600.0` s; set by node; applies live.

### `api.metrics_stale_s`

How old a cached metrics answer may be and still be served while another request computes it; cached answers older than this (and than ten times api.metrics_cache_s) are dropped.

- When to change: Leave.
- Type `f64`, default `300.0`, range `1.0..=86400.0` s; set by node; applies live.

### `api.message_intake_wait_s`

How long a message sent to a fleet waits for the message intake to commit it before the request fails (it may be retried with the same request_id).

- When to change: Raise if message sends fail while the node's database is slow.
- Type `f64`, default `60.0`, range `1.0..=3600.0` s; set by node; applies live.

### `api.capability_url_s`

How long a URL the local public API hands out without a bearer (an upload part, a blob, an export) stays good.

- When to change: Lower to shorten the life of a leaked URL; raise if long transfers outlive their URLs.
- Type `u64`, default `86400`, range `60..=31536000` s; set by node; applies live.

### `api.dashboard_session_s`

How long a sign-in to the node's dashboard lasts.

- When to change: Lower on shared machines.
- Type `u64`, default `43200`, range `60..=31536000` s; set by node; applies live.

### `api.delete_verify_wait_s`

How long a fleet delete through the local public API waits on the node's verification still in progress before it answers 409.

- When to change: Raise if deletes of large fleets answer 409 while their verification still runs.
- Type `f64`, default `120.0`, range `0.0..=86400.0` s; set by node; applies live.

### `api.max_ingress_tunnels`

Concurrent ingress TCP tunnels open on one node link at once; more are refused with 503.

- When to change: Raise on nodes serving many concurrent HTTP, SSE or WebSocket ingress clients.
- Type `u64`, default `256`, range `1..=4096` tunnels; set by node; applies live.

### `api.tunnel_chunk_bytes`

Read buffer size of one ingress tunnel frame carried over the node link.

- When to change: Leave; raise only when tuning high-throughput bulk ingress streams.
- Type `u64`, default `32768`, range `1024..=1048576` bytes; set by node; applies live.

### `api.tunnel_channel_depth`

Queued inbound frames per ingress tunnel before a stalled tunnel is dropped without blocking the link.

- When to change: Raise for bursty WebSocket clients; lower to bound per-tunnel memory.
- Type `u64`, default `64`, range `4..=1024` frames; set by node; applies live.

### `api.fleet_api_max_connections`

Concurrent HTTP and SSE connections accepted by the node's fleet.internal listener.

- When to change: Raise on hosts with large fleets that keep many SSE event streams open.
- Type `u64`, default `256`, range `16..=4096` connections; set by node; applies restart.

### `api.fleet_api_sse_poll_max_s`

Longest server-side long-poll wait per outbox turn on a fleet.internal SSE stream.

- When to change: Lower for more frequent keep-alive pings; raise to reduce internal polls.
- Type `u64`, default `20`, range `1..=300` s; set by node; applies live.

### `api.fleet_api_index_ttl_s`

How long the fleet.internal IP-to-VM caller index is reused before refreshing from the node store (misses still refresh immediately).

- When to change: Raise on nodes with very many fleets; lower if VM IPs rotate frequently.
- Type `f64`, default `5.0`, range `0.5..=300.0` s; set by node; applies live.

## `limits`

### `limits.max_agents_per_fleet`

Agents one fleet may have (at create, resize and clone).

- When to change: Lower to keep one fleet from taking the whole node; the most is the grammar's bound.
- Type `u64`, default `4096`, range `1..=10000` agents; set by node; applies live.
- Imported from platform.json `limits.max_agents_per_fleet`.

### `limits.max_vm_memory_mib`

Memory of one VM: its guarantee and its burst ceiling.

- When to change: Raise for workloads that need big VMs; lower so that one VM cannot take most of the pool.
- Type `u64`, default `32768`, range `1..=1048576` MiB; set by node; applies live.
- Imported from platform.json `limits.max_vm_memory_mib`.

### `limits.min_vm_memory_mib`

The least memory one VM may guarantee (memoryMiB).

- When to change: Fixed: below it the base image does not boot reliably.
- Type `u64`, default `512`, range `512..=512` MiB; set by fixed; applies live.

### `limits.min_vm_memory_mib_per_ceiling_gib`

Guarantee a VM that bursts needs per GiB of its ceiling (memoryLimitMiB), above min_vm_memory_mib: the guest kernel's overhead for its ceiling comes out of its guarantee.

- When to change: Fixed: measured guest kernel overhead.
- Type `u64`, default `32`, range `32..=32` MiB per GiB; set by fixed; applies live.

### `limits.max_vm_memory_burst_ratio`

The most a VM's ceiling (memoryLimitMiB) may be as a multiple of its guarantee (memoryMiB).

- When to change: Fixed.
- Type `u64`, default `8`, range `8..=8` times; set by fixed; applies live.

### `limits.max_vm_cpu`

Guest vCPUs of one VM.

- When to change: Raise for CPU-heavy VMs, up to the VMM's maximum of 32.
- Type `u64`, default `16`, range `1..=32` vCPU; set by node; applies live.
- Imported from platform.json `limits.max_vm_cpu`.

### `limits.max_lifetime_s`

A finite fleet's lifetime, extensions included (30 days).

- When to change: Lower to bound how long a forgotten fleet can hold the node.
- Type `u64`, default `2592000`, range `1..=2592000` s; set by node; applies live.
- Imported from platform.json `limits.max_lifetime_s`.

### `limits.max_published_ports`

Guest ports one fleet may publish on the node's addresses.

- When to change: Raise for fleets that serve many ports; 0 refuses publishing. A node with no publish addresses publishes 0.
- Type `u64`, default `16`, range `0..=64` ports; set by node; applies live.
- Imported from platform.json `publish.maxPortsPerFleet`.

### `limits.max_endpoint_admission`

Concurrent calls a fleet may ask for to one model endpoint it names itself.

- When to change: Raise when fleets bring endpoints that serve many concurrent calls.
- Type `u64`, default `256`, range `1..=4096` calls; set by node; applies live.
- Imported from platform.json `modelEndpoints.maxAdmission`.

### `limits.default_fleet_disk_mib`

Disk quota of a fleet that states none: this much, plus default_vm_disk_mib per VM.

- When to change: Raise when fleets without storage.quota fill their disks; lower on a small data disk.
- Type `u64`, default `16384`, range `0..=1073741824` MiB; set by node; applies next start.
- Imported from platform.json `diskQuota.fleetMiB`.

### `limits.default_vm_disk_mib`

The per-VM part of a fleet's default disk quota.

- When to change: Raise when VMs of fleets without storage.quota write a lot.
- Type `u64`, default `1024`, range `0..=1073741824` MiB; set by node; applies next start.
- Imported from platform.json `diskQuota.vmMiB`.

### `limits.default_fleet_inodes`

File quota of a fleet that states none: this many, plus default_vm_inodes per VM.

- When to change: Raise for workloads with many small files.
- Type `u64`, default `1000000`, range `0..=4294967295` inodes; set by node; applies next start.
- Imported from platform.json `diskQuota.fleetInodes`.

### `limits.default_vm_inodes`

The per-VM part of a fleet's default file quota.

- When to change: Raise for VMs that create many files.
- Type `u64`, default `10000`, range `0..=4294967295` inodes; set by node; applies next start.
- Imported from platform.json `diskQuota.vmInodes`.

### `limits.max_fleet_disk_mib`

The largest disk quota a fleet may ask for (storage.quota.diskMiB), and the cap of the default.

- When to change: Lower so that one fleet cannot claim the whole data disk.
- Type `u64`, default `4194304`, range `0..=1073741824` MiB; set by node; applies live.
- Imported from platform.json `diskQuota.maxMiB`.

### `limits.max_fleet_inodes`

The largest file quota a fleet may ask for (storage.quota.inodes), and the cap of the default.

- When to change: Lower so that one fleet cannot exhaust the filesystem's inodes.
- Type `u64`, default `67108864`, range `0..=4294967295` inodes; set by node; applies live.
- Imported from platform.json `diskQuota.maxInodes`.

### `limits.dataset_storage_bytes`

Unique bytes the organization stores: its dataset versions, uploads no version names and exports (1 TB).

- When to change: Set per organization on its control plane.
- Type `u64`, default `1000000000000`, range `0..=1152921504606846976` bytes; set by org; applies live.

### `limits.fleet_cpu`

Reserved CPU cores of one fleet of the organization (the sum of its VMs').

- When to change: Set per organization on its control plane; unset, the nodes' budgets are the only bound.
- Type `Option<u64>`, default `null`, range `0..=1048576` cores; set by org; applies live.

### `limits.fleet_memory_mib`

Reserved memory of one fleet of the organization (the sum of its VMs').

- When to change: Set per organization on its control plane.
- Type `Option<u64>`, default `null`, range `0..=1099511627776` MiB; set by org; applies live.

### `limits.fleet_vms`

VMs of one fleet of the organization.

- When to change: Set per organization on its control plane.
- Type `Option<u64>`, default `null`, range `0..=1048576` VMs; set by org; applies live.

### `limits.total_fleets`

Fleets of the organization that are not stopped, at once.

- When to change: Set per organization on its control plane to bound concurrent active fleets.
- Type `u64`, default `100`, range `0..=1048576` fleets; set by org; applies live.

### `limits.total_agents`

Agents across the organization's fleets that are not stopped.

- When to change: Set per organization on its control plane.
- Type `Option<u64>`, default `null`, range `0..=1073741824` agents; set by org; applies live.

### `limits.total_cpu`

Reserved CPU cores across the organization's fleets that are not stopped.

- When to change: Set per organization on its control plane.
- Type `Option<u64>`, default `null`, range `0..=1073741824` cores; set by org; applies live.

### `limits.total_memory_mib`

Reserved memory across the organization's fleets that are not stopped.

- When to change: Set per organization on its control plane.
- Type `Option<u64>`, default `null`, range `0..=1125899906842624` MiB; set by org; applies live.

### `limits.total_vms`

VMs across the organization's fleets that are not stopped.

- When to change: Set per organization on its control plane.
- Type `Option<u64>`, default `null`, range `0..=1073741824` VMs; set by org; applies live.

### `limits.max_volumes_per_fleet`

Volumes one fleet may mount, its shared volume included (the grammar and the node's NFS server).

- When to change: Fixed by the NFS export layout.
- Type `u64`, default `17`, range `17..=17` volumes; set by fixed; applies live.

### `limits.max_command_bytes`

UTF-8 bytes of a fleet's command, which begins every agent's task.

- When to change: Fixed by the grammar.
- Type `u64`, default `32768`, range `32768..=32768` bytes; set by fixed; applies live.

### `limits.max_prompt_bytes`

UTF-8 bytes of one agent's prompt (its group's prompt, then its own).

- When to change: Fixed by the grammar.
- Type `u64`, default `32768`, range `32768..=32768` bytes; set by fixed; applies live.

### `limits.max_app_config_bytes`

Bytes as JSON of one app's config, or of an inline app's props: every agent of the app gets a copy (the session app's config is checked field by field).

- When to change: Fixed by the grammar.
- Type `u64`, default `16384`, range `16384..=16384` bytes; set by fixed; applies live.

### `limits.max_spec_bytes`

Bytes as JSON of a whole fleet with its groups written out as agents and VMs (what a node stores), and of a fleet file with its YAML aliases written out.

- When to change: Fixed by the grammar.
- Type `u64`, default `33554432`, range `33554432..=33554432` bytes; set by fixed; applies live.

### `limits.max_spec_depth`

Nesting of objects and lists in a fleet document (the agent runtime refuses props nested past 128).

- When to change: Fixed by the grammar.
- Type `u64`, default `64`, range `64..=64` levels; set by fixed; applies live.

### `limits.max_runtime_config_bytes`

Bytes of the agent runtime configuration a node writes for one start of a fleet (each copy).

- When to change: Fixed by the runtime's deployment format.
- Type `u64`, default `268435456`, range `268435456..=268435456` bytes; set by fixed; applies live.

### `limits.max_message_chars`

Characters of one message sent to a fleet's agents (the control plane and the node).

- When to change: Fixed by the API.
- Type `u64`, default `16384`, range `16384..=16384` characters; set by fixed; applies live.

### `limits.max_inline_asset_bytes`

Bytes of one asset sent inline with a launch; larger ones are uploaded first.

- When to change: Fixed by the API.
- Type `u64`, default `8388608`, range `8388608..=8388608` bytes; set by fixed; applies live.

### `limits.max_build_setup_s`

Seconds an image build's setup script may run.

- When to change: Fixed by the build service.
- Type `u64`, default `14400`, range `14400..=14400` s; set by fixed; applies live.

### `limits.max_concurrent_builds`

Image builds of one tenant in flight at once.

- When to change: Fixed by the build concurrency cap.
- Type `u64`, default `4`, range `4..=4` builds; set by fixed; applies live.
