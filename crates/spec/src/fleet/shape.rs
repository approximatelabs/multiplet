//! Readers of a normalized VM's shape, and the memory-shape rule every path
//! that takes a VM in applies.
use crate::limit_registry::default;
use serde_json::{json, Number, Value};

fn field(vm: &Value, key: &str, otherwise: impl FnOnce() -> Value) -> Value {
    vm.get(key).cloned().unwrap_or_else(otherwise)
}

/// The guest's vCPUs: `vcpu`, else its CPU limit or quota rounded up, else 1.
pub fn vcpu_of(vm: &Value) -> Value {
    field(vm, "vcpu", || json!(crate::units::default_vcpu(vm).unwrap_or(1)))
}

/// Reserved CPU time (cpuQuota), defaulting to the guest vCPU count.
pub fn quota_of(vm: &Value) -> Value {
    field(vm, "cpuQuota", || vcpu_of(vm))
}

/// Burst ceiling (cpuLimit), defaulting to the guest vCPU count.
pub fn limit_of(vm: &Value) -> Value {
    field(vm, "cpuLimit", || vcpu_of(vm))
}

/// The RAM the guest sees (`memoryLimitMiB`), defaulting to the guarantee.
pub fn memory_limit_of(vm: &Value) -> Value {
    field(vm, "memoryLimitMiB", || vm["memoryMiB"].clone())
}

/// A VM with a memory limit above its guarantee opted into preemption (the host may
/// reclaim what is above the guarantee).
pub fn preemptible(vm: &Value) -> bool {
    let (limit, guarantee) = (memory_limit_of(vm).as_f64(), vm["memoryMiB"].as_f64());
    limit.zip(guarantee).is_some_and(|(l, g)| l > g)
}

/// MiB above the guarantee that the host may reclaim (0: not preemptible).
pub fn burst_of(vm: &Value) -> Value {
    let (limit, guarantee) = (memory_limit_of(vm), &vm["memoryMiB"]);
    match (limit.as_i64(), guarantee.as_i64()) {
        (Some(l), Some(g)) => json!((l - g).max(0)),
        _ => json!((limit.as_f64().unwrap_or(0.0) - guarantee.as_f64().unwrap_or(0.0)).max(0.0)),
    }
}

/// The least guarantee (memoryMiB) a VM with burst ceiling `ceiling` may have: the larger
/// of min_vm_memory_mib plus min_vm_memory_mib_per_ceiling_gib for each GiB of the ceiling
/// (the guest kernel's page tables for the RAM it sees come out of the guarantee) and the
/// ceiling over max_vm_memory_burst_ratio.
pub fn min_guarantee_mib(ceiling: f64) -> i64 {
    overhead_floor(ceiling).max((ceiling / default("max_vm_memory_burst_ratio") as f64).ceil() as i64)
}

fn overhead_floor(ceiling: f64) -> i64 {
    default("min_vm_memory_mib") as i64 + (ceiling * default("min_vm_memory_mib_per_ceiling_gib") as f64 / 1024.0).ceil() as i64
}

/// Why a VM guaranteeing `guarantee` MiB cannot have the burst ceiling `ceiling`, or None.
/// The one rule for every path that takes a VM in: the grammar (a CLI, a node at create and
/// resize) and the limits check (a control plane). A VM without a ceiling above its
/// guarantee is not held to it. A stored fleet is not checked again (normalize's
/// `bounds=false`).
pub fn memory_shape_error(guarantee: &Value, ceiling: &Value) -> Option<String> {
    memory_bounds(guarantee.as_number()?, ceiling.as_number()?)
}

pub(crate) fn memory_bounds(guarantee: &serde_json::Number, ceiling: &serde_json::Number) -> Option<String> {
    let (g, c) = (guarantee.as_f64()?, ceiling.as_f64()?);
    if c <= g {
        return None;
    }
    let need = min_guarantee_mib(c);
    if g >= need as f64 {
        return None;
    }
    let ratio = default("max_vm_memory_burst_ratio");
    // Name the term that sets the floor: for 32 GiB it is 1/8 (4096), not 512 + 1024.
    let why = if need > overhead_floor(c) {
        format!("1/{ratio} of its ceiling: a VM bursts to at most {ratio} times its guarantee")
    } else {
        format!(
            "{} plus {} MiB per GiB of ceiling: the guest kernel's overhead for its ceiling comes out of the guarantee",
            default("min_vm_memory_mib"),
            default("min_vm_memory_mib_per_ceiling_gib")
        )
    };
    Some(format!("VM memoryMiB {guarantee} is too small for its memoryLimitMiB {ceiling}: a VM that bursts guarantees at least {need} MiB ({why}); raise memoryMiB or lower memoryLimitMiB"))
}

/// The sum of numbers, an integer while every part is one.
pub(crate) fn sum<N: std::borrow::Borrow<Number>>(values: impl IntoIterator<Item = Option<N>>) -> Option<Number> {
    let (mut int, mut float, mut all_int) = (0i64, 0f64, true);
    for v in values {
        let v = v.as_ref().map(|n| n.borrow());
        match v.and_then(Number::as_i64) {
            Some(n) if all_int => int += n,
            _ => {
                all_int = false;
                float += v.and_then(Number::as_f64).unwrap_or(0.0);
            }
        }
    }
    if all_int { Some(int.into()) } else { Number::from_f64(float + int as f64) }
}

/// `{cpu, memoryMiB, vms}` of a normalized fleet document: its VMs' reserved cores and
/// memory, and their count.
pub fn resources(doc: &Value) -> Value {
    let vms = doc.pointer("/spec/vms").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let quotas = vms.iter().map(|vm| match quota_of(vm) { Value::Number(n) => Some(n), _ => None });
    json!({"cpu": sum(quotas), "memoryMiB": sum(vms.iter().map(|vm| vm["memoryMiB"].as_number())), "vms": vms.len()})
}

/// `value` when it is a UUID in canonical (lowercase, hyphenated) form.
pub fn canonical_uuid(value: &str) -> Option<&str> {
    let ok = value.len() == 36
        && value.bytes().enumerate().all(|(index, b)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        });
    ok.then_some(value)
}

/// Whether a manual lifetime also gives a fixed end (`seconds` or `warnings`).
pub(crate) fn manual_lifetime_conflict(seconds: bool, warnings: Option<&Value>) -> bool {
    seconds || warnings.is_some_and(|w| !w.is_null() && w.as_array().is_none_or(|a| !a.is_empty()))
}
