//! Agent VMs killed for memory: recorded once, and shown as failures, never as "stopped".
//!
//! When the kernel OOM-terminates a VM's Firecracker process (at the VM's own memory.max
//! or at an ancestor's: the VM pool, multiplet-host.service, multiplet.slice), the
//! harness only sees its agent's commands fail and reports the agent "stopped", which
//! would otherwise leave client views showing zero failures.
//!
//! The host's observation notices the exit, compares the VM cgroup's OOM counters with
//! those recorded at its boot, and calls [`record`]: ``vms/<id>/oom.json`` keeps the
//! history and the fleet's memory ledger gets one ``vm.out_of_memory`` record (a fleet
//! event and an operator incident). [`overlay`] then turns each bound agent the harness
//! reports stopped or failed into "failed" with the reason, wherever agents are shown
//! (agent list, metrics counts, fleet).
//!
//! Which limit fired: the VM's own when its ``oom`` counter moved; else the nearest
//! ancestor whose own ``memory.events.local`` ``oom`` counter moved since the previous
//! observation ([`limit_levels`]); else, when none did, the host itself ran out of
//! memory (a global OOM, which no cgroup counts: memory used outside Multiplet counts
//! too). Without a previous observation of the ancestors it is "above" (some limit
//! above the VM).

pub use kernel::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

pub const REASON: &str = "agent VM out of memory";

pub const HISTORY: usize = 20;

/// Where a hit's limit is, as its detail names it.
fn place(limit: &str) -> &'static str {
    match limit {
        "vm" => "its own memory limit",
        "fleet" => "the memory limit of its fleet's VMs on its CPU domain",
        "domain" => "the memory limit of every VM on its CPU domain",
        "pool" => "the memory limit shared by all VMs on this host",
        "service" => "the memory limit of Multiplet's host service",
        "slice" => "Multiplet's memory limit on this host",
        "host" => {
            "the host running out of memory (no Multiplet limit was reached; memory used outside Multiplet counts)"
        }
        _ => "a memory limit above the VM",
    }
}

/// Where the fleet's records go (the memory ledger, which raises fleet events and
/// operator incidents).
pub trait Ledger {
    fn ledger_append(&self, work: &Path, entry: Json) -> Result<()>;
}

/// One of a fleet's agents, with the VM it runs on.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct FleetAgent {
    pub id: String,
    pub vm: Option<String>,
}

/// The cgroups above a VM's, named by level, nearest first.
pub fn ancestors(group: &Path, pool: &Path) -> Vec<(&'static str, PathBuf)> {
    let service = pool.parent().unwrap_or(pool);
    let slice = service.parent().unwrap_or(service);
    let mut below = ["fleet", "domain"].into_iter();
    let mut out = vec![];
    for p in group.ancestors().skip(1) {
        if !p.join("cgroup.type").exists() {
            break;
        }
        let level = if p == slice {
            "slice"
        } else if p == service {
            "service"
        } else if p == pool {
            "pool"
        } else {
            below.next().unwrap_or("above")
        };
        out.push((level, p.to_owned()));
    }
    out
}

/// A cgroup's own ``oom`` counter (``memory.events.local``); None when unreadable.
pub fn ooms(path: &Path) -> Option<i64> {
    let text = fs::read_to_string(path.join("memory.events.local")).ok()?;
    text.lines().find_map(|line| line.strip_prefix("oom ")).and_then(|n| n.trim().parse().ok())
}

/// Each level with whether its counter moved since the previous observation (None
/// when either count is unknown).
pub fn limit_levels(
    levels: &[(&'static str, PathBuf)],
    now: &HashMap<PathBuf, i64>,
    before: &HashMap<PathBuf, i64>,
) -> Vec<(&'static str, PathBuf, Option<bool>)> {
    levels
        .iter()
        .map(|(level, path)| {
            let moved = now.get(path).zip(before.get(path)).map(|(now, old)| now > old);
            (*level, path.clone(), moved)
        })
        .collect()
}

/// The VM's cgroup counters (``memory.events``).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MemoryEvents {
    #[serde(deserialize_with = "kernel::lenient::int_or_zero")]
    pub oom: i64,
    #[serde(deserialize_with = "kernel::lenient::int_or_zero")]
    pub oom_kill: i64,
}

/// A VM's boot (the incarnation in its record, `resources::vms::record`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Incarnation {
    pub at: Option<f64>,
    pub cgroup: Option<String>,
    /// Absent when the boot preceded counter recording.
    pub memory_events_at_start: Option<MemoryEvents>,
}

/// An OOM hit: how many, and which limit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Kill {
    pub oom_kills: i64,
    pub limit: String,
    pub group: Option<String>,
}

/// Whether an exited VM was OOM-killed, and at which limit.
pub fn detect(
    incarnation: &Incarnation,
    events: &MemoryEvents,
    running: bool,
    levels: &[(&'static str, PathBuf, Option<bool>)],
) -> Option<Kill> {
    let start = incarnation.memory_events_at_start.as_ref().filter(|_| !running)?;
    let count = events.oom_kill - start.oom_kill;
    if count <= 0 {
        return None;
    }
    let (limit, group) = if events.oom > start.oom {
        ("vm".to_string(), incarnation.cgroup.clone())
    } else if let Some((level, path, _)) = levels.iter().find(|r| r.2 == Some(true)) {
        (level.to_string(), Some(path.display().to_string()))
    } else if !levels.is_empty() && levels.iter().all(|r| r.2.is_some()) {
        ("host".into(), None)
    } else {
        ("above".into(), None)
    };
    Some(Kill { oom_kills: count, limit, group })
}

/// A VM's sizes as its spec gives them.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Vm {
    pub id: String,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: Option<i64>,
    #[serde(rename = "memoryLimitMiB")]
    pub memory_limit_mib: Option<i64>,
}

/// One hit as ``oom.json`` keeps it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KillRecord {
    pub at: f64,
    pub incarnation_at: Option<f64>,
    pub limit: String,
    pub oom_kills: i64,
    pub agents: Vec<String>,
}

/// ``vms/<id>/oom.json``: the VM's OOM terminations.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OomState {
    pub count: i64,
    pub last: Option<KillRecord>,
    pub history: Vec<KillRecord>,
}

/// The ledger's record of a hit.
#[derive(Clone, Debug, Serialize)]
pub struct OutOfMemory {
    pub at: f64,
    pub kind: &'static str,
    pub fleet_uid: String,
    pub vm: String,
    pub reason: &'static str,
    pub limit: String,
    pub limit_group: Option<String>,
    pub detail: String,
    pub agents: Vec<String>,
    pub guarantee_mib: Option<i64>,
    pub limit_mib: Option<i64>,
    pub oom_kills: i64,
}

fn oom_path(work: &Path, vm: &str) -> PathBuf {
    work.join("vms").join(vm).join("oom.json")
}

/// Record a hit once per VM boot: in ``oom.json`` and in the fleet's ledger.
#[allow(clippy::too_many_arguments)]
pub fn record(
    ledger: &dyn Ledger,
    work: &Path,
    uid: &str,
    vm: &Vm,
    incarnation: &Incarnation,
    hit: &Kill,
    agents: &[String],
    now: f64,
) -> Result<Option<OutOfMemory>> {
    let path = oom_path(work, &vm.id);
    let state: OomState = kernel::fs::read(&path).ok().flatten().unwrap_or_default();
    if state.last.as_ref().is_some_and(|last| last.incarnation_at == incarnation.at) {
        return Ok(None);
    }
    let entry = KillRecord {
        at: now,
        incarnation_at: incarnation.at,
        limit: hit.limit.clone(),
        oom_kills: hit.oom_kills,
        agents: agents.to_vec(),
    };
    let mut history = state.history;
    history.drain(..history.len().saturating_sub(HISTORY - 1));
    history.push(entry.clone());
    kernel::fs::atomic_json(&path, &OomState { count: state.count + 1, last: Some(entry), history })?;
    let record = OutOfMemory {
        at: now,
        kind: "vm.out_of_memory",
        fleet_uid: uid.into(),
        vm: vm.id.clone(),
        reason: REASON,
        limit: hit.limit.clone(),
        limit_group: hit.group.clone(),
        detail: format!("The kernel stopped VM {} at {}; its processes were lost.", vm.id, place(&hit.limit)),
        agents: agents.to_vec(),
        guarantee_mib: vm.memory_mib,
        limit_mib: vm.memory_limit_mib.or(vm.memory_mib),
        oom_kills: hit.oom_kills,
    };
    ledger.ledger_append(work, serde_json::to_value(&record)?)?;
    Ok(Some(record))
}

/// Every VM of the run with a recorded hit, by VM id.
pub fn records(work: &Path) -> BTreeMap<String, OomState> {
    let mut out = BTreeMap::new();
    for item in fs::read_dir(work.join("vms")).into_iter().flatten().flatten() {
        let Ok(Some(state)) = kernel::fs::read::<OomState>(&item.path().join("oom.json")) else { continue };
        if state.count != 0 && state.last.is_some() {
            out.insert(item.file_name().to_string_lossy().into_owned(), state);
        }
    }
    out
}

/// The run's OOM terminations in one view.
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub reason: &'static str,
    pub vms: usize,
    #[serde(rename = "kills")]
    pub count: i64,
    pub agents: Vec<String>,
    pub last_at: f64,
}

/// The run's OOM terminations, with the agents bound to the killed VMs; None without any.
pub fn summary(work: &Path, agents: &[FleetAgent]) -> Option<Summary> {
    let found = records(work);
    let last_at = found.values().filter_map(|s| s.last.as_ref()).map(|l| l.at).reduce(f64::max)?;
    let mut names: Vec<String> = agents
        .iter()
        .filter(|a| a.vm.as_ref().is_some_and(|vm| found.contains_key(vm)))
        .map(|a| a.id.clone())
        .collect();
    names.sort();
    names.dedup();
    Some(Summary {
        reason: REASON,
        vms: found.len(),
        count: found.values().map(|s| s.count).sum(),
        agents: names,
        last_at,
    })
}

/// What an agent shows of its VM's OOM terminations.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Note {
    pub count: i64,
    pub last_at: f64,
    pub limit: String,
}

/// The failure an agent shows when its VM was killed under it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Failure {
    pub reason: &'static str,
    pub vm: String,
    pub at: f64,
    pub limit: String,
}

const STOPPED: &[&str] = &["stopped", "stop", "done", "failed", "error"];

/// The note and, for an agent the harness reports stopped since its VM's last boot, the
/// failure of an agent bound to a killed VM.
pub fn agent_failure(
    found: &BTreeMap<String, OomState>,
    vm: Option<&str>,
    state: &str,
    last_activity_ms: Option<f64>,
) -> Option<(Note, Option<Failure>)> {
    let vm = vm?;
    let oom = found.get(vm)?;
    let last = oom.last.as_ref()?;
    let note = Note { count: oom.count, last_at: last.at, limit: last.limit.clone() };
    let stopped_at = last_activity_ms.filter(|ms| *ms > 0.0).map(|ms| ms / 1000.0);
    // An agent that had already stopped before this VM's boot did not fail with it.
    let before_boot = stopped_at.zip(last.incarnation_at).is_some_and(|(stopped, boot)| stopped < boot);
    let failed = STOPPED.contains(&state.to_lowercase().as_str()) && !before_boot;
    let failure = failed.then(|| Failure { reason: REASON, vm: vm.into(), at: last.at, limit: last.limit.clone() });
    Some((note, failure))
}

/// Mark the harness's observation (``agents/observed.json``): each agent bound to a
/// killed VM gets ``vm_out_of_memory``, and one reported stopped is shown failed with
/// the reason.
pub fn overlay(observed: &mut Json, agents: &[FleetAgent], work: &Path) {
    let found = records(work);
    if found.is_empty() {
        return;
    }
    let vm_of: HashMap<&str, Option<&str>> = agents.iter().map(|a| (a.id.as_str(), a.vm.as_deref())).collect();
    let Some(rows) = observed.get_mut("agents").and_then(Json::as_array_mut) else { return };
    for a in rows.iter_mut().filter_map(Json::as_object_mut) {
        let vm = a.get("id").and_then(Json::as_str).and_then(|id| vm_of.get(id).copied().flatten());
        let state = a.get("state").and_then(Json::as_str).unwrap_or_default();
        let activity = a.get("last_activity_ms").and_then(Json::as_f64);
        let Some((note, failure)) = agent_failure(&found, vm, state, activity) else { continue };
        a.insert("vm_out_of_memory".into(), serde_json::to_value(note).unwrap_or_default());
        if let Some(failure) = failure {
            a.insert("state".into(), "failed".into());
            a.insert("healthy".into(), false.into());
            a.insert("failure".into(), serde_json::to_value(failure).unwrap_or_default());
        }
    }
}
