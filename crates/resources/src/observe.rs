//! Composite resource observation. Missing evidence never becomes free capacity.

use multiplet_kernel::fs as kfs;
use crate::edge;
use crate::enforce::vm_records;
use crate::error::{Error, Kind, Result};
use crate::host::Host;
use crate::model::MIB;
use crate::system;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// An integer from a kernel file.
pub fn int(text: &str) -> Result<i64> {
    text.trim().parse().map_err(|_| Error::invalid(format!("invalid integer {text:?}")))
}

/// Two whitespace-separated fields per line. Any other length is invalid.
fn pairs(text: &str) -> Result<std::collections::BTreeMap<&str, &str>> {
    let mut out = std::collections::BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value), None) = (fields.next(), fields.next(), fields.next()) else {
            return Err(Error::invalid(format!("line {index} does not have two fields")));
        };
        out.insert(key, value);
    }
    Ok(out)
}

/// Residency of each NUMA node across the supplied cgroups, in MiB.
pub fn composite_residency<'a>(groups: impl IntoIterator<Item = &'a Path>) -> Result<crate::policy::NodeMap<f64>> {
    let mut totals = crate::policy::NodeMap::new();
    for group in groups { add_residency(&mut totals, group)?; }
    totals.0.sort_by_cached_key(|(node, _)| node.to_string());
    Ok(totals)
}

pub(crate) fn add_residency(totals: &mut crate::policy::NodeMap<f64>, group: &Path) -> Result<()> {
    for (node, mib) in crate::placement::resident_by_node(group)?.0 {
        let sum = totals.get(node).copied().unwrap_or(0.0) + mib;
        if !sum.is_finite() { return Err(Error::invalid("residency total is out of range")); }
        totals.set(node, sum);
    }
    Ok(())
}

/// memory.current of the group in MiB: 0.0 for a group that does not exist, None when it
/// exists but cannot be read.
pub fn current_mib(path: &Path) -> Result<Option<f64>> {
    match kfs::read_text(&path.join("memory.current")).map_err(Error::from) {
        Ok(text) => Ok(Some(int(&text)? as f64 / MIB as f64)),
        Err(error) if error.kind == Kind::NotFound => Ok(if path.exists() { None } else { Some(0.0) }),
        Err(error) if error.is(Kind::Io) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn effective_cpus(path: &Path) -> Result<Vec<i32>> {
    system::cpus(&kfs::read_text(&path.join("cpuset.cpus.effective"))?)
}

fn walk_from(path: &Path) -> PathBuf {
    let normalized = kfs::normalize(path);
    if normalized == Path::new(".") { PathBuf::new() } else { normalized }
}

fn ratio(numer: i64, denom: i64) -> Result<f64> {
    if denom == 0 { return Err(Error::invalid("division by zero")); }
    Ok(numer as f64 / denom as f64)
}

/// Tightest inherited cpu.max; None means no known bandwidth ceiling.
pub fn ancestor_cpu_capacity(path: &Path) -> Result<Option<f64>> {
    let mut best: Option<f64> = None;
    for parent in walk_from(path).ancestors() {
        let target = parent.join("cpu.max");
        if !target.exists() { continue; }
        let text = kfs::read_text(&target)?;
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [amount, period] = fields.as_slice() else { return Err(Error::invalid("cpu.max must contain a quota and a period")); };
        if *amount == "max" { continue; }
        let limit = ratio(int(amount)?, int(period)?)?;
        best = Some(best.map(|held| held.min(limit)).unwrap_or(limit));
    }
    Ok(best)
}

/// MemTotal of `meminfo` (/proc/meminfo) in MiB.
pub fn host_memory_mib(meminfo: &Path) -> Result<f64> {
    for line in kfs::read_text(meminfo)?.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let field = rest.split_whitespace().next().ok_or_else(|| Error::invalid("MemTotal is missing a value"))?;
            return Ok(int(field)? as f64 / 1024.0);
        }
    }
    Err(Error::invalid(""))
}

/// The tightest memory.max of `path` and its ancestors (multiplet.slice's MemoryMax
/// included), within the host's RAM.
pub fn effective_memory_mib(host: &Host, path: &Path) -> Result<f64> {
    let mut total = host.host_memory_mib()?;
    for parent in walk_from(path).ancestors() {
        let maximum = parent.join("memory.max");
        if !maximum.exists() { continue; }
        let raw = kfs::read_text(&maximum)?;
        let raw = raw.trim();
        if raw != "max" { total = total.min(int(raw)? as f64 / MIB as f64); }
    }
    Ok(total)
}

/// The entries of the directory `path`, all listed before any is looked at.
pub(crate) fn entries(path: &Path) -> Result<Vec<PathBuf>> {
    let failed = |e: std::io::Error| Error::from(multiplet_kernel::Error::os(&e, Some(path)));
    std::fs::read_dir(path).map_err(failed)?.map(|entry| entry.map(|e| e.path()).map_err(failed)).collect()
}

/// The directories directly below `path`. A missing or unreadable directory is empty.
pub fn subgroups(path: &Path) -> Result<Vec<PathBuf>> {
    match std::fs::read_dir(path).map_err(|e| Error::from(multiplet_kernel::Error::os(&e, Some(path)))) {
        Ok(entries) => Ok(subgroup_entries(entries.map(|entry| entry.map(|entry| entry.path())))),
        Err(error) if error.is(Kind::Io) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// A directory listing may fail after it has already yielded a directory.
pub fn subgroup_entries(entries: impl IntoIterator<Item = std::io::Result<PathBuf>>) -> Vec<PathBuf> {
    let Ok(paths) = entries.into_iter().collect::<std::io::Result<Vec<_>>>() else { return vec![]; };
    paths.into_iter().filter(|path| path.is_dir()).collect()
}

/// `(group, slot)` of fleet `uid`'s harness under `root`, or `(None, None)`.
/// `group` is where its processes run (`root/<slot>/<uid>`). `slot` carries memory, CPU,
/// and cpuset. A pre-pool group, `root/<uid>` with nothing below it, is both.
pub fn harness(root: &Path, uid: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    try_harness(root, uid).unwrap_or_default()
}

pub fn try_harness(root: &Path, uid: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    let root = kfs::normalize(root);
    let root = root.as_path();
    for slot in subgroups(root)? {
        if slot.join(uid).is_dir() { return Ok((Some(slot.join(uid)), Some(slot))); }
    }
    let own = root.join(uid);
    if own.is_dir() && subgroups(&own)?.is_empty() { return Ok((Some(own.clone()), Some(own))); }
    Ok((None, None))
}

/// Percpu bookkeeping of the harness pool's idle slots, in MiB. The kernel charges a
/// group's percpu to its parent and never reclaims it while the group exists. Each slot
/// costs the same, so the root's `percpu` is split by count. 0 when unreadable.
pub fn idle_slots_mib(root: &Path) -> Result<f64> {
    let slots = subgroups(root)?;
    let measured = (|| -> Result<(i64, usize)> {
        let text = kfs::read_text(&root.join("memory.stat"))?;
        let stat = pairs(&text)?;
        let percpu = match stat.get("percpu") { Some(text) => int(text)?, None => 0 };
        let mut idle = 0;
        for slot in &slots {
            if subgroups(slot)?.is_empty() && kfs::read_text(&slot.join("cgroup.procs"))?.trim().is_empty() { idle += 1; }
        }
        Ok((percpu, idle))
    })();
    match measured {
        Ok((percpu, idle)) if !slots.is_empty() => {
            let bytes = percpu.checked_mul(idle as i64).ok_or_else(|| Error::invalid("memory value is out of range"))? / slots.len() as i64;
            Ok(bytes as f64 / MIB as f64)
        }
        Ok(_) => Ok(0.0),
        Err(error) if error.is(Kind::Io) || error.kind == Kind::Invalid => Ok(0.0),
        Err(error) => Err(error),
    }
}

/// The group that carries the controls of harness group `group`: its slot, or the group
/// itself when it predates the pool.
pub fn harness_slot(root: &Path, group: &Path) -> PathBuf {
    let group = kfs::normalize(group);
    match group.parent() {
        Some(parent) if parent.parent() == Some(kfs::normalize(root).as_path()) => parent.to_path_buf(),
        _ => group,
    }
}

/// Only operator-owned plans supply cgroup paths; specs cannot set them.
pub fn vm_handle(root: &Path, uid: &str, vm: &Value) -> Result<PathBuf> {
    if let Some(cgroup) = edge::opt(vm, "cgroup")? {
        if !cgroup.as_str().is_some_and(str::is_empty) { return system::path_value(cgroup); }
    }
    let name = edge::id_text(edge::field(vm, "id")?)?;
    Ok(kfs::normalize(&root.join(system::fsencode(uid)?).join(system::fsencode(&name)?)))
}

pub fn alive_retiring(allocation: &Value, wanted: &[String]) -> Result<Vec<Value>> {
    let work = system::path_value(edge::field(allocation, "work")?)?;
    let mut kept = Vec::new();
    for vm in vm_records(allocation)? {
        let id = edge::id_text(edge::field(vm, "id")?)?;
        if wanted.iter().any(|wanted| wanted == &id) { continue; }
        let running = crate::vms::record::read(&work, &id)?.alive();
        let contracted = match edge::opt(vm, "resourceContract")? {
            Some(value) => edge::whole(value).ok() == Some(1),
            None => false,
        };
        if running || (contracted && system::path_value(edge::field(vm, "cgroup")?)?.exists()) { kept.push(vm.clone()); }
    }
    Ok(kept)
}

/// An orphan is still occupied capacity, even after its journal was lost. An idle slot
/// of the harness pool (no group below it, no process) is the pool's, not an orphan; a
/// harness group has no memory controller (its slot is charged).
pub fn unowned_groups(records: &Map<String, Value>, vm_root: &Path, harness_root: &Path) -> Result<bool> {
    let roots = [kfs::normalize(vm_root), kfs::normalize(harness_root)];
    let mut expected: std::collections::HashSet<PathBuf> = roots.iter().cloned().collect();
    for (uid, record) in records {
        if edge::mib_or(record, "harnessMemoryMiB", 0)? > 0 {
            let (group, slot) = try_harness(&roots[1], uid)?;
            expected.extend(group);
            expected.extend(slot);
        }
        for vm in vm_records(record)? {
            let group = vm_handle(&roots[0], uid, vm)?;
            let parent = group.parent().map(Path::to_path_buf).unwrap_or_else(|| group.clone());
            let grand = parent.parent().map(Path::to_path_buf).unwrap_or_else(|| parent.clone());
            expected.extend([group, parent, grand]);
        }
    }
    for root in &roots {
        if !root.exists() { continue; }
        if !kfs::read_text(&root.join("cgroup.procs"))?.trim().is_empty() { return Ok(true); }
        let mut pending = vec![root.clone()];
        while let Some(next) = pending.pop() {
            for child in crate::observe::entries(&next)? {
                if !child.is_dir() { continue; }
                pending.push(child.clone());
                if expected.contains(&child) { continue; }
                let text = kfs::read_text(&child.join("cgroup.events"))?;
                let events = pairs(&text)?;
                let below_root = child.parent() == Some(root.as_path());
                let pool = root == &roots[1] && below_root && subgroups(&child)?.is_empty();
                let used = if root == &roots[1] && !below_root { Some(0.0) } else { current_mib(&child)? };
                let populated = events.get("populated").copied();
                if populated != Some("0") || (!pool && used.map(|used| used > 0.0).unwrap_or(true)) { return Ok(true); }
            }
        }
    }
    Ok(false)
}
