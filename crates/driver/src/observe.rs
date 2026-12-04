//! One observation of a running fleet: what its VM processes, harness, egress proxy and
//! file server are doing, read on the host. Observation is independent of desired
//! membership and never treats a PID count as guest health. On the way it records the
//! memory kills and agent stops it sees (fleet events).

use crate::driver::{typed, untyped, meter_error, read_identity, reclaim_error};
use crate::errors::{Error, Result};
use crate::hostops::{self, Observation};
use crate::seam::Deps;
use crate::system;
use indexmap::IndexMap;
use nodecore::agent_stops::Observed;
use nodecore::memory_failures::{self, FleetAgent, Incarnation, MemoryEvents};
use nodecore::{agent_stops, failures, utilization};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// The fleet record's `memory_limits`: the oom counts (`<cgroup>`, `<cgroup>#oom_kill`) observe last saw.
#[derive(Default, Serialize, Deserialize)]
pub struct MemoryLimits { pub counts: BTreeMap<String, i64> }
impl kernel::fleet_record::Section for MemoryLimits { const KEY: &'static str = "memory_limits"; }

#[derive(Default)]
struct CpuCounters {
    usage_usec: Option<u64>,
    throttled_usec: Option<u64>,
    nr_periods: Option<u64>,
    nr_throttled: Option<u64>,
}

impl CpuCounters {
    fn read(path: &Path) -> Result<Self> {
        let mut counters = Self::default();
        for line in system::read_text(path)?.lines() {
            let mut fields = line.split_ascii_whitespace();
            let (Some(name), Some(value), None) = (fields.next(), fields.next(), fields.next()) else {
                return Err(Error::value("invalid cpu.stat counter"));
            };
            let counter = match name {
                "usage_usec" => &mut counters.usage_usec,
                "throttled_usec" => &mut counters.throttled_usec,
                "nr_periods" => &mut counters.nr_periods,
                "nr_throttled" => &mut counters.nr_throttled,
                _ => continue,
            };
            *counter = value.parse().ok();
        }
        Ok(counters)
    }
}

/// One utilization sample's four CPU counters, resident MiB and guest available MiB.
pub use hostbase::records::UtilizationRow;

/// One problem an observation found.
#[derive(Serialize)]
struct Issue {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    vm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_limit_mib: Option<i64>,
}

impl Issue {
    fn of(kind: &'static str) -> Issue {
        Issue { kind, vm: None, agent: None, reason: None, memory_limit: None, memory_limit_mib: None }
    }
}

/// One VM as the observation reports it.
#[derive(Serialize)]
struct Machine {
    id: String,
    process_alive: bool,
    ready: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sleeping: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sleep_blocked_reason: Option<String>,
    last_ready: Option<Map<String, Value>>,
    memory_events: IndexMap<String, i64>,
    cpu_usage_us: Option<u64>,
    cpu_quota: Value,
    memory_current_bytes: Option<u64>,
    memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<BurstView>,
}

/// A failure the observation tolerates: the next one retries.
fn tolerated(outcome: Result<()>, allow: impl FnOnce(&Error) -> bool) -> Result<()> {
    match outcome {
        Err(e) if allow(&e) => Ok(()),
        other => other,
    }
}

fn is_io_or_value(e: &Error) -> bool {
    e.is_os() || e.is_value()
}

fn is_io_value_or_control(e: &Error) -> bool {
    is_io_or_value(e) || e.is_control()
}

fn is_io_value_or_lookup(e: &Error) -> bool {
    is_io_or_value(e) || matches!(e.class.as_str(), "MissingKey" | "InvalidType")
}

fn is_io_value_lookup_or_control(e: &Error) -> bool {
    is_io_value_or_lookup(e) || e.is_control()
}

/// A cgroup's `memory.events`, in the kernel's order; none when it cannot be read.
fn memory_events(group: &Path) -> Result<IndexMap<String, i64>> {
    let text = match system::read_text(&group.join("memory.events")) {
        Ok(text) => text,
        Err(e) if e.is_os() => return Ok(IndexMap::new()),
        Err(e) => return Err(e),
    };
    let mut events = IndexMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(count)) = (fields.next(), fields.next()) else {
            return Err(Error::index("malformed memory.events line"));
        };
        let count = count.parse().map_err(|_| Error::value(format!("invalid integer: {count:?}")))?;
        events.insert(name.to_owned(), count);
    }
    Ok(events)
}

/// The counted values of `counts` by path.
fn oom_counts<'a>(counts: impl IntoIterator<Item = (&'a String, Option<i64>)>) -> HashMap<PathBuf, i64> {
    counts.into_iter().filter_map(|(path, count)| Some((PathBuf::from(path), count?))).collect()
}

/// One observation of the fleet `request` names. `cg`: the VM pool's root.
pub fn observe(deps: &Deps, cg: &Path, request: &hostops::Observe, resource_state: Option<&Value>) -> Result<Observation> {
    let os = &deps.os;
    let alive = |path: &Path| -> Result<bool> { Ok(os.alive(read_identity(path)?.as_ref())) };
    let work = system::lexical(&request.workspace);
    let uid = request.fleet_uid.as_str();
    let spec_doc = &request.spec.spec;
    let fleet: spec::normalized::NormalizedFleet = typed(spec_doc)?;
    let mut issues: Vec<Issue> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    let mut machines: Vec<Machine> = Vec::new();
    let now = os.time();
    // Utilization (reserved against used) is sampled at most every SAMPLE_INTERVAL_S,
    // only from running VMs: a stopped VM's cgroup is gone.
    let sampling = utilization::due(&work, now, utilization::SAMPLE_INTERVAL_S as f64);
    let mut samples = BTreeMap::new();
    // The own oom counts of the VM groups' ancestors, against the previous
    // observation's: which limit killed a VM (memory_failures::detect).
    let limits_before = kernel::fleet_record::read::<MemoryLimits>(&work)?.counts;
    let before = oom_counts(limits_before.iter().map(|(path, count)| (path, Some(*count))));
    let mut limits_now: IndexMap<String, Option<i64>> = IndexMap::new();
    let mut proxied = false;
    let mut burst_memory = false;
    let mut ancestry = HashMap::new();
    for vm in &fleet.vms {
        let id = vm.id.clone();
        proxied |= vm.network.uses_proxy();
        let root = work.join("vms").join(&id);
        let held = resources::vms::record::read(&work, &id)?;
        let running = os.alive(held.process.as_ref());
        // A preemption stops and restarts the VM from its disk; the gap is the
        // reclaimer's, not a crash, so it must not queue a recovery (which would
        // restart the whole harness).
        let preempting = held.preempting(os.time());
        // Bound the mid-wake grace window so a host crash mid-wake cannot mask a dead VM forever.
        const WAKING_GRACE_S: f64 = 120.0;
        let sleeping = held.is_sleeping() || held.waking_since.is_some_and(|t| now - t < WAKING_GRACE_S);
        let sleep_blocked_reason = held.sleep_blocked_reason.clone();
        let booted = held.incarnation.as_ref().and_then(|i| i.boot.as_ref());
        let incarnation = Incarnation {
            at: booted.map(|b| b.at),
            cgroup: held.incarnation.as_ref().map(|i| i.cgroup.clone()),
            memory_events_at_start: booted.map(|b| MemoryEvents {
                oom: b.memory_events_at_start.get("oom").copied().unwrap_or(0),
                oom_kill: b.memory_events_at_start.get("oom_kill").copied().unwrap_or(0),
            }),
        };
        let group = system::lexical(Path::new(incarnation.cgroup.as_deref().unwrap_or("/nonexistent")));
        let events = memory_events(&group)?;
        let parent = group.parent().unwrap_or(&group);
        let levels = ancestry.entry(system::parts(parent)).or_insert_with(|| memory_failures::ancestors(&group, cg));
        for (_, path) in levels.iter() {
            limits_now.entry(system::path_str(path)).or_insert_with(|| memory_failures::ooms(path));
        }
        if !running && !preempting && !sleeping {
            let mut issue = Issue { vm: Some(id.clone()), ..Issue::of("vm-process-exited") };
            // The kernel OOM-killed it (its own memory.max or an ancestor's): a visible
            // failure of its agents with the reason, never a silent stop.
            let fired = memory_failures::limit_levels(levels, &oom_counts(limits_now.iter().map(|(p, c)| (p, *c))), &before);
            let counted = MemoryEvents {
                oom: events.get("oom").copied().unwrap_or(0),
                oom_kill: events.get("oom_kill").copied().unwrap_or(0),
            };
            if let Some(killed) = memory_failures::detect(&incarnation, &counted, running, &fired) {
                issue.reason = Some("out_of_memory");
                let recorded = (|| -> Result<()> {
                    let on_it: Vec<String> = fleet.agents.iter().filter(|a| a.vm.as_deref() == Some(id.as_str())).map(|a| a.id.clone()).collect();
                    let vm_json = serde_json::to_value(vm).map_err(|e| Error::value(e.to_string()))?;
                    memory_failures::record(&*deps.ledger, &work, uid, &typed(&vm_json)?, &incarnation, &killed, &on_it, kernel::clock::wall_time())?;
                    Ok(())
                })();
                match recorded {
                    Err(e) if e.is_os() => {} // the next observation records it
                    other => other?,
                }
            }
            issues.push(issue);
            gone.push(id.clone());
        }
        let (mut memory_current, mut memory_max) = (None, None);
        let mut cpu = CpuCounters::default();
        let measured = (|| -> Result<()> {
            cpu = CpuCounters::read(&group.join("cpu.stat"))?;
            if cpu.usage_usec.is_some() {
                let read = |name| -> Result<u64> {
                    system::read_text(&group.join(name))?.trim().parse().map_err(|_| Error::value(format!("invalid {name} counter")))
                };
                memory_current = Some(read("memory.current")?);
                memory_max = Some(read("memory.max")?);
            }
            Ok(())
        })();
        tolerated(measured, is_io_or_value)?;
        let memory = match (&vm.memory_mib, &vm.memory_limit_mib) {
            (guarantee, Some(limit)) if guarantee.as_f64().zip(limit.as_f64()).is_some_and(|(g, l)| l > g) =>
                Some(burst_view(guarantee, limit, &root, booted.map(|b| b.socket.as_str()), running, preempting)?),
            _ => None,
        };
        burst_memory |= memory.is_some();
        if sampling && running && cpu.usage_usec.is_some() {
            let available = memory.as_ref().and_then(|m| m.guest_available_mib);
            let resident = crate::memreclaim::cgroup_mib(&group).map_err(reclaim_error)?.map(|mib| kernel::json::round_decimals(mib, 1));
            let count = |value: Option<u64>| value.map(|number| number as f64);
            samples.insert(id.clone(), vec![
                count(cpu.usage_usec), count(cpu.throttled_usec), count(cpu.nr_periods),
                count(cpu.nr_throttled), resident, available,
            ]);
        }
        machines.push(Machine {
            ready: running && held.confirmed_ready(),
            sleeping: held.is_sleeping(),
            sleep_blocked_reason,
            last_ready: held.ready.map(|ready| ready.document),
            id,
            process_alive: running,
            memory_events: events,
            cpu_usage_us: cpu.usage_usec,
            cpu_quota: Value::Number(vm.cpu_quota.clone().unwrap_or_else(|| vm.vcpu.clone())),
            memory_current_bytes: memory_current,
            memory_limit_bytes: memory_max,
            memory,
        });
    }
    // The harness's slot in the harness pool (`<pool>/slot-<n>/<uid>`, the pool beside the
    // VM pool), found while it runs and remembered with its counts: a harness the kernel
    // killed is reported with the limit that killed it, not as a bare exit.
    let harness_pool = cg.parent().unwrap_or(cg).join("harness");
    let slot = Some(uid).filter(|uid| !uid.is_empty()).and_then(|uid| harness_slot(&harness_pool, uid)).or_else(|| {
        limits_before.keys().filter(|key| !key.contains('#')).map(PathBuf::from).find(|path| path.parent() == Some(harness_pool.as_path()))
    });
    if let Some(slot) = &slot {
        limits_now.insert(format!("{}#oom_kill", system::path_str(slot)), oom_kills(slot));
        limits_now.insert(system::path_str(slot), memory_failures::ooms(slot));
        limits_now.insert(system::path_str(&harness_pool), memory_failures::ooms(&harness_pool));
    }
    let counted: BTreeMap<String, i64> = limits_now.iter().filter_map(|(path, count)| Some((path.clone(), (*count)?))).collect();
    if !counted.is_empty() {
        kernel::fleet_record::update::<MemoryLimits, _>(&work, |limits| Ok(limits.counts = counted))?;
    }
    if !samples.is_empty() {
        match utilization::append(&work, now, &samples).map_err(Error::from) {
            Err(e) if e.is_os() => {} // telemetry: a full disk must not fail the health observation
            other => other?,
        }
    }
    let harness = resources::harness_record::read(&work).map_err(|e| Error::control(e.to_string()))?.process;
    let runtime_alive = os.alive(harness.as_ref());
    if !runtime_alive {
        let mut issue = Issue::of("harness-process-exited");
        if let Some(slot) = &slot {
            let current = oom_counts(limits_now.iter().map(|(p, c)| (p, *c)));
            let moved = |path: PathBuf| current.get(&path).zip(before.get(&path)).is_some_and(|(now, old)| now > old);
            if moved(PathBuf::from(format!("{}#oom_kill", system::path_str(slot)))) {
                // The slot's own oom count moved: its cap; otherwise the pool's.
                let limit = if moved(slot.clone()) || !moved(harness_pool.clone()) { slot } else { &harness_pool };
                issue.reason = Some("out_of_memory");
                issue.memory_limit = Some(system::path_str(limit));
                issue.memory_limit_mib = memory_max_mib(limit);
            }
        }
        issues.push(issue);
    }
    // What has exited stops being metered now, not when a recovery or stop gets to it.
    let exited = meter::execution_meter::Meter::new().exited(&work, &gone, !runtime_alive).map(drop).map_err(meter_error);
    // the next observation retries; this one must still report
    tolerated(exited, is_io_value_lookup_or_control)?;
    // Proxy-mode VMs have no internet path but the fleet's egress proxy. A dead proxy
    // silently cuts them off; recovery restarts it with the fleet.
    if proxied && !alive(&work.join("network/proxy-process.json"))? {
        issues.push(Issue::of("egress-proxy-exited"));
    }
    // The fleet's NFS server: its supervisor restarts a crashed server by itself; a
    // supervisor that is gone is restarted by the recovery's start.
    let nfs = work.join("network/nfs");
    if system::exists(&nfs.join("plan.json")) && !system::exists(&nfs.join("stop")) && !alive(&nfs.join("supervisor.json"))? {
        issues.push(Issue::of("nfs-server-exited"));
    }
    let runtime = system::read_unsynced(&work.join("agents/observed.json"), Value::Object(Map::new()))?;
    let observed: Observed = serde::Deserialize::deserialize(&runtime).unwrap_or_default();
    if runtime_alive && os.time() - observed.at.unwrap_or(0.0) > multiplet_config::get().driver.observation_stale_s {
        issues.push(Issue::of("harness-observation-stale"));
    }
    let mut failed = Vec::new();
    for agent in &observed.agents {
        if matches!(agent.state.as_deref(), Some("failed" | "stopped")) {
            issues.push(Issue { agent: Some(agent.id.clone()), ..Issue::of("agent-stopped") });
            failed.push(agent.id.clone().into());
        }
    }
    // Each agent newly stopped, failed or stuck: its cause read once (agent_stops), kept
    // for the agent list, and one ledger record (a fleet event; a loss is also an incident).
    let recorded = (|| -> Result<()> {
        let failures = failures::Failures::new();
        let fleet_agents: Vec<FleetAgent> = fleet
            .agents
            .iter()
            .map(|a| FleetAgent { id: a.id.clone(), vm: a.vm.clone() })
            .collect();
        agent_stops::record(&failures, &*deps.ledger, &work, uid, &observed, &fleet_agents, kernel::clock::wall_time())?;
        Ok(())
    })();
    tolerated(recorded, is_io_value_or_lookup)?;
    // Model calls outstanding with none completing: one model.stalled fleet event, then
    // one model.recovered (model_stall). Only a live harness's observation says anything.
    if runtime_alive {
        let stall_s = multiplet_config::get().driver.model_stall_s;
        let stalled = nodecore::model_stall::record(&*deps.ledger, &work, uid, &runtime, kernel::clock::wall_time(), stall_s);
        tolerated(stalled.map(drop).map_err(Error::from), is_io_value_or_lookup)?;
    }
    let mut rest = Map::new();
    // The reclaimer's ledger; the controller records entries it has not seen as fleet
    // events. From `memory_after_seq` (the controller's cursor) it gets every record
    // after it, oldest first, a page at a time, so none is lost however many were written
    // between observations; for a negative cursor, the recent tail. Only for a fleet
    // with preemptible VMs, or once a VM of it was killed for memory.
    if burst_memory || system::exists(&work.join("runtime/memory/ledger.jsonl")) {
        let ledger = match request.memory_after_seq {
            after if after >= 0 => crate::memreclaim::ledger_since(&work, after, crate::memreclaim::LEDGER_PAGE),
            _ => crate::memreclaim::ledger_tail(&work, crate::memreclaim::LEDGER_TAIL),
        };
        let rows = ledger.map_err(reclaim_error)?.into_iter().map(Value::Object).collect();
        rest.insert("memory_ledger".into(), Value::Array(rows));
    }
    // Execution revoked (the host's stop, the allowance spent): the host itself stops the
    // VMs and the harness, before the controller records the end. What exited is the
    // fleet ending, never a failure to recover.
    if !issues.is_empty() {
        let revoked = match nodecore::authority::revoked(&nodecore::authority::NodeHost, &work, Some(now)) {
            // unknown is not revoked: a real failure must still be reported
            Err(e) if e.is_os() || e.is_value() || e.is_control() || matches!(e.class.as_str(), "MissingKey" | "InvalidType") => None,
            other => other?,
        };
        if let Some(reason) = revoked.filter(|reason| !reason.is_empty()) {
            rest.insert("revoked".into(), reason.into());
        }
    }
    if let Some(state) = resource_state.filter(|s| !s.is_null()) {
        rest.insert("resources".into(), state.clone());
    }
    Ok(Observation {
        at: os.time(),
        healthy: issues.is_empty(),
        issues: issues.iter().map(untyped).collect::<Result<_>>()?,
        failed_agents: failed,
        vms: machines.iter().map(untyped).collect::<Result<_>>()?,
        runtime_alive,
        rest,
    })
}

/// A preemptible VM's guarantee, limit and balloon, read live from the VMM.
#[derive(Serialize)]
struct BurstView {
    guarantee_mib: Number,
    limit_mib: Number,
    balloon_target_mib: Option<Number>,
    balloon_actual_mib: Option<Number>,
    guest_available_mib: Option<f64>,
    preempting: bool,
    preemptions: Number,
    reclaims: Number,
    reclaimed_mib_total: Number,
    burst_mib_s: Number,
    ballooned_mib_s: Number,
}

fn zero() -> Number { Number::from(0) }

/// What the reclaimer counted for a VM (`vms/<id>/memory.json`).
#[derive(Deserialize)]
struct ReclaimTotals {
    #[serde(default = "zero")]
    preemptions: Number,
    #[serde(default = "zero")]
    reclaims: Number,
    #[serde(default = "zero")]
    reclaimed_mib_total: Number,
    #[serde(default = "zero")]
    burst_mib_s: Number,
    #[serde(default = "zero")]
    ballooned_mib_s: Number,
}

/// The balloon device's statistics, as the reclaimer reads them from the VMM.
#[derive(Deserialize)]
struct BalloonStats {
    #[serde(default)]
    target_mib: Option<Number>,
    #[serde(default)]
    actual_mib: Option<Number>,
    #[serde(default)]
    available_memory: Option<f64>,
}

/// The burst view of the preemptible VM `vm` (its directory `root`; `socket`: its VMM's,
/// read only while it runs).
fn burst_view(guarantee: &Number, limit: &Number, root: &Path, socket: Option<&str>, running: bool, preempting: bool) -> Result<BurstView> {
    let state = system::read_unsynced(&root.join("memory.json"), Value::Object(Map::new()))?;
    let state = if crate::truthy(Some(&state)) { state } else { Value::Object(Map::new()) };
    let totals: ReclaimTotals = typed(&state)?;
    let mut view = BurstView {
        guarantee_mib: guarantee.clone(),
        limit_mib: limit.clone(),
        balloon_target_mib: None,
        balloon_actual_mib: None,
        guest_available_mib: None,
        preempting,
        preemptions: totals.preemptions,
        reclaims: totals.reclaims,
        reclaimed_mib_total: totals.reclaimed_mib_total,
        burst_mib_s: totals.burst_mib_s,
        ballooned_mib_s: totals.ballooned_mib_s,
    };
    if let Some(socket) = socket.filter(|s| running && !s.is_empty()) {
        let read = (|| -> Result<()> {
            let stats = crate::memreclaim::firecracker::balloon_stats(&crate::memreclaim::runtime::NodeVmm, &system::lexical(Path::new(socket))).map_err(reclaim_error)?;
            let stats: BalloonStats = typed(&stats)?;
            view.balloon_target_mib = stats.target_mib;
            view.balloon_actual_mib = stats.actual_mib;
            view.guest_available_mib = stats.available_memory.map(|bytes| kernel::json::round_decimals(bytes / 1048576.0, 1));
            Ok(())
        })();
        tolerated(read, is_io_value_or_control)?;
    }
    Ok(view)
}

/// The harness pool's slot holding fleet `uid`'s harness group, if any.
fn harness_slot(pool: &Path, uid: &str) -> Option<PathBuf> {
    std::fs::read_dir(pool).ok()?.filter_map(|entry| entry.ok()).map(|entry| entry.path())
        .find(|slot| slot.join(uid).is_dir())
}

/// `oom_kill` of `group`'s memory.events: processes the kernel killed in it, whichever
/// limit (its own or an ancestor's) ran out.
fn oom_kills(group: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(group.join("memory.events")).ok()?;
    text.lines().find_map(|line| line.strip_prefix("oom_kill ")).and_then(|n| n.trim().parse().ok())
}

/// `group`'s memory.max in MiB; None when `max` or unreadable.
fn memory_max_mib(group: &Path) -> Option<i64> {
    std::fs::read_to_string(group.join("memory.max")).ok()?.trim().parse::<i64>().ok().map(|bytes| bytes >> 20)
}
