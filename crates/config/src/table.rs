//! Every key, one row each (see `macros.rs` for the row's fields). Ranges are inclusive
//! and in the key's unit. A key's legacy platform.json path is imported once
//! (`store::Store::import`); nothing reads platform.json for it afterwards.

table! {
resources: Resources {
    host_reserve_mib: u64 = 16384, [0 ..= 1048576], "MiB", Node, NextStart, ["hostReserveMiB"],
        "RAM kept outside the VM pool for Multiplet's services, daemons and bulk I/O; half of it caps the services and, unless reclaim.floor_mib is set, half of it (at least 2048) is the free-RAM floor the reclaimer defends.",
        "Raise when host services run short of memory or the host swaps; lower on a small machine to fit more VMs.";
    vm_overhead_mib: u64 = 64, [0 ..= 4096], "MiB", Node, NextStart, ["vmOverheadMiB"],
        "Memory charged per VM on top of its guarantee for the VMM process (Firecracker) and its kernel structures.",
        "Raise if VM cgroups hit their limit while the guest is under its guarantee; lower only with measurements.";
    harness_base_mib: u64 = 1024, [0 ..= 65536], "MiB", Node, NextStart, ["harnessBaseMiB"],
        "Memory reserved for every fleet's agent harness before any per-agent share; agent history lives on this heap.",
        "Raise when small fleets' harnesses near their cgroup cap late in long runs.";
    harness_floor_mib: u64 = 512, [0 ..= 65536], "MiB", Node, NextStart, ["harnessFloorMiB"],
        "The least per-agent share of a harness reservation, whatever the agent count.",
        "Raise if harnesses of fleets with few agents run out of memory.";
    agent_overhead_mib: u64 = 16, [0 ..= 4096], "MiB", Node, NextStart, ["agentOverheadMiB"],
        "Harness memory reserved per agent, above the floor.",
        "Raise when large fleets' harnesses approach their cap; lower to admit more agents per node.";
    tool_transport_mib: u64 = 32, [0 ..= 4096], "MiB", Node, NextStart, ["toolTransportMiB"],
        "Harness memory reserved per concurrent VM command (its vm_exec and ssh); 0 reserves none.",
        "Raise if harness memory peaks track concurrent tool calls; lower when commands are small.";
    burst_headroom_mib: Option<u64> = None, [0 ..= 1048576], "MiB", Node, Live, ["memoryAdmission.headroomMiB"],
        "Pool memory kept free of burst grants for guarantees and the reclaimer's reaction time; null means resources.burst_headroom_fraction of the pool.",
        "Set when bursting VMs are reclaimed too often; leave null to scale with the pool.";
    burst_headroom_fraction: f64 = 0.02, [0.0 ..= 1.0], "fraction", Node, Live, ["memoryAdmission.headroomFraction"],
        "Share of the pool kept free of burst when resources.burst_headroom_mib is null.",
        "Raise if burst grants starve new guarantees.";
    default_burst_fraction: f64 = 0.25, [0.0 ..= 1.0], "fraction", Node, Live, ["memoryAdmission.defaultBurstFraction"],
        "Expected burst of a new VM, as a share of its ceiling above its guarantee, until the node has measured its own VMs.",
        "Raise if newly admitted bursting fleets get reclaimed; lower to admit more bursting VMs.";
    min_burst_samples: u64 = 16, [1 ..= 100000], "VMs", Node, Live, ["memoryAdmission.minBurstSamples"],
        "Bursting VMs measured before their mean burst replaces resources.default_burst_fraction.",
        "Raise on nodes whose workloads vary a lot between fleets.";
    limit_write_timeout_s: f64 = 0.15, [0.01 ..= 60.0], "s", Node, Live, [],
        "Deadline of one write of a VM or fleet memory limit (memory.max, memory.high); a write that could make the kernel reclaim runs in a child that is killed at this deadline.",
        "Raise only if limit writes are reported as timing out while the host has memory to spare.";
    reclaim_write_s: f64 = 5.0, [0.1 ..= 600.0], "s", Node, Live, [],
        "The longest one request to the kernel to reclaim a group's memory (memory.reclaim) runs when a limit is lowered below what the group holds.",
        "Raise if lowering limits leaves groups above them on a host with slow swap; lower to bound the time a limit change takes.";
    release_reclaim_s: f64 = 2.0, [0.0 ..= 600.0], "s", Node, Live, [],
        "The longest the page cache a stopped fleet's harness left in its slot is reclaimed for before the slot is given to the next fleet.",
        "Raise if new fleets start charged with the previous fleet's cache.";
    ledger_busy_timeout_s: u64 = 30, [1 ..= 600], "s", Node, Live, [],
        "How long a write to the host's resource ledger waits for another process's transaction before it fails (database is locked).",
        "Raise if VM starts or reclaim passes fail with database is locked while the host is under memory pressure.";
}
admission: Admission {
    period_s: f64 = 10.0, [0.1 ..= 3600.0], "s", Node, Live, [],
        "How often the per-endpoint admission daemon recomputes each fleet's agent and in-flight model-call caps.",
        "Lower for faster reaction to model load; raise to reduce work on very large nodes.";
    grant_poll_s: f64 = 1.0, [0.1 ..= 600.0], "s", Node, Live, [],
        "How often the admission daemon checks the control plane for a new grant of the endpoint's model budget.",
        "Raise to reduce control-plane traffic; lower for faster grant changes.";
    cache_observe_s: f64 = 60.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How often each agent's last prompt is re-read to estimate its model-cache footprint.",
        "Lower for tighter KV-cache admission; raise to save I/O.";
}
reclaim: Reclaim {
    enabled: bool = true, [], "", Node, Live, ["memoryReclaim.enabled"],
        "Whether the reclaimer lends burst memory and takes it back when the host is short; off, nothing does, and VMs stay at their guarantees.",
        "Leave on wherever VMs burst (memoryLimitMiB above memoryMiB).";
    interval_s: u64 = 2, [1 ..= 300], "s", Node, Live, ["memoryReclaim.intervalS"],
        "How often a reclaimer pass runs: how long before a shortfall is acted on or a VM is lent more.",
        "Lower for faster reaction; raise to cut work on very large nodes.";
    floor_mib: Option<u64> = None, [0 ..= 1048576], "MiB", Node, Live, ["memoryReclaim.floorMiB"],
        "Free host RAM the reclaimer defends and admission keeps; below it, burst memory is taken back. Null means half of resources.host_reserve_mib, at least 2048.",
        "Set when the default floor is wrong for this machine's services.";
    hysteresis_mib: Option<u64> = None, [0 ..= 1048576], "MiB", Node, Live, ["memoryReclaim.hysteresisMiB"],
        "How far above the floor a reclaim restores free RAM, and how far above it free RAM must be before burst is lent again; null means a quarter of the floor, at least 1024.",
        "Raise if the reclaimer flaps between taking and lending.";
    deadline_s: u64 = 20, [1 ..= 30], "s", Node, Live, [],
        "How long a VM has to give burst memory back once asked; a VM that has not, while the host is still short, is killed and restarted at its guarantee.",
        "Raise for guests that free memory slowly; it may not exceed 30 s.";
    restart_limit: u64 = 1, [1 ..= 100], "kills", Node, Live, [],
        "Memory kills after which a VM stays at its guarantee: it is lent no more burst, so the same work cannot be killed again and again.",
        "Raise to let a VM that was killed burst again.";
    stats_interval_s: u64 = 1, [0 ..= 60], "s", Node, NextStart, ["memoryReclaim.statsIntervalS"],
        "Balloon statistics interval of each new VM: how often its balloon position and guest out-of-memory count are refreshed.",
        "Raise to cut guest wakeups; 0 turns balloon statistics off (reclaims are then judged by resident memory alone).";
    free_page_reporting: bool = true, [], "", Node, NextStart, ["memoryReclaim.freePageReporting"],
        "Whether new VMs report freed pages to the host, which takes them back at once.",
        "Leave on unless a guest kernel misbehaves with it.";
    balloon_patch_timeout_s: f64 = 10.0, [0.5 ..= 300.0], "s", Node, Live, [],
        "How long the reclaimer waits for a VM's VMM to accept a new balloon target; a call that times out is tried again at the next pass.",
        "Raise if balloon changes time out on a heavily loaded host (its VMM answers slowly exactly when memory is short).";
    balloon_stats_timeout_s: f64 = 2.0, [0.1 ..= 60.0], "s", Node, Live, [],
        "How long the reclaimer waits for one VM's balloon statistics; that pass then goes without the VM's balloon figures.",
        "Raise if statistics reads time out on a loaded host; keep it below reclaim.interval_s.";
    restart_ready_timeout_s: f64 = 180.0, [10.0 ..= 3600.0], "s", Node, Live, [],
        "How long a VM the reclaimer restarted at its guarantee has to become ready again.",
        "Raise for images that boot slowly.";
    restart_marker_s: f64 = 300.0, [10.0 ..= 3600.0], "s", Node, Live, [],
        "The longest a VM the reclaimer is restarting is marked as being restarted (and left alone); the mark is cleared when the restart ends, so this only bounds a mark a crashed reclaimer left behind.",
        "Keep above a VM's stop plus reclaim.restart_ready_timeout_s.";
    health_stale_min_s: f64 = 30.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "The node's health reports the memory reclaimer as not running when its last pass is older than three of its intervals (reclaim.interval_s), and at least this.",
        "Leave.";
}
quota: Quota {
    stop_headroom_mib: u64 = 1024, [0 ..= 1073741824], "MiB", Node, Live, ["diskQuota.stopHeadroomMiB"],
        "Free space a stopping fleet may still use above its quota to write its final records.",
        "Raise if stops fail with ENOSPC on full fleets.";
    stop_headroom_inodes: u64 = 10000, [0 ..= 4294967295], "inodes", Node, Live, ["diskQuota.stopHeadroomInodes"],
        "Inodes a stopping fleet may still use above its quota.",
        "Raise if stops fail for want of inodes.";
    journal_mib: u64 = 1024, [0 ..= 1073741824], "MiB", Node, NextStart, ["diskQuota.journalMiB"],
        "Disk admission keeps for a running fleet's journals and resume records, plus quota.journal_agent_mib per agent.",
        "Raise if fleets' journals outgrow it; measured use is far below.";
    journal_agent_mib: u64 = 64, [0 ..= 1048576], "MiB", Node, NextStart, ["diskQuota.journalAgentMiB"],
        "Journal disk kept per agent (nine times the most measured).",
        "Raise for agents with very long histories.";
    growth_incident_gb: u64 = 1000, [1 ..= 1000000], "GB", Node, Live, ["diskQuota.growthIncidentGB"],
        "Each step of a fleet's disk overhead that raises an incident.",
        "Lower to hear about growing fleets sooner.";
    build_mib: Option<u64> = None, [0 ..= 1073741824], "MiB", Node, NextStart, ["diskQuota.buildMiB"],
        "Disk bound of an image build beyond its disks; null means limits.default_fleet_disk_mib.",
        "Set when image builds need more scratch space than a default fleet.";
    build_inodes: Option<u64> = None, [0 ..= 4294967295], "inodes", Node, NextStart, ["diskQuota.buildInodes"],
        "Inode bound of an image build; null means limits.default_fleet_inodes.",
        "Set for builds that unpack many files.";
    reserve_mib: Option<u64> = None, [0 ..= 1073741824], "MiB", Node, Live, ["diskQuota.reserveMiB"],
        "Data-filesystem space no fleet quota may promise; null means 5% of the filesystem.",
        "Set on very large or very small data disks where 5% is wrong.";
    tool_timeout_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline of each xfs_quota run that sets or reads a fleet's project quota.",
        "Raise if quota changes time out on a slow or very full data filesystem.";
    usage_refresh_s: u64 = 30, [1 ..= 86400], "s", Node, Live, [],
        "How old the node's published disk usage of fleets (status and usage reporting) may get before an observation publishes it again.",
        "Lower for fresher disk usage figures; raise to read quotas less often on nodes with many fleets.";
}
storage: Storage {
    release_enabled: bool = true, [], "", Node, Live, ["storage.cold.enabled"],
        "Whether stopped fleets' disks are packed and released from the machine, and fleets stopped when the data disk fills.",
        "Leave on; off, stopped fleets keep their disks until deleted.";
    hot_disk_retention_s: u64 = 28800, [0 ..= 31536000], "s", Node, Live, ["storage.cold.releaseHours" * 3600],
        "How long a stopped fleet's disks stay on the machine before they are removed locally (the fleet can be resumed until then; afterwards its saved run is a dataset a new fleet mounts).",
        "Lower on a small data disk; raise when fleets are often resumed hours after they stop.";
    read_mounts_linger_s: u64 = 10, [0 ..= 3600], "s", Node, Live, [],
        "How long a stopped fleet's volumes stay mounted after the last read of its files, so the next read finds them mounted (0: unmounted at once, and mounted again for each read).",
        "Raise when stopped fleets' files are browsed or pulled over a long time; lower to give a stopped fleet's mounts back sooner.";
    job_workers: u64 = 4, [1 ..= 32], "jobs", Node, Restart, [],
        "How many fleets' runs are saved at once: one fleet's long pack does not hold up another's.",
        "Raise on a machine with many fleets stopping together and disk throughput to spare; lower if saves slow running fleets.";
    idle_check_s: u64 = 30, [1 ..= 3600], "s", Node, Live, [],
        "How long a storage runner with nothing due sleeps before it looks again (it wakes at once for a new job, and at a waiting job's due time).",
        "Lower for disk pressure to release stopped fleets sooner; raise on a node with very many stopped fleets.";
    keep_local_archive: bool = false, [], "", Node, Live, ["storage.cold.keepLocalArchive"],
        "Whether the local packed archive of a released fleet is kept beside its copy in object storage.",
        "Turn on when object storage is slow or absent and the data disk has room.";
    admission_watermark_pct: f64 = 85.0, [1.0 ..= 100.0], "% used", Node, Live, ["storage.cold.watermarks.admission"],
        "Data filesystem use at which no fleet starts.",
        "Lower to keep more room for running fleets to grow.";
    reclaim_watermark_pct: f64 = 92.0, [1.0 ..= 100.0], "% used", Node, Live, ["storage.cold.watermarks.reclaim"],
        "Data filesystem use at which stopped fleets are released early, oldest stop first, until use is below it.",
        "Lower to release sooner under disk pressure.";
    stop_watermark_pct: f64 = 97.0, [1.0 ..= 100.0], "% used", Node, Live, ["storage.cold.watermarks.stop"],
        "Data filesystem use at which the running fleet whose disk grew most is stopped (disk_full).",
        "Lower for more safety margin; a dry run names the fleet that would stop.";
    check_interval_s: f64 = 30.0, [0.0 ..= 3600.0], "s", Node, Live, ["storage.cold.checkSeconds"],
        "How often the release policy and the watermarks are checked.",
        "Lower on disks that fill fast.";
    pack_stall_s: f64 = 600.0, [10.0 ..= 86400.0], "s", Node, Live, [],
        "How long a stopped fleet's run pack may show no progress before it is stopped and tried again later (a large disk image is packed in pieces, each one progress).",
        "Raise if packs on slow storage are stopped while they still work.";
    pack_progress_log_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How often a running pack logs its progress in the host service's journal.",
        "Raise to log less.";
    pack_poll_s: f64 = 0.5, [0.01 ..= 60.0], "s", Node, Live, [],
        "How often a pack's supervisor checks its packer.",
        "Leave; keep well below storage.pack_stall_s.";
    snapshot_wait_s: f64 = 60.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long a fleet's start waits for the snapshot of its last stopped run being taken; past it the start waits as waiting_archive and is tried again.",
        "Raise if starts of fleets with very large run folders keep waiting on their snapshot.";
    snapshot_copy_workers: u64 = 64, [1 ..= 1024], "processes", Node, Live, [],
        "Copy processes that clone a stopped run folder into its snapshot at once.",
        "Lower if snapshots slow running fleets' disk access; raise on fast storage with many small files.";
    snapshot_batch_paths: u64 = 256, [1 ..= 65536], "paths", Node, Live, [],
        "Paths each snapshot copy process is given.",
        "Leave; measured fastest on XFS.";
    host_job_keep_s: f64 = 604800.0, [3600.0 ..= 31536000.0], "s", Node, Live, [],
        "How long a finished host job's directory (its log and result) is kept after its last write (7 days).",
        "Lower on a small state disk; raise to keep job logs longer for diagnosis.";
    host_job_pass_s: f64 = 3600.0, [60.0 ..= 86400.0], "s", Node, Restart, [],
        "How often the host service looks for finished host job directories to remove.",
        "Leave.";
    pack_limit_s: u64 = 21600, [60 ..= 604800], "s", Node, Live, ["archive.limitSeconds"],
        "The longest packing a stopped fleet's run may take before the pack is stopped and fails (storage.pack_stall_s stops a wedged pack sooner).",
        "Raise only for runs so large that healthy packs take longer.";
    pack_memory_mib: u64 = 16384, [512 ..= 1048576], "MiB", Node, Live, ["archive.memoryMiB"],
        "Memory cap of one pack of a run; it also sets how many workers the pack uses (2048 MiB for the packer, then one worker per 768 MiB, 1 to 64).",
        "Lower on a small host; raise to pack large runs with more workers.";
    seal_retry_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long after a failed seal of a copied run archive (an I/O error, not a mismatch) it is tried again.",
        "Lower to recover sooner from short storage faults; raise to retry less often.";
    job_attempts: u64 = 6, [1 ..= 100], "attempts", Node, Live, [],
        "Attempts of a fleet's save or restore job after which any failure parks it until the fleet's next stop, start or delete.",
        "Raise on a node whose object storage has long outages.";
    job_backoff_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "The wait before a failed save or restore job's first retry; it quadruples with each attempt, up to storage.job_backoff_max_s.",
        "Lower to retry sooner after short faults.";
    job_backoff_max_s: f64 = 3600.0, [1.0 ..= 604800.0], "s", Node, Live, [],
        "The longest wait between two attempts of a save or restore job.",
        "Lower so jobs recover sooner after a long outage ends; keep at least storage.job_backoff_s.";
}
images: Images {
    store_bytes: Option<u64> = None, [1 ..= 1152921504606846976], "bytes", Node, Live, ["imageStoreBytes"],
        "Bytes of built images the node keeps; over it, the least recently used unheld images are evicted. null means 15% of the state filesystem.",
        "Raise when fleets rebuild images they used recently; lower on a small state disk.";
    idle_s: u64 = 2592000, [0 ..= 315360000], "s", Node, Live, ["imageStoreIdleDays" * 86400],
        "An unheld image nothing used for this long is evicted even under the budget (30 days); 0 evicts for the budget alone.",
        "Lower when platform changes leave many stale images; 0 to keep images until the budget is reached.";
    prebuilt_keep_s: u64 = 2592000, [0 ..= 315360000], "s", Node, Live, ["imageStorePrebuiltDays" * 86400],
        "How long an image a build request named is held after its last use (30 days); a fleet that names an evicted tag is refused.",
        "Raise when tenants reference prebuilt tags rarely but expect them to stay.";
    golden_copy_timeout_s: f64 = 120.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline of the reflink copy of the golden disk that begins an image build.",
        "Raise if builds fail copying the golden disk on storage without fast reflinks.";
    copy_timeout_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline of copying a built image into the image store, and a stored image into a fleet.",
        "Raise if copies of large images time out on storage without reflinks.";
    grow_timeout_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline of each of the check (e2fsck) and the resize (resize2fs) that grow a disk image to its requested size.",
        "Raise if growing large disks times out on slow storage.";
    stale_partial_s: f64 = 7200.0, [60.0 ..= 2592000.0], "s", Node, Live, [],
        "Age past which a half-written image copy (a hidden .partial file beside its target) is removed by the next copy to that target.",
        "Keep above images.copy_timeout_s, so a copy still running is never removed.";
    guest_tool_timeout_s: f64 = 300.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline, and CPU-time limit, of each confined e2fsprogs run (journal replay, key edit) on a disk a guest has written.",
        "Raise if key edits or journal replays of very large disks time out.";
    guest_tool_memory_mib: u64 = 2048, [64 ..= 65536], "MiB", Node, Live, [],
        "Address space of each confined e2fsprogs run on a disk a guest has written; an edit or journal replay needs far less.",
        "Raise only if those runs fail for memory on very large disks.";
    build_redrive_attempts: u64 = 5, [0 ..= 100], "attempts", Node, Live, [],
        "Times an image build that failed for want of capacity (a starved setup VM) is tried again; a build that waits for placement does not spend these.",
        "Raise on busy nodes where builds often fail under load; lower to fail them sooner.";
    build_infra_redrive_attempts: u64 = 3, [0 ..= 100], "attempts", Node, Live, [],
        "Times an image build that failed on an infrastructure or network fault (an internal SSH timeout, a reset download, a busy database) is tried again.",
        "Raise if builds fail on blips that clear in minutes; lower so a setup that downloads from a dead mirror stops sooner.";
    build_redrive_backoff_s: u64 = 30, [1 ..= 86400], "s", Node, Live, [],
        "The wait before a failed build is tried again, doubling with each attempt (30 s to 8 min); also how often a build waiting for placement is tried.",
        "Raise if host load that starved a setup VM takes longer to clear.";
    store_check_s: f64 = 300.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How often the image store is measured and images past images.idle_s or over images.store_bytes are evicted.",
        "Lower on a small state disk; raise to measure less often.";
    store_retry_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long after an eviction that could not finish (its image still held) it is tried again.",
        "Lower to free space sooner once images are released.";
}
datasets: Datasets {
    cache_bytes: Option<u64> = None, [1 ..= 1152921504606846976], "bytes", Node, Live, ["datasetCacheBytes"],
        "Bytes of dataset versions the node caches; a pull evicts the least recently used unpinned ones to fit. null means 20% of the state filesystem.",
        "Raise when fleets wait on pulls of versions they used recently; a version larger than this cannot be pulled.";
    unclaimed_upload_keep_s: f64 = 604800.0, [0.0 ..= 31536000.0], "s", Node, Live, [],
        "How long an uploaded dataset blob no version names is kept (an asset a fleet file may still name), 7 days.",
        "Lower on a small state disk.";
}
database: Database {
    retention_enabled: bool = true, [], "", Node, Live, ["storage.database.enabled"],
        "Whether old rows of deleted fleets are removed from the node database.",
        "Leave on; off, the database grows without bound.";
    retention_after_s: u64 = 86400, [0 ..= 31536000], "s", Node, Live, ["storage.database.afterHours" * 3600],
        "How long rows of a fleet stay after it is gone before they are deleted.",
        "Raise to keep history of deleted fleets longer.";
    batch_rows: u64 = 2000, [1 ..= 10000], "rows", Node, Live, ["storage.database.batchRows"],
        "Rows deleted per batch; each batch holds the writer lock once.",
        "Lower if live fleets' writes wait on retention.";
    budget_s: f64 = 0.5, [0.01 ..= 60.0], "s", Node, Live, ["storage.database.budgetSeconds"],
        "Time one reconciler tick may spend deleting.",
        "Raise to catch up on a backlog faster.";
    check_interval_s: f64 = 60.0, [0.0 ..= 86400.0], "s", Node, Live, ["storage.database.checkSeconds"],
        "How often newly eligible fleets are looked for.",
        "Raise to look less often.";
    batch_thread_idle_s: f64 = 30.0, [0.1 ..= 3600.0], "s", Node, Live, [],
        "How long a thread that batches writes (group fsync of logs, the message intake and delivery) waits idle for more before it exits; the next write starts a new one.",
        "Leave.";
}
usage: Usage {
    sample_window_s: f64 = 60.0, [5.0 ..= 3600.0], "s", Node, Live, [],
        "Window over which each VM's CPU and memory readings are summarized into one record of the effects log (its CPU counter and memory at the end, its peak and mean memory).",
        "Lower for finer usage-over-time; raise to grow the effects log more slowly (one record per VM per window).";
    frame_records: u64 = 512, [16 ..= 65536], "records", Node, Live, [],
        "Most records (model calls, trace chunks, VM samples) one append to the effects log carries; more are written as several appends.",
        "Lower if appends of large nodes hold the log's writer lock too long; raise to append fewer, larger frames.";
    heartbeat_s: f64 = 15.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How often the host service writes a heartbeat into the effects log of every fleet with open usage; after a host crash, usage is closed at the last record, so this bounds what is lost.",
        "Lower to lose less usage in a crash; raise to write the effects logs less often.";
    utilization_window_s: f64 = 1800.0, [60.0 ..= 86400.0], "s", Node, Live, [],
        "Length of one segment of a fleet's VM utilization samples; two are kept, so 1 to 2 times this is shown.",
        "Raise to see utilization over longer; each segment is also bounded to 32 MiB.";
}
viewer: Viewer {
    outbox_poll_s: f64 = 0.05, [0.01 ..= 5.0], "s", Node, Live, [],
        "How often a long poll of a fleet's outbox (wait_s) looks for a new matching entry.",
        "Raise to cut CPU on nodes with many waiting polls; lower for faster answers.";
    live_full_scan_s: f64 = 30.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How often the live view of a running fleet lists every agent again, not only those whose files changed. The local viewer of the command-line tool, which has no config store, uses the default.",
        "Raise to cut file listing on nodes watching very large fleets; lower if agents added to a run show late.";
    live_index_budget_mib: u64 = 64, [1 ..= 65536], "MiB", Node, Live, [],
        "Bytes of model-call captures one pass of the live view reads to index calls for search; the rest wait for later passes. The local viewer of the command-line tool, which has no config store, uses the default.",
        "Raise so calls of busy fleets become searchable sooner; lower to keep each pass short.";
    archive_idle_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long an archived run the viewer opened stays open unused before it is let go.",
        "Raise if reopening large archived runs is slow and memory allows; lower to free memory sooner.";
    live_idle_s: f64 = 1800.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long the view of a stopped fleet's run folder stays open unused before it is let go (a running fleet's view stays).",
        "Lower to free memory sooner on nodes viewing many stopped fleets.";
    cache_sweep_s: f64 = 60.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How often the viewer's open runs are checked for ones idle past viewer.archive_idle_s or viewer.live_idle_s.",
        "Leave; keep well below the idle times.";
    download_max_bytes: u64 = 67108864, [1 ..= 1099511627776], "bytes", Node, Live, [],
        "Largest file the viewer's node API sends whole (a full download, 64 MiB); a larger one is refused.",
        "Raise to download larger files of a run through the node API.";
}
network: Network {
    egress_source_ip: Option<String> = None, [], "IP address", Node, NextStart, ["egressSourceIp"],
        "Source address fleets' egress proxies bind for upstream connections, so a policy route sends fleet traffic out a dedicated NIC; null or blank leaves binding off.",
        "Set on a host with a secondary egress NIC configured with source-based policy routing; an address the host does not have breaks egress.";
    wireguard_dir: Option<std::path::PathBuf> = None, [], "directory", Node, NextStart, [],
        "Directory of WireGuard client configs (*.conf) for fleet egress: each fleet with internet brings up network.wireguard_per_fleet of them, chosen at random, and each VM leaves through one; fleet traffic never leaves by the node's own address (fail closed). Null turns it off.",
        "Set to send fleet traffic out through a pool of tunnels; unusable files are logged and skipped (docs/wireguard.md).";
    wireguard_per_fleet: u64 = 16, [1 ..= 250], "tunnels", Node, NextStart, [],
        "How many tunnels of network.wireguard_dir each fleet brings up (fewer when the directory has fewer).",
        "Raise for more distinct exit addresses per fleet; lower to use fewer tunnels per fleet.";
    wireguard_handshake_s: f64 = 5.0, [1.0 ..= 120.0], "s", Node, NextStart, [],
        "How long a fleet's start waits for its tunnels' first handshakes; a tunnel without one is dropped, and a fleet with none is refused.",
        "Raise when healthy tunnels are dropped at start because their servers answer slowly.";
    wireguard_connect_s: f64 = 2.0, [0.5 ..= 30.0], "s", Node, NextStart, [],
        "How long the egress proxy waits for an upstream connection (and a name lookup) through a VM's tunnel before it moves the VM to another of the fleet's tunnels and retries there once; also the timeout of each tunnel's health probe on the periodic observation, after which an unanswered tunnel is replaced.",
        "Raise when tunnels with slow servers are replaced while healthy; lower for faster failover.";
    wireguard_route_table: Option<u64> = None, [1 ..= 4294967295], "table", Node, NextStart, [],
        "Routing table (a number) by which the WireGuard tunnels' own encrypted packets leave the node: each tunnel marks them (fwmark 0x6d000001) and one node rule sends that mark to this table, with an unreachable rule after it so a table without a default route drops them; a start is refused when the table has no default route. Null leaves them on the default route.",
        "Set to a table whose default route is the interface the tunnels should use (e.g. a second, slower uplink with its own policy table).";
    wireguard_handshakes_per_min: u64 = 40, [1 ..= 10000], "links", Node, Live, [],
        "Maximum WireGuard bring-ups across all fleets in a sliding minute. A burst against different servers can cause the provider to block the node's shared key for every fleet.",
        "Set to the attempt rate the provider allows for one node key.";
    wireguard_allowance_wait_s: f64 = 90.0, [0.0 ..= 600.0], "s", Node, NextStart, [],
        "How long any fleet start may wait for WireGuard handshake allowance before proceeding with what the ceiling allows. During recover or reconcile, a running fleet keeps its tunnels while it waits. Repairs never wait.",
        "Increase for larger bursts of starts. Set to zero to skip the wait and take whatever the ceiling allows immediately (all, some, or none of the requested tunnels).";
    wireguard_handshake_poll_s: f64 = 0.5, [0.05 ..= 10.0], "s", Node, Live, [],
        "How often a fleet's start looks for its new tunnels' first handshakes while it waits for them (network.wireguard_handshake_s).",
        "Leave; keep well below network.wireguard_handshake_s.";
    wireguard_start_spare_fraction: f64 = 0.25, [0.0 ..= 1.0], "fraction", Node, Live, [],
        "Share of a fleet's requested tunnels that its start may bring up once more to replace those without a handshake (at least one, at most network.wireguard_start_spare_max); one round only.",
        "Raise if fleets often start with fewer tunnels than requested; lower to make fewer attempts against the provider.";
    wireguard_start_spare_max: u64 = 16, [1 ..= 256], "tunnels", Node, Live, [],
        "Most replacement tunnels one fleet's start brings up for tunnels without a handshake.",
        "Lower if the provider limits connection attempts.";
    wireguard_replace_max: u64 = 4, [1 ..= 256], "tunnels", Node, Live, [],
        "Most tunnels one check of a running fleet brings up to replace dead ones.",
        "Raise to restore a fleet's tunnels faster after many die at once; lower to churn less against the provider.";
    wireguard_replace_interval_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "The least time between two checks of one running fleet that bring tunnels up.",
        "Lower to replace dead tunnels sooner; raise to churn less against the provider.";
    wireguard_stale_s: f64 = 180.0, [30.0 ..= 86400.0], "s", Node, Live, [],
        "A tunnel whose newest handshake is older than this counts as dead and is replaced. Keepalives every 25 s make WireGuard handshake again every 2 minutes, so a live tunnel's handshake never gets this old.",
        "Leave above 120 s (WireGuard's own rekey interval), or live tunnels are replaced.";
    link_quiet_s: f64 = 0.25, [0.0 ..= 10.0], "s", Node, Live, [],
        "Pause after each batch of network link changes, holding the node's link lock, so that other processes' address and route dumps get through between batches.",
        "Raise if logins or sudo on the host stall while many fleets start; lower to start large fleets faster.";
    link_create_batch: u64 = 128, [1 ..= 4096], "links", Node, Live, [],
        "VM network links (taps) set up per batch, one ip process each, before the quiet pause.",
        "Lower if address and route dumps on the host stall during large starts; raise to start large fleets faster.";
    link_delete_batch: u64 = 128, [1 ..= 4096], "threads", Node, Live, [],
        "VM links removed at once in a teardown, for those a group delete left behind.",
        "Lower if teardowns load the host too much; raise if stops of very large fleets take long.";
    link_group_delete_batch: u64 = 256, [1 ..= 4096], "links", Node, Live, [],
        "VM links removed by one group delete in a teardown, before the quiet pause.",
        "Lower if a stop of a large fleet stalls the host's address and route dumps.";
    tap_attempts: u64 = 4, [1 ..= 20], "attempts", Node, Live, [],
        "Times a batch of VM links is tried before a start fails.",
        "Raise if starts fail on transient link errors.";
    netns_workers: u64 = 32, [1 ..= 1024], "threads", Node, Live, [],
        "VM network namespaces created and wired at once during a start.",
        "Raise to start large fleets faster on a host with many CPUs; lower if starts load the host too much.";
    vm_connections_max: u64 = 16384, [16 ..= 4194304], "connections", Node, NextStart, [],
        "Most connections one VM may hold in the host's connection-tracking table; the first packet of another is dropped until some end. The table is shared by every fleet, so the host's nf_conntrack_max must hold this times the VMs it runs.",
        "Raise for workloads that open very many connections at once (and nf_conntrack_max with it); lower on a host with a small table.";
    proxy_start_check_s: f64 = 0.5, [0.0 ..= 60.0], "s", Node, Live, [],
        "How long a fleet's start watches its new egress proxy for an immediate exit (port in use, bad certificate) before it goes on; every start that has a proxy waits this long.",
        "Raise if proxies that fail at launch are not caught at start; lower to start fleets sooner.";
    wireguard_keepalive_s: u64 = 25, [1 ..= 65535], "s", Node, NextStart, [],
        "PersistentKeepalive of each fleet tunnel: the tunnel handshakes as soon as it is up and keeps NAT state fresh.",
        "Leave; lower only behind NATs that forget idle UDP flows within 25 s.";
    bandwidth_queue_s: f64 = 0.05, [0.001 ..= 5.0], "s", Node, NextStart, [],
        "Traffic at a VM's bandwidth cap absorbed above the cap, in seconds at the cap: the download shaper's queue (tc tbf latency) and the upload policer's burst.",
        "Raise if capped VMs lose throughput to drops on bursty transfers; lower to cut the delay a full queue adds.";
}
driver: Driver {
    setup_poll_s: f64 = 15.0, [0.0 ..= 600.0], "s", Node, Live, [],
        "How often an image build's setup script is checked for completion.",
        "Lower for faster builds of short setups; raise to cut SSH traffic on nodes building many images.";
    rebind_drain_s: f64 = 65.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long commands already running on a VM an agent is moved off may finish before that VM stops (vm_exec bounds each at 60 s, then 2 s to kill).",
        "Keep above the longest command bound plus its kill time.";
    reclaim_wait_s: f64 = 30.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long a start that fits once the reclaimer hands back other fleets' memory waits for it in place, while the shortfall keeps shrinking; sent back to the controller's queue, each attempt waited a reconciler tick instead (7-29 s).",
        "Raise when starts give up while the reclaimer is still returning memory.";
    reclaim_stall_s: f64 = 10.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long that wait continues without the shortfall shrinking (a reclaim pass is 2 s; an unused 4 GiB grant comes back in one).",
        "Raise if starts give up between slow reclaim passes.";
    reclaim_poll_s: f64 = 1.0, [0.01 ..= 60.0], "s", Node, Live, [],
        "How often that waiting start re-tries its reservation.",
        "Leave at about half the reclaimer's pass.";
    quick_result_s: f64 = 1.0, [0.0 ..= 60.0], "s", Node, Live, [],
        "How long a dispatch that launched a job waits for it before answering pending (the controller then waits on the job and collects it when it ends).",
        "Raise to answer more short jobs in one round trip; lower to free the controller sooner.";
    quick_result_poll_s: f64 = 0.02, [0.001 ..= 10.0], "s", Node, Live, [],
        "How often that dispatch checks the job within driver.quick_result_s.",
        "Leave.";
    request_workers: u64 = 512, [8 ..= 65536], "requests", Node, Live, [],
        "Requests the host service serves at once, each on a thread of its own; a further connection waits until one ends.",
        "Raise if node requests wait behind long guest-file reads; lower to bound the host service's threads.";
    guest_reads: u64 = 32, [1 ..= 4096], "requests", Node, Live, [],
        "Guest-file requests (a listing, a read or a download of a fleet's files) the host service serves at once; a further one waits for a turn, up to 20 s.",
        "Raise if reads of fleets' files wait behind each other (the node's log names them as slow requests); lower to bound what the privileged reader does at once.";
    observation_stale_s: f64 = 120.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How old a live harness's status snapshot (agents/observed.json) may be before it counts as stuck and the fleet is recovered. A slow disk ages the file while every agent works (the runtime skips a snapshot while earlier journal lines wait for fsync): a shorter bound restarts healthy harnesses. An older snapshot also says nothing to the stuck-agent and model-stall checks.",
        "Raise if busy harnesses on slow disks are restarted while they work; a really stuck harness is still restarted this long after its last snapshot.";
    model_stall_s: f64 = 60.0, [5.0 ..= 86400.0], "s", Node, Live, [],
        "How long a running fleet's model calls may be outstanding with none completing (no agent's turns or generated tokens moving) before the fleet records one model.stalled event and shows the stall in its status; the first completion records model.recovered. A server that answers its status endpoints but has stopped generating looks exactly like this.",
        "Raise for models whose single calls legitimately run longer than this with nothing else completing; a busy server that completes any call is never a stall.";
    lock_wait_s: f64 = 60.0, [1.0 ..= 60.0], "s", Node, Live, [],
        "The longest any operation waits for a lock another holds (a fleet's authority gate, its lifecycle and launch locks, the allocation lock, the database writer lock); then it fails naming the lock and, when the kernel shows it, the holder's pid and command.",
        "Leave; a holder that keeps a lock longer is the fault to fix.";
    host_request_timeout_s: f64 = 15.0, [1.0 ..= 600.0], "s", Node, Live, [],
        "Read and write timeout of each request on the host service's socket.",
        "Raise if node requests to the host service time out while the host is loaded.";
    capabilities_ttl_s: f64 = 60.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How long the driver's capabilities, asked once, are reused before it is asked again.",
        "Leave; capabilities change only with a deploy, which restarts the node.";
}
vm: Vm {
    ready_limit_s: f64 = 900.0, [60.0 ..= 86400.0], "s", Node, Live, [],
        "The longest a VM may take to boot and report ready, however much its console or balloon still shows progress; then its start fails.",
        "Raise for images whose boot legitimately takes longer than this.";
    ready_marker_grace_s: f64 = 45.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long a VM's console may stay silent before its ready marker is given up on and readiness is checked over SSH instead.",
        "Raise for guests that print their marker late after a quiet stretch; keep above vm.ready_marker_poll_s.";
    ready_marker_poll_s: f64 = 1.0, [0.01 ..= 60.0], "s", Node, Live, [],
        "How often a booting VM's console is read for its ready marker.",
        "Leave; keep below vm.ready_marker_grace_s.";
    boot_memory_stall_s: f64 = 30.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "Memory stall time a booting VM at its own memory limit may accumulate before its start fails as too small for its memory.",
        "Raise if VMs that would boot are failed as out of memory on a slow host.";
    balloon_poll_s: f64 = 1.0, [0.01 ..= 60.0], "s", Node, Live, [],
        "How often a booting VM's balloon is read while its start waits for it to inflate to its starting size.",
        "Leave; it must stay well below the start's progress timeout.";
    slot_wait_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long a short VM operation (a readiness check, an image or disk preparation) waits for a host or disk slot before it fails.",
        "Raise if starts fail waiting for slots during large launches.";
    source_wait_s: f64 = 1800.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long an operation waits for its turn on a source image before it fails.",
        "Raise if large images are prepared for many fleets at once.";
    slot_poll_s: f64 = 0.1, [0.001 ..= 10.0], "s", Node, Live, [],
        "How often a waiting operation tries for a slot again.",
        "Leave; keep below vm.slot_wait_s.";
    clone_timeout_s: f64 = 120.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "The fixed part of the time a VM disk clone may take; vm.clone_timeout_per_gib_s is added per GiB of the source.",
        "Raise on slow storage where clones of small images time out.";
    clone_timeout_per_gib_s: f64 = 15.0, [0.0 ..= 3600.0], "s per GiB", Node, Live, [],
        "Time a VM disk clone may take per GiB of its source, above vm.clone_timeout_s.",
        "Raise on slow storage where clones of large images time out.";
    sync_timeout_s: u64 = 8, [1 ..= 600], "s", Node, Live, [],
        "How long a stopping VM's guest has to flush its filesystems before it is killed anyway (a guest with a startup unit to stop has 60 s).",
        "Raise if guests with slow disks lose writes at stop.";
    stop_kill_wait_s: f64 = 30.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How long a stop waits for a killed VM process to exit before it fails and keeps the VM's allocation for inspection.",
        "Leave; a VMM that outlives this is a host fault to inspect.";
    handoff_timeout_s: f64 = 120.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How long the jailer has to hand a starting VM's process over before the start fails.",
        "Raise if VM starts fail at the handoff on a heavily loaded host.";
    cgroup_sweep_age_s: f64 = 600.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How old an unused VM or harness cgroup must be before the host service removes it.",
        "Raise if cgroups of VMs that are still starting are removed; lower to clean up sooner.";
    guest_file_timeout_s: u64 = 30, [1 ..= 3600], "s", Node, Live, [],
        "Deadline of one read of a guest's files through the host service (listing or reading a VM's files for the viewer and exports).",
        "Raise if reads of large guest trees time out.";
    exec_output_max_bytes: u64 = 16777216, [1024 ..= 1073741824], "bytes", Node, Live, [],
        "Output of one agent command in a VM the node keeps (16 MiB); more is cut off.",
        "Raise if agents need longer command output; each running command may hold this much in the host service.";
    exec_connect_wait_s: f64 = 120.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long an agent's command is retried while it cannot reach its VM (the connection fails before the remote shell runs), after the VM was confirmed ready.",
        "Raise if first commands on slowly booting VMs fail with connection errors.";
    host_operation_slots: u64 = 128, [1 ..= 4096], "operations", Node, Live, [],
        "Short VM operations (a readiness check, an image or disk preparation) the host runs at once; more wait up to vm.slot_wait_s.",
        "Lower if bursts of VM operations overload the host; raise on large hosts whose launches wait for slots.";
    disk_operation_slots: u64 = 96, [1 ..= 4096], "operations", Node, Live, [],
        "VM disk operations the host runs at once; more wait up to vm.slot_wait_s.",
        "Lower if disk preparation saturates the storage; raise on fast storage.";
    source_operation_slots: u64 = 2, [1 ..= 256], "operations", Node, Live, [],
        "Operations on one source image at once; more wait up to vm.source_wait_s.",
        "Leave.";
    guest_output_max_bytes: u64 = 1048576, [1024 ..= 1073741824], "bytes", Node, Live, [],
        "Output of one of the node's own commands on a guest (over SSH) the node keeps (1 MiB); more is cut off, so one guest cannot stream gigabytes into the service.",
        "Leave.";
    exec_control_persist_s: u64 = 120, [0 ..= 3600], "s", Node, Live, [],
        "How long an idle SSH ControlMaster connection for agent commands stays warm before closing (0 disables persistence).",
        "Raise for workloads with sparse commands; lower to release idle SSH masters sooner.";
    exec_server_alive_interval_s: u64 = 15, [1 ..= 300], "s", Node, Live, [],
        "How often an agent command's SSH connection checks that the guest sshd still answers.",
        "Lower to notice dead guest connections sooner; raise on heavily loaded hosts.";
    exec_server_alive_count_max: u64 = 2, [1 ..= 20], "probes", Node, Live, [],
        "Missed keep-alive probes before an agent command's SSH connection is closed.",
        "Raise if transient scheduling stalls drop healthy SSH sessions.";
    exec_wake_wait_s: f64 = 25.0, [1.0 ..= 300.0], "s", Node, Live, [],
        "How long an agent command waits for a sleeping VM to wake before proceeding.",
        "Raise if wakes on contended hosts take longer than this.";
}
sleep: Sleep {
    wake_headroom_mib: u64 = 512, [0 ..= 1048576], "MiB", Node, Live, [],
        "Free host memory kept above a waking VM's guarantee before the wake is admitted, so waking a sleeping fleet does not exhaust active fleets.",
        "Raise on heavily loaded hosts where waking VMs trigger memory pressure; lower on small machines.";
    wake_admission_wait_s: f64 = 15.0, [0.5 ..= 600.0], "s", Node, Live, [],
        "How long a waking VM waits for host memory headroom before failing with a capacity error.",
        "Raise if wakes fail while the host reclaims burst memory; lower for faster fail-over.";
    net_idle_bytes_per_s: f64 = 4096.0, [0.0 ..= 1073741824.0], "bytes per s", Node, Live, [],
        "Combined receive and transmit rate below which a VM's network counts as idle for idle sleep.",
        "Raise for guests with noisy background heartbeats that should still sleep.";
    idle_tick_s: f64 = 5.0, [1.0 ..= 300.0], "s", Node, Live, [],
        "How often the host idle-sleep watcher evaluates running VMs whose sleep mode is idle.",
        "Lower for tighter idle detection; raise to cut background work on very large hosts.";
    rpc_timeout_s: f64 = 25.0, [1.0 ..= 300.0], "s", Node, Live, [],
        "Deadline of a node request to the host service to sleep or wake a VM.",
        "Raise on hosts where wakes wait longer for memory headroom or slow cold-boot fallback.";
    inhibit_max_ttl_s: u64 = 3600, [1 ..= 86400], "s", Node, Live, [],
        "Longest sleep-inhibit lease a VM may hold through fleet.internal before it must renew.",
        "Raise for long unattended guest tasks that must stay awake; lower to cap stale leases.";
    vsock_control_port: u64 = 5252, [1024 ..= 65535], "port", Node, NextStart, [],
        "Guest virtio-vsock port where the guest sleep-safety probe agent listens.",
        "Leave unless the guest image binds the control daemon to another port.";
    self_sleep_max_threads: u64 = 16, [1 ..= 256], "requests", Node, Live, [],
        "Concurrent asynchronous self-sleep requests admitted at once on fleet.internal.",
        "Raise on hosts where many VMs request self-sleep simultaneously.";
}
volumes: Volumes {
    nfs_lease_s: u64 = 60, [10 ..= 3600], "s", Node, NextStart, [],
        "NFSv4 lease of a fleet's file server: how long a VM that stopped renewing keeps its locks and open files.",
        "Lower so that locks of a VM that vanished free sooner; keep volumes.nfs_grace_s at least this.";
    nfs_grace_s: u64 = 90, [10 ..= 3600], "s", Node, NextStart, [],
        "NFSv4 grace period of a fleet's file server after it restarts, while VMs reclaim their locks and new locks wait.",
        "Leave at or above volumes.nfs_lease_s; lower only if restarts of file servers hold VMs up too long.";
    nfs_listen_timeout_s: f64 = 30.0, [1.0 ..= 600.0], "s", Node, Live, [],
        "How long a fleet's start waits for its file server to answer before it fails.",
        "Raise if file servers start slowly on a loaded host.";
    nfs_stop_timeout_s: f64 = 10.0, [0.1 ..= 600.0], "s", Node, Restart, [],
        "How long a fleet's file server has to exit after it is asked to stop, before it is killed.",
        "Raise if file servers are killed while they still flush.";
    nfs_kill_timeout_s: f64 = 5.0, [0.1 ..= 600.0], "s", Node, Restart, [],
        "How long a stop waits for a killed file server to exit before it fails.",
        "Leave; a server that outlives a kill is a host fault.";
    tool_timeout_s: f64 = 120.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline of each system tool run on volume images (losetup, mount, mkfs, xfs_quota, a reflink copy).",
        "Raise if these fail by timeout on slow storage.";
    remove_timeout_s: f64 = 3600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "Deadline of removing a volume's or image's directory tree.",
        "Raise if removals of very large trees time out.";
    busy_unmount_wait_s: f64 = 30.0, [0.0 ..= 3600.0], "s", Node, Restart, [],
        "How long an unmount the node needs (moving or removing a volume image) waits for a busy mount.",
        "Raise if such operations fail on mounts that are briefly busy.";
    release_unmount_wait_s: f64 = 2.0, [0.0 ..= 3600.0], "s", Node, Restart, [],
        "How long releasing an image mount waits for it while busy (a reader's open file); one still busy fails and is tried again later.",
        "Leave short: a release is retried.";
    unmount_timeout_s: u64 = 120, [1 ..= 86400], "s", Node, Live, [],
        "How long a caller waits for one unmount's child process; past it the caller stops waiting and the child keeps running under its marker.",
        "Raise if unmounts of busy filesystems time out while they still progress. A fleet file server's sealed start, which does not read the store, always uses the default.";
    unmount_stuck_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Restart, [],
        "How long an unmount (or a task asleep in an unmount path) may run before it counts as stuck and new unmounts are refused.",
        "Raise if slow but healthy unmounts are reported stuck. A fleet file server's sealed start, which does not read the store, always uses the default.";
    unmount_confirm_s: f64 = 1.0, [0.0 ..= 60.0], "s", Node, Restart, [],
        "How long after a task is first seen in an unmount path it is looked at again before it counts.",
        "Leave; keep well below volumes.unmount_stuck_s.";
    unmount_clean_s: f64 = 5.0, [0.0 ..= 600.0], "s", Node, Restart, [],
        "How long a look at every task that found none stuck is trusted before the next unmount looks again.",
        "Lower for stricter checks; raise when releases of many images spend time looking.";
}
controller: Controller {
    pass_interval_s: f64 = 1.0, [0.01 ..= 3600.0], "s", Node, Live, [],
        "Pause between the controller's full passes: accounting, observation, storage upkeep, and every fleet's lifecycle as a safety net. A command, or a host job that ends, is acted on at once, not at the next pass.",
        "Raise to cut background work on a node with many fleets; lower so that lifetime limits and host-side changes are noticed sooner.";
    result_wait_s: f64 = 20.0, [1.0 ..= 25.0], "s", Node, Live, [],
        "How long the controller's one wait on the host's ended jobs lasts before it asks again; a job that ends is collected at once either way.",
        "Leave.";
    start_timeout_s: f64 = 1800.0, [60.0 ..= 86400.0], "s", Node, Live, ["executionStartupTimeoutS"],
        "How long a start may stay starting before the controller stops the fleet (reason start_failed; resume starts it again). A start waiting in the queue for room is not starting.",
        "Raise for fleets whose images or VMs take longer than this to come up.";
    operation_attempts: u64 = 6, [1 ..= 20], "attempts", Node, Live, [],
        "How many times a start, a stop or another fleet operation is tried before it fails for good. An error that needs the customer (a refusal, a fleet too large for its model endpoint, a model server that does not answer) fails at once; the others are retried with a growing pause, at most 60 s apart.",
        "Lower to fail sooner on a node whose faults do not clear by themselves; raise on a node with long infrastructure blips.";
    projection_budget_s: f64 = 1.0, [0.01 ..= 60.0], "s", Node, Live, [],
        "Time one controller pass may spend writing fleets' journals and state to their workspaces; fleets left over are done in the next pass.",
        "Raise to catch up faster after a restart with many fleets; lower to keep passes short.";
    projection_full_compare_s: f64 = 600.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How often the controller compares every fleet with what it last wrote to its workspace, not only fleets that may have changed.",
        "Lower if a fleet's workspace state is seen lagging; raise to cut idle work on nodes with thousands of stopped fleets.";
    provider_refusal_clear_s: f64 = 300.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How long a platform model profile whose provider refused requests may go unused by any running fleet before its refusal is forgotten and its incident cleared.",
        "Raise to keep a refused profile marked longer after fleets stop using it; lower to clear it sooner.";
    provider_incident_reopen_s: f64 = 600.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "The least time between two openings of one platform model profile's provider incident, so repeated refusals do not alert again and again.",
        "Raise if operators are alerted too often for the same provider fault; lower to hear of a recurrence sooner.";
    unclaimed_secret_keep_s: f64 = 3600.0, [60.0 ..= 604800.0], "s", Node, Live, [],
        "How long a secret value put for a fleet the node does not know yet (its create follows) is kept before it is removed.",
        "Raise if creates arrive long after their secrets on a slow control-plane link.";
    effect_admit_wait_s: u64 = 600, [1 ..= 86400], "s", Node, Live, [],
        "How long a queued effect on a fleet waits to start before it is withdrawn and refused; one already running is waited for under its own bounds.",
        "Raise if commands are refused while the fleet is busy with long work; lower to answer sooner.";
    lifecycle_move_wait_s: f64 = 120.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How long moving a fleet's lifecycle authority (join, unlink) waits for commands already admitted to be recorded.",
        "Raise if moves fail while many commands are in flight.";
    exposure_incident_s: f64 = 3600.0, [0.0 ..= 604800.0], "s", Node, Live, [],
        "The least time between two incidents for one fleet's refused exposed route (a console that keeps polling would raise one per request).",
        "Raise to be alerted less often; lower to hear of a repeat sooner.";
    secrets_check_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How often the controller drops the secret values of fleets whose run data was released (the control plane sends them again at a resume).",
        "Raise to look less often on nodes with many fleets.";
    recent_stops_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How often the fleets whose stop has not settled are shown to their storage record, which archives a stop whose notification was lost.",
        "Lower so a lost stop notification is caught sooner; raise to cut work.";
    queue_max_bypass: u64 = 8, [1 ..= 10000], "starts", Node, Live, [],
        "Times a waiting fleet may be passed by younger fleets that fit before it is protected: no younger fleet starts before it.",
        "Lower so large fleets wait less behind small ones; raise to fill the node more eagerly.";
    queue_max_wait_s: f64 = 60.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long a fleet may wait for room before it is protected: no younger fleet starts before it.",
        "Lower so large fleets wait less behind small ones; raise to fill the node more eagerly.";
    stop_settle_s: f64 = 600.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How long after its stop a stopped fleet is still looked at by every pass; its stop's last records (usage, the host's stop receipt) land by then.",
        "Raise if a stopped fleet's last usage or stop receipt is recorded late; lower to make passes over many stopped fleets cheaper.";
}
harness: Harness {
    capped_wait_s: u64 = 1800, [0 ..= 86400], "s", Node, NextStart, [],
        "The longest a session agent may wait on a timer, a VM process or a file (wait with seconds, wait_process, wait_file); a peer message still wakes it.",
        "Raise for workloads whose agents babysit long jobs; lower to make idle agents look again sooner.";
    event_wait_s: Option<u64> = None, [0 ..= 31536000], "s", Node, NextStart, [],
        "The longest a session agent may wait for a message, webhook or human alone (wait without seconds); null waits until one arrives.",
        "Set to wake idle agents periodically even when nothing arrives.";
    model_answer_s: f64 = 5.0, [0.5 ..= 5.0], "s", Node, Live, [],
        "How long a configured model server has to answer a start's read of its cache size (/get_server_info), which then fails at once naming the server.",
        "Leave; a server that needs longer to answer a status request is not serving.";
    max_default_workers: u64 = 256, [1 ..= 4096], "workers", Node, NextStart, [],
        "The most concurrent agent workers a fleet's harness gets when the fleet states none (fewer on a host with fewer CPUs, fewer for a fleet with fewer agents).",
        "Raise for large fleets on hosts with many CPUs; lower to cut harness CPU use.";
    checkpoint_wait_s: f64 = 180.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How long a checkpoint of a fleet's run waits for the agent runtime to exit once asked to stop, before its process is killed.",
        "Keep above harness.close_grace_s, the time the runtime gives running calls.";
    close_grace_s: f64 = 150.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How long a run asked to stop gives its running calls to finish before it cancels them and exits.",
        "Raise for workloads whose calls run long and should finish; keep below harness.checkpoint_wait_s.";
    serving_probe_s: f64 = 20.0, [1.0 ..= 600.0], "s", Node, Live, [],
        "How long a start's one-token completion may take on each rank of a model server before the server's own counters decide between busy and not serving.",
        "Raise for model servers whose first token is slow even when idle.";
    model_server_info_ttl_s: f64 = 60.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How long a model server's cache size, read at a start, is reused by later starts before it is read again.",
        "Lower if model servers are reconfigured often; raise to cut status requests.";
    model_cache_reservation_s: f64 = 1800.0, [60.0 ..= 86400.0], "s", Node, Live, [],
        "The longest a starting fleet's share of a model server's cache is held for it while its start runs (the hold ends earlier if the starting process exits).",
        "Raise if starts take longer than this and other fleets are admitted into their share.";
    agent_stuck_s: f64 = 1800.0, [60.0 ..= 86400.0], "s", Node, Live, [],
        "How long an agent in a model call or a tool may show no progress, while its harness reports, before it counts as stuck. Calls and tools run for minutes, not half an hour.",
        "Raise for workloads whose single tool calls legitimately run longer.";
    overview_stale_s: f64 = 15.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How old a harness's status snapshot may be for the fleet's agent overview to still flag agents from it; older, nothing is flagged.",
        "Raise if harnesses on slow disks write their snapshot less often and the overview stops flagging.";
    agent_idle_s: f64 = 120.0, [10.0 ..= 86400.0], "s", Node, Live, [],
        "How long a VM agent may complete no model or tool activity before the agent overview flags it for attention.",
        "Raise for workloads whose agents legitimately work for minutes between completed calls.";
    model_endpoint_probe_s: f64 = 5.0, [0.1 ..= 120.0], "s", Node, Live, [],
        "Deadline of the request that asks a registered model endpoint (URL/models) for its context window.",
        "Raise for slow or distant model endpoints whose window is reported as unknown.";
}
api: Api {
    retry_after_s: u64 = 5, [1 ..= 3600], "s", Node, Live, [],
        "How long the node API tells a client to wait before it retries a request refused because the node is busy (Retry-After and the error's retry_after_s).",
        "Raise if busy nodes see retries arrive faster than they drain.";
    model_health_cache_s: f64 = 10.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long the health of the models this node provides (each probed at its endpoint) is reused before they are probed again.",
        "Raise if frequent health requests load the model servers with probes.";
    metrics_cache_s: f64 = 15.0, [0.0 ..= 3600.0], "s", Node, Live, [],
        "How long a fleet's metrics answer (per window) is reused before it is computed again.",
        "Raise if dashboards polling many fleets' metrics load the node.";
    metrics_stale_s: f64 = 300.0, [1.0 ..= 86400.0], "s", Node, Live, [],
        "How old a cached metrics answer may be and still be served while another request computes it; cached answers older than this (and than ten times api.metrics_cache_s) are dropped.",
        "Leave.";
    message_intake_wait_s: f64 = 60.0, [1.0 ..= 3600.0], "s", Node, Live, [],
        "How long a message sent to a fleet waits for the message intake to commit it before the request fails (it may be retried with the same request_id).",
        "Raise if message sends fail while the node's database is slow.";
    capability_url_s: u64 = 86400, [60 ..= 31536000], "s", Node, Live, [],
        "How long a URL the local public API hands out without a bearer (an upload part, a blob, an export) stays good.",
        "Lower to shorten the life of a leaked URL; raise if long transfers outlive their URLs.";
    dashboard_session_s: u64 = 43200, [60 ..= 31536000], "s", Node, Live, [],
        "How long a sign-in to the node's dashboard lasts.",
        "Lower on shared machines.";
    delete_verify_wait_s: f64 = 120.0, [0.0 ..= 86400.0], "s", Node, Live, [],
        "How long a fleet delete through the local public API waits on the node's verification still in progress before it answers 409.",
        "Raise if deletes of large fleets answer 409 while their verification still runs.";
    max_ingress_tunnels: u64 = 256, [1 ..= 4096], "tunnels", Node, Live, [],
        "Concurrent ingress TCP tunnels open on one node link at once; more are refused with 503.",
        "Raise on nodes serving many concurrent HTTP, SSE or WebSocket ingress clients.";
    tunnel_chunk_bytes: u64 = 32768, [1024 ..= 1048576], "bytes", Node, Live, [],
        "Read buffer size of one ingress tunnel frame carried over the node link.",
        "Leave; raise only when tuning high-throughput bulk ingress streams.";
    tunnel_channel_depth: u64 = 64, [4 ..= 1024], "frames", Node, Live, [],
        "Queued inbound frames per ingress tunnel before a stalled tunnel is dropped without blocking the link.",
        "Raise for bursty WebSocket clients; lower to bound per-tunnel memory.";
    fleet_api_max_connections: u64 = 256, [16 ..= 4096], "connections", Node, Restart, [],
        "Concurrent HTTP and SSE connections accepted by the node's fleet.internal listener.",
        "Raise on hosts with large fleets that keep many SSE event streams open.";
    fleet_api_sse_poll_max_s: u64 = 20, [1 ..= 300], "s", Node, Live, [],
        "Longest server-side long-poll wait per outbox turn on a fleet.internal SSE stream.",
        "Lower for more frequent keep-alive pings; raise to reduce internal polls.";
    fleet_api_index_ttl_s: f64 = 5.0, [0.5 ..= 300.0], "s", Node, Live, [],
        "How long the fleet.internal IP-to-VM caller index is reused before refreshing from the node store (misses still refresh immediately).",
        "Raise on nodes with very many fleets; lower if VM IPs rotate frequently.";
}
limits: Limits {
    max_agents_per_fleet: u64 = 4096, [1 ..= 10000], "agents", Node, Live, ["limits.max_agents_per_fleet"], limit("fleet", "refuse"),
        "Agents one fleet may have (at create, resize and clone).",
        "Lower to keep one fleet from taking the whole node; the most is the grammar's bound.";
    max_vm_memory_mib: u64 = 32768, [1 ..= 1048576], "MiB", Node, Live, ["limits.max_vm_memory_mib"], limit("vm", "refuse"),
        "Memory of one VM: its guarantee and its burst ceiling.",
        "Raise for workloads that need big VMs; lower so that one VM cannot take most of the pool.";
    min_vm_memory_mib: u64 = 512, [512 ..= 512], "MiB", Fixed, Live, [], limit("vm", "refuse"),
        "The least memory one VM may guarantee (memoryMiB).",
        "Fixed: below it the base image does not boot reliably.";
    min_vm_memory_mib_per_ceiling_gib: u64 = 32, [32 ..= 32], "MiB per GiB", Fixed, Live, [], limit("vm", "refuse"),
        "Guarantee a VM that bursts needs per GiB of its ceiling (memoryLimitMiB), above min_vm_memory_mib: the guest kernel's overhead for its ceiling comes out of its guarantee.",
        "Fixed: measured guest kernel overhead.";
    max_vm_memory_burst_ratio: u64 = 8, [8 ..= 8], "times", Fixed, Live, [], limit("vm", "refuse"),
        "The most a VM's ceiling (memoryLimitMiB) may be as a multiple of its guarantee (memoryMiB).",
        "Fixed.";
    max_vm_cpu: u64 = 16, [1 ..= 32], "vCPU", Node, Live, ["limits.max_vm_cpu"], limit("vm", "refuse"),
        "Guest vCPUs of one VM.",
        "Raise for CPU-heavy VMs, up to the VMM's maximum of 32.";
    max_lifetime_s: u64 = 2592000, [1 ..= 2592000], "s", Node, Live, ["limits.max_lifetime_s"], limit("fleet", "refuse"),
        "A finite fleet's lifetime, extensions included (30 days).",
        "Lower to bound how long a forgotten fleet can hold the node.";
    max_published_ports: u64 = 16, [0 ..= 64], "ports", Node, Live, ["publish.maxPortsPerFleet"], limit("fleet", "refuse"),
        "Guest ports one fleet may publish on the node's addresses.",
        "Raise for fleets that serve many ports; 0 refuses publishing. A node with no publish addresses publishes 0.";
    max_endpoint_admission: u64 = 256, [1 ..= 4096], "calls", Node, Live, ["modelEndpoints.maxAdmission"], limit("fleet", "refuse"),
        "Concurrent calls a fleet may ask for to one model endpoint it names itself.",
        "Raise when fleets bring endpoints that serve many concurrent calls.";
    default_fleet_disk_mib: u64 = 16384, [0 ..= 1073741824], "MiB", Node, NextStart, ["diskQuota.fleetMiB"], limit("fleet", "ENOSPC"),
        "Disk quota of a fleet that states none: this much, plus default_vm_disk_mib per VM.",
        "Raise when fleets without storage.quota fill their disks; lower on a small data disk.";
    default_vm_disk_mib: u64 = 1024, [0 ..= 1073741824], "MiB", Node, NextStart, ["diskQuota.vmMiB"], limit("fleet", "ENOSPC"),
        "The per-VM part of a fleet's default disk quota.",
        "Raise when VMs of fleets without storage.quota write a lot.";
    default_fleet_inodes: u64 = 1000000, [0 ..= 4294967295], "inodes", Node, NextStart, ["diskQuota.fleetInodes"], limit("fleet", "ENOSPC"),
        "File quota of a fleet that states none: this many, plus default_vm_inodes per VM.",
        "Raise for workloads with many small files.";
    default_vm_inodes: u64 = 10000, [0 ..= 4294967295], "inodes", Node, NextStart, ["diskQuota.vmInodes"], limit("fleet", "ENOSPC"),
        "The per-VM part of a fleet's default file quota.",
        "Raise for VMs that create many files.";
    max_fleet_disk_mib: u64 = 4194304, [0 ..= 1073741824], "MiB", Node, Live, ["diskQuota.maxMiB"], limit("fleet", "refuse"),
        "The largest disk quota a fleet may ask for (storage.quota.diskMiB), and the cap of the default.",
        "Lower so that one fleet cannot claim the whole data disk.";
    max_fleet_inodes: u64 = 67108864, [0 ..= 4294967295], "inodes", Node, Live, ["diskQuota.maxInodes"], limit("fleet", "refuse"),
        "The largest file quota a fleet may ask for (storage.quota.inodes), and the cap of the default.",
        "Lower so that one fleet cannot exhaust the filesystem's inodes.";
    dataset_storage_bytes: u64 = 1000000000000, [0 ..= 1152921504606846976], "bytes", Org, Live, [], limit("org", "refuse", "dataset_storage_bytes"),
        "Unique bytes the organization stores: its dataset versions, uploads no version names and exports (1 TB).",
        "Set per organization on its control plane.";
    fleet_cpu: Option<u64> = None, [0 ..= 1048576], "cores", Org, Live, [], limit("fleet", "refuse", "cpu"),
        "Reserved CPU cores of one fleet of the organization (the sum of its VMs').",
        "Set per organization on its control plane; unset, the nodes' budgets are the only bound.";
    fleet_memory_mib: Option<u64> = None, [0 ..= 1099511627776], "MiB", Org, Live, [], limit("fleet", "refuse", "memory_mib"),
        "Reserved memory of one fleet of the organization (the sum of its VMs').",
        "Set per organization on its control plane.";
    fleet_vms: Option<u64> = None, [0 ..= 1048576], "VMs", Org, Live, [], limit("fleet", "refuse", "vms"),
        "VMs of one fleet of the organization.",
        "Set per organization on its control plane.";
    total_fleets: u64 = 100, [0 ..= 1048576], "fleets", Org, Live, [], limit("org", "refuse", "fleets"),
        "Fleets of the organization that are not stopped, at once.",
        "Set per organization on its control plane to bound concurrent active fleets.";
    total_agents: Option<u64> = None, [0 ..= 1073741824], "agents", Org, Live, [], limit("org", "refuse", "agents"),
        "Agents across the organization's fleets that are not stopped.",
        "Set per organization on its control plane.";
    total_cpu: Option<u64> = None, [0 ..= 1073741824], "cores", Org, Live, [], limit("org", "refuse", "cpu"),
        "Reserved CPU cores across the organization's fleets that are not stopped.",
        "Set per organization on its control plane.";
    total_memory_mib: Option<u64> = None, [0 ..= 1125899906842624], "MiB", Org, Live, [], limit("org", "refuse", "memory_mib"),
        "Reserved memory across the organization's fleets that are not stopped.",
        "Set per organization on its control plane.";
    total_vms: Option<u64> = None, [0 ..= 1073741824], "VMs", Org, Live, [], limit("org", "refuse", "vms"),
        "VMs across the organization's fleets that are not stopped.",
        "Set per organization on its control plane.";
    max_volumes_per_fleet: u64 = 17, [17 ..= 17], "volumes", Fixed, Live, [], limit("fleet", "refuse"),
        "Volumes one fleet may mount, its shared volume included (the grammar and the node's NFS server).",
        "Fixed by the NFS export layout.";
    max_command_bytes: u64 = 32768, [32768 ..= 32768], "bytes", Fixed, Live, [], limit("fleet", "refuse"),
        "UTF-8 bytes of a fleet's command, which begins every agent's task.",
        "Fixed by the grammar.";
    max_prompt_bytes: u64 = 32768, [32768 ..= 32768], "bytes", Fixed, Live, [], limit("fleet", "refuse"),
        "UTF-8 bytes of one agent's prompt (its group's prompt, then its own).",
        "Fixed by the grammar.";
    max_app_config_bytes: u64 = 16384, [16384 ..= 16384], "bytes", Fixed, Live, [], limit("fleet", "refuse"),
        "Bytes as JSON of one app's config, or of an inline app's props: every agent of the app gets a copy (the session app's config is checked field by field).",
        "Fixed by the grammar.";
    max_spec_bytes: u64 = 33554432, [33554432 ..= 33554432], "bytes", Fixed, Live, [], limit("fleet", "refuse"),
        "Bytes as JSON of a whole fleet with its groups written out as agents and VMs (what a node stores), and of a fleet file with its YAML aliases written out.",
        "Fixed by the grammar.";
    max_spec_depth: u64 = 64, [64 ..= 64], "levels", Fixed, Live, [], limit("fleet", "refuse"),
        "Nesting of objects and lists in a fleet document (the agent runtime refuses props nested past 128).",
        "Fixed by the grammar.";
    max_runtime_config_bytes: u64 = 268435456, [268435456 ..= 268435456], "bytes", Fixed, Live, [], limit("fleet", "the start fails"),
        "Bytes of the agent runtime configuration a node writes for one start of a fleet (each copy).",
        "Fixed by the runtime's deployment format.";
    max_message_chars: u64 = 16384, [16384 ..= 16384], "characters", Fixed, Live, [], limit("fleet", "refuse"),
        "Characters of one message sent to a fleet's agents (the control plane and the node).",
        "Fixed by the API.";
    max_inline_asset_bytes: u64 = 8388608, [8388608 ..= 8388608], "bytes", Fixed, Live, [], limit("fleet", "refuse"),
        "Bytes of one asset sent inline with a launch; larger ones are uploaded first.",
        "Fixed by the API.";
    max_build_setup_s: u64 = 14400, [14400 ..= 14400], "s", Fixed, Live, [], limit("build", "the build fails"),
        "Seconds an image build's setup script may run.",
        "Fixed by the build service.";
    max_concurrent_builds: u64 = 4, [4 ..= 4], "builds", Fixed, Live, [], limit("org", "429"),
        "Image builds of one tenant in flight at once.",
        "Fixed by the build concurrency cap.";
}
}

/// platform.json keys of earlier releases, each with the key that replaced it: an import
/// reports one still present instead of ignoring it.
pub const RETIRED: &[(&str, &str)] = &[
    ("qualifiedToolTransportMiB", "resources.tool_transport_mib"),
    ("storage.cold.pausedHours", "storage.hot_disk_retention_s"),
    ("storage.cold.endedHours", "storage.hot_disk_retention_s"),
    ("storage.cold.watermarks.pause", "storage.stop_watermark_pct"),
];

/// Keys of earlier releases that nothing replaced, by store name and platform.json path
/// (either may be empty), with why. A store still holding one ignores it; a platform.json
/// still naming one is warned about, never refused.
pub const REMOVED: &[(&str, &str, &str)] = &[
    ("reclaim.pool_margin_mib", "memoryReclaim.poolMarginMiB", RECLAIM),
    ("reclaim.count_unused_reservations", "memoryReclaim.countUnusedReservations", RECLAIM),
    ("reclaim.psi_some_avg10", "memoryReclaim.psiSomeAvg10", RECLAIM),
    ("reclaim.tier1_margin_mib", "memoryReclaim.tier1MarginMiB", RECLAIM),
    ("reclaim.min_gain_mib", "memoryReclaim.minGainMiB", RECLAIM),
    ("reclaim.need_below_mib", "memoryReclaim.needBelowMiB", RECLAIM),
    ("reclaim.idle_return_s", "memoryReclaim.idleReturnS", RECLAIM),
    ("reclaim.peak_window_s", "memoryReclaim.peakWindowS", RECLAIM),
    ("reclaim.escalate_after_s", "memoryReclaim.escalateAfterS", RECLAIM),
    ("reclaim.sustained_escalate_s", "memoryReclaim.sustainedEscalateS", RECLAIM),
    ("reclaim.sustained_squeeze_per_pass", "memoryReclaim.sustainedSqueezePerPass", RECLAIM),
    ("reclaim.squeeze_grace_s", "memoryReclaim.squeezeGraceS", RECLAIM),
    ("reclaim.oom_kill_attempts", "memoryReclaim.oomKillAttempts", RECLAIM),
    ("reclaim.max_tier", "memoryReclaim.maxTier", RECLAIM),
    ("reclaim.max_preemptions_per_pass", "memoryReclaim.maxPreemptionsPerPass", RECLAIM),
    ("reclaim.stats_failures_before_preempt", "memoryReclaim.statsFailuresBeforePreempt", RECLAIM),
    ("reclaim.deflate_hold_s", "memoryReclaim.deflateHoldS", RECLAIM),
    ("reclaim.deflate_step_mib", "memoryReclaim.deflateStepMiB", RECLAIM),
    ("reclaim.deflate_interval_s", "memoryReclaim.deflateIntervalS", RECLAIM),
    ("reclaim.error_repeat_s", "memoryReclaim.errorRepeatS", RECLAIM),
    ("reclaim.burst_hold_max_s", "memoryReclaim.burstHoldMaxS", RECLAIM),
    ("reclaim.psi_trigger_stall_us", "memoryReclaim.psiTriggerStallUs", RECLAIM),
    ("reclaim.psi_trigger_window_us", "memoryReclaim.psiTriggerWindowUs", RECLAIM),
    ("health.starting_budget_s", "health.budgets.starting", HEALTH),
    ("health.stopping_budget_s", "health.budgets.stopping", HEALTH),
    ("health.building_budget_s", "health.budgets.building", HEALTH),
    ("health.input_cost_s", "health.budgets.input_cost_s", HEALTH),
    ("health.reclaimer_stale_min_s", "", HEALTH),
    ("health.queue_wait_warning_s", "", HEALTH),
    ("health.queue_wait_critical_s", "", HEALTH),
    ("health.memory_cap_warning", "", HEALTH),
    ("health.memory_cap_critical", "", HEALTH),
    ("health.throughput_warning", "", HEALTH),
    ("health.throughput_critical", "", HEALTH),
    ("health.model_answer_s", "", "it moved to harness.model_answer_s"),
    ("database.warn_gb", "storage.database.warnGB", HEALTH),
    ("", "health.units", HEALTH),
    ("", "health.slice", HEALTH),
];

/// Memory reclaim went from three tiers to one (crates/driver/RECLAIM.md).
const RECLAIM: &str = "memory reclaim has one tier";
/// The node's health is /healthz and /metrics; alerting is outside the node (docs/health.md).
const HEALTH: &str = "node health is /healthz and /metrics";
