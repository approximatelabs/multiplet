//! Usage, resources, calls, reservations, lifecycle and overhead as pure folds of L2.
//!
//! Usage is the integral of a counter's open incarnations over monotonic time, at the
//! unit rate of the membership open at the time. A frame of a new boot first closes
//! every incarnation still open at the last instant the earlier boot recorded. A
//! `never_ran` exit charges the interval since the counter's previous record without
//! what never ran. `multiplet_ns` is the part of `active_ns` in which no agent is at
//! work (the Multiplet window: boot, restore, a start, a stop); billable seconds are
//! `active_ns - multiplet_ns`. Counters adopted from an earlier meter keep its epoch,
//! its reported sequence (`opened_sequence`) and what it had billed
//! (`opened_billable_ns`, below which a reported value never goes).
//!
//! Calls, samples, overhead and lifecycle are kept per workspace as aggregates only;
//! the raw records stay in the log (and the captures and traces in the saved run).
//! Duplicates are refused with bounded state: one capture watermark and one trace
//! cursor per agent.
//!
//! `encode` is canonical (BTreeMap keys sorted, struct fields in definition order).
//! Replaying the log from 0 and folding incrementally, with the cache saved and
//! reloaded at any frame boundary, give byte-identical encodings.

use crate::errors::{Error, Result};
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::log as effects_log;
use super::schema::{serde_bigint, serde_opt_bigint, AgentRef, Effect, Frame, Reserved, VmUnit};

pub const TICKS: i128 = 51200; // unit ticks per standard unit-microsecond (usage.TICKS)
pub const VERSION: i128 = 7;
const WINDOWS_KEPT: usize = 4;
const LIFECYCLE_KEPT: usize = 64;
pub const RECENT_TICKS: usize = 240;
const MIB: u64 = 1 << 20;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallTotals {
    pub calls: u64,
    pub without_usage: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cost_microdollars: u64,
    pub latency_ns: u64,
    pub latency_ns_max: u64,
}

impl CallTotals {
    pub fn add(&mut self, o: &Self) {
        self.calls += o.calls;
        self.without_usage += o.without_usage;
        self.errors += o.errors;
        self.input_tokens += o.input_tokens;
        self.cached_tokens += o.cached_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
        self.output_tokens += o.output_tokens;
        self.cost_microdollars = self.cost_microdollars.saturating_add(o.cost_microdollars);
        self.latency_ns = self.latency_ns.saturating_add(o.latency_ns);
        self.latency_ns_max = self.latency_ns_max.max(o.latency_ns_max);
    }
    fn report(&self, combined: bool) -> Map<String, Value> {
        let mean = (self.calls > 0).then(|| self.latency_ns as f64 / self.calls as f64 / 1e6);
        let seconds = self.latency_ns as f64 / 1e9;
        let max = self.latency_ns_max as f64 / 1e6;
        let (start, end) = if combined {
            ([("latency_ms_max", max.into()), ("model_calls", self.calls.into()), ("model_calls_without_usage", self.without_usage.into())],
             [("model_errors", self.errors.into()), ("latency_ms_mean", mean.into()), ("model_seconds", seconds.into())])
        } else {
            ([("calls", self.calls.into()), ("calls_without_usage", self.without_usage.into()), ("errors", self.errors.into())],
             [("seconds", seconds.into()), ("latency_ms_mean", mean.into()), ("latency_ms_max", max.into())])
        };
        let tokens = [("input_tokens", self.input_tokens.into()), ("cached_tokens", self.cached_tokens.into()),
                      ("cache_write_tokens", self.cache_write_tokens.into()), ("output_tokens", self.output_tokens.into())];
        let mut map: Map<String, Value> = start.into_iter().chain(tokens).chain(end).map(|(key, value)| (key.to_owned(), value)).collect();
        if self.cost_microdollars > 0 {
            map.insert("cost_microdollars".to_owned(), self.cost_microdollars.into());
        }
        map
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolTotals {
    pub calls: u64,
    pub duration_ns: u64,
    pub duration_ns_max: u64,
    pub timeouts: u64,
    pub failures: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ToolSummary {
    pub calls: u64,
    pub seconds: f64,
    pub mean_seconds: Option<f64>,
    pub max_seconds: f64,
    pub timeouts: u64,
    pub failures: u64,
}

impl ToolTotals {
    fn add(&mut self, o: &Self) {
        self.calls += o.calls;
        self.duration_ns = self.duration_ns.saturating_add(o.duration_ns);
        self.duration_ns_max = self.duration_ns_max.max(o.duration_ns_max);
        self.timeouts += o.timeouts;
        self.failures += o.failures;
    }
    pub fn summary(&self) -> ToolSummary {
        ToolSummary {
            calls: self.calls,
            seconds: self.duration_ns as f64 / 1e9,
            mean_seconds: (self.calls > 0).then(|| self.duration_ns as f64 / self.calls as f64 / 1e9),
            max_seconds: self.duration_ns_max as f64 / 1e9,
            timeouts: self.timeouts,
            failures: self.failures,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentUsage {
    pub vm: Option<String>,
    pub calls: CallTotals,
    pub models: BTreeMap<String, CallTotals>,
    pub tools: BTreeMap<String, ToolTotals>,
    /// The newest capture folded: `(mark_ns, request_id)`.
    pub request_mark: Option<(u64, String)>,
    pub trace_ino: u64,
    pub trace_end: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VmUsage {
    #[serde(with = "serde_bigint")]
    pub cpu_units: BigInt,
    #[serde(with = "serde_bigint")]
    pub memory_mib: BigInt,
    pub cpu_ns: u64,
    pub last_cpu_ns: Option<u64>,
    pub last_boot: String,
    #[serde(with = "serde_bigint")]
    pub last_ns: BigInt,
    pub rss_bytes_last: u64,
    pub rss_bytes_max: u64,
    pub rss_mib_sum: u64,
    pub samples: u64,
    pub memory_limit_bytes: Option<u64>,
    pub guaranteed_mib: Option<u64>,
    pub granted_mib: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpanTotals {
    pub spans: u64,
    pub duration_ns: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleRecord {
    pub kind: String,
    pub cause: String,
    pub at: f64,
    #[serde(with = "serde_bigint")]
    pub seq: BigInt,
    pub operation_id: Option<String>,
}

/// One telemetry tick of a workspace: the sum over its VMs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tick {
    pub at: f64,
    pub memory_mib: f64,
    pub cpu_cores: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkUsage {
    /// The key of the counter last recorded for this workspace.
    pub counter: String,
    pub agents: BTreeMap<String, AgentUsage>,
    pub vms: BTreeMap<String, VmUsage>,
    pub ticks: u64,
    pub memory_mib_tick_sum: u64,
    pub memory_bytes_max: u64,
    pub memory_bytes_last: u64,
    pub recent: VecDeque<Tick>,
    pub overhead: BTreeMap<String, SpanTotals>,
    /// Multiplet time inside agent time (renders, spans outside the window).
    pub agent_overhead_ns: u64,
    pub lifecycle: VecDeque<LifecycleRecord>,
    pub lifecycle_counts: BTreeMap<String, u64>,
    pub stop_reason: Option<String>,
    /// Model call latency and time to first token: counts per log bucket (`bucket`).
    pub latency_hist: BTreeMap<u16, u64>,
    pub ttft_hist: BTreeMap<u16, u64>,
    /// Model calls the harness admitted, and those it admitted at once.
    pub admissions: u64,
    pub admitted_immediately: u64,
    /// The log offset of the frame of its first model call (where paging them starts).
    pub calls_from: Option<u64>,
}

impl WorkUsage {
    fn note(&mut self, kind: &str, cause: &str, at: f64, seq: &BigInt, operation_id: Option<&String>) {
        *self.lifecycle_counts.entry(format!("{kind}:{cause}")).or_default() += 1;
        if kind == "stop" {
            self.stop_reason = Some(cause.into());
            // The windowed ticks describe a running fleet only.
            self.recent.clear();
        }
        if self.lifecycle.len() == LIFECYCLE_KEPT {
            self.lifecycle.pop_front();
        }
        self.lifecycle.push_back(LifecycleRecord { kind: kind.into(), cause: cause.into(), at, seq: seq.clone(), operation_id: operation_id.cloned() });
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetUsage {
    pub fleet: String,
    pub counter: String,
    pub uid: Option<String>,
    pub boot: String,
    #[serde(with = "serde_bigint")]
    pub since_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub last_ns: BigInt,
    pub vms: BTreeMap<String, VmUnit>,
    pub agents: Vec<AgentRef>,
    #[serde(with = "serde_bigint")]
    pub rate: BigInt,
    #[serde(with = "serde_bigint")]
    pub active_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub agent_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub unit_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub multiplet_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_agent_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_unit_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_cpu_unit_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_memory_mib_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_unbound_agent_ns: BigInt,
    pub ready: bool,
    pub epoch: String,
    #[serde(with = "serde_bigint")]
    pub opened_billable_ns: BigInt,
    #[serde(with = "serde_opt_bigint")]
    pub opened_sequence: Option<BigInt>,
    #[serde(with = "serde_bigint")]
    pub credit_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub records: BigInt,
    #[serde(with = "serde_bigint")]
    pub first_seq: BigInt,
    #[serde(with = "serde_bigint")]
    pub last_seq: BigInt,
    /// Recent closed Multiplet-window intervals in `boot`, and the open one's start.
    pub windows: Vec<(String, String)>,
    #[serde(with = "serde_opt_bigint")]
    pub window_open: Option<BigInt>,
    pub traced_window_ns: u64,
}

impl FleetUsage {
    pub fn new(fleet: &str, counter: &str) -> Self {
        Self { fleet: fleet.into(), counter: counter.into(), ..Default::default() }
    }
    pub fn open(&self) -> bool { !self.vms.is_empty() || !self.agents.is_empty() }
    fn close_window(&mut self) {
        if let Some(start) = self.window_open.take() {
            if self.windows.len() == WINDOWS_KEPT {
                self.windows.remove(0);
            }
            self.windows.push((start.to_string(), self.since_ns.to_string()));
        }
    }
    /// The part of `[from, to]` inside this counter's recorded Multiplet windows.
    fn in_window(&self, from: &BigInt, to: &BigInt) -> BigInt {
        let mut spans: Vec<(BigInt, BigInt)> = self.windows.iter()
            .filter_map(|(s, e)| Some((s.parse().ok()?, e.parse().ok()?))).collect();
        if let Some(s) = &self.window_open {
            spans.push((s.clone(), to.clone()));
        }
        spans.iter().map(|(s, e)| (e.min(to) - s.max(from)).max(0.into())).sum()
    }
}

fn new_identity() -> Arc<()> { Arc::new(()) }
fn default_fold_version() -> BigInt { VERSION.into() }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Projection {
    #[serde(skip, default = "new_identity")]
    pub(crate) identity: Arc<()>,
    #[serde(with = "serde_bigint", default = "default_fold_version")]
    pub v: BigInt,
    #[serde(with = "serde_bigint")]
    pub offset: BigInt,
    #[serde(with = "serde_bigint")]
    pub tail: BigInt,
    #[serde(with = "serde_bigint")]
    pub seq: BigInt,
    pub boot: String,
    #[serde(with = "serde_bigint")]
    pub mono_ns: BigInt,
    pub wall: f64,
    pub fleets: BTreeMap<String, FleetUsage>,
    pub works: BTreeMap<String, WorkUsage>,
    pub reservations: BTreeMap<String, Reserved>,
    pub last_reservations: BTreeMap<String, Reserved>,
    #[serde(with = "serde_bigint")]
    pub ignored: BigInt,
    /// In a union of logs (`fleets::NodeFold`): each counter's clock, the newest instant of
    /// the log it is folded from (`clock`). Derived from the parts, never stored.
    #[serde(skip)]
    pub clocks: BTreeMap<String, BigInt>,
    /// In a union of logs: the newest instant of the node's own log in this boot (its boot
    /// frame), below which no counter's clock reads. Derived, never stored.
    #[serde(skip)]
    pub node_ns: BigInt,
}

impl PartialEq for Projection {
    fn eq(&self, o: &Self) -> bool { encode(self) == encode(o) }
}

impl Default for Projection {
    fn default() -> Self {
        Self {
            identity: Arc::new(()), v: VERSION.into(), offset: 0.into(), tail: 0.into(), seq: 0.into(),
            boot: String::new(), mono_ns: 0.into(), wall: 0.0, fleets: BTreeMap::new(), works: BTreeMap::new(),
            reservations: BTreeMap::new(), last_reservations: BTreeMap::new(), ignored: 0.into(),
            clocks: BTreeMap::new(), node_ns: 0.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    pub active_ns: BigInt,
    pub agent_ns: BigInt,
    pub unit_ns: BigInt,
    pub credit_ns: BigInt,
    pub running: bool,
    pub records: BigInt,
    pub multiplet_ns: BigInt,
    pub billable_agent_ns: BigInt,
    pub billable_unit_ns: BigInt,
    pub billable_cpu_unit_ns: BigInt,
    pub billable_memory_mib_ns: BigInt,
    pub billable_unbound_agent_ns: BigInt,
}
impl Usage {
    pub fn billable_ns(&self) -> BigInt { &self.active_ns - &self.multiplet_ns }
}

pub fn encode(p: &Projection) -> Vec<u8> { serde_json::to_vec(p).expect("projection JSON") }
pub fn decode(data: &[u8]) -> Result<Projection> {
    serde_json::from_slice(data).map_err(|e| Error::invalid(format!("invalid projection cache: {e}")))
}
pub fn key(fleet: &str, counter: &str) -> String { format!("{fleet}#{counter}") }

/// usage.unit_rate over a membership: ticks per microsecond.
pub fn unit_rate(vms: &BTreeMap<String, VmUnit>, agents: &[AgentRef]) -> BigInt {
    let mut sharers: HashMap<&str, i128> = HashMap::new();
    for agent in agents { *sharers.entry(agent.vm.as_str()).or_insert(0) += 1; }
    let present: HashSet<&str> = vms.keys().map(String::as_str).collect();
    let mut total = BigInt::from(
        sharers.iter().filter(|(vm, _)| !present.contains(**vm)).map(|(_, c)| *c).sum::<i128>() * TICKS,
    );
    for vm in vms.values() {
        let count = sharers.get(vm.id.as_str()).copied().unwrap_or(0);
        total += BigInt::from(TICKS.max(count * TICKS)).max(&vm.cpu_units * 512).max(&vm.memory_mib * 25);
    }
    total
}

fn resource_rates(vms: &BTreeMap<String, VmUnit>, agents: &[AgentRef]) -> (BigInt, BigInt, i128) {
    let mut cpu_units = BigInt::from(0);
    let mut memory_mib = BigInt::from(0);
    for vm in vms.values() {
        cpu_units += &vm.cpu_units;
        memory_mib += &vm.memory_mib;
    }
    let unbound = agents.iter().filter(|a| a.vm.is_empty()).count() as i128;
    (cpu_units, memory_mib, unbound)
}

fn accrue(f: &mut FleetUsage, until: &BigInt, counted: Option<(BTreeMap<String, VmUnit>, Vec<AgentRef>)>) {
    let (open, agents, rate, cpu_units, memory_mib, unbound) = match &counted {
        None => {
            let (c, m, u) = resource_rates(&f.vms, &f.agents);
            (f.open(), f.agents.len() as i128, f.rate.clone(), c, m, u)
        }
        Some((vms, agents)) => {
            let (c, m, u) = resource_rates(vms, agents);
            (!vms.is_empty() || !agents.is_empty(), agents.len() as i128, unit_rate(vms, agents), c, m, u)
        }
    };
    let window = open && !(agents > 0 && f.ready);
    if window && f.window_open.is_none() {
        f.window_open = Some(f.since_ns.clone());
    } else if !window {
        f.close_window();
    }
    if open && until > &f.since_ns {
        let dt = until - &f.since_ns;
        f.active_ns += &dt;
        f.agent_ns += &dt * agents;
        f.unit_ns += &dt * &rate;
        if agents > 0 && f.ready {
            f.billable_agent_ns += &dt * agents;
            f.billable_unit_ns += &dt * &rate;
            f.billable_cpu_unit_ns += &dt * &cpu_units;
            f.billable_memory_mib_ns += &dt * &memory_mib;
            f.billable_unbound_agent_ns += &dt * unbound;
        } else {
            f.multiplet_ns += &dt;
        }
    }
    if until > &f.since_ns { f.since_ns = until.clone(); }
}

fn close(f: &mut FleetUsage, at: &BigInt) {
    accrue(f, at, None);
    f.credit_ns += (at - &f.last_ns).max(0.into());
    f.vms.clear();
    f.agents.clear();
    f.rate = 0.into();
    f.close_window();
}

/// `p` as the first frame of a later boot leaves it: every incarnation open in its boot
/// closed at the last instant it recorded. A fold whose log has not been written since a
/// reboot reads as this (`fleets::union`).
pub fn closed_at_boot_end(p: &Projection) -> Projection {
    let mut closed = p.clone();
    close_boot(&mut closed, &(&p.seq + 1));
    closed
}

fn close_boot(p: &mut Projection, seq: &BigInt) {
    let (boot, mono_ns, wall) = (p.boot.clone(), p.mono_ns.clone(), p.wall);
    for f in p.fleets.values_mut() {
        if f.open() && f.boot == boot {
            close(f, &mono_ns);
            p.works.entry(f.fleet.clone()).or_default().note("stop", "reboot", wall, seq, None);
        }
        f.windows.clear();
    }
}

fn ensure_fleet<'a>(p: &'a mut Projection, fleet: &str, counter: &str, seq: &BigInt) -> &'a mut FleetUsage {
    let k = key(fleet, counter);
    let (boot, mono) = (p.boot.clone(), p.mono_ns.clone());
    let f = p.fleets.entry(k).or_insert_with(|| {
        let mut f = FleetUsage::new(fleet, counter);
        f.boot = boot.clone();
        f.since_ns = mono.clone();
        f.first_seq = seq.clone();
        f
    });
    if f.boot != boot { f.boot = boot; f.since_ns = mono; }
    f
}

fn adopt(f: &mut FleetUsage, r: &super::schema::Adopted) -> bool {
    if f.records != 0.into() {
        return false;
    }
    f.active_ns = r.active_ns.clone();
    f.agent_ns = r.agent_ns.clone();
    f.unit_ns = r.unit_ns.clone();
    f.multiplet_ns = r.multiplet_ns.clone();
    f.opened_billable_ns = &r.active_ns - &r.multiplet_ns;
    f.billable_agent_ns = r.billable_agent_ns.as_ref().unwrap_or(&r.agent_ns).clone();
    f.billable_unit_ns = r.billable_unit_ns.as_ref().unwrap_or(&r.unit_ns).clone();
    f.epoch = r.epoch.clone().unwrap_or_default();
    f.opened_sequence = r.sequence.clone();
    f.vms = r.vms.iter().map(|v| (v.id.clone(), v.clone())).collect();
    f.agents = r.agents.clone();
    f.uid = r.uid.clone();
    f.ready = !r.agents.is_empty(); // a running fleet adopted at work
    true
}

/// Fold one frame (whose line spans [start, end) of the log) into `p`.
pub fn apply(p: &mut Projection, frame: &Frame, end: u64, start: u64) {
    if frame.boot != p.boot {
        close_boot(p, &frame.seq);
        p.boot = frame.boot.clone();
        p.mono_ns = frame.mono_ns.clone();
    }
    if frame.mono_ns > p.mono_ns { p.mono_ns = frame.mono_ns.clone(); }
    p.wall = frame.wall;
    let (t, boot, wall, seq) = (p.mono_ns.clone(), p.boot.clone(), frame.wall, frame.seq.clone());

    let mut grouped: BTreeMap<String, Vec<&Effect>> = BTreeMap::new();
    for e in &frame.effects {
        if let Some((fleet, counter)) = e.fleet_counter() {
            grouped.entry(key(fleet, counter)).or_default().push(e);
        }
    }
    let mut ignored = 0;
    for (k, records) in grouped {
        let (fleet, counter) = records[0].fleet_counter().expect("counter record");
        let work = p.works.entry(fleet.to_string()).or_default();
        work.counter = k.clone();
        let mut notes = Vec::new();
        let mut started = Vec::new();
        let f = ensure_fleet(p, fleet, counter, &seq);
        let (mut void_vms, mut void_harness) = (HashSet::<String>::new(), false);
        for r in &records {
            match r {
                Effect::VmExited { vms, cause, .. } if cause == "never_ran" =>
                    void_vms.extend(vms.iter().cloned()),
                Effect::HarnessExited { cause, .. } if cause == "never_ran" => void_harness = true,
                _ => {}
            }
        }
        let counted = (!void_vms.is_empty() || void_harness).then(|| {
            let mut vms = f.vms.clone();
            vms.retain(|id, _| !void_vms.contains(id));
            (vms, if void_harness { Vec::new() } else { f.agents.clone() })
        });
        accrue(f, &t, counted);
        for r in &records {
            match r {
                Effect::VmStarted { vms, uid, .. } => {
                    for v in vms {
                        f.vms.insert(v.id.clone(), v.clone());
                        started.push(v.clone());
                    }
                    if uid.as_deref().is_some_and(|u| !u.is_empty()) { f.uid = uid.clone(); }
                }
                Effect::VmExited { vms, cause, .. } => {
                    let removed: HashSet<&str> = vms.iter().map(String::as_str).collect();
                    f.vms.retain(|id, _| !removed.contains(id.as_str()));
                    if cause == "crashed" || cause == "never_ran" { notes.push(("vm_exit", cause.clone())); }
                }
                Effect::HarnessStarted { agents, uid, .. } => {
                    f.agents = agents.clone();
                    f.ready = false;
                    if uid.as_deref().is_some_and(|u| !u.is_empty()) { f.uid = uid.clone(); }
                }
                Effect::HarnessExited { cause, .. } => {
                    f.agents.clear();
                    f.ready = false;
                    if cause == "crashed" || cause == "never_ran" { notes.push(("harness_exit", cause.clone())); }
                }
                Effect::Ready { ready, .. } => f.ready = *ready && !f.agents.is_empty(),
                Effect::Adopted(r) => if !adopt(f, r) { ignored += 1 },
                Effect::SequenceCarried { sequence, .. } => {
                    if f.opened_sequence.is_none() && !f.epoch.is_empty() { f.opened_sequence = Some(sequence.clone()) } else { ignored += 1 }
                }
                _ => {}
            }
        }
        // A record that ends the agents' work closes the window it opened at once.
        accrue(f, &t, None);
        if !f.open() { f.close_window(); }
        f.rate = unit_rate(&f.vms, &f.agents);
        f.records += records.len() as i128;
        f.last_ns = t.clone();
        f.last_seq = seq.clone();
        let agents = f.agents.clone();
        let work = p.works.get_mut(fleet).expect("inserted");
        for v in started {
            let u = work.vms.entry(v.id.clone()).or_default();
            u.cpu_units = v.cpu_units;
            u.memory_mib = v.memory_mib;
        }
        for a in agents {
            let vm = Some(a.vm.as_str()).filter(|v| !v.is_empty()).map(str::to_owned);
            let entry = work.agents.entry(a.id.clone()).or_default();
            if vm.is_some() { entry.vm = vm; }
        }
        for (kind, cause) in notes { work.note(kind, &cause, wall, &seq, None); }
    }

    for e in &frame.effects {
        match e {
            Effect::ModelCall(m) => {
                let w = p.works.entry(m.fleet.clone()).or_default();
                let a = w.agents.entry(m.agent.clone()).or_default();
                // An attempt is `(mark_ns, request_id)`: a capture the harness rewrote
                // (a refused session resent) is a later mark, so a second attempt.
                let mark = (m.mark_ns, m.request_id.clone());
                if a.request_mark.as_ref().is_none_or(|seen| &mark > seen) {
                    a.request_mark = Some(mark);
                } else if !m.historical {
                    ignored += 1;
                    continue;
                }
                w.calls_from.get_or_insert(start);
                let delta = CallTotals {
                    calls: 1, without_usage: u64::from(!m.usage), errors: u64::from(m.error.is_some() || m.status.is_some_and(|s| s >= 400)),
                    input_tokens: m.input_tokens, cached_tokens: m.cached_tokens, cache_write_tokens: m.cache_write_tokens,
                    output_tokens: m.output_tokens, cost_microdollars: m.cost_microdollars, latency_ns: m.latency_ns, latency_ns_max: m.latency_ns,
                };
                a.calls.add(&delta);
                a.models.entry(m.model.clone()).or_default().add(&delta);
                *w.latency_hist.entry(bucket(m.latency_ns)).or_default() += 1;
                if let Some(ttft) = m.ttft_ns { *w.ttft_hist.entry(bucket(ttft)).or_default() += 1; }
            }
            Effect::TraceChunk(c) => {
                let work = p.works.entry(c.fleet.clone()).or_default();
                let a = work.agents.entry(c.agent.clone()).or_default();
                let resync = c.reset_from.is_some_and(|from| a.trace_ino == c.ino && from == a.trace_end && c.start == 0);
                if a.trace_ino == c.ino && c.start < a.trace_end && !resync {
                    ignored += 1;
                    continue;
                }
                (a.trace_ino, a.trace_end) = (c.ino, c.end);
                for tc in &c.tools {
                    a.tools.entry(tc.tool.clone()).or_default().add(&ToolTotals {
                        calls: 1, duration_ns: tc.duration_ns, duration_ns_max: tc.duration_ns,
                        timeouts: u64::from(tc.timed_out), failures: u64::from(tc.failed || tc.exit_code.is_some_and(|c| c != 0)),
                    });
                }
                work.admissions += c.admissions;
                work.admitted_immediately += c.admitted_immediately;
                if c.renders > 0 {
                    let o = work.overhead.entry("harness_render".into()).or_default();
                    o.spans += c.renders;
                    o.duration_ns = o.duration_ns.saturating_add(c.render_ns);
                    work.agent_overhead_ns = work.agent_overhead_ns.saturating_add(c.render_ns);
                }
            }
            Effect::ResourceSampleBatch { samples, ticks } => {
                // Per fleet: its memory at the window's end and its CPU cores over it.
                let mut ends: BTreeMap<&str, (u64, Option<f64>)> = BTreeMap::new();
                for s in samples {
                    let v = p.works.entry(s.fleet.clone()).or_default().vms.entry(s.vm.clone()).or_default();
                    let end = ends.entry(&s.fleet).or_default();
                    if let Some(cur) = s.cpu_usage_ns {
                        let same = v.last_boot == boot;
                        let delta = match v.last_cpu_ns { Some(prev) if same && cur >= prev => cur - prev, _ => cur };
                        if same && v.last_cpu_ns.is_some() && t > v.last_ns {
                            let dt = (&t - &v.last_ns).to_f64().unwrap_or(f64::INFINITY);
                            *end.1.get_or_insert(0.0) += delta as f64 / dt;
                        }
                        v.cpu_ns = v.cpu_ns.saturating_add(delta);
                        v.last_cpu_ns = Some(cur);
                        (v.last_boot, v.last_ns) = (boot.clone(), t.clone());
                    }
                    if let Some(rss) = s.memory_rss_bytes {
                        v.rss_bytes_last = rss;
                        v.rss_bytes_max = v.rss_bytes_max.max(s.memory_rss_max_bytes.unwrap_or(rss).max(rss));
                        v.rss_mib_sum = v.rss_mib_sum.saturating_add(s.memory_rss_mib_sum.unwrap_or(rss / MIB));
                        end.0 = end.0.saturating_add(rss);
                    }
                    if s.memory_limit_bytes.is_some() { v.memory_limit_bytes = s.memory_limit_bytes; }
                    if s.guaranteed_mib.is_some() { v.guaranteed_mib = s.guaranteed_mib; }
                    if s.granted_mib.is_some() { v.granted_mib = s.granted_mib; }
                    v.samples += s.samples;
                }
                for (fleet, (bytes, cores)) in ends {
                    let summary = ticks.iter().find(|t| t.fleet == fleet);
                    let w = p.works.get_mut(fleet).expect("sampled");
                    let (n, mib_sum, max) = summary.map_or((1, bytes / MIB, bytes), |t| (t.ticks, t.memory_mib_sum, t.memory_bytes_max));
                    w.ticks += n;
                    w.memory_mib_tick_sum = w.memory_mib_tick_sum.saturating_add(mib_sum);
                    w.memory_bytes_max = w.memory_bytes_max.max(max);
                    w.memory_bytes_last = bytes;
                    if w.recent.len() == RECENT_TICKS { w.recent.pop_front(); }
                    w.recent.push_back(Tick { at: wall, memory_mib: bytes as f64 / MIB as f64, cpu_cores: cores });
                }
            }
            Effect::OverheadSpan(o) => span(p, &o.fleet, &o.kind, o.duration_ns, &t),
            Effect::FleetLifecycle(l) => {
                let work = p.works.entry(l.fleet.clone()).or_default();
                // A retried operation records once: the same operation's same kind again is a duplicate.
                if l.operation_id.is_some() && work.lifecycle.back().is_some_and(|last| last.kind == l.kind && last.operation_id == l.operation_id) {
                    ignored += 1;
                    continue;
                }
                work.note(&l.kind, &l.cause, wall, &seq, l.operation_id.as_ref());
                for (stage, ns) in &l.stages {
                    let o = work.overhead.entry(format!("{}.{stage}", l.kind)).or_default();
                    o.spans += 1;
                    o.duration_ns = o.duration_ns.saturating_add(*ns);
                }
                if l.duration_ns > 0 { span(p, &l.fleet, &l.kind, l.duration_ns, &t); }
            }
            Effect::Reserved(r) => {
                // The last reservation of each workspace (a fleet's earlier uids' go).
                if let Some(work) = &r.work {
                    p.last_reservations.retain(|uid, old| uid == &r.uid || old.work.as_ref() != Some(work));
                }
                p.reservations.insert(r.uid.clone(), r.clone());
                p.last_reservations.insert(r.uid.clone(), r.clone());
            }
            Effect::Released { uid } => { p.reservations.remove(uid); }
            _ => {}
        }
    }
    p.ignored += ignored;
    p.seq = seq;
    p.offset = end.into();
    p.tail = start.into();
}

/// The log bucket of a duration: eight per doubling of microseconds (about 9% wide).
fn bucket(ns: u64) -> u16 {
    (((ns / 1000).max(1) as f64).log2() * 8.0).floor() as u16
}

/// The `q` quantile (nearest rank) of a bucket histogram, in milliseconds: the
/// geometric middle of its bucket.
pub fn quantile_ms(hist: &BTreeMap<u16, u64>, q: f64) -> Option<f64> {
    let n: u64 = hist.values().sum();
    let rank = ((n.checked_sub(1)?) as f64 * q).floor() as u64;
    let mut seen = 0;
    hist.iter().find(|(_, c)| { seen += **c; seen > rank }).map(|(b, _)| 2f64.powf((*b as f64 + 0.5) / 8.0) / 1000.0)
}

/// A Multiplet span of `duration_ns` that ended at `t`: the part inside the counter's
/// Multiplet window is traced window time, the rest Multiplet time inside agent time.
/// The window is as the last counter record left it (it changes only at one), so the
/// overlap is read without accruing: a span never moves a counter.
fn span(p: &mut Projection, fleet: &str, kind: &str, duration_ns: u64, t: &BigInt) {
    let work = p.works.entry(fleet.to_string()).or_default();
    let o = work.overhead.entry(kind.to_string()).or_default();
    o.spans += 1;
    o.duration_ns = o.duration_ns.saturating_add(duration_ns);
    let counter = work.counter.clone();
    let inside = match p.fleets.get_mut(&counter).filter(|f| f.boot == p.boot) {
        Some(f) => {
            let inside = f.in_window(&(t - BigInt::from(duration_ns)), t).to_u64().unwrap_or(0);
            f.traced_window_ns = f.traced_window_ns.saturating_add(inside);
            inside
        }
        None => 0,
    };
    let work = p.works.get_mut(fleet).expect("inserted");
    work.agent_overhead_ns = work.agent_overhead_ns.saturating_add(duration_ns - inside);
}

pub fn replay(path: &Path) -> Result<Projection> {
    let (mut p, mut start) = (Projection::default(), 0);
    for result in effects_log::read(path, 0) {
        let (frame, end) = result?;
        apply(&mut p, &frame, end, start);
        start = end;
    }
    Ok(p)
}

/// The instant counter `k`'s open interval is billed up to from the fold: the newest frame of
/// the log it is folded from (a fleet's own log, which the host's heartbeat writes while it
/// runs), never earlier than the node log's boot frame. Another fleet's frames never move
/// it, so a fleet reads the same in its own fold (`NodeFold::scoped`) as in the node's.
/// In the fold of one log, that log's newest instant.
pub fn clock(p: &Projection, k: &str) -> BigInt {
    match p.clocks.get(k) {
        Some(ns) => ns.max(&p.node_ns).clone(),
        None => p.mono_ns.clone(),
    }
}

/// Counter `k`'s usage, its open interval billed up to `mono_ns` when `boot` is the fold's
/// (a live reading), else up to the fold's `clock`.
pub fn usage(p: &Projection, k: &str, boot: &str, mono_ns: impl Into<BigInt>) -> Option<Usage> {
    let f = p.fleets.get(k)?;
    let (mut active, mut agent, mut unit, mut credit, mut bare, mut billed_agent, mut billed_unit, mut billed_cpu, mut billed_mem, mut billed_unbound) = (
        f.active_ns.clone(), f.agent_ns.clone(), f.unit_ns.clone(), f.credit_ns.clone(),
        f.multiplet_ns.clone(), f.billable_agent_ns.clone(), f.billable_unit_ns.clone(),
        f.billable_cpu_unit_ns.clone(), f.billable_memory_mib_ns.clone(), f.billable_unbound_agent_ns.clone(),
    );
    let mut running = f.open() && f.boot == p.boot;
    if running {
        let clock = clock(p, k);
        let until = if boot == p.boot { mono_ns.into() } else { clock.clone() };
        let dt = (until - &f.since_ns).max(0.into());
        let agents = f.agents.len() as i128;
        let (cpu_units, memory_mib, unbound) = resource_rates(&f.vms, &f.agents);
        active += &dt;
        agent += &dt * agents;
        unit += &dt * &f.rate;
        if agents > 0 && f.ready {
            billed_agent += &dt * agents;
            billed_unit += &dt * &f.rate;
            billed_cpu += &dt * &cpu_units;
            billed_mem += &dt * &memory_mib;
            billed_unbound += &dt * unbound;
        } else {
            bare += &dt;
        }
        if boot != p.boot { credit += (&clock - &f.last_ns).max(0.into()); running = false; }
    }
    Some(Usage {
        active_ns: active, agent_ns: agent, unit_ns: unit, credit_ns: credit, running,
        records: f.records.clone(), multiplet_ns: bare, billable_agent_ns: billed_agent,
        billable_unit_ns: billed_unit, billable_cpu_unit_ns: billed_cpu,
        billable_memory_mib_ns: billed_mem, billable_unbound_agent_ns: billed_unbound,
    })
}

fn ns_to_s(ns: &BigInt) -> f64 { ns.to_f64().unwrap_or(0.0) / 1e9 }
fn mib(bytes: u64) -> f64 { (bytes as f64 / MIB as f64 * 100.0).round() / 100.0 }

/// The US-23 and SR-04 accounting of one counter and its workspace, from L2 only:
/// aggregates, in the fleet spec's model names. It holds no provider model name, no
/// error text and no operation id, so it can go to a customer as it is.
pub(crate) fn fleet_accounting(p: &Projection, f: &FleetUsage, u: &Usage, agent_filter: Option<&str>) -> Value {
    static EMPTY: std::sync::LazyLock<WorkUsage> = std::sync::LazyLock::new(WorkUsage::default);
    let w = p.works.get(&f.fleet).unwrap_or(&EMPTY);
    let uid = f.uid.as_deref().or_else(|| f.counter.strip_prefix("u:")).unwrap_or("");
    let (active_s, multiplet_s) = (ns_to_s(&u.active_ns), ns_to_s(&u.multiplet_ns));
    let traced_s = f.traced_window_ns as f64 / 1e9;
    let agent_overhead_s = w.agent_overhead_ns as f64 / 1e9;
    let overhead_s = multiplet_s + agent_overhead_s;

    let (mut calls, mut models, mut tools, mut agents) = (CallTotals::default(), BTreeMap::<&str, CallTotals>::new(), BTreeMap::<&str, ToolTotals>::new(), Map::new());
    for (id, a) in w.agents.iter().filter(|(id, _)| agent_filter.is_none_or(|want| want == id.as_str())) {
        calls.add(&a.calls);
        let mut agent_tools = ToolTotals::default();
        for (m, t) in &a.models { models.entry(m).or_default().add(t); }
        for (n, t) in &a.tools { tools.entry(n).or_default().add(t); agent_tools.add(t); }
        let mut obj = a.calls.report(true);
        obj.insert("vm".into(), json!(a.vm));
        obj.insert("models".into(), a.models.iter().map(|(k, v)| (k.clone(), Value::Object(v.report(false)))).collect::<Map<_, _>>().into());
        obj.insert("tools".into(), a.tools.iter().map(|(k, v)| (k.clone(), serde_json::to_value(v.summary()).unwrap_or_default())).collect::<Map<_, _>>().into());
        obj.insert("tool_calls".into(), agent_tools.calls.into());
        obj.insert("tool_seconds".into(), (agent_tools.duration_ns as f64 / 1e9).into());
        agents.insert(id.clone(), Value::Object(obj));
    }
    let tool_totals = tools.values().fold(ToolTotals::default(), |mut acc, t| { acc.add(t); acc });
    let cpu_ns: u64 = w.vms.values().map(|v| v.cpu_ns).fold(0, u64::saturating_add);
    let samples: u64 = w.vms.values().map(|v| v.samples).sum();
    let vms: Map<String, Value> = w.vms.iter().map(|(id, v)| (id.clone(), json!({
        "cpu_units": v.cpu_units.to_i64().unwrap_or(0), "memory_mib": v.memory_mib.to_i64().unwrap_or(0),
        "cpu_seconds": v.cpu_ns as f64 / 1e9, "memory_mib_max": mib(v.rss_bytes_max), "memory_mib_last": mib(v.rss_bytes_last),
        "memory_mib_mean": (v.samples > 0).then(|| v.rss_mib_sum as f64 / v.samples as f64),
        "memory_limit_mib": v.memory_limit_bytes.map(mib), "guaranteed_mib": v.guaranteed_mib, "granted_mib": v.granted_mib,
        "samples": v.samples,
    }))).collect();
    let active_reservation = p.reservations.get(uid);
    let reservation = active_reservation.or_else(|| p.last_reservations.get(uid)).map(|r| json!({
        "active": active_reservation.is_some(), "generation": r.generation.to_i64().unwrap_or(0),
        "slot": r.slot.as_ref().and_then(ToPrimitive::to_i64), "cpu": r.cpu,
        "memory_mib": r.memory_mib.to_i64().unwrap_or(0), "vms": r.vms.to_i64().unwrap_or(0),
    }));
    let mut out = calls.report(true);
    out.insert("fleet".into(), f.fleet.as_str().into());
    out.insert("uid".into(), f.uid.as_deref().into());
    out.insert("running".into(), u.running.into());
    out.insert("active_seconds".into(), active_s.into());
    out.insert("billable_seconds".into(), ns_to_s(&u.billable_ns()).into());
    out.insert("agent_seconds".into(), ns_to_s(&u.agent_ns).into());
    out.insert("billable_agent_seconds".into(), ns_to_s(&u.billable_agent_ns).into());
    if u.billable_ns() > 0.into() {
        out.insert("billable_cpu_seconds".into(), (ns_to_s(&u.billable_cpu_unit_ns) / 100.0).into());
        out.insert("billable_memory_gib_seconds".into(), (ns_to_s(&u.billable_memory_mib_ns) / 1024.0).into());
        out.insert("billable_unbound_agent_seconds".into(), ns_to_s(&u.billable_unbound_agent_ns).into());
    }
    out.insert("multiplet_seconds".into(), multiplet_s.into());
    out.insert("traced_window_seconds".into(), traced_s.into());
    out.insert("untraced_seconds".into(), (multiplet_s - traced_s).max(0.0).into());
    out.insert("agent_overhead_seconds".into(), agent_overhead_s.into());
    out.insert("overhead_seconds".into(), overhead_s.into());
    out.insert("overhead_pct".into(), (if active_s > 0.0 { overhead_s / active_s * 100.0 } else { 0.0 }).into());
    let overhead = w.overhead.iter().map(|(k, v)| (k.clone(), json!({"spans":v.spans, "seconds":v.duration_ns as f64 / 1e9}))).collect();
    out.insert("overhead_by_kind".into(), Value::Object(overhead));
    out.insert("latency_ms_p50".into(), quantile_ms(&w.latency_hist, 0.5).into());
    out.insert("latency_ms_p95".into(), quantile_ms(&w.latency_hist, 0.95).into());
    out.insert("ttft_ms_p50".into(), quantile_ms(&w.ttft_hist, 0.5).into());
    let immediate = (w.admissions > 0).then(|| (10000.0 * w.admitted_immediately as f64 / w.admissions as f64).round() / 100.0);
    out.insert("model_admitted_immediately_pct".into(), immediate.into());
    out.insert("models".into(), Value::Object(models.into_iter().map(|(k, v)| (k.to_owned(), Value::Object(v.report(false)))).collect()));
    out.insert("tool_calls".into(), tool_totals.calls.into());
    out.insert("tool_seconds".into(), (tool_totals.duration_ns as f64 / 1e9).into());
    out.insert("tool_timeouts".into(), tool_totals.timeouts.into());
    out.insert("tool_failures".into(), tool_totals.failures.into());
    out.insert("tools".into(), serde_json::to_value(tools.into_iter().map(|(k, v)| (k.to_owned(), v.summary())).collect::<BTreeMap<_, _>>()).unwrap_or_default());
    out.insert("cpu_seconds".into(), (cpu_ns as f64 / 1e9).into());
    out.insert("resource_samples".into(), samples.into());
    out.insert("memory_mib_max".into(), mib(w.memory_bytes_max).into());
    out.insert("memory_mib_last".into(), mib(w.memory_bytes_last).into());
    out.insert("memory_mib_mean".into(), (w.ticks > 0).then(|| w.memory_mib_tick_sum as f64 / w.ticks as f64).into());
    out.insert("vms".into(), Value::Object(vms));
    out.insert("agents".into(), Value::Object(agents));
    out.insert("reservation".into(), reservation.unwrap_or(Value::Null));
    let lifecycle = w.lifecycle.iter().map(|l| json!({"kind":l.kind, "cause":l.cause, "at":l.at})).collect();
    out.insert("lifecycle".into(), Value::Array(lifecycle));
    out.insert("lifecycle_counts".into(), json!(w.lifecycle_counts));
    out.insert("stop_reason".into(), w.stop_reason.as_deref().into());
    Value::Object(out)
}

#[derive(Default)]
pub struct LiveProjection(std::sync::RwLock<Arc<Projection>>);
impl LiveProjection {
    pub fn snapshot(&self) -> Arc<Projection> { self.0.read().unwrap().clone() }
    pub(crate) fn write(&self) -> std::sync::RwLockWriteGuard<'_, Arc<Projection>> { self.0.write().unwrap() }
}

pub struct Folder {
    pub path: PathBuf,
    pub cache: Option<PathBuf>,
    pub projection: Arc<LiveProjection>,
    log_identity: Option<(u64, u64)>,
    /// The checksum field of the last frame folded (the line at `tail`).
    crc: Option<effects_log::LineCrc>,
    saved: (BigInt, Option<std::time::Instant>),
    /// Create the cache's directory to save it (false: a fleet's, which only its log creates).
    pub make_cache_dir: bool,
}

fn log_identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|info| (info.dev(), info.ino()))
}

impl Folder {
    pub fn new(path: &Path, cache: Option<&Path>) -> Result<Self> {
        let mut folder = Folder {
            path: multiplet_kernel::fs::normalize(path),
            cache: cache.map(multiplet_kernel::fs::normalize),
            projection: Arc::default(),
            log_identity: None,
            crc: None,
            saved: (0.into(), None),
            make_cache_dir: true,
        };
        let identity = log_identity(&folder.path);
        let loaded = folder.load()?;
        folder.log_identity = log_identity(&folder.path);
        let mut projection = if identity == folder.log_identity { loaded } else { Projection::default() };
        if projection.offset != 0.into() {
            // The cache matched this file's frame at `tail`: continue only after it.
            let tail = projection.tail.to_u64();
            folder.crc = tail.and_then(|tail| std::fs::File::open(&folder.path).ok().and_then(|f| effects_log::crc_at(&f, tail)));
            if folder.crc.is_none() {
                projection = Projection::default();
            }
        }
        folder.projection = Arc::new(LiveProjection(std::sync::RwLock::new(Arc::new(projection))));
        folder.saved.0 = folder.projection.snapshot().offset.clone();
        Ok(folder)
    }

    fn load(&self) -> Result<Projection> {
        let Some(cache) = &self.cache else { return Ok(Projection::default()); };
        let data = match multiplet_kernel::fs::read_bytes(cache) {
            Ok(bytes) => bytes,
            Err(e) if e.is_os() => return Ok(Projection::default()),
            Err(e) => return Err(e),
        };
        let p = match decode(&data) {
            Ok(projection) => projection,
            Err(_) => return Ok(Projection::default()),
        };
        if p.v != VERSION.into() || (p.offset != 0.into() && !self.matches(&p)?) {
            return Ok(Projection::default());
        }
        Ok(p)
    }

    fn matches(&self, p: &Projection) -> Result<bool> {
        use std::io::{Read, Seek, SeekFrom};
        let (Some(tail), Some(length)) = (p.tail.to_u64(), (&p.offset - &p.tail).to_u64()) else { return Ok(false) };
        let mut line = Vec::new();
        let read = std::fs::File::open(&self.path)
            .and_then(|mut file| file.seek(SeekFrom::Start(tail)).and_then(|_| file.take(length).read_to_end(&mut line)));
        if read.is_err() {
            return Ok(false);
        }
        Ok(line.strip_suffix(b"\n").and_then(effects_log::decode_line).is_some_and(|frame| frame.seq == p.seq))
    }

    pub fn catch_up(&mut self) -> Result<Arc<LiveProjection>> {
        let mut inner = self.projection.0.write().unwrap();
        // The file opened is the one folded: one that replaced the log (the split of a
        // shared log, a recreated fleet log) is folded from 0.
        // The inode number alone does not prove that (a later rewrite can reuse it, a
        // migration can cut the log back and append again): the last frame folded,
        // its sequence and checksum, must still end where the fold stopped.
        let Some((mut frames, identity)) = effects_log::Frames::open(&self.path, 0)? else {
            return Ok(self.projection.clone());
        };
        let continues = match (inner.tail.to_u64(), inner.offset.to_u64(), &self.crc) {
            (_, Some(0), _) => true,
            (Some(tail), Some(end), Some(crc)) => frames.continues(tail, end, &inner.seq, crc),
            _ => false,
        };
        if Some(identity) != self.log_identity || !continues {
            // A replacement may come with its saved fold (the split cuts one per fleet):
            // continue from it when it names this file's frame at its tail, instead of
            // folding the whole log again.
            // The saved fold and its checksum are read by path: use them only if the path
            // still names the file `frames` reads once they are read.
            let saved = self.load()?;
            let crc = saved.tail.to_u64().filter(|_| saved.offset != 0.into())
                .and_then(|tail| std::fs::File::open(&self.path).ok().and_then(|f| effects_log::crc_at(&f, tail)));
            self.log_identity = Some(identity);
            match (crc, saved.offset.to_u64()) {
                (Some(crc), Some(offset)) if log_identity(&self.path) == Some(identity) => {
                    frames.skip_to(offset)?;
                    self.crc = Some(crc);
                    *inner = Arc::new(saved);
                }
                _ => {
                    *inner = Arc::new(Projection::default());
                    self.crc = None;
                }
            }
        } else {
            frames.skip_to(inner.offset.to_u64().unwrap_or(0))?;
        }
        let mut start = inner.offset.to_u64().unwrap_or(0);
        // The checksum follows each frame applied, so an error later in the log leaves
        // the fold continuing from the last frame it took.
        while let Some(result) = frames.next() {
            let (frame, end) = result?;
            apply(Arc::make_mut(&mut inner), &frame, end, start);
            start = end;
            self.crc = frames.last_crc();
        }
        Ok(self.projection.clone())
    }

    /// Save the cache when the fold has moved 1 MiB of log, or at all in a minute, since
    /// it was last saved (a restart then folds only the log after it).
    pub fn save_if_due(&mut self) -> Result<()> {
        let offset = self.projection.snapshot().offset.clone();
        let moved = &offset - &self.saved.0;
        let stale = self.saved.1.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(60));
        if moved > (1 << 20).into() || (moved > 0.into() && stale) {
            self.save()?;
            self.saved = (offset, Some(std::time::Instant::now()));
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        let Some(cache) = &self.cache else { return Ok(()); };
        if self.make_cache_dir {
            return save_projection(cache, &self.projection.snapshot());
        }
        // A fleet's fold is saved in its folder under its log's lock, never making either:
        // an erasure holds that lock while it removes the folder, and a folder it removed
        // stays removed (the save finds no lock, or no folder to write in).
        let lock = multiplet_kernel::fs::sibling(&self.path, ".lock");
        let lock = match std::fs::OpenOptions::new().append(true).open(&lock) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::os(&e, Some(&lock))),
        };
        let _held = multiplet_kernel::fs::flocked(lock, libc::LOCK_EX)?;
        write_projection(cache, &self.projection.snapshot())
    }
}

/// Write `p` as the saved fold at `cache` (atomically, shared with the control root's owner).
pub fn save_projection(cache: &Path, p: &Projection) -> Result<()> {
    let control = effects_log::control_root(cache);
    if let Some(parent) = cache.parent() { multiplet_kernel::fs::mkdirs(parent)?; crate::system::share(parent, control); }
    write_projection(cache, p)
}

/// `save_projection` into a folder that is there.
fn write_projection(cache: &Path, p: &Projection) -> Result<()> {
    let control = effects_log::control_root(cache);
    static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = multiplet_kernel::fs::sibling(cache, &format!(".{}.{nonce}.tmp", std::process::id()));
    std::fs::write(&temporary, encode(p)).map_err(|e| Error::os(&e, Some(&temporary)))?;
    crate::system::share(&temporary, control);
    if let Err(e) = std::fs::rename(&temporary, cache) {
        let _ = std::fs::remove_file(&temporary);
        return Err(Error::os(&e, Some(&temporary)));
    }
    Ok(())
}
