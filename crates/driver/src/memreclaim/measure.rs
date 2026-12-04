//! Measurement: cgroup and host memory, and every VM's records and balloon.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};


use crate::memreclaim::deps::Env;
use crate::memreclaim::errors::{ErrorKind, Error, Result};

/// A count of bytes (or kB, ``shift`` 10) in MiB.
pub fn mib(bytes: i64, shift: u32) -> f64 {
    bytes as f64 / (1u64 << (20 - shift)) as f64
}

/// A kernel file's decimal number.
pub fn decimal(text: &str) -> Option<i64> {
    text.trim().parse().ok()
}
use crate::memreclaim::system::{read_text, vm_overhead_mib};
use crate::memreclaim::views::{VMView, ViewRef, MIB};

/// Parses whitespace-separated key-value pairs; every line must have exactly two tokens.
fn pairs(text: &str) -> Option<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    for line in text.lines() {
        let parts = line.split_whitespace().collect::<Vec<_>>();
        if parts.len() != 2 {
            return None; // InvalidValue
        }
        found.insert(parts[0].to_string(), parts[1].to_string());
    }
    Some(found)
}

/// Non-reclaimable memory charged to a cgroup, in MiB (None if unreadable).
///
/// Guest RAM is the VMM's anonymous mapping, so it shows as ``anon``. Not
/// ``memory.current``: that also counts host page cache of the VM's disk
/// writes (cache_type Writeback), which the host reclaims on its own; the
/// bench measured ~270 MiB of it on a guest that had written a 600 MiB file.
/// Close to placement.resident_by_node (anon, shmem and unreclaimable kernel
/// memory), but from memory.stat rather than per-node memory.numa_stat.
pub fn cgroup_mib(path: &Path) -> Result<Option<f64>> {
    let bytes = || -> Option<i64> {
        let stat = pairs(&read_text(&path.join("memory.stat")).ok()?)?;
        let entry = |key: &str| stat.get(key).map_or(Some(0), |n| decimal(n));
        let kernel = if stat.contains_key("kernel") {
            entry("kernel")?
        } else {
            entry("kernel_stack")? + entry("pagetables")? + entry("slab_unreclaimable")?
        };
        Some(entry("anon")? + entry("shmem")? + kernel)
    };
    Ok(bytes().map(|n| mib(n, 0)))
}

/// ``(pool, outer)``: MiB left for non-reclaimable memory under the VM pool's
/// own memory.max, and under the tightest memory.max of its ancestors up to the
/// cgroup root (multiplet-host.service, multiplet.slice). Each is None when
/// uncapped or unreadable (then only MemAvailable counts).
///
/// The pool alone is not enough: on one node multiplet.slice OOM-killed VMs at its
/// own cap while the pool sat below its own. They are kept apart because they hold
/// different things: the pool only the VMs, the slice the harnesses and services too.
pub fn cap_rooms(root: &Path) -> Result<(Option<f64>, Option<f64>)> {
    let mut pool = None;
    let mut outer: Option<f64> = None;
    for (depth, group) in crate::memreclaim::system::ancestors(root).enumerate() {
        let raw = match read_text(&group.join("memory.max")) {
            Ok(text) => text.trim().to_string(),
            Err(error) if error.kind == ErrorKind::Os => {
                if depth == 0 {
                    return Ok((None, None));
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        if raw == "max" {
            continue;
        }
        let Some(used) = cgroup_mib(&group)? else { continue };
        let left = mib(decimal(&raw).ok_or_else(|| Error::value(format!("invalid memory.max: {raw}")))?, 0) - used;
        if depth == 0 {
            pool = Some(left);
        } else {
            outer = Some(match outer {
                None => left,
                Some(least) => if left < least { left } else { least },
            });
        }
    }
    Ok((pool, outer))
}

/// The tightest of cap_rooms (None: no cap).
pub fn fleet_cap_headroom_mib(root: &Path) -> Result<Option<f64>> {
    let (pool, outer) = cap_rooms(root)?;
    Ok(match (pool, outer) {
        (Some(pool), Some(outer)) => Some(if outer < pool { outer } else { pool }),
        (pool, outer) => pool.or(outer),
    })
}

pub fn meminfo_available_mib(path: &Path) -> Result<f64> {
    let text = read_text(path)?;
    for line in text.lines() {
        if line.starts_with("MemAvailable:") {
            let parts = line.split_whitespace().collect::<Vec<_>>();
            let value = parts.get(1).ok_or_else(|| Error::index("malformed MemAvailable line"))?;
            return decimal(value).map(|n| mib(n, 10)).ok_or_else(|| Error::value(format!("invalid MemAvailable: {value}")));
        }
    }
    Err(Error::control("MemAvailable missing from /proc/meminfo"))
}

/// A group's memory.stat as ``{key: bytes}``; None when unreadable.
pub fn stat(group: &Path) -> Option<indexmap::IndexMap<String, i64>> {
    let text = read_text(&group.join("memory.stat")).ok()?;
    let mut found = indexmap::IndexMap::new();
    for line in text.lines() {
        let parts = line.split_whitespace().collect::<Vec<_>>();
        if parts.len() != 2 {
            return None;
        }
        found.insert(parts[0].to_string(), decimal(parts[1])?);
    }
    Some(found)
}

/// Page cache that memory.min protects, in MiB: MemAvailable counts it, but the
/// kernel will not reclaim it. Per top-level cgroup with a memory.min (the slice
/// passes protection down only up to its own), the file pages beyond what its use
/// above memory.min could give back.
///
/// On a test node the host OOM killer fired at 6.4 GiB "available", above the
/// 6.0 GiB floor: 6.2 GiB of it was cache under multiplet.slice's memory.min.
pub fn protected_cache_mib(cgroup_fs: &Path) -> Result<f64> {
    use std::ffi::{CStr, CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    let root = crate::memreclaim::system::posix_path(cgroup_fs);
    let path = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| Error::value("scandir: embedded null character in path"))?;
    // Exhaust and close the directory stream up front because std::fs::ReadDir's
    // destructor can panic on a failed closedir.
    let directory = unsafe { libc::opendir(path.as_ptr()) };
    if directory.is_null() { return Ok(0.0); }
    let mut paths = Vec::new();
    let failed = loop {
        unsafe { *libc::__errno_location() = 0; }
        let entry = unsafe { libc::readdir64(directory) };
        if entry.is_null() { break unsafe { *libc::__errno_location() != 0 }; }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if !matches!(name, b"." | b"..") { paths.push(root.join(OsStr::from_bytes(name))); }
    };
    unsafe { libc::closedir(directory); }
    if failed { return Ok(0.0); }
    let groups: Vec<_> = paths.into_iter().filter(|p|p.join("memory.min").exists()).collect();
    let mut protected = 0.0;
    for group in groups {
        if let Some((file, slack)) = slice_protection(&group)? {
            protected += f64::max(0.0, file - slack);
        }
    }
    Ok(protected)
}

/// ``(file_mib, slack_mib)`` of a group with a memory.min: its page cache and how
/// far its use is above its memory.min (the cache it holds beyond ``slack`` is
/// protected). None without a memory.min or when unreadable.
pub fn slice_protection(group: &Path) -> Result<Option<(f64, f64)>> {
    let number = |name: &str| decimal(&read_text(&group.join(name)).ok()?);
    let Some(minimum) = number("memory.min") else { return Ok(None) };
    let Some(current) = number("memory.current") else { return Ok(None) };
    if minimum == 0 { return Ok(None); }
    let Some(stat) = stat(group).filter(|s| !s.is_empty()) else { return Ok(None) };
    let file = stat.get("file").copied().unwrap_or_default();
    Ok(Some((mib(file, 0), mib((current - minimum).max(0), 0))))
}

/// ``(available, protected)``: MemAvailable less the page cache memory.min
/// protects, and that cache (HostView.available_mib, protected_mib).
pub fn host_available_mib(meminfo: &Path, cgroup_fs: &Path) -> Result<(f64, f64)> {
    let protected = protected_cache_mib(cgroup_fs)?;
    Ok((f64::max(0.0, meminfo_available_mib(meminfo)? - protected), protected))
}

/// ``for i, item in pool.map(work, items)`` on at most 32 threads.
pub(crate) fn parallel<T: Sync>(items: &[T], work: &(dyn Fn(&T) -> Result<()> + Sync)) -> Result<()> {
    parallel_with_shutdown(items, work, || {})
}

fn parallel_with_shutdown<T: Sync>(
    items: &[T], work: &(dyn Fn(&T) -> Result<()> + Sync), shutdown: impl FnOnce(),
) -> Result<()> {
    use std::collections::VecDeque;
    use std::sync::{mpsc, Mutex};

    let (jobs, replies): (VecDeque<_>, Vec<_>) = items.iter().map(|item| {
        let (sender, reply) = mpsc::channel();
        ((item, sender), reply)
    }).unzip();
    let pending = Mutex::new(jobs);
    std::thread::scope(|scope| {
        let result = (|| {
            for _ in 0..items.len().min(32) {
                std::thread::Builder::new().spawn_scoped(scope, || loop {
                    let job = pending.lock().unwrap().pop_front();
                    let Some((item, sender)) = job else { break };
                    let _ = sender.send(work(item));
                }).map_err(|error| Error::io(&error, None))?;
            }
            for reply in replies {
                reply.recv().map_err(|_| Error::other("Runtime", "memory worker exited"))??;
            }
            Ok(())
        })();
        pending.lock().unwrap().clear();
        shutdown();
        result
    })
}

/// Every VM on the node, with guarantees, residency and balloon state.
///
/// Reads only the host's own records: the resource ledger (one entry per placed
/// fleet), each fleet's runtime/{placement,network,applied-spec}.json and each VM's
/// process/incarnation/memory.json.
pub fn inventory(env: &Env, config: &crate::memreclaim::Config, cgroup_root: &Path) -> Result<Vec<ViewRef>> {
    let host_root = crate::memreclaim::system::host_root(config)?;
    let registry: BTreeMap<_, _> = resources::ledger::allocations(&host_root).map_err(crate::memreclaim::runtime::resource_err)?.into_iter().collect();
    // A record without its own vmmOverheadMiB is charged placement's figure.
    let overhead = vm_overhead_mib();
    let mut views = Vec::new();
    for (uid, allocation) in registry {
        // One malformed record (or fleet file) costs that fleet this pass, not every fleet.
        let fleet = Allocation::active(allocation).and_then(|allocation| match allocation {
            Some(allocation) => fleet_inventory(&uid, allocation, cgroup_root, overhead),
            None => Ok(Vec::new()),
        });
        match fleet {
            Ok(fleet) => views.extend(fleet),
            Err(error) => eprintln!("memreclaim: skipping fleet {uid}: {error}"),
        }
    }
    // One VMM request per bursting VM, in parallel, to keep pass latency low at scale.
    let asking: Vec<ViewRef> = views
        .iter()
        .filter(|view| {
            let v = view.get();
            v.preemptible() && v.alive && v.socket.as_ref().is_some_and(|s| !s.as_os_str().is_empty())
        })
        .cloned()
        .collect();
    parallel(&asking, &|view: &ViewRef| read_balloon(env, view))?;
    // Then what each VM holds, read after its VMM answered: read before a slow VMM, a
    // guest that grew meanwhile was counted at its old size.
    for view in &views {
        let mut v = view.get();
        let group = v.cgroup.clone().unwrap_or_default();
        v.resident_mib = if v.alive { cgroup_mib(&group)? } else { Some(0.0) };
    }
    Ok(views)
}

/// What the VMM reports of its balloon and guest (GET /balloon/statistics).
#[derive(serde::Deserialize)]
struct BalloonStats {
    target_mib: Option<i64>,
    actual_mib: Option<i64>,
    /// Bytes.
    available_memory: Option<f64>,
    total_memory: Option<f64>,
    oom_kill: Option<i64>,
}

/// Fill ``view``'s balloon and guest figures from its VMM (one HTTP request).
pub fn read_balloon(env: &Env, view: &ViewRef) -> Result<()> {
    let filled = (|| -> Result<()> {
        let socket = view.get().socket.clone().unwrap_or_default();
        let stats: BalloonStats = crate::memreclaim::firecracker::firecracker(env.vmm.as_ref(), &socket, crate::memreclaim::firecracker::BalloonRequest::Statistics, None)?;
        let mut v = view.get();
        v.balloon_target_mib = stats.target_mib;
        v.balloon_actual_mib = stats.actual_mib;
        v.guest_available_mib = stats.available_memory.map(|bytes| bytes / MIB as f64);
        v.guest_total_mib = stats.total_memory.map(|bytes| bytes / MIB as f64);
        v.guest_oom_kills = stats.oom_kill;
        Ok(())
    })();
    match filled {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.kind, ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld) => {
            // The VMM refused the request (4xx, e.g. no balloon device): a
            // definite "no working balloon", left as None. A 5xx is transient.
            if error.status.is_none_or(|status| status >= 500) {
                view.get().stats_failed = true;
            }
            Ok(())
        }
        Err(error) if matches!(error.kind, ErrorKind::Os | ErrorKind::Value) => {
            // Timeout, refused socket or a garbled answer: unknown this pass.
            view.get().stats_failed = true;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// A fleet's entry in the resource ledger.
#[derive(Clone, serde::Deserialize)]
pub struct Allocation {
    pub work: PathBuf,
    #[serde(default)]
    pub vms: Vec<resources::vms::VmSpec>,
    #[serde(rename = "retiringVms", default)]
    pub retiring_vms: Vec<resources::vms::VmSpec>,
}
impl Allocation {
    fn active(row: serde_json::Value) -> Result<Option<Self>> {
        use serde::Deserialize;
        let invalid = |e: serde_json::Error| Error::value(format!("allocation: {e}"));
        if row.get("networkPending").map(bool::deserialize).transpose().map_err(invalid)?.unwrap_or(false) {
            return Ok(None);
        }
        serde_json::from_value(row).map(Some).map_err(invalid)
    }
}
#[derive(serde::Deserialize)]
struct AppliedAgent {
    id: String,
    #[serde(default)]
    vm: Option<String>,
}
#[derive(serde::Deserialize, Default)]
struct Applied {
    #[serde(default)]
    agents: Vec<AppliedAgent>,
}
/// A record file read as `T`; absent, null or unreadable as T's default (a torn or foreign
/// record must not stop the reclaimer: it sees that VM as unplaced or unbound).
fn record<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match crate::memreclaim::system::read_json::<T>(path) {
        Ok(found) => found.unwrap_or_default(),
        Err(error) => {
            eprintln!("memreclaim: {}: unreadable, taken as empty: {error}", path.display());
            T::default()
        }
    }
}

/// A fleet's VMs from its records (``inventory`` adds what they hold).
pub fn fleet_inventory(uid: &str, allocation: Allocation, cgroup_root: &Path, overhead: f64) -> Result<Vec<ViewRef>> {
    let work = &allocation.work;
    let blocked = nodecore::recovery::read_gates(&work).map_err(hostbase::errors::Error::from)?.blocked_vms;
    let fleet_running = crate::memreclaim::runtime::fleet_running(&work)?;
    // The fleet's network section (an unreadable one: no addresses, as a missing file was).
    let addresses: BTreeMap<String, resources::vms::Address> = network::record::read(&work).ok()
        .and_then(|n| n.addresses.into_iter().map(|(id, a)| {
            let share = a.share.map(|p| p.into_os_string().into_string()).transpose().ok()?;
            Some((id, resources::vms::Address { ip: a.ip?.to_string(), gateway: a.gateway?.to_string(), mac: a.mac?, tap: a.tap?, share }))
        }).collect::<Option<_>>()).unwrap_or_default();
    let mut bound: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for agent in record::<Applied>(&work.join("runtime/applied-spec.json")).agents {
        if let Some(vm) = agent.vm.filter(|vm| !vm.is_empty()) {
            bound.entry(vm).or_default().push(agent.id);
        }
    }
    let mut views = Vec::new();
    for vm in allocation.vms.into_iter().chain(allocation.retiring_vms) {
        // A record that cannot be read must not stop the reclaimer: it sees that VM as unbound.
        let held = resources::vms::record::read(&work, &vm.id).unwrap_or_else(|error| {
            eprintln!("memreclaim: VM {}: its record is unreadable, taken as empty: {error}", vm.id);
            Default::default()
        });
        let running = held.alive();
        let identity = held.process.clone();
        let booted = held.incarnation.as_ref().map(|i| i.cgroup.clone());
        let group = match vm.cgroup.clone().filter(|g| !g.is_empty()).or_else(|| booted.filter(|g| !g.is_empty())) {
            Some(group) => PathBuf::from(group),
            None => crate::memreclaim::system::posix_path(&cgroup_root.join(uid).join(&vm.id)),
        };
        // Written about another VMM, a reclaim asked of it is not this one's:
        // for_vmm drops it.
        let state = match crate::memreclaim::system::read_json::<crate::memreclaim::state::VmState>(&work.join("vms").join(&vm.id).join("memory.json")) {
            Ok(state) => state.unwrap_or_default(),
            // Written without fsync: a torn sample. A pending reclaim or count it
            // held is lost, so say so.
            Err(error) if error.kind == ErrorKind::Value => {
                eprintln!("memreclaim: VM {}: its reclaim state is unreadable and starts afresh (a pending reclaim and counters it held are dropped): {}", vm.id, error);
                Default::default()
            }
            Err(error) => return Err(error),
        }
        .for_vmm(identity.as_ref());
        let mut view = VMView::new(uid, &vm.id, vm.memory_mib, vm.memory_limit_mib.unwrap_or(vm.memory_mib));
        view.overhead_mib = vm.rest.get("vmmOverheadMiB").and_then(serde_json::Value::as_f64).unwrap_or(overhead);
        view.alive = running;
        view.running = fleet_running && !blocked.contains(&vm.id);
        view.agents = bound.get(&vm.id).cloned().unwrap_or_default();
        view.state = state;
        view.process_identity = identity;
        view.work = Some(work.clone());
        view.socket = held.incarnation.and_then(|i| i.boot).map(|boot| PathBuf::from(boot.socket));
        view.address = addresses.get(&vm.id).cloned();
        view.plan = Some(vm);
        view.cgroup = Some(group);
        views.push(ViewRef::new(view));
    }
    Ok(views)
}

#[cfg(test)]
mod reclaim_measure_tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::{Barrier, Condvar, Mutex};

    #[test]
    fn a_pending_network_lease_defers_vm_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut row = serde_json::json!({"work": dir.path(), "networkPending": true, "vms": [{"id": "vm1"}]});
        assert!(Allocation::active(row.clone()).unwrap().is_none());
        row["networkPending"] = false.into();
        let err = Allocation::active(row).err().unwrap();
        assert!(err.kind == crate::memreclaim::errors::ErrorKind::Value && err.text.contains("memoryMiB"));
    }

    #[test]
    fn queued_effects_cancelled_on_ordered_failure() {
        let items: Vec<usize> = (0..80).collect();
        let started = Barrier::new(2);
        let released = (Mutex::new(false), Condvar::new());
        let last_ran = std::sync::atomic::AtomicBool::new(false);
        let error = parallel_with_shutdown(&items, &|&i| {
            if i < 2 { started.wait(); }
            if i == 0 { return Err(Error::type_error("bad PATCH")); }
            if i == 79 { last_ran.store(true, Ordering::SeqCst); }
            drop(released.1.wait_while(released.0.lock().unwrap(), |open| !*open).unwrap());
            Ok(())
        }, || {
            *released.0.lock().unwrap() = true;
            released.1.notify_all();
        }).unwrap_err();
        assert_eq!(error.class, "InvalidType");
        assert_eq!(error.text, "bad PATCH");
        assert!(!last_ran.load(Ordering::SeqCst));
    }
}
