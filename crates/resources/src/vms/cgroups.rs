//! The node's cgroup tree.
//!
//! multiplet.slice caps the budget. multiplet-host.service owns the delegated tree
//! under it: daemon, vm-pool, harness, services, nfs, and bulk. Harnesses stay
//! outside the VM pool cap. A group this node removes does not carry its own memory
//! controller, except a VM group, whose removal moves only the handful of inodes
//! the VMM wrote.

use std::os::unix::fs::MetadataExt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::vms::errors::{self, Error, Result};
use crate::vms::peers::Peers;
use crate::vms::model::VmSpec;
use crate::vms::peers::{self, Profile};
use crate::vms::system;

pub const CGROUP_FS: &str = "/sys/fs/cgroup";
pub const MIB: i64 = 1024 * 1024;

pub const OOM_SCORE_VM: i64 = 100;
pub const OOM_SCORE_VM_BURSTING: i64 = 600;
pub const OOM_SCORE_HARNESS: i64 = -500;

pub const BULK_CPU_WEIGHT: i64 = 20;
pub const NFS_TASKS_MAX: i64 = 8192;
pub const NFS_CPU_SHARE: i64 = 4;
pub const NFS_CPU_FLOOR: i64 = 2;
pub const CPU_PERIOD_US: i64 = 100_000;

pub fn slice() -> PathBuf {
    PathBuf::from(CGROUP_FS).join("multiplet.slice")
}
pub fn root() -> PathBuf {
    slice().join("multiplet-host.service")
}
pub fn daemon_cg() -> PathBuf {
    root().join("daemon")
}
pub fn cg() -> PathBuf {
    root().join("vm-pool")
}
pub fn harness_cg() -> PathBuf {
    root().join("harness")
}
pub fn services_cg() -> PathBuf {
    root().join("services")
}
pub fn nfs_cg() -> PathBuf {
    root().join("nfs")
}
pub fn bulk_cg() -> PathBuf {
    root().join("bulk")
}

/// OOM score for a VM `over_mib` above its guarantee. Within the guarantee the
/// score stays at [`OOM_SCORE_VM`]. Above it the score climbs from
/// [`OOM_SCORE_VM_BURSTING`] to 1000, in steps of 50.
pub fn oom_score_vm(over_mib: f64, burst_mib: f64) -> i64 {
    if burst_mib <= 0.0 || over_mib < 16.0 {
        return OOM_SCORE_VM;
    }
    let share = (over_mib / burst_mib).min(1.0);
    (OOM_SCORE_VM_BURSTING + 50 * round_half_even(8.0 * share)).min(1000)
}

fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let fraction = value - floor;
    let even_down = floor as i64;
    if fraction > 0.5 || (fraction == 0.5 && even_down % 2 != 0) {
        even_down + 1
    } else {
        even_down
    }
}

/// Best-effort. An unprivileged test, or a process that already exited, leaves the score unchanged.
pub fn set_oom_score(pid: i64, score: i64) {
    let _ = multiplet_kernel::fs::write(Path::new(&format!("/proc/{pid}/oom_score_adj")), &score.to_string());
}

fn host_reserve() -> Result<i64> {
    i64::try_from(multiplet_config::get().resources.host_reserve_mib).map_err(|_| Error::invalid("host reserve does not fit"))
}

pub fn services_cap_mib() -> Result<i64> {
    Ok(host_reserve()? >> 1)
}

/// multiplet.slice MemoryMax. None when the platform has no workload pool.
/// An explicit multipletMemoryMiB must still hold the pool and the services cap.
pub fn budget_mib(config: &crate::vms::model::Platform) -> Result<Option<i64>> {
    let Some(pool) = config.capacity.as_ref().and_then(|c| c.memory_mib).filter(|n| *n != 0) else {
        return Ok(None);
    };
    let reserve = host_reserve()?;
    let budget = match config.multiplet_memory_mib.filter(|n| *n != 0) {
        Some(given) => given,
        None => pool.checked_add(reserve).ok_or_else(|| Error::invalid("memory budget overflow"))?,
    };
    let services = services_cap_mib()?;
    let floor = pool.checked_add(services).ok_or_else(|| Error::invalid("memory budget overflow"))?;
    if budget < floor {
        return Err(Error::control(format!(
            "multipletMemoryMiB {budget} is below capacity.memoryMiB {pool} plus the services' cap {services}"
        )));
    }
    Ok(Some(budget))
}

/// (memory.high, memory.max) in MiB for the daemon and for every fleet's NFS server.
pub fn reserve_limits_mib(reserve: i64) -> (i64, i64) {
    ((reserve >> 3).max(1024), (reserve >> 2).max(2048))
}

fn mib_bytes(mib: i64) -> String {
    (i128::from(mib) * i128::from(MIB)).to_string()
}

fn read_bytes_count(path: &Path) -> Result<Option<i128>> {
    match multiplet_kernel::fs::read_text(path) {
        Ok(text) => Ok(text.trim().parse().ok()),
        Err(error) if error.is_os() => Ok(None),
        Err(error) => Err(error),
    }
}

/// memory.high always. memory.max only when the group is already at or below it.
pub fn cap_total(group: &Path, high_mib: i64, max_mib: i64) -> Result<()> {
    multiplet_kernel::fs::write(&group.join("memory.high"), &mib_bytes(high_mib))?;
    let max_bytes = i128::from(max_mib) * i128::from(MIB);
    match read_bytes_count(&group.join("memory.current"))? {
        Some(current) if current <= max_bytes => multiplet_kernel::fs::write(&group.join("memory.max"), &max_bytes.to_string())?,
        current => eprintln!(
            "{}: memory.max {max_mib} MiB deferred, usage {} bytes",
            group.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            current.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into())
        ),
    }
    multiplet_kernel::fs::write(&group.join("memory.swap.max"), "0")
}

pub fn prepare_root(control_cpus: Option<&[i64]>, reserve_mib: Option<i64>) -> Result<()> {
    let root = root();
    if !root.is_dir() {
        return Err(Error::control(format!(
            "{} is missing: multiplet-host must run in multiplet.slice with Delegate=yes; re-run install.sh",
            root.display()
        )));
    }
    multiplet_kernel::fs::write(&root.join("cgroup.subtree_control"), "+cpu +cpuset +memory +pids")?;
    let daemon = daemon_cg();
    multiplet_kernel::fs::make_dir(&daemon, 0o777)?;
    if let Some(cpus) = control_cpus.filter(|cpus| !cpus.is_empty()) {
        multiplet_kernel::fs::write(&daemon.join("cpuset.cpus"), &system::cpulist(cpus))?;
    }
    multiplet_kernel::fs::write(&daemon.join("cpu.weight"), "1000")?;
    if let Some(reserve) = reserve_mib.filter(|n| *n != 0) {
        let (high, max) = reserve_limits_mib(reserve);
        cap_total(&daemon, high, max)?;
    }
    Ok(())
}

/// memory.min of the slice and of multiplet-host.service, through systemd.
pub fn protect(minimum_mib: i64) -> Result<()> {
    let target = i128::from(minimum_mib) * i128::from(MIB);
    for group in [slice(), root()] {
        let unit = group.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        match read_bytes_count(&group.join("memory.min")) {
            Ok(Some(current)) if current == target => continue,
            Ok(_) => {}
            Err(error) if error.is_os() => {}
            Err(error) => return Err(error),
        }
        let argv = ["systemctl".into(), "set-property".into(), "--runtime".into(), unit.clone(), format!("MemoryMin={target}")];
        let (code, _, stderr) = system::run_status(&argv, 30.0, true)?;
        if code != 0 {
            return Err(errors::unavailable(format!("resource enforcement unavailable: {unit} MemoryMin: {}", stderr.trim())));
        }
    }
    Ok(())
}

pub fn cap_fleet_root<H: Peers>(h: &H, capacity_mib: Option<i64>, cpus: Option<&[i64]>, mems: Option<&[i64]>) -> Result<()> {
    let Some(capacity_mib) = capacity_mib else { return Ok(()) };
    let cg = cg();
    multiplet_kernel::fs::make_dir(&cg, 0o777)?;
    if let Some(cpus) = cpus.filter(|c| !c.is_empty()) {
        multiplet_kernel::fs::write(&cg.join("cpuset.cpus"), &system::cpulist(cpus))?;
    }
    if let Some(mems) = mems.filter(|m| !m.is_empty()) {
        multiplet_kernel::fs::write(&cg.join("cpuset.mems"), &system::cpulist(mems))?;
    }
    multiplet_kernel::fs::write(&cg.join("cgroup.subtree_control"), "+cpu +cpuset +memory +pids")?;
    if cg.join("memory.current").exists() {
        h.safe_memory_cap(&cg, capacity_mib)?;
    } else {
        multiplet_kernel::fs::write(&cg.join("memory.max"), &mib_bytes(capacity_mib))?;
    }
    multiplet_kernel::fs::write(&cg.join("memory.swap.max"), "0")
}

pub fn root_cpuset<H: Peers>(h: &H) -> Result<(Vec<i64>, Vec<i64>)> {
    h.root_cpuset()
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PlacementVm {
    #[serde(default)]
    pub id: String,
    #[serde(default, rename = "allowedMemoryNodes", deserialize_with = "int_vec")]
    pub allowed_memory_nodes: Vec<i64>,
    #[serde(default, rename = "memoryNodes", deserialize_with = "int_vec")]
    pub memory_nodes: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Placement {
    #[serde(default, rename = "resourceContract", deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub resource_contract: Option<i64>,
    #[serde(default, rename = "harnessMemoryNodes", deserialize_with = "int_vec")]
    pub harness_memory_nodes: Vec<i64>,
    #[serde(default)]
    pub vms: Vec<PlacementVm>,
}

#[derive(Deserialize)]
struct Whole(#[serde(deserialize_with = "multiplet_kernel::lenient::int")] i64);

fn int_vec<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<i64>, D::Error> {
    match Option::<Vec<Whole>>::deserialize(deserializer)? {
        Some(items) => Ok(items.into_iter().map(|item| item.0).collect()),
        None => Ok(Vec::new()),
    }
}

/// Sorted unique memory nodes a fleet's cgroup must allow.
pub fn fleet_memory_nodes(placement: &Placement) -> Vec<i64> {
    let mut nodes = placement.harness_memory_nodes.clone();
    for vm in &placement.vms {
        nodes.extend(&vm.allowed_memory_nodes);
        nodes.extend(&vm.memory_nodes);
    }
    nodes.sort_unstable();
    nodes.dedup();
    nodes
}

pub fn cgroups(_uid: &str, placement: &Placement) -> Result<PathBuf> {
    if placement.resource_contract != Some(1) {
        return Err(Error::control("VM placement is missing the current resource contract"));
    }
    Ok(cg())
}

pub fn harness_group<H: Peers>(h: &H, uid: &str) -> Result<PathBuf> {
    let harness = harness_cg();
    multiplet_kernel::fs::make_dir(&harness, 0o777)?;
    multiplet_kernel::fs::write(&harness.join("cgroup.subtree_control"), "+cpu +memory +pids")?;
    Ok(h.harness_place(&harness, uid)?.0)
}

pub fn harness_found<H: Peers>(h: &H, uid: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    h.harness(&harness_cg(), uid)
}

pub fn services_group<H: Peers>(h: &H, config: &crate::vms::model::Platform) -> Result<Option<PathBuf>> {
    let profile = h.profile(config)?;
    if !profile.enabled {
        return Ok(None);
    }
    let group = services_cg();
    let made = (|| -> Result<()> {
        multiplet_kernel::fs::make_dir(&group, 0o777)?;
        multiplet_kernel::fs::write(&group.join("cpuset.cpus"), &system::cpulist(&profile.harness_cpus))?;
        multiplet_kernel::fs::write(&group.join("memory.max"), &mib_bytes(services_cap_mib()?))?;
        multiplet_kernel::fs::write(&group.join("memory.swap.max"), "0")
    })();
    soften(made, &group, "services cgroup unavailable")
}

/// (memory.high, memory.max). `memory_mib` is the packer's cap when set; otherwise an eighth of the host reserve.
pub fn bulk_limits_mib(_config: &crate::vms::model::Platform, memory_mib: Option<i64>) -> Result<(i64, i64)> {
    let maximum = match memory_mib.filter(|n| *n != 0) {
        Some(memory) => memory,
        None => (host_reserve()? >> 3).max(4096),
    };
    Ok((maximum, maximum))
}

pub fn bulk_group<H: Peers>(h: &H, config: &crate::vms::model::Platform, memory_mib: Option<i64>) -> Result<Option<PathBuf>> {
    let profile = h.profile(config)?;
    if !profile.enabled {
        return Ok(None);
    }
    let (high, maximum) = bulk_limits_mib(config, memory_mib)?;
    let group = bulk_cg();
    let made = (|| -> Result<()> {
        multiplet_kernel::fs::make_dir(&group, 0o777)?;
        multiplet_kernel::fs::write(&group.join("cpuset.cpus"), &system::cpulist(&profile.harness_cpus))?;
        multiplet_kernel::fs::write(&group.join("cpu.weight"), &BULK_CPU_WEIGHT.to_string())?;
        multiplet_kernel::fs::write(&group.join("memory.min"), "0")?;
        multiplet_kernel::fs::write(&group.join("memory.low"), "0")?;
        multiplet_kernel::fs::write(&group.join("memory.high"), &mib_bytes(high))?;
        multiplet_kernel::fs::write(&group.join("memory.max"), &mib_bytes(maximum))?;
        multiplet_kernel::fs::write(&group.join("memory.swap.max"), "0")
    })();
    soften(made, &group, "bulk I/O cgroup unavailable")
}

fn soften(made: Result<()>, group: &Path, what: &str) -> Result<Option<PathBuf>> {
    match made {
        Ok(()) => Ok(Some(group.to_path_buf())),
        Err(error) if error.is_os() => {
            eprintln!("{what}: {error}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn fleet_uid(uid: &str) -> Result<()> {
    if !uid.is_empty() && uid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        Ok(())
    } else {
        Err(Error::control(format!("invalid fleet uid {uid} for an NFS server group")))
    }
}

pub fn nfs_group_path(uid: &str) -> Result<PathBuf> {
    let root = root();
    if !root.is_dir() {
        return Err(Error::control(format!(
            "each fleet's NFS server runs in multiplet-host's delegated cgroup tree, and {} does not exist: reinstall the node (install.sh) and run under multiplet-host.service (node/docs/operations.md, Shared storage)",
            root.display()
        )));
    }
    fleet_uid(uid)?;
    let nfs = nfs_cg();
    let base = system::resolve(&nfs)?;
    let group = system::resolve(&nfs.join(uid))?;
    let real_root = system::resolve(&root)?;
    if group.parent() != Some(base.as_path()) || !system::is_relative_to(&base, &real_root) || base == real_root {
        return Err(Error::control(format!("NFS server group {} is not directly under {}", group.display(), base.display())));
    }
    Ok(group)
}

pub fn nfs_cpu_quota_us(profile: &Profile) -> i64 {
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    let cpus = if profile.enabled { profile.harness_cpus.len() as i64 } else { online.max(1) as i64 };
    cpus.min(NFS_CPU_FLOOR.max(cpus / NFS_CPU_SHARE)) * CPU_PERIOD_US
}

pub fn nfs_group<H: Peers>(h: &H, uid: &str, config: &crate::vms::model::Platform) -> Result<PathBuf> {
    let group = nfs_group_path(uid)?;
    let nfs = nfs_cg();
    let made = (|| -> Result<()> {
        multiplet_kernel::fs::make_dir(&nfs, 0o777)?;
        let profile = h.profile(config)?;
        if profile.enabled {
            multiplet_kernel::fs::write(&nfs.join("cpuset.cpus"), &system::cpulist(&profile.harness_cpus))?;
        }
        multiplet_kernel::fs::write(&nfs.join("cgroup.subtree_control"), "+cpu +pids")?;
        nfs_memory_off()?;
        let (high, max) = reserve_limits_mib(host_reserve()?);
        cap_total(&nfs, high, max)?;
        multiplet_kernel::fs::make_dir(&group, 0o777)?;
        multiplet_kernel::fs::write(&group.join("pids.max"), &NFS_TASKS_MAX.to_string())?;
        multiplet_kernel::fs::write(&group.join("cpu.max"), &format!("{} {CPU_PERIOD_US}", nfs_cpu_quota_us(&profile)))
    })();
    match made {
        Ok(()) => Ok(group),
        Err(error) if error.is_os() => Err(Error::control(format!("NFS server cgroup for fleet {uid} unavailable: {error}"))),
        Err(error) => Err(error),
    }
}

/// True when the memory controller is off for groups under `nfs`.
pub fn nfs_memory_off() -> Result<bool> {
    let nfs = nfs_cg();
    let control = nfs.join("cgroup.subtree_control");
    match multiplet_kernel::fs::read_text(&control) {
        Ok(text) if !text.split_whitespace().any(|word| word == "memory") => return Ok(true),
        Ok(_) => {}
        Err(error) if error.is_not_found() => return Ok(true),
        Err(error) => return Err(error),
    }
    if directory_entries(&nfs)?.iter().any(|child| child.is_dir()) {
        return Ok(false);
    }
    multiplet_kernel::fs::write(&control, "-memory")?;
    Ok(true)
}

pub fn remove_cgroup(path: &Path) -> Result<bool> {
    let path = system::normalize(path);
    let cg = system::normalize(&cg());
    if !system::is_relative_to(&path, &cg) || path == cg {
        return Ok(false);
    }
    match fs::remove_dir(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(true),
        Err(error) => {
            if !matches!(error.raw_os_error(), Some(libc::EBUSY) | Some(libc::ENOTEMPTY)) {
                eprintln!("cannot remove cgroup {}: {error}", path.display());
            }
            Ok(false)
        }
    }
}

fn directory_entries(path: &Path) -> Result<Vec<PathBuf>> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::invalid("embedded null byte in path"));
    }
    fs::read_dir(path).and_then(|entries| entries.map(|entry| entry.map(|e| e.path())).collect()).map_err(|e| Error::os(&e, Some(path)))
}

fn subdirectories(path: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs: Vec<_> = directory_entries(path)?.into_iter().filter(|p| p.is_dir()).collect();
    dirs.sort();
    Ok(dirs)
}

pub fn remove_fleet_cgroup(uid: &str) -> Result<bool> {
    let group = system::normalize(&cg().join(uid));
    let children = match subdirectories(&group) {
        Ok(children) => children,
        Err(error) if error.is_not_found() => return Ok(true),
        Err(error) if error.is_os() => return Ok(false),
        Err(error) => return Err(error),
    };
    for child in children {
        remove_cgroup(&child)?;
    }
    remove_cgroup(&group)
}

pub fn procs(path: &Path) -> Result<Vec<String>> {
    match multiplet_kernel::fs::read_text(&path.join("cgroup.procs")) {
        Ok(text) => Ok(text.split_whitespace().map(str::to_string).collect()),
        Err(error) if error.is_not_found() => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

pub fn sweep_cgroups(busy: &dyn Fn(&str) -> bool, root: Option<&Path>, min_age_s: f64, now: Option<f64>) -> Result<i64> {
    let root = root.filter(|p| !p.as_os_str().is_empty()).map(system::normalize).unwrap_or_else(|| cg());
    let now = now.unwrap_or_else(|| multiplet_kernel::clock::wall_time());
    let mut removed = 0i64;
    let old = |path: &Path| -> Result<bool> {
        match std::fs::metadata(path).map_err(|e| Error::os(&e, Some(path))) {
            Ok(st) => Ok(now - (st.mtime() as f64 + st.mtime_nsec() as f64 * 1e-9) >= min_age_s),
            Err(error) if error.is_not_found() => Ok(false),
            Err(error) => Err(error),
        }
    };
    let leaf_gone = |path: &Path, aged: bool| -> Result<bool> {
        if !aged {
            return Ok(false);
        }
        let attempt = (|| -> Result<bool> {
            let entries = directory_entries(path)?;
            if entries.iter().any(|entry| entry.is_dir()) || !procs(path)?.is_empty() {
                return Ok(false);
            }
            fs::remove_dir(path).map_err(|e| Error::os(&e, Some(path)))?;
            Ok(true)
        })();
        match attempt {
            Err(error) if error.is_not_found() => Ok(false),
            Err(error) if error.is_os() && matches!(error.errno, Some(libc::EBUSY) | Some(libc::ENOTEMPTY)) => Ok(false),
            other => other,
        }
    };
    let fleets = match subdirectories(&root) {
        Ok(fleets) => fleets,
        Err(error) if error.is_not_found() => return Ok(0),
        Err(error) => return Err(error),
    };
    for fleet in fleets {
        let name = fleet.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with("domain-") || busy(name) {
            continue;
        }
        let fleet_aged = old(&fleet)?;
        let children = match subdirectories(&fleet) {
            Ok(children) => children,
            Err(error) if error.is_not_found() => continue,
            Err(error) => return Err(error),
        };
        for child in children {
            removed += i64::from(leaf_gone(&child, old(&child)?)?);
        }
        removed += i64::from(leaf_gone(&fleet, fleet_aged)?);
    }
    Ok(removed)
}

pub fn sweep_harness<H: Peers>(h: &H, busy: &dyn Fn(&str) -> bool, min_age_s: f64, now: Option<f64>) -> Result<i64> {
    let now = now.unwrap_or_else(|| multiplet_kernel::clock::wall_time());
    let mut removed = 0i64;
    let harness = harness_cg();
    let slots = match subdirectories(&harness) {
        Ok(slots) => slots,
        Err(error) if error.is_not_found() => return Ok(0),
        Err(error) => return Err(error),
    };
    for slot in slots {
        let mut groups = subdirectories(&slot)?;
        let pre_pool = groups.is_empty() && !slot.file_name().and_then(|n| n.to_str()).unwrap_or("").starts_with(peers::HARNESS_SLOT);
        if pre_pool {
            groups = vec![slot.clone()];
        }
        for group in groups {
            let aged = match std::fs::metadata(&group).map_err(|e| Error::os(&e, Some(&group))) {
                Ok(st) => now - (st.mtime() as f64 + st.mtime_nsec() as f64 * 1e-9) >= min_age_s,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error),
            };
            let name = group.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if aged && !busy(name) && procs(&group)?.is_empty() && h.release_harness(&harness, name)? {
                removed += i64::from(group != slot);
            }
        }
    }
    Ok(removed)
}

fn require_contract(vm: &VmSpec) -> Result<()> {
    if vm.contract_current() {
        Ok(())
    } else {
        Err(Error::control("VM is missing its current resource allocation"))
    }
}

pub fn settle_cpu<H: Peers>(h: &H, uid: &str, vm: &VmSpec) -> Result<()> {
    set_cpu(h, uid, vm)
}

pub fn set_cpu<H: Peers>(h: &H, uid: &str, vm: &VmSpec) -> Result<()> {
    require_contract(vm)?;
    let group = peers::vm_handle(&cg(), uid, vm)?;
    if group.exists() {
        h.enforce_cpu(&group, vm)?;
    }
    Ok(())
}

pub fn guest_group<H: Peers>(h: &H, uid: &str, vm: &VmSpec) -> Result<PathBuf> {
    require_contract(vm)?;
    h.enforce_guest(&peers::vm_handle(&cg(), uid, vm)?, vm, true)
}
