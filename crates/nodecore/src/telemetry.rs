//! Record measured VM resource observations: update `health.json` and return the
//! samples, which the node appends to L2 in one `ResourceSampleBatch` per tick.

use kernel::Result;
use meter::effects::{capture, schema::VmResourceSample};
use meter::execution_meter;
use serde_json::Value as Json;
use std::{collections::HashMap, path::Path};

fn number(v: Option<&Json>) -> Option<f64> {
    v.and_then(Json::as_f64).filter(|n| n.is_finite())
}
fn count(n: Option<&serde_json::Number>) -> Option<u64> {
    let n = n?;
    n.as_u64().or_else(|| n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
}

/// Write the host's observation of a fleet (``{at, vms: [...], ...}``) to its
/// ``health.json``, each VM with ``cpu_quota_utilization_pct`` since the previous one, and
/// return the VMs' resource samples for L2.
pub fn record(work: &Path, observation: &Json) -> Result<Vec<VmResourceSample>> {
    let path = work.join("health.json");
    let previous: Json = kernel::fs::read(&path).ok().flatten().unwrap_or_default();
    let elapsed = number(observation.get("at")).zip(number(previous.get("at"))).map_or(0.0, |(at, prior)| at - prior);
    let before: HashMap<&str, f64> = previous["vms"].as_array().into_iter().flatten()
        .filter_map(|vm| Some((vm.get("id")?.as_str()?, number(vm.get("cpu_usage_us"))?))).collect();
    let mut doc = observation.clone();
    let mut samples = Vec::new();
    for vm in doc.get_mut("vms").and_then(Json::as_array_mut).into_iter().flatten().filter_map(Json::as_object_mut) {
        let id = vm.get("id");
        let old = id.and_then(Json::as_str).and_then(|id| before.get(id));
        let usage = vm.get("cpu_usage_us").and_then(Json::as_number);
        let pct = match (old, usage.and_then(serde_json::Number::as_f64), vm.get("cpu_quota").and_then(Json::as_f64)) {
            (Some(old), Some(now), Some(quota)) if now >= *old && elapsed > 0.0 && elapsed < 30.0 && quota != 0.0 => {
                Some(100.0 * (now - old) / 1e6 / elapsed / quota)
            }
            _ => None,
        };
        let memory = vm.get("memory");
        let granted = |k: &str| count(memory.and_then(|m| m.get(k)).and_then(Json::as_number));
        samples.push(VmResourceSample {
            vm: id.map(|id| id.as_str().map_or_else(|| id.to_string(), String::from)).unwrap_or_default(),
            cpu_usage_ns: count(usage).map(|us| us.saturating_mul(1000)),
            memory_rss_bytes: count(vm.get("memory_current_bytes").and_then(Json::as_number)),
            memory_limit_bytes: count(vm.get("memory_limit_bytes").and_then(Json::as_number)),
            guaranteed_mib: granted("guarantee_mib"),
            granted_mib: granted("granted_mib"),
            ..VmResourceSample::new("", "")
        });
        vm.insert("cpu_quota_utilization_pct".into(), pct.into());
    }
    kernel::fs::atomic_json(&path, &doc)?;
    let root = execution_meter::root_of(work);
    let Ok(fleet) = capture::fleet_key(&root, work) else { return Ok(Vec::new()) };
    for sample in &mut samples { sample.fleet.clone_from(&fleet); }
    Ok(samples)
}
