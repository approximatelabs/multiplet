//! A fleet's run in brief: its model calls (from the effects fold), agents and VMs, and
//! how much of its reserved CPU and memory it used.

use crate::storage::Store;
use kernel::{Error, Result};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub type SpecDoc = multiplet_spec::normalized::NormalizedFleetDoc;

/// A workspace's model calls as the effects fold totals them (the sums of its
/// `model_call` records), and its latency distribution; None if it has none.
pub fn model_call_totals(work: &Path) -> Option<(meter::effects::fold::CallTotals, meter::effects::fold::WorkUsage)> {
    let root = meter::execution_meter::root_of(work);
    let key = meter::effects::capture::fleet_key(&root, work).ok()?;
    let p = meter::execution_meter::fleet_projection(&root, &key).ok()?.snapshot();
    let w = p.works.get(&key)?.clone();
    let mut totals = meter::effects::fold::CallTotals::default();
    w.agents.values().for_each(|a| totals.add(&a.calls));
    (totals.calls > 0).then_some((totals, w))
}

/// The fleet's model calls in brief.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RequestSummary {
    pub requests: u64,
    pub failed: u64,
    pub without_usage: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub latency_seconds_p50: Option<f64>,
    pub latency_seconds_p95: Option<f64>,
}

pub fn request_summary(work: &Path) -> Option<RequestSummary> {
    let (t, w) = model_call_totals(work)?;
    let seconds = |q| meter::effects::fold::quantile_ms(&w.latency_hist, q).map(|ms| ms / 1000.0);
    Some(RequestSummary {
        requests: t.calls as u64,
        failed: t.errors as u64,
        without_usage: t.without_usage as u64,
        input_tokens: t.input_tokens as u64,
        output_tokens: t.output_tokens as u64,
        cached_tokens: t.cached_tokens as u64,
        cache_write_tokens: t.cache_write_tokens as u64,
        latency_seconds_p50: seconds(0.5),
        latency_seconds_p95: seconds(0.95),
    })
}

/// The fields of a fleet record the summary reads.
#[derive(Clone, Debug, Deserialize)]
pub struct FleetView {
    pub name: String,
    #[serde(default)]
    pub uid: Option<String>,
    #[serde(default)]
    pub generation: Value,
    #[serde(default)]
    pub active_seconds: Value,
    pub workspace: String,
    pub spec: multiplet_spec::normalized::NormalizedFleetDoc,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UtilizationBasis {
    pub cpu: &'static str,
    pub memory: &'static str,
}

/// ``archives.summary``: the fleet's request, token, queue and resource totals.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Summary {
    pub fleet: String,
    pub uid: Option<String>,
    pub generation: Value,
    pub active_seconds: Value,
    pub agents_current: usize,
    pub agents_peak_declared: usize,
    pub agent_identities_total: usize,
    pub vms_current: usize,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub input_token_samples: u64,
    pub output_token_samples: u64,
    pub queue_samples: u64,
    pub queue_seconds_total: u64,
    pub queue_seconds_mean: Option<f64>,
    pub vm_cpu_utilization_mean: Option<f64>,
    pub vm_memory_utilization_mean: Option<f64>,
    pub utilization_basis: UtilizationBasis,
    pub resource_samples: u64,
    pub agent_active_fraction: Option<f64>,
    pub unavailable_metrics: Vec<&'static str>,
}

pub fn summary(store: &Store, fleet: &FleetView) -> Result<Summary> {
    let work = store.root.join(&fleet.workspace);
    // CPU and memory used against what was reserved, from the L2 fold's aggregates.
    let (cpu, memory, resource_samples) = {
        let root = meter::execution_meter::root_of(&work);
        let key = meter::effects::capture::fleet_key(&root, &work).ok();
        let p = key.as_ref().and_then(|k| meter::execution_meter::fleet_projection(&root, k).ok()).map(|p| p.snapshot());
        let found = p.as_ref().zip(key.as_ref()).and_then(|(p, k)| {
            let (_, f) = meter::execution_meter::current(p, k, fleet.uid.as_deref());
            Some((f?, p.works.get(k)?))
        });
        match found {
            Some((f, w)) => {
                let samples: u64 = w.vms.values().map(|v| v.samples).sum();
                let (used, limit) = w.vms.values().filter(|v| v.samples > 0 && v.memory_limit_bytes.is_some_and(|l| l > 0))
                    .fold((0.0, 0.0), |(u, l), v| (u + v.rss_mib_sum as f64 / v.samples as f64, l + v.memory_limit_bytes.unwrap_or(0) as f64 / 1048576.0));
                let reserved: f64 = w.vms.values().map(|v| num_traits::ToPrimitive::to_f64(&v.cpu_units).unwrap_or(0.0) / 100.0).sum();
                let active = num_traits::ToPrimitive::to_f64(&f.active_ns).unwrap_or(0.0) / 1e9;
                let cpu_s: f64 = w.vms.values().map(|v| v.cpu_ns as f64 / 1e9).sum();
                let ratio = |a: f64, b: f64| (samples > 0 && b > 0.0).then(|| a / b);
                (ratio(cpu_s, active * reserved), ratio(used, limit), samples)
            }
            None => (None, None, 0),
        }
    };
    let mut peak = None;
    for document in store.connect(|db| Ok(::store::revisions::documents(db, &fleet.name)?))? {
        let spec: SpecDoc = serde_json::from_str(&document)?;
        let n = spec.spec.agents.len();
        peak = Some(peak.unwrap_or(n).max(n));
    }
    let identities = store.connect(|db| Ok(::store::identities::count(db, &fleet.name, "agents")?))?;
    let calls = model_call_totals(&work).map(|(t, _)| t).unwrap_or_default();
    let measured = (calls.calls - calls.without_usage) as u64;
    let mut unavailable = vec![];
    if cpu.is_none() {
        unavailable.push("vm_cpu_utilization_mean");
    }
    if memory.is_none() {
        unavailable.push("vm_memory_utilization_mean");
    }
    unavailable.push("agent_active_fraction");
    Ok(Summary {
        fleet: fleet.name.clone(),
        uid: fleet.uid.clone(),
        generation: fleet.generation.clone(),
        active_seconds: fleet.active_seconds.clone(),
        agents_current: fleet.spec.spec.agents.len(),
        agents_peak_declared: peak.ok_or_else(|| Error::not_found(format!("fleet {} has no revisions", fleet.name)))?,
        agent_identities_total: identities,
        vms_current: fleet.spec.spec.vms.len(),
        requests: calls.calls as u64,
        input_tokens: calls.input_tokens as u64,
        output_tokens: calls.output_tokens as u64,
        input_token_samples: measured,
        output_token_samples: measured,
        // The harness's admission queue is not in a capture: no queue samples.
        queue_samples: 0,
        queue_seconds_total: 0,
        queue_seconds_mean: None,
        vm_cpu_utilization_mean: cpu,
        vm_memory_utilization_mean: memory,
        utilization_basis: UtilizationBasis {
            cpu: "fraction of reserved CPU time over measured intervals",
            memory: "fraction of host VM cgroup memory limits, sample-weighted",
        },
        resource_samples,
        agent_active_fraction: None,
        unavailable_metrics: unavailable,
    })
}

/// Set a tar header's time; the exact time as a pax ``mtime`` when the header cannot
/// hold it (before 1970, or with nanoseconds).
pub(crate) fn tar_mtime(header: &mut tar::Header, seconds: i64, nanos: i64) -> Option<String> {
    header.set_mtime(seconds.max(0) as u64);
    (seconds < 0 || nanos != 0).then(|| {
        let nanos = i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        let magnitude = nanos.abs();
        format!("{}{}.{:09}", if nanos < 0 { "-" } else { "" }, magnitude / 1_000_000_000, magnitude % 1_000_000_000)
    })
}
