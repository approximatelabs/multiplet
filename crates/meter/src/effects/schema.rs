//! L2 append-only effects log record types.
//!
//! A frame is one durable append: a batch of effects that share one instant
//! `(boot, mono_ns)` read under the log's writer lock. `wall` is for people only;
//! no duration fold reads it.
//!
//! Two kinds of fleet record: counter records (`fleet`, `counter`), which open and
//! close the incarnations usage is integrated over, and workspace records (`fleet`
//! only): calls, samples, overhead and lifecycle, which belong to the workspace
//! whatever counter meters it. Every record type any earlier version wrote still
//! decodes (`adopted`, and the `receipt_start` records, which were written as
//! `vm_started`/`harness_started`), so an upgraded node replays its own log.

use num_bigint::BigInt;
use num_traits::ToPrimitive;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const VERSION: i128 = 1;

fn is_zero_u64(v: &u64) -> bool { *v == 0 }

pub const EXIT_CAUSES: [&str; 5] = ["stopped", "resized", "replaced", "never_ran", "crashed"];

pub mod serde_bigint {
    use super::*;

    pub fn serialize<S: Serializer>(v: &BigInt, s: S) -> Result<S::Ok, S::Error> {
        if let Some(n) = v.to_i64() {
            s.serialize_i64(n)
        } else if let Some(n) = v.to_u64() {
            s.serialize_u64(n)
        } else {
            s.serialize_str(&v.to_string())
        }
    }

    /// An integer of any size (serde_json's `arbitrary_precision` keeps its digits),
    /// or its decimal string. A float is refused, as msgspec refuses one for an int.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<BigInt, D::Error> {
        use serde::de::Error;
        let text = match serde_json::Value::deserialize(d)? {
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::String(s) => s,
            other => return Err(D::Error::custom(format!("expected an integer, got {other}"))),
        };
        text.parse::<BigInt>().map_err(|_| D::Error::custom(format!("not an integer: {text}")))
    }
}

pub mod serde_opt_bigint {
    use super::*;

    pub fn serialize<S: Serializer>(v: &Option<BigInt>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(n) => serde_bigint::serialize(n, s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<BigInt>, D::Error> {
        use serde::de::{Error, IntoDeserializer};
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::Null => Ok(None),
            v => serde_bigint::deserialize(v.into_deserializer()).map(Some).map_err(D::Error::custom),
        }
    }
}

/// A VM incarnation's metered size: reserved centi-CPUs and memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmUnit {
    pub id: String,
    #[serde(with = "serde_bigint")]
    pub cpu_units: BigInt,
    #[serde(with = "serde_bigint")]
    pub memory_mib: BigInt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRef {
    pub id: String,
    pub vm: String,
}

impl AgentRef {
    pub fn new(id: &str, vm: &str) -> Self {
        AgentRef { id: id.into(), vm: vm.into() }
    }
}

impl Serialize for AgentRef {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (&self.id, &self.vm).serialize(s)
    }
}

impl<'de> Deserialize<'de> for AgentRef {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (id, vm) = <(String, String)>::deserialize(d)?;
        Ok(AgentRef { id, vm })
    }
}

/// A host resource reservation (from the resource ledger).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reserved {
    pub uid: String,
    #[serde(with = "serde_bigint")]
    pub generation: BigInt,
    #[serde(with = "serde_opt_bigint")]
    pub slot: Option<BigInt>,
    pub cpu: f64,
    #[serde(with = "serde_bigint")]
    pub memory_mib: BigInt,
    #[serde(with = "serde_bigint")]
    pub vms: BigInt,
    #[serde(default)]
    pub work: Option<String>,
}

/// An opening balance written by earlier versions: a counter that existed before the
/// log was the meter, adopted once. Totals in the fold's units. Shadow-era records
/// (counter = the JSON meter's epoch) carry only the totals; later ones carry what of
/// them was billed, the control plane's epoch and, later still, its sequence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adopted {
    pub fleet: String,
    pub counter: String,
    #[serde(with = "serde_bigint")]
    pub active_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub agent_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub unit_ns: BigInt,
    pub vms: Vec<VmUnit>,
    pub agents: Vec<AgentRef>,
    #[serde(default)]
    pub uid: Option<String>,
    #[serde(with = "serde_bigint", default)]
    pub multiplet_ns: BigInt,
    #[serde(with = "serde_opt_bigint", default)]
    pub billable_agent_ns: Option<BigInt>,
    #[serde(with = "serde_opt_bigint", default)]
    pub billable_unit_ns: Option<BigInt>,
    #[serde(default)]
    pub epoch: Option<String>,
    #[serde(with = "serde_opt_bigint", default)]
    pub sequence: Option<BigInt>,
}

/// One completed model request, read from the harness's capture once its response
/// file exists. `request_id` with `agent` is its identity; `mark_ns` (the response
/// file's mtime) orders an agent's captures, so the fold keeps one watermark per
/// agent instead of every id. `model` is the name the fleet's spec uses for it;
/// `upstream_model` and `error` are as the provider gave them, for operators only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCall {
    pub fleet: String,
    pub agent: String,
    pub request_id: String,
    pub mark_ns: u64,
    /// A deduplicated row imported from the legacy request index. Its completion
    /// may precede captures already in the log.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub historical: bool,
    pub model: String,
    #[serde(default)]
    pub upstream_model: Option<String>,
    /// The response reported token usage; false: the counts below are unknown, not zero.
    pub usage: bool,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Provider-reported request cost in microdollars (1e-6 USD), e.g. OpenRouter `usage.cost`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cost_microdollars: u64,
    #[serde(default)]
    pub latency_ns: u64,
    #[serde(default)]
    pub ttft_ns: Option<u64>,
    #[serde(default)]
    pub status: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
}

/// One tool call in an agent's trace; `offset` (its line's byte offset) is its id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub offset: u64,
    pub tool: String,
    #[serde(default)]
    pub vm: Option<String>,
    #[serde(default)]
    pub duration_ns: u64,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub failed: bool,
}

/// The complete lines `[start, end)` of one agent's `trace.jsonl` (inode `ino`):
/// its tool calls, and its prompt renders (Multiplet time inside agent time).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceChunk {
    pub fleet: String,
    pub agent: String,
    pub ino: u64,
    pub start: u64,
    pub end: u64,
    #[serde(default)]
    pub tools: Vec<ToolCall>,
    #[serde(default)]
    pub renders: u64,
    #[serde(default)]
    pub render_ns: u64,
    /// Model calls admitted by the harness, and those admitted within
    /// `ADMITTED_IMMEDIATELY_NS` (their `harness_queue_ms`).
    #[serde(default)]
    pub admissions: u64,
    #[serde(default)]
    pub admitted_immediately: u64,
    /// The trace was truncated in place below this cursor: its lines are read again from 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_from: Option<u64>,
}

/// One VM's measured cgroup CPU and memory over a sample window (one record per VM
/// and window, not per tick): the CPU counter and memory at the window's end, the
/// window's peak and sum of memory, and how many ticks it summarizes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmResourceSample {
    pub fleet: String,
    pub vm: String,
    #[serde(default)]
    pub cpu_usage_ns: Option<u64>,
    #[serde(default)]
    pub memory_rss_bytes: Option<u64>,
    #[serde(default)]
    pub memory_limit_bytes: Option<u64>,
    #[serde(default)]
    pub guaranteed_mib: Option<u64>,
    #[serde(default)]
    pub granted_mib: Option<u64>,
    #[serde(default = "one")]
    pub samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_rss_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_rss_mib_sum: Option<u64>,
}

fn one() -> u64 {
    1
}

impl VmResourceSample {
    /// One tick's reading.
    pub fn new(fleet: &str, vm: &str) -> Self {
        VmResourceSample { fleet: fleet.into(), vm: vm.into(), cpu_usage_ns: None, memory_rss_bytes: None, memory_limit_bytes: None,
            guaranteed_mib: None, granted_mib: None, samples: 1, memory_rss_max_bytes: None, memory_rss_mib_sum: None }
    }
}

/// A fleet's memory over the ticks of a sample window: the sum over its VMs at each
/// tick, summed (MiB) and at its peak. A batch without one for a fleet is one tick.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetTicks {
    pub fleet: String,
    pub ticks: u64,
    pub memory_mib_sum: u64,
    pub memory_bytes_max: u64,
}

/// A Multiplet-owned span that ended at the frame's instant (a reclaim kill, ...).
/// The fold counts the part inside the fleet's Multiplet window as traced window
/// time; the rest is Multiplet time inside agent time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverheadSpan {
    pub fleet: String,
    pub kind: String,
    pub duration_ns: u64,
    #[serde(default)]
    pub vm: Option<String>,
}

/// A fleet start completed or a stop closed its usage, with the cause. `duration_ns`
/// is the operation's time up to this instant (an overhead span of kind `kind`), and
/// `stages` its breakdown, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetLifecycle {
    pub fleet: String,
    pub kind: String,
    pub cause: String,
    #[serde(default)]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub duration_ns: u64,
    #[serde(default)]
    pub stages: Vec<(String, u64)>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Effect {
    Boot,
    Heartbeat,
    VmStarted {
        fleet: String,
        counter: String,
        vms: Vec<VmUnit>,
        uid: Option<String>,
    },
    VmExited {
        fleet: String,
        counter: String,
        vms: Vec<String>,
        cause: String,
    },
    HarnessStarted {
        fleet: String,
        counter: String,
        agents: Vec<AgentRef>,
        uid: Option<String>,
    },
    HarnessExited {
        fleet: String,
        counter: String,
        cause: String,
    },
    Ready {
        fleet: String,
        counter: String,
        ready: bool,
    },
    Adopted(Adopted),
    /// The sequence the control plane last saw in a counter's epoch, carried once from
    /// the JSON meter for counters adopted before adoptions carried it.
    SequenceCarried {
        fleet: String,
        counter: String,
        #[serde(with = "serde_bigint")]
        sequence: BigInt,
    },
    Reserved(Reserved),
    Released {
        uid: String,
    },
    ModelCall(ModelCall),
    TraceChunk(TraceChunk),
    ResourceSampleBatch {
        samples: Vec<VmResourceSample>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ticks: Vec<FleetTicks>,
    },
    OverheadSpan(OverheadSpan),
    FleetLifecycle(FleetLifecycle),
}

impl<'de> Deserialize<'de> for Effect {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as DeError;
        let mut val = serde_json::Value::deserialize(d)?;
        let obj = val.as_object_mut().ok_or_else(|| D::Error::custom("effect must be an object"))?;
        let tag = obj
            .remove("t")
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| D::Error::custom("missing effect tag `t`"))?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Exit { fleet: String, counter: String, #[serde(default)] vms: Vec<String>, cause: String }
        Ok(match tag.as_str() {
            "boot" => Effect::Boot,
            "heartbeat" => Effect::Heartbeat,
            "vm_started" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { fleet: String, counter: String, vms: Vec<VmUnit>, #[serde(default)] uid: Option<String> }
                let s: S = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::VmStarted { fleet: s.fleet, counter: s.counter, vms: s.vms, uid: s.uid }
            }
            "vm_exited" => {
                let s: Exit = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::VmExited { fleet: s.fleet, counter: s.counter, vms: s.vms, cause: s.cause }
            }
            "harness_started" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { fleet: String, counter: String, agents: Vec<AgentRef>, #[serde(default)] uid: Option<String> }
                let s: S = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::HarnessStarted { fleet: s.fleet, counter: s.counter, agents: s.agents, uid: s.uid }
            }
            "harness_exited" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { fleet: String, counter: String, cause: String }
                let s: S = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::HarnessExited { fleet: s.fleet, counter: s.counter, cause: s.cause }
            }
            "ready" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { fleet: String, counter: String, #[serde(default = "default_true")] ready: bool }
                let s: S = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::Ready { fleet: s.fleet, counter: s.counter, ready: s.ready }
            }
            "adopted" => Effect::Adopted(serde::Deserialize::deserialize(val).map_err(D::Error::custom)?),
            "sequence_carried" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { fleet: String, counter: String, #[serde(with = "serde_bigint")] sequence: BigInt }
                let s: S = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::SequenceCarried { fleet: s.fleet, counter: s.counter, sequence: s.sequence }
            }
            "reserved" => Effect::Reserved(serde::Deserialize::deserialize(val).map_err(D::Error::custom)?),
            "released" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { uid: String }
                Effect::Released { uid: S::deserialize(val).map_err(D::Error::custom)?.uid }
            }
            "model_call" => Effect::ModelCall(serde::Deserialize::deserialize(val).map_err(D::Error::custom)?),
            "trace_chunk" => Effect::TraceChunk(serde::Deserialize::deserialize(val).map_err(D::Error::custom)?),
            "resource_sample_batch" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct S { samples: Vec<VmResourceSample>, #[serde(default)] ticks: Vec<FleetTicks> }
                let s: S = serde::Deserialize::deserialize(val).map_err(D::Error::custom)?;
                Effect::ResourceSampleBatch { samples: s.samples, ticks: s.ticks }
            }
            "overhead_span" => Effect::OverheadSpan(serde::Deserialize::deserialize(val).map_err(D::Error::custom)?),
            "fleet_lifecycle" => Effect::FleetLifecycle(serde::Deserialize::deserialize(val).map_err(D::Error::custom)?),
            other => {
                return Err(D::Error::custom(format!("unknown effect tag `{other}`")));
            }
        })
    }
}

impl Effect {
    /// `(fleet, counter)` of a counter record, None for the others.
    pub fn fleet_counter(&self) -> Option<(&str, &str)> {
        match self {
            Effect::VmStarted { fleet, counter, .. }
            | Effect::VmExited { fleet, counter, .. }
            | Effect::HarnessStarted { fleet, counter, .. }
            | Effect::HarnessExited { fleet, counter, .. }
            | Effect::Ready { fleet, counter, .. }
            | Effect::SequenceCarried { fleet, counter, .. } => Some((fleet, counter)),
            Effect::Adopted(a) => Some((&a.fleet, &a.counter)),
            _ => None,
        }
    }

    /// The workspace of a workspace record (calls, overhead, lifecycle), None for the others.
    pub fn workspace(&self) -> Option<&str> {
        match self {
            Effect::ModelCall(m) => Some(&m.fleet),
            Effect::TraceChunk(t) => Some(&t.fleet),
            Effect::OverheadSpan(o) => Some(&o.fleet),
            Effect::FleetLifecycle(l) => Some(&l.fleet),
            _ => None,
        }
    }
}

fn default_version() -> BigInt {
    VERSION.into()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    #[serde(with = "serde_bigint")]
    pub seq: BigInt,
    pub boot: String,
    #[serde(with = "serde_bigint")]
    pub mono_ns: BigInt,
    pub wall: f64,
    pub effects: Vec<Effect>,
    #[serde(with = "serde_bigint", default = "default_version")]
    pub v: BigInt,
}

pub fn encode_frame(frame: &Frame) -> String {
    serde_json::to_string(frame).expect("frame JSON")
}

/// A frame's payload, decoded and validated; Err says why it is not a valid frame.
pub fn decode_frame(payload: &str) -> Result<Frame, String> {
    let frame: Frame = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    if !frame.wall.is_finite() {
        return Err("wall is not finite".into());
    }
    for effect in &frame.effects {
        match effect {
            Effect::VmExited { cause, .. } | Effect::HarnessExited { cause, .. }
                if !EXIT_CAUSES.contains(&cause.as_str()) =>
            {
                return Err(format!("unknown exit cause `{cause}`"));
            }
            Effect::Reserved(r) if !r.cpu.is_finite() => return Err("reserved cpu is not finite".into()),
            _ => {}
        }
    }
    Ok(frame)
}
