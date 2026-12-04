//! Resource arithmetic. No host IO and no billing policy here.

use serde_json::{Map, Value};

use crate::edge;
use crate::error::{Error, Result};

pub const CPU_UNITS: i64 = 100;
pub const MIB: i64 = 1024 * 1024;
pub const CONTRACT_VERSION: i64 = 1;
/// Grammar floor for a guest (`min_vm_memory_mib`).
pub const MIN_VM_MEMORY_MIB: i64 = 512;

pub(crate) fn vm_id(vm: &Value) -> Result<String> {
    edge::id_text(edge::field(vm, "id")?).map_err(|_| Error::invalid("vm id must be a string or integer"))
}

pub type CpuId = i32;

/// Round a positive CPU reservation up to a whole hundredth, using the decimal
/// text the caller submitted. `0.1` is ten hundredths, not a binary approximation.
pub fn cpu_units(text: &str) -> Result<i64> {
    hundredths(text.trim()).ok_or_else(|| Error::control("CPU minimum must be positive and finite"))
}

fn hundredths(text: &str) -> Option<i64> {
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let mantissa = mantissa.strip_prefix('+').unwrap_or(mantissa);
    if mantissa.starts_with('-') {
        return None;
    }
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) || (whole.is_empty() && fraction.is_empty()) {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return None;
    }
    let coefficient = digits.parse::<i64>().ok()?;
    let exponent = exponent.parse::<i64>().ok()?;
    let power = i128::from(exponent) - fraction.len() as i128 + 2;
    if power + digits.len() as i128 > 18 {
        return None;
    }
    if power >= 0 {
        coefficient.checked_mul(10_i64.checked_pow(power as u32)?)
    } else if -power >= digits.len() as i128 {
        Some(1)
    } else {
        let scale = 10_i64.checked_pow((-power) as u32)?;
        Some(coefficient / scale + i64::from(coefficient % scale != 0))
    }
}

pub fn cpu_total(units: impl IntoIterator<Item = Result<i64>>) -> Result<i64> {
    units.into_iter().try_fold(0i64, |sum, unit| sum.checked_add(unit?)
        .ok_or_else(|| Error::control("CPU reservation exceeds representable scheduling domain")))
}

pub(crate) fn domain_weight(units: i64) -> Result<i64> {
    if units <= 0 { return Err(Error::control("CPU minimum must be positive and finite")); }
    if units > 10_000 { return Err(Error::control("CPU reservation exceeds representable scheduling domain")); }
    Ok(units)
}

pub fn cpu_weight(value: &Value) -> Result<i64> {
    domain_weight(cpu_units(edge::decimal(value)?)?)
}

/// `cpuQuota`, else `vcpu`, else 1.
pub(crate) fn requested_cpu(vm: &Value) -> Result<Option<&Value>> {
    let fields = edge::object(vm)?;
    Ok(fields.get("cpuQuota").filter(|v| !v.is_null()).or_else(|| fields.get("vcpu").filter(|v| !v.is_null())))
}

pub(crate) fn vm_units(vm: &Value) -> Result<i64> {
    requested_cpu(vm)?.map(cpu_weight).transpose().map(|units| units.unwrap_or(CPU_UNITS))
}

pub fn vm_cpu(vm: &Value) -> Result<f64> {
    Ok(vm_units(vm)? as f64 / CPU_UNITS as f64)
}

/// CPU ceiling from a VM record, defaulting to its vCPU count.
pub(crate) fn cpu_ceiling(vm: &Value) -> Result<f64> {
    let limit = edge::opt(vm, "cpuLimit")?.or(edge::opt(vm, "vcpu")?);
    limit.map(edge::finite).transpose().map_err(|_| Error::control("CPU ceiling must be finite"))
        .map(|ceiling| ceiling.unwrap_or(1.0))
}

pub fn vm_limit(minimum_units: i64, ceiling: f64) -> Result<f64> {
    if !ceiling.is_finite() { return Err(Error::control("CPU ceiling must be finite")); }
    if ceiling + 1e-9 < domain_weight(minimum_units)? as f64 / CPU_UNITS as f64 {
        return Err(Error::control("cpuLimit is below the minimum rounded up to 0.01 CPU"));
    }
    Ok(ceiling)
}

/// CPUs that are both in `cpus` and in `workers`, in ascending id order.
pub(crate) fn worker_intersection(local: Vec<CpuId>, workers: &[CpuId]) -> Vec<CpuId> {
    let mut matched: Vec<CpuId> = local.into_iter().filter(|cpu| workers.contains(cpu)).collect();
    matched.sort_unstable();
    matched.dedup();
    matched
}

/// Host resource profile. Required for native execution.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub enabled: bool,
    pub worker_cpus: Vec<CpuId>,
    pub harness_cpus: Vec<CpuId>,
    pub control_cpus: Vec<CpuId>,
    pub domain_size: i64,
    /// Page cache a VM's disk may hold above its grant (must stay above the
    /// memcg dirty limit so guests are not throttled or OOM-killed).
    pub cache_mib: i64,
    pub harness_cpu: f64,
    pub minimum_guest_mib: i64,
    pub pool_overhead_mib: i64,
    pub inference_cpus: Vec<CpuId>,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            enabled: false,
            worker_cpus: vec![],
            harness_cpus: vec![],
            control_cpus: vec![],
            domain_size: 64,
            cache_mib: 256,
            harness_cpu: 0.25,
            minimum_guest_mib: MIN_VM_MEMORY_MIB,
            pool_overhead_mib: 64,
            inference_cpus: vec![],
        }
    }
}

impl Profile {
    pub fn from_config(config: &Value) -> Result<Profile> {
        let Some(raw) = edge::opt(config, "resourceContract")? else {
            return Ok(Profile::default());
        };
        let version = edge::object(raw)?.get("version").map(edge::whole).transpose()?;
        if version != Some(CONTRACT_VERSION) {
            return Err(Error::control("resourceContract requires version 1"));
        }
        let mut sets = Vec::new();
        for key in ["workerCpus", "harnessCpus", "controlCpus", "inferenceCpus"] {
            let optional = key == "inferenceCpus";
            let cpus = match edge::object(raw)?.get(key) {
                Some(v) => v,
                None if optional => &Value::Array(vec![]),
                None => &Value::Null,
            };
            let Some(list) = cpus.as_array() else {
                return Err(Error::control(format!("resourceContract.{key} must be distinct CPU IDs")));
            };
            let ids: Vec<CpuId> = list.iter().filter_map(edge::cpu_id).collect();
            let mut distinct = ids.clone();
            distinct.sort_unstable();
            distinct.dedup();
            if (!list.is_empty() || optional) && ids.len() == list.len() && distinct.len() == list.len() {
                sets.push(distinct);
            } else {
                return Err(Error::control(format!("resourceContract.{key} must be distinct CPU IDs")));
            }
        }
        let mut union: Vec<CpuId> = sets.iter().flatten().copied().collect();
        union.sort_unstable();
        union.dedup();
        if sets.iter().map(Vec::len).sum::<usize>() != union.len() {
            return Err(Error::control("worker, harness, control and inference CPU pools must be disjoint"));
        }
        let size = bounded_int(raw, "domainSize", 64, 1, 100)?;
        let cache = bounded_int(raw, "pageCacheMiB", 256, 0, 4096)?;
        let minimum = bounded_int(raw, "minimumGuestMemoryMiB", 512, 128, 1_048_576)?;
        let pool_overhead = bounded_int(raw, "poolOverheadMiB", 64, 0, 65536)?;
        let harness_cpu = match edge::object(raw)?.get("harnessCpu") {
            Some(v) => cpu_weight(v)? as f64 / CPU_UNITS as f64,
            None => 0.25,
        };
        let inference = sets.pop().unwrap();
        let control = sets.pop().unwrap();
        let harness = sets.pop().unwrap();
        let worker = sets.pop().unwrap();
        Ok(Profile {
            enabled: true,
            worker_cpus: worker,
            harness_cpus: harness,
            control_cpus: control,
            domain_size: size,
            cache_mib: cache,
            harness_cpu,
            minimum_guest_mib: minimum,
            pool_overhead_mib: pool_overhead,
            inference_cpus: inference,
        })
    }

    /// Pools the host can schedule: workers, inference, per-node workers, harness, control.
    pub fn pools(&self, nodes: &[Value]) -> Result<Value> {
        if !self.enabled {
            return Err(Error::control("explicit profile required"));
        }
        let mut effective = Vec::new();
        for node in nodes {
            effective.extend(edge::cpu_list(edge::field(node, "cpus")?));
        }
        let requested = self.worker_cpus.iter().chain(&self.harness_cpus).chain(&self.control_cpus);
        if !requested.clone().all(|cpu| effective.contains(cpu)) {
            return Err(Error::control("resource profile CPUs are outside the effective host cpuset"));
        }
        let mut domains = Map::new();
        for node in nodes {
            let local = worker_intersection(edge::cpu_list(edge::field(node, "cpus")?), &self.worker_cpus);
            if !local.is_empty() {
                domains.insert(edge::id_text(edge::field(node, "id")?)?, serde_json::json!(local));
            }
        }
        Ok(Value::Object(Map::from_iter([
            ("workers".into(), serde_json::json!(self.worker_cpus)),
            ("inference".into(), serde_json::json!(self.inference_cpus)),
            ("nodes".into(), Value::Object(domains)),
            ("harness".into(), serde_json::json!(self.harness_cpus)),
            ("control".into(), serde_json::json!(self.control_cpus)),
        ])))
    }
}

fn bounded_int(raw: &Value, name: &str, default: i64, lower: i64, upper: i64) -> Result<i64> {
    let value = match edge::object(raw)?.get(name) {
        None => default,
        Some(v) => edge::whole(v).map_err(|_| Error::control(format!("invalid resourceContract.{name}")))?,
    };
    if (lower..=upper).contains(&value) {
        Ok(value)
    } else {
        Err(Error::control(format!("invalid resourceContract.{name}")))
    }
}

/// Default resource contract for a host's topology.
///
/// Inference CPUs, then the first `reserve` CPUs, are in no pool. Of the rest,
/// about 1/64 (at least two) runs node control, about 1/16 (at least two) runs
/// agent harnesses, and the remainder runs agent VMs. Control and harness come
/// first so worker domains stay whole on later nodes.
pub fn derived_contract(mut nodes: Vec<(i32, Vec<CpuId>)>, reserve: i64, inference: &[CpuId]) -> Result<Profile> {
    let reserve = usize::try_from(reserve).map_err(|_| Error::control("reserveHostCpus must be a nonnegative integer"))?;
    let mut skip = inference.to_vec();
    skip.sort_unstable();
    skip.dedup();
    nodes.sort_by_key(|(id, _)| *id);
    let mut cpus = Vec::new();
    for (_, mut local) in nodes {
        local.sort_unstable();
        local.dedup();
        for cpu in local {
            if !skip.contains(&cpu) {
                cpus.push(cpu);
            }
        }
    }
    let mut cpus: Vec<CpuId> = cpus.into_iter().skip(reserve).collect();
    let control = 2.max(cpus.len() / 64);
    let harness = 2.max(cpus.len() / 16);
    if cpus.len() < control + harness + 1 {
        return Err(Error::control(format!(
            "a host needs at least {} CPUs for control, harness and VMs",
            control + harness + 1
        )));
    }
    let workers = cpus.split_off(control + harness);
    let harness_cpus = cpus.split_off(control);
    Ok(Profile {
        enabled: true,
        control_cpus: cpus,
        harness_cpus,
        worker_cpus: workers,
        inference_cpus: skip,
        ..Profile::default()
    })
}
