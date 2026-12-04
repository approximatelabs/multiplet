//! Linux cgroup actuation with readback. Does not decide ownership or manufacture RAM.

use multiplet_kernel::fs as kfs;
use crate::edge::{self, mib_or};
use crate::error::{Error, Kind, Result};
use crate::host::{Host, CGROUP_FS};
use crate::model::{cpu_ceiling, cpu_total, cpu_units, cpu_weight, domain_weight, vm_units, vm_limit, Profile, MIB};
use crate::observe::{self, current_mib, vm_handle};
use crate::system::{self, cpulist, cpus};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// A fleet harness's memory.max is HARNESS_CAP_FACTOR times its reservation. The
/// reservation is its protected floor, not its ceiling: agent history grows past it
/// (a cap at the reservation OOM-killed a resumed harness). At stop no harness on a
/// busy node held more than 1.7 times its fleet's agent formula, so four times never
/// limits a normal fleet. With no cap, one harness could take every other harness's
/// unused reservation and have them OOM-killed.
pub const HARNESS_CAP_FACTOR: i64 = 4;

/// Kept above what a harness holds when its cap is written. A smaller reservation (a
/// resize to fewer agents) never sets the cap under the heap, which would have the
/// kernel kill it.
pub const HARNESS_KEEP_MIB: i64 = 256;

fn name(path: &Path) -> String {
    let text = multiplet_disk::exports::text::fsdecode(kfs::normalize(path).as_os_str());
    if text == "." { String::new() } else { text.rsplit('/').next().unwrap_or("").to_owned() }
}

fn mib_bytes(mib: i64) -> Result<String> {
    Ok(mib.checked_mul(MIB).ok_or_else(|| Error::invalid("memory value is out of range"))?.to_string())
}

fn checked_add(left: i64, right: i64) -> Result<i64> {
    left.checked_add(right).ok_or_else(|| Error::invalid("memory value is out of range"))
}

fn sum_i64(values: impl IntoIterator<Item = Result<i64>>) -> Result<i64> {
    values.into_iter().try_fold(0, |total, value| checked_add(total, value?))
}

fn mib_field(value: &Value, key: &str) -> Result<i64> { edge::whole(edge::field(value, key)?) }

/// The memory.max, in MiB, of a harness that reserves `reserved_mib`.
pub fn harness_cap_mib(reserved_mib: i64) -> Result<i64> {
    reserved_mib.checked_mul(HARNESS_CAP_FACTOR).ok_or_else(|| Error::invalid("harness reservation is too large"))
}

/// One entry of `group`'s memory.stat, in bytes; None when unreadable or absent.
pub fn memory_stat(group: &Path, key: &str) -> Option<i64> {
    let text = kfs::read_text(&group.join("memory.stat")).ok()?;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(key) { return fields.next().and_then(|value| value.parse().ok()); }
    }
    None
}

/// Anonymous memory charged to `group` (`anon` in memory.stat), in MiB: what reclaim
/// cannot take back without swap. Unreadable: memory.current (None: unknown).
pub fn anon_mib(group: &Path) -> Result<Option<f64>> {
    match memory_stat(group, "anon") { None => current_mib(group), Some(anon) => Ok(Some(anon as f64 / MIB as f64)) }
}

fn whole_mib(value: f64) -> Result<i64> {
    if value.is_finite() && value >= i64::MIN as f64 && value < i64::MAX as f64 { Ok(value.trunc() as i64) }
    else { Err(Error::invalid("memory value is out of range")) }
}

/// memory.max to write for harness group `group`: its cap, but never under anonymous
/// memory plus HARNESS_KEEP_MIB. Page cache does not count. A slot keeps the clean
/// cache of earlier fleets, which reclaim takes back; counting it would make a reused
/// slot's cap follow every earlier fleet's files.
pub fn harness_max_mib(group: &Path, reserved_mib: i64) -> Result<i64> {
    let cap = harness_cap_mib(reserved_mib)?;
    let held = anon_mib(group)?.unwrap_or(0.0);
    if held == 0.0 { return Ok(cap); }
    Ok(cap.max(whole_mib(held)?.saturating_add(HARNESS_KEEP_MIB)))
}

fn reclaim_bytes(mib: f64) -> Result<i64> {
    if !mib.is_finite() || mib < 0.0 { return Err(Error::invalid("memory value is out of range")); }
    let bytes = mib * MIB as f64;
    if bytes >= i64::MAX as f64 { return Err(Error::invalid("memory value is out of range")); }
    Ok(bytes.trunc() as i64)
}

/// Before `group`'s memory.max is lowered to `cap_mib`: what it holds above that is
/// reclaimed, bounded, so the write does not leave the kernel reclaiming it in the writer.
pub fn lower_cap(group: &Path, cap_mib: i64) -> Result<()> {
    if let Some(held) = current_mib(group)? {
        if held != 0.0 && held > cap_mib as f64 { reclaim(group, reclaim_bytes(held - cap_mib as f64)?, multiplet_config::get().resources.reclaim_write_s)?; }
    }
    Ok(())
}

/// The harness pool. A fleet's harness needs a memory cgroup of its own: its reservation
/// is a protected floor, its cap keeps one harness from taking the others' reservations,
/// and an OOM kills it whole. Removing a memory cgroup makes the kernel move every inode
/// it cached to the parent, and every unmount waits for that. So harness memory cgroups
/// are never removed: each is a slot, `harness/slot-<n>`, that one fleet at a time uses.
/// Processes run in `harness/slot-<n>/<uid>` with no controller of its own. When the
/// harness ends, the group is removed and the slot kept. The pool grows to the most
/// harnesses the node has run at once and never shrinks. An idle slot's percpu stays;
/// the page cache its last fleet left is reclaimed on release and never counts toward
/// the next fleet's cap.
pub const HARNESS_SLOT: &str = "slot-";

fn procs(group: &Path) -> Result<Vec<String>> {
    match kfs::read_text(&group.join("cgroup.procs")).map_err(Error::from) {
        Ok(text) => Ok(text.split_whitespace().map(str::to_owned).collect()),
        Err(error) if error.is(Kind::Io) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Run `body` holding the harness root's directory flock: one placement at a time.
fn in_pool<T>(root: &Path, body: impl FnOnce() -> Result<T>) -> Result<T> {
    use std::os::unix::fs::OpenOptionsExt;
    let handle = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY)
        .open(root).map_err(|error| multiplet_kernel::Error::os(&error, Some(root)))?;
    if let Err(error) = kfs::flock(&handle, libc::LOCK_EX) {
        kfs::close_file(handle)?;
        return Err(error.into());
    }
    let result = body();
    kfs::release(handle)?;
    result
}

fn found(pair: (Option<PathBuf>, Option<PathBuf>)) -> Option<(PathBuf, PathBuf)> {
    match pair { (Some(group), Some(slot)) => Some((group, slot)), _ => None }
}

/// `(group, slot)` of fleet `uid`'s harness, in the first free slot (no group below it
/// and no process) or a new slot. A pre-pool group is only ever its own fleet's.
pub fn harness_place(root: &Path, uid: &str) -> Result<(PathBuf, PathBuf)> {
    let root = kfs::normalize(root);
    let root = root.as_path();
    if let Some(pair) = found(observe::try_harness(root, uid)?) { return Ok(pair); }
    kfs::make_dir(root, 0o777)?;
    in_pool(root, || {
        if let Some(pair) = found(observe::try_harness(root, uid)?) { return Ok(pair); }
        let mut slots: Vec<PathBuf> = children(root)?.into_iter().filter(|slot| name(slot).starts_with(HARNESS_SLOT)).collect();
        slots.sort();
        let mut free = None;
        for slot in &slots {
            if children(slot)?.is_empty() && procs(slot)?.is_empty() { free = Some(slot); break; }
        }
        let slot = match free {
            Some(slot) => slot.clone(),
            None => {
                let names: Vec<String> = slots.iter().map(|slot| name(slot)).collect();
                let fresh = (0u64..).map(|n| format!("{HARNESS_SLOT}{n}")).find(|n| !names.contains(n)).unwrap();
                let slot = root.join(fresh);
                std::fs::create_dir(&slot).map_err(|e| multiplet_kernel::Error::os(&e, Some(&slot)))?;
                slot
            }
        };
        std::fs::create_dir(&slot.join(uid)).map_err(|e| multiplet_kernel::Error::os(&e, Some(&slot.join(uid))))?;
        Ok((slot.join(uid), slot))
    })
}

/// After fleet `uid`'s harness stopped: its group removed and its slot kept, with no
/// protection and no cpuset of its own. False while a process remains. Under the pool's
/// lock, so a placement never takes the slot before its settings are cleared. Then,
/// outside the lock, the page cache left in the slot (`file` in memory.stat) is
/// reclaimed for at most resources.release_reclaim_s. Left charged, the next fleet's slot would
/// count it as held.
pub fn release_harness(root: &Path, uid: &str) -> Result<bool> {
    let root = kfs::normalize(root);
    let root = root.as_path();
    if !root.is_dir() { return Ok(true); }
    use std::ops::ControlFlow::{Break, Continue};
    let release = in_pool(root, || {
        let mut released = false;
        let Some((group, slot)) = found(observe::try_harness(root, uid)?) else { return Ok(Break(true)); };
        if !procs(&group)?.is_empty() { return Ok(Break(false)); }
        if group != slot {
            match std::fs::remove_dir(&group).map_err(|error| Error::from(multiplet_kernel::Error::os(&error, Some(&group)))) {
                Ok(()) => released = true,
                Err(error) if error.kind == Kind::NotFound => {}
                Err(error) if error.is(Kind::Io) => return Ok(Break(false)),
                Err(error) => return Err(error),
            }
        }
        // Written only when set (an idle slot is looked at by every sweep). An empty
        // cpuset is the root's CPUs; a zero-byte write would never reach the kernel.
        for (file, idle) in [("memory.min", "0"), ("cpuset.cpus", "\n")] {
            match kfs::read_text(&slot.join(file)).map_err(Error::from) {
                Ok(text) if text.trim() != idle.trim() => match write_verified(&slot.join(file), idle) {
                    Ok(()) => released = true,
                    Err(error) if error.kind == Kind::NotFound => {}
                    Err(error) => return Err(error),
                },
                Ok(_) => {}
                Err(error) if error.kind == Kind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let cache = if released { memory_stat(&slot, "file").unwrap_or(0) } else { 0 };
        Ok(Continue((slot, cache)))
    })?;
    let (slot, cache) = match release { Break(done) => return Ok(done), Continue(pair) => pair };
    if cache != 0 { reclaim(&slot, cache, multiplet_config::get().resources.release_reclaim_s)?; }
    Ok(true)
}

/// ReclaimNeeded: `Error::mib` is the headroom in MiB. A failure reading memory.max is
/// returned instead of this error.
pub fn reclaim_needed(group: &Path, target: f64, current: f64) -> Error {
    let raw = match kfs::read_text(&group.join("memory.max")).map_err(Error::from) { Ok(raw) => raw, Err(error) => return error };
    let raw = raw.trim();
    let old = if raw == "max" { current } else {
        match raw.parse::<i64>() { Ok(bytes) => bytes as f64 / MIB as f64, Err(_) => return Error::invalid(format!("invalid integer {raw:?}")) }
    };
    let headroom = old - target + 64.0;
    Error::new(Kind::ReclaimNeeded, format!("waiting_reclaim: {} has not returned memory", name(group)))
        .with_mib(if headroom > 1.0 { headroom } else { 1.0 })
}

/// Write, read back, and compare. A cpuset matches as a set of CPU ids.
pub fn write_verified(path: &Path, value: &str) -> Result<()> {
    let path = kfs::normalize(path);
    let path = path.as_path();
    let file = name(path);
    let written = (|| -> Result<String> {
        if (file == "memory.max" || file == "memory.high") && path.starts_with(CGROUP_FS) { crate::writes::bounded_write(path, value, None, multiplet_config::get().resources.limit_write_timeout_s)?; }
        else { std::fs::write(path, value)?; }
        Ok(kfs::read_text(path)?.trim().to_owned())
    })();
    let observed = match written {
        Ok(observed) => observed,
        Err(error) if error.is(Kind::Io) => {
            let mut wrapped = Error::unavailable(format!("resource enforcement unavailable: {file}"));
            wrapped.source = Some(Box::new(error));
            return Err(wrapped);
        }
        Err(error) => return Err(error),
    };
    let expected = value.trim();
    let equal = if file.starts_with("cpuset.") {
        let (mut left, mut right) = (cpus(&observed)?, cpus(expected)?);
        left.sort_unstable(); left.dedup(); right.sort_unstable(); right.dedup();
        left == right
    } else if file == "cgroup.subtree_control" {
        let have: Vec<String> = observed.replace('+', "").split_whitespace().map(str::to_owned).collect();
        expected.split_whitespace().all(|token| have.iter().any(|item| item == token.trim_start_matches('+')))
    } else {
        observed.split_whitespace().eq(expected.split_whitespace())
    };
    if equal { Ok(()) } else { Err(Error::unavailable(format!("resource enforcement readback failed: {file}"))) }
}

/// Ask the kernel to reclaim up to `amount_bytes` from `group`, for at most `timeout`
/// seconds. The write runs in a child killed at the deadline: asked for more than it
/// can give, the kernel may keep retrying instead of failing with EAGAIN. Returns whether the
/// kernel reclaimed all of it; a request it could not fill is EAGAIN. The child writes
/// with one unbuffered `write(2)` — a buffered close swallowed the refusal and every
/// reclaim read as done. Callers that need to know what was freed measure it.
pub fn reclaim(group: &Path, amount_bytes: i64, timeout: f64) -> Result<bool> {
    if amount_bytes <= 0 { return Ok(true); }
    let mut child = crate::writes::launch("reclaim", &group.join("memory.reclaim"), &amount_bytes.to_string(), None)?;
    match child.wait(timeout)? {
        Some(status) => Ok(status == 0),
        None => { child.kill()?; child.wait(f64::INFINITY)?; Ok(false) }
    }
}

static DETACHED: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

/// Poll children retained after their launcher dropped them.
pub(crate) fn reap_detached() {
    DETACHED.lock().unwrap().retain_mut(|child| matches!(child.try_wait(), Ok(None)));
}

/// Keep a child that has not exited so it is reaped by a later launch.
pub(crate) fn retain_detached(mut child: std::process::Child) {
    if !matches!(child.try_wait(), Ok(Some(_))) { DETACHED.lock().unwrap().push(child); }
}

pub fn popen_detached(argv: &[String]) -> Result<i64> {
    use std::process::{Command, Stdio};
    let (program, args) = argv.split_first().ok_or_else(|| Error::invalid("empty command"))?;
    let mut command = Command::new(system::fsencode(program)?);
    command.args(args.iter().map(|arg| system::fsencode(arg)).collect::<Result<Vec<_>>>()?)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    multiplet_kernel::process::child_setup(&mut command, None, true);
    reap_detached();
    let mut child = system::spawn(&mut command)?;
    let pid = child.id();
    if child.try_wait()?.is_none() { DETACHED.lock().unwrap().push(child); }
    Ok(pid as i64)
}

pub fn safe_memory_cap(group: &Path, amount_mib: i64) -> Result<()> {
    let group = kfs::normalize(group);
    let group = group.as_path();
    let Some(current) = current_mib(group)? else {
        return Err(Error::capacity(format!("waiting_reclaim: {} has not returned memory", name(group))));
    };
    if current > amount_mib as f64 {
        // Usually clean page cache left by work that ended: ask for the excess back
        // before giving up (a node restart must not wait on it forever).
        reclaim(group, reclaim_bytes(current - amount_mib as f64)?, multiplet_config::get().resources.reclaim_write_s)?;
        match current_mib(group)? {
            Some(now) if now <= amount_mib as f64 => {}
            other => return Err(reclaim_needed(group, amount_mib as f64, other.unwrap_or(amount_mib as f64))),
        }
    }
    write_verified(&group.join("memory.max"), &mib_bytes(amount_mib)?)?;
    // A cap write and its initial usage sample are not an atomic handoff.
    // Confirm backing after actuation too, before permitting a recipient.
    match current_mib(group)? {
        None => Err(Error::capacity(format!("waiting_reclaim: {} accounting unavailable", name(group)))),
        Some(now) if now > amount_mib as f64 => Err(reclaim_needed(group, amount_mib as f64, now)),
        Some(_) => Ok(()),
    }
}

/// The harness pool's memory.max, in MiB. A fleet's harness reservation is its slot's
/// protected floor and its slot's cap is HARNESS_CAP_FACTOR times that, so the pool
/// holds every slot's cap, plus `extra_mib` (the pool's bookkeeping and the percpu of
/// idle slots), within the workload budget, and never less than the reservations plus
/// `extra_mib`. A pool capped at the reservations alone made every slot cap unreachable:
/// a harness and its command relays one MiB over the fleet's reservation were OOM-killed
/// by the pool, not by their own slot, and a lone fleet could never use its headroom.
/// What harnesses hold above their reservations is not admitted capacity: it comes out
/// of host room, which the reclaimer defends by taking burst back.
pub fn harness_pool_cap_mib(reservations: impl IntoIterator<Item = Result<i64>>, extra_mib: i64, budget_mib: i64) -> Result<i64> {
    let mut caps = extra_mib;
    let mut total = 0;
    for reserved in reservations {
        let reserved = reserved?;
        total = checked_add(total, reserved)?;
        if reserved > 0 { caps = checked_add(caps, harness_cap_mib(reserved)?)?; }
    }
    let floor = checked_add(total, extra_mib)?;
    Ok(caps.min(budget_mib).max(floor))
}

/// Set the VM pool's and the harness pool's memory.max: the VM pool gets the budget less
/// what harnesses reserve (`harness_mib`); the harness pool gets `harness_mib`.
pub fn root_budgets(vm_root: &Path, harness_root: &Path, budget_mib: i64, harness_mib: i64) -> Result<()> {
    root_budgets_capped(vm_root, harness_root, budget_mib, harness_mib, harness_mib)
}

/// `root_budgets` with the harness pool capped at `harness_cap_mib` (at least
/// `harness_mib`, see `harness_pool_cap_mib`) while the VM pool still gets the budget less
/// the reservations `harness_mib`. Lower donors before raising recipients; no instant
/// capacity transfer.
pub fn root_budgets_capped(vm_root: &Path, harness_root: &Path, budget_mib: i64, harness_mib: i64,
                           harness_cap_mib: i64) -> Result<()> {
    let vm_budget = budget_mib.checked_sub(harness_mib).ok_or_else(|| Error::invalid("memory budget is out of range"))?;
    if vm_budget < 0 || harness_mib < 0 {
        return Err(Error::capacity("harness allocations exceed the workload memory budget"));
    }
    let targets = [(vm_root.to_path_buf(), vm_budget), (harness_root.to_path_buf(), harness_cap_mib.max(harness_mib))];
    let mut changes: Vec<(bool, PathBuf, i64)> = Vec::new();
    for (group, target) in targets {
        kfs::make_dir(&group, 0o777)?;
        let limit = group.join("memory.max");
        let raw = if limit.exists() { kfs::read_text(&limit)?.trim().to_owned() } else { "max".to_owned() };
        let old = if raw == "max" { f64::INFINITY } else {
            raw.parse::<i64>().map_err(|_| Error::invalid(format!("invalid integer {raw:?}")))? as f64 / MIB as f64
        };
        changes.push((target as f64 >= old, group, target));
    }
    changes.sort_by_key(|change| change.0);
    for (_, group, target) in changes {
        match safe_memory_cap(&group, target) {
            Err(error) if error.kind == Kind::ReclaimNeeded => {
                // An idle pool keeps kernel residue (dentries, percpu of removed groups)
                // that reclaim may never return: 134 MiB against a 64 MiB harness budget
                // on one node. An empty group is recreated instead; rmdir hands that
                // residue to the parent, outside the workload budget.
                if !recreate_empty(&group)? { return Err(error); }
                safe_memory_cap(&group, target)?;
            }
            other => other?,
        }
        write_verified(&group.join("memory.swap.max"), "0")?;
    }
    Ok(())
}

/// Remove and recreate a group without processes or children.
pub fn recreate_empty(group: &Path) -> Result<bool> {
    let group = kfs::normalize(group);
    let group = group.as_path();
    let removed = (|| -> Result<bool> {
        if !kfs::read_text(&group.join("cgroup.procs"))?.trim().is_empty() { return Ok(false); }
        for entry in crate::observe::entries(group)? { if entry.is_dir() { return Ok(false); } }
        std::fs::remove_dir(group).map_err(|error| multiplet_kernel::Error::os(&error, Some(group)))?;
        Ok(true)
    })();
    match removed {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(error) if error.is(Kind::Io) => return Ok(false),
        Err(error) => return Err(error),
    }
    std::fs::create_dir(&group).map_err(|e| multiplet_kernel::Error::os(&e, Some(&group)))?;
    Ok(true)
}

pub fn initialize(group: &Path, cpu_ids: &[i32], memory_nodes: &[i32]) -> Result<PathBuf> {
    initialize_controls(group, &cpulist(cpu_ids), &cpulist(memory_nodes))
}

fn initialize_controls(group: &Path, cpu_ids: &str, memory_nodes: &str) -> Result<PathBuf> {
    let group = kfs::normalize(group);
    let group = group.as_path();
    kfs::make_dir(group, 0o777)?;
    write_verified(&group.join("cpuset.cpus"), cpu_ids)?;
    write_verified(&group.join("cpuset.mems"), memory_nodes)?;
    write_verified(&group.join("cgroup.subtree_control"), "+cpu +cpuset +memory +pids")?;
    Ok(group.to_path_buf())
}

/// `max(1000, round(ceiling * 100000))` as cpu.max's quota, in microseconds.
fn quota_us(ceiling: f64) -> Result<String> {
    if !ceiling.is_finite() { return Err(Error::control("CPU ceiling must be finite")); }
    let scaled = (ceiling * 100_000.0).round_ties_even();
    let quota = if scaled >= 1000.0 && scaled < i64::MAX as f64 { scaled as i64 } else { 1000 };
    Ok(quota.to_string())
}

fn weight_of(cpus: f64) -> Result<i64> {
    let number = serde_json::Number::from_f64(cpus).ok_or_else(|| Error::control("CPU minimum must be positive and finite"))?;
    domain_weight(cpu_units(number.as_str())?)
}

/// A booting VM may use all its vCPUs and is weighted for them; once ready it returns to
/// its cpuLimit and reservation. At low reservation weight or a tight cpuLimit, kernel
/// init and systemd generators can time out before boot completes. The fleet's own weight
/// is unchanged, so the boost draws only on its siblings.
pub fn cpu(group: &Path, vm: &Value, booting: bool) -> Result<()> {
    let group = kfs::normalize(group);
    let group = group.as_path();
    let ceiling = cpu_ceiling(vm)?;
    let minimum = vm_units(vm)?;
    let limit = vm_limit(minimum, ceiling)?;
    let ceiling = if booting {
        let vcpu = match edge::opt(vm, "vcpu")? {
            Some(vcpu) => edge::finite(vcpu).map_err(|_| Error::control("vcpu must be finite"))?,
            None => 1.0,
        };
        limit.max(vcpu)
    } else { limit };
    write_verified(&group.join("cpu.max"), &format!("{} 100000", quota_us(ceiling)?))?;
    let weight = if booting { weight_of(ceiling)? } else { minimum };
    write_verified(&group.join("cpu.weight"), &weight.to_string())
}

/// (memory.min, memory.high, memory.max) of a VM's group, in MiB.
///
/// The guest can touch at most its grant (the balloon holds the rest), so the group
/// must hold that, the VMM, AND the host page cache of its disk before the kernel may
/// act. Otherwise the host OOM-kills the whole VM where the guest's own OOM killer
/// should have stopped one process. `high` sits just below `max` so reclaim of that
/// cache starts before the hard limit rather than throttling disk writes at grant + overhead.
pub fn vm_limits(vm: &Value) -> Result<(i64, i64, i64)> {
    let cache = mib_or(vm, "pageCacheMiB", 0)?;
    let maximum = checked_add(mib_field(vm, "hostMemoryMiB")?, cache)?;
    let minimum = floor_of(vm)?;
    let high = if cache == 0 { maximum } else { maximum.checked_sub(8.max(cache / 8)).ok_or_else(|| Error::invalid("memory value is out of range"))? };
    Ok((minimum, high, maximum))
}

fn cpu_ids(value: &Value) -> Result<Vec<i32>> {
    let list = value.as_array().ok_or_else(|| Error::invalid("expected CPU ids"))?;
    let mut ids = Vec::with_capacity(list.len());
    for id in list { ids.push(edge::cpu_id(id).ok_or_else(|| Error::invalid("expected CPU ids"))?); }
    Ok(ids)
}

/// Only a VM start boots. Memory grants re-apply this to running VMs, which keep their
/// reservation weight so later recovery verification sees the settled cpu.weight.
pub fn guest(group: &Path, vm: &Value, booting: bool) -> Result<PathBuf> {
    let group = kfs::normalize(group);
    let group = group.as_path();
    kfs::make_dir(group, 0o777)?;
    write_verified(&group.join("cpuset.cpus"), &cpulist(&cpu_ids(edge::field(vm, "cpus")?)?))?;
    let nodes = match edge::opt(vm, "allowedMemoryNodes")? { Some(nodes) => nodes, None => edge::field(vm, "memoryNodes")? };
    write_verified(&group.join("cpuset.mems"), &cpulist(&cpu_ids(nodes)?))?;
    let (minimum, high, maximum) = vm_limits(vm)?;
    write_verified(&group.join("memory.min"), &mib_bytes(minimum)?)?;
    write_verified(&group.join("memory.high"), &mib_bytes(high)?)?;
    safe_memory_cap(group, maximum)?;
    write_verified(&group.join("memory.swap.max"), "0")?;
    write_verified(&group.join("memory.oom.group"), "1")?;
    write_verified(&group.join("pids.max"), "256")?;
    cpu(group, vm, booting)?;
    Ok(group.to_path_buf())
}

pub(crate) fn reserved_harness(records: &Map<String, Value>) -> Result<i64> {
    sum_i64(records.values().map(|record| mib_or(record, "harnessMemoryMiB", 0)))
}

fn floor_of(vm: &Value) -> Result<i64> { checked_add(mib_field(vm, "memoryMiB")?, mib_or(vm, "vmmOverheadMiB", 64)?) }

fn memory_nodes_of(vm: &Value) -> Result<Vec<i32>> {
    if let Some(nodes) = edge::opt(vm, "allowedMemoryNodes")? { return cpu_ids(nodes); }
    match edge::opt(vm, "memoryNodes")? { Some(nodes) => cpu_ids(nodes), None => Ok(Vec::new()) }
}

fn contracted(vm: &Value) -> Result<bool> {
    Ok(match edge::opt(vm, "resourceContract")? { None => false, Some(value) => edge::whole(value).ok() == Some(1) })
}

/// Compile every domain and fleet ancestor from backed child allocations.
pub fn hierarchy(host: &Host, vm_root: &Path, harness_root: &Path, records: &Map<String, Value>, profile: &Profile,
                 memory_nodes: Option<&[i32]>) -> Result<()> {
    let mut node_ids = Vec::new();
    for record in records.values() {
        for vm in vm_records(record)? { node_ids.extend(memory_nodes_of(vm)?); }
    }
    let nodes = if node_ids.is_empty() {
        memory_nodes.filter(|ids| !ids.is_empty()).map(cpulist).unwrap_or_else(|| "0".into())
    } else { cpulist(&node_ids) };
    initialize_controls(vm_root, &cpulist(&profile.worker_cpus), &nodes)?;
    // A fleet harness restoring its agents keeps its burst. Any other group, including
    // one a crashed start left wide, returns to the harness CPUs.
    let mut wide = Vec::new();
    for (uid, record) in records {
        if mib_or(record, "harnessMemoryMiB", 0)? > 0 {
            if let Some(work) = edge::opt(record, "work")? {
                if work.as_str().is_some_and(|text| !text.is_empty()) && bursting_at(&system::path_value(work)?) {
                    wide.push(uid.as_str());
                }
            }
        }
    }
    let widened = burst_cpus(profile);
    let root_cpus = if wide.is_empty() { &profile.harness_cpus } else { &widened };
    initialize_controls(harness_root, &cpulist(root_cpus), &nodes)?;
    harness_root_cpu(harness_root, profile, !wide.is_empty())?;
    let mut guaranteed = 0;
    for record in records.values() {
        for vm in vm_records(record)? { guaranteed = checked_add(guaranteed, floor_of(vm)?)?; }
    }
    let reserved = reserved_harness(records)?;
    write_verified(&vm_root.join("memory.min"), &mib_bytes(guaranteed)?)?;
    write_verified(&harness_root.join("memory.min"), &mib_bytes(reserved)?)?;
    if vm_root.parent() == Some(host.vms_root().as_path()) {
        host.protect(checked_add(guaranteed, reserved)?)?; // the slice passes protection down only up to its own
    }
    let mut groups: Vec<(PathBuf, Vec<&Value>)> = Vec::new();
    for (uid, record) in records {
        let listed = vm_records(record)?;
        for vm in listed {
            if !contracted(vm)? { return Err(Error::capacity("allocation does not match the configured resource profile")); }
            let handle = vm_handle(vm_root, uid, vm)?;
            let group = handle.parent().map(Path::to_path_buf).unwrap_or_default();
            match groups.iter_mut().find(|(path, _)| *path == group) {
                Some((_, machines)) => machines.push(vm),
                None => groups.push((group, vec![vm])),
            }
        }
    }
    // Aggregate domain groups before their fleet children.
    let mut domains: Vec<(PathBuf, Vec<&Value>)> = Vec::new();
    for (group, machines) in &groups {
        let parent = group.parent().map(Path::to_path_buf).unwrap_or_default();
        match domains.iter_mut().find(|(path, _)| *path == parent) {
            Some((_, all)) => all.extend(machines.iter().copied()),
            None => domains.push((parent, machines.clone())),
        }
    }
    for (group, machines) in domains.iter().chain(groups.iter()) {
        let mut ids = Vec::new();
        for vm in machines { ids.extend(cpu_ids(edge::field(vm, "cpus")?)?); }
        initialize_controls(group, &cpulist(&ids), &nodes)?;
        let minimum = sum_i64(machines.iter().map(|vm| floor_of(vm)))?;
        let maximum = sum_i64(machines.iter().map(|vm| checked_add(mib_field(vm, "hostMemoryMiB")?, mib_or(vm, "pageCacheMiB", 0)?)))?;
        write_verified(&group.join("memory.min"), &mib_bytes(minimum)?)?;
        safe_memory_cap(group, maximum)?;
        if groups.iter().any(|(path, _)| path == group) {
            let units = cpu_total(machines.iter().map(|vm| vm_units(vm)))?;
            write_verified(&group.join("cpu.weight"), &domain_weight(units)?.to_string())?;
        }
    }
    for (uid, record) in records {
        let harness_mib = mib_or(record, "harnessMemoryMiB", 0)?;
        if harness_mib <= 0 { continue; }
        let group = harness_place(harness_root, uid)?.1;
        let cpu_ids = if wide.iter().any(|id| *id == uid.as_str()) { &widened } else { &profile.harness_cpus };
        write_verified(&group.join("cpuset.cpus"), &cpulist(cpu_ids))?;
        write_verified(&group.join("cpuset.mems"), &nodes)?;
        // A harness's reservation is its protected floor, not its ceiling: agent history
        // lives on its heap and grows over a run, so it may grow into the harness pool
        // up to its own cap.
        write_verified(&group.join("memory.min"), &mib_bytes(harness_mib)?)?;
        let cap = harness_max_mib(&group, harness_mib)?;
        lower_cap(&group, cap)?;
        write_verified(&group.join("memory.max"), &mib_bytes(cap)?)?;
        write_verified(&group.join("memory.swap.max"), "0")?;
        let weight = match edge::opt(record, "harnessCpu")? { Some(value) => cpu_weight(value)?, None => weight_of(profile.harness_cpu)? };
        write_verified(&group.join("cpu.weight"), &weight.to_string())?;
    }
    Ok(())
}

fn array_field<'a>(record: &'a Value, key: &str) -> Result<&'a [Value]> {
    match edge::opt(record, key)? {
        None => Ok(&[]),
        Some(value) => value.as_array().map(Vec::as_slice).ok_or_else(|| Error::invalid(format!("{key} must be an array"))),
    }
}

pub(crate) fn vm_records(record: &Value) -> Result<impl Iterator<Item = &Value>> {
    Ok(array_field(record, "vms")?.iter().chain(array_field(record, "retiringVms")?))
}

pub fn verify_guest(vm: &Value) -> Result<()> {
    let group = system::path_value(edge::field(vm, "cgroup")?)?;
    let (minimum, high, maximum) = vm_limits(vm)?;
    let weight = vm_units(vm)?;
    let wanted = [("memory.max", maximum.checked_mul(MIB).ok_or_else(|| Error::invalid("memory value is out of range"))?),
                  ("memory.high", high.checked_mul(MIB).ok_or_else(|| Error::invalid("memory value is out of range"))?),
                  ("memory.min", minimum.checked_mul(MIB).ok_or_else(|| Error::invalid("memory value is out of range"))?),
                  ("memory.swap.max", 0), ("memory.oom.group", 1), ("cpu.weight", weight)];
    for (key, value) in wanted {
        let text = kfs::read_text(&group.join(key))?;
        let observed = text.trim().parse::<i64>().map_err(|_| Error::invalid(format!("invalid integer {text:?}")))?;
        if observed != value { return Err(Error::control(format!("resource settings changed before acknowledgment: {key}"))); }
    }
    let text = kfs::read_text(&group.join("cpu.max"))?;
    let quota = quota_us(vm_limit(weight, cpu_ceiling(vm)?)?)?;
    if text.split_whitespace().ne([quota.as_str(), "100000"]) {
        return Err(Error::control("resource settings changed before acknowledgment: cpu.max"));
    }
    let mut effective = cpus(&kfs::read_text(&group.join("cpuset.cpus.effective"))?)?;
    let mut wanted = cpu_ids(edge::field(vm, "cpus")?)?;
    effective.sort_unstable(); effective.dedup(); wanted.sort_unstable(); wanted.dedup();
    if effective != wanted { return Err(Error::capacity("degraded_capacity: effective VM CPU set changed")); }
    Ok(())
}

// The harness start burst, until resume comes from checkpoints. A resume replays every
// agent's journal, pure CPU per worker, while the harness cgroup is normally pinned to
// the harness CPUs. While a fleet's harness restores its agents, its group and the harness
// root may also use the worker CPUs, then return to the harness CPUs. VMs boot on those CPUs at the same
// time, so the burst shares them by weight: the harness root weighs HARNESS_BURST_WEIGHT
// against the VM pool's 100. Inference CPUs are never included.
pub const HARNESS_ROOT_WEIGHT: i64 = 100;
pub const HARNESS_BURST_WEIGHT: i64 = 50;

/// CPUs a fleet harness may use while it restores: harness and worker CPUs, never
/// inference CPUs.
pub fn burst_cpus(profile: &Profile) -> Vec<i32> {
    let mut all: Vec<i32> = profile.harness_cpus.iter().chain(&profile.worker_cpus).copied()
        .filter(|cpu| !profile.inference_cpus.contains(cpu)).collect();
    all.sort_unstable();
    all.dedup();
    all
}

/// Whether `work`'s harness start is bursting now: the start its record's `harness.burst`
/// names still lives. Any other wide group returns to the harness CPUs on the next
/// hierarchy apply.
pub fn bursting(work: Option<&str>) -> bool {
    let Some(work) = work.filter(|work| !work.is_empty()) else { return false };
    bursting_at(Path::new(work))
}

fn bursting_at(work: &Path) -> bool {
    let held = crate::harness_record::read(work).ok().and_then(|held| held.burst).and_then(|burst| burst.process);
    held.is_some_and(|process| process.alive())
}

/// The harness root's cpuset and weight: widened while any fleet bursts.
pub fn harness_root_cpu(harness_root: &Path, profile: &Profile, wide: bool) -> Result<()> {
    let harness_root = kfs::normalize(harness_root);
    let harness_root = harness_root.as_path();
    let cpus = if wide { burst_cpus(profile) } else { profile.harness_cpus.clone() };
    write_verified(&harness_root.join("cpuset.cpus"), &cpulist(&cpus))?;
    write_verified(&harness_root.join("cpu.weight"), &(if wide { HARNESS_BURST_WEIGHT } else { HARNESS_ROOT_WEIGHT }).to_string())
}

fn children(root: &Path) -> Result<Vec<PathBuf>> { observe::subgroups(root) }

/// CPUs the group's own cpuset.cpus names. None means it follows its parent.
fn requested(group: &Path) -> Result<Vec<i32>> {
    match kfs::read_text(&group.join("cpuset.cpus")).map_err(Error::from) {
        Ok(text) => cpus(&text),
        Err(error) if error.is(Kind::Io) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Widen fleet `uid`'s harness slot (and the root) to burst_cpus. A sibling without a
/// cpuset of its own would inherit the wider root, so it is pinned first.
pub fn burst_harness(harness_root: &Path, uid: &str, profile: &Profile) -> Result<()> {
    let harness_root = kfs::normalize(harness_root);
    let harness_root = harness_root.as_path();
    let Some(slot) = observe::try_harness(harness_root, uid)?.1 else { return Ok(()); };
    for child in children(harness_root)? {
        if child != slot && requested(&child)?.is_empty() {
            write_verified(&child.join("cpuset.cpus"), &cpulist(&profile.harness_cpus))?;
        }
    }
    harness_root_cpu(harness_root, profile, true)?;
    write_verified(&slot.join("cpuset.cpus"), &cpulist(&burst_cpus(profile)))
}

/// Return fleet `uid`'s harness slot to the harness CPUs. The root follows once no
/// fleet's slot is wider.
pub fn settle_harness(harness_root: &Path, uid: &str, profile: &Profile) -> Result<()> {
    let harness_root = kfs::normalize(harness_root);
    let harness_root = harness_root.as_path();
    if let Some(slot) = observe::try_harness(harness_root, uid)?.1 {
        write_verified(&slot.join("cpuset.cpus"), &cpulist(&profile.harness_cpus))?;
    }
    let mut wide = false;
    for child in children(harness_root)? {
        if requested(&child)?.iter().any(|cpu| !profile.harness_cpus.contains(cpu)) { wide = true; break; }
    }
    harness_root_cpu(harness_root, profile, wide)
}
