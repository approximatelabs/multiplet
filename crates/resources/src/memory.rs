//! Memory admission against what VMs actually use, not only what they are guaranteed.
//!
//! The ledger proves every guarantee and RAM grant is backed by the workload pool.
//! That is necessary and not sufficient: admitting fleets solely on base guarantees while
//! running VMs burst toward their limits can fill the pool, stall reclaim demand, and
//! trigger slice OOM kills.
//!
//! Admission charges each running VM what it holds (never less than its guarantee plus
//! VMM overhead), each harness its reservation, and each new VM its guarantee, overhead,
//! and the burst VMs here really use. `headroomMiB` stays free. Whatever is measured,
//! total burst (every ceiling less its guarantee) stays within `MAX_BURST_POOLS` times
//! the pool. A fleet that does not fit is queued (`Capacity` "memory_queue: ..."); it
//! does not demand reclaim, so it never fences running VMs.

use multiplet_kernel::fs as kfs;
use std::io::Write as _;
use crate::edge::{self, mib_or};
use crate::error::{Error, Result};
use crate::model::{Profile, MIB};
use crate::observe::vm_handle;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Pool share kept free of burst (`resources.burst_headroom_mib`, else
/// `resources.burst_headroom_fraction` of the pool), truncated toward zero.
pub fn burst_headroom_mib(pool_mib: i64) -> Result<i64> {
    let config = &multiplet_config::get().resources;
    match config.burst_headroom_mib {
        Some(mib) => Ok(mib as i64),
        None => whole_mib(pool_mib as f64 * config.burst_headroom_fraction),
    }
}

fn whole_mib(value: f64) -> Result<i64> {
    if value.is_finite() && value >= i64::MIN as f64 && value < i64::MAX as f64 { Ok(value.trunc() as i64) }
    else { Err(Error::invalid("memory value is out of range")) }
}

fn checked_add(left: i64, right: i64) -> Result<i64> {
    left.checked_add(right).ok_or_else(|| Error::invalid("memory value is out of range"))
}

/// The most burst (sum of ceiling minus guarantee) a node admits, as a multiple of its
/// pool. The measured fraction falls once enough idle VMs are sampled, and one fleet's
/// burst is bounded by the default share only: spread over several fleets, ceilings
/// reached 4.3x a test node's RAM and every bursting VM died. 4 is 1 /
/// defaultBurstFraction, so the per-fleet rule never meets this cap first.
pub const MAX_BURST_POOLS: i64 = 4;

/// Pages the kernel will not give back by itself.
pub const STRANDED: [&str; 5] = ["anon", "shmem", "sock", "file_dirty", "file_writeback"];

fn mib_field(value: &Value, key: &str) -> Result<i64> { edge::whole(edge::field(value, key)?) }

/// A cgroup's memory.stat as `{key: bytes}`, or None when unreadable or malformed.
pub(crate) fn stats(group: &Path) -> Option<BTreeMap<String, i64>> {
    let text = kfs::read_text(&group.join("memory.stat")).ok()?;
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value), None) = (fields.next(), fields.next(), fields.next()) else { return None };
        out.insert(key.to_owned(), value.parse().ok()?);
    }
    Some(out)
}

/// Memory the kernel will not give back by itself, in MiB.
pub(crate) fn stranded_mib(values: &BTreeMap<String, i64>) -> Result<f64> {
    let bytes = |key: &str| values.get(key).copied().unwrap_or_default();
    let mut total = 0i64;
    for key in STRANDED { total = checked_add(total, bytes(key))?; }
    let kernel = bytes("kernel").saturating_sub(bytes("slab_reclaimable")).saturating_sub(bytes("percpu")).max(0);
    Ok(checked_add(total, kernel)? as f64 / MIB as f64)
}

/// What a VM's cgroup holds, in MiB: 0 when the group does not exist, None when it
/// exists but cannot be read.
pub fn working_set_mib(group: &Path) -> Result<Option<f64>> {
    match stats(group) {
        None => Ok(if group.exists() { None } else { Some(0.0) }),
        Some(values) => stranded_mib(&values).map(Some),
    }
}

/// One VM's guarantee, ceiling, overhead, grant, and measured working set.
#[derive(Debug, Clone, PartialEq)]
pub struct VmUse {
    pub guarantee_mib: i64,
    pub limit_mib: i64,
    pub overhead_mib: i64,
    pub grant_mib: Option<i64>,
    /// None: unreadable, charged at its grant. A grant of 0 is no grant.
    pub working_set_mib: Option<f64>,
}

impl VmUse {
    pub fn new(guarantee_mib: i64, limit_mib: i64, overhead_mib: i64, grant_mib: Option<i64>, working_set_mib: Option<f64>) -> Self {
        VmUse { guarantee_mib, limit_mib, overhead_mib, grant_mib, working_set_mib }
    }
    pub fn floor_mib(&self) -> i64 { self.guarantee_mib.saturating_add(self.overhead_mib) }
    pub fn burst_mib(&self) -> i64 { self.limit_mib.saturating_sub(self.guarantee_mib).max(0) }
    pub fn charge_mib(&self) -> f64 {
        match self.working_set_mib {
            None => self.grant_mib.filter(|grant| *grant != 0).unwrap_or(self.guarantee_mib).saturating_add(self.overhead_mib) as f64,
            Some(held) => (self.floor_mib() as f64).max(held),
        }
    }
    /// Share of its burst the VM uses. None when it cannot burst or was not measured.
    pub fn burst_fraction(&self) -> Option<f64> {
        let held = self.working_set_mib.filter(|held| *held != 0.0)?;
        let burst = self.burst_mib();
        if burst <= 0 { return None; }
        Some(((held - self.floor_mib() as f64) / burst as f64).clamp(0.0, 1.0))
    }
    fn holds(&self) -> bool { self.working_set_mib.is_some_and(|held| held != 0.0) }
}

/// Whether a plan fits, and the numbers a refusal reports.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub fits: bool,
    pub pool_mib: i64,
    pub headroom_mib: i64,
    pub used_mib: f64,
    pub need_mib: f64,
    pub burst_fraction: f64,
    pub measured_vms: i64,
    /// Burst of the node with the new VMs (each ceiling less its guarantee).
    pub burst_mib: i64,
}

fn gib(mib: f64) -> String { format!("{:.1} GiB", mib / 1024.0) }
impl Plan {
    pub fn limit_mib(&self) -> i64 { self.pool_mib.saturating_sub(self.headroom_mib) }
    pub fn burst_cap_mib(&self) -> i64 { burst_cap_mib(self.pool_mib) }
    pub fn shortfall_mib(&self) -> f64 { (self.used_mib + self.need_mib - self.limit_mib() as f64).max(0.0) }
    pub fn reason(&self) -> Result<String> {
        if self.used_mib + self.need_mib <= self.limit_mib() as f64 {
            return Ok(format!("memory_queue: the node's VMs would burst {} above their guarantees with this fleet, past {} ({MAX_BURST_POOLS}x the {} pool, the most burst a node admits)",
                gib(self.burst_mib as f64), gib(self.burst_cap_mib() as f64), gib(self.pool_mib as f64)));
        }
        Ok(format!("memory_queue: the fleet needs {} (guarantees plus {:.0}% of burst, as measured on {} VMs); running fleets use {} of {} with {} kept free; short {}",
            gib(self.need_mib), self.burst_fraction * 100.0, self.measured_vms, gib(self.used_mib), gib(self.pool_mib as f64), gib(self.headroom_mib as f64), gib(self.shortfall_mib())))
    }

}

/// The most burst a node with pool `pool_mib` admits.
pub fn burst_cap_mib(pool_mib: i64) -> i64 { pool_mib.saturating_mul(MAX_BURST_POOLS) }

fn expected_burst_fraction(existing: &[VmUse], settings: &multiplet_config::Resources) -> Result<(f64, i64)> {
    let samples: Vec<f64> = existing.iter().filter_map(VmUse::burst_fraction).collect();
    if (samples.len() as i64) < settings.min_burst_samples as i64 {
        return Ok((settings.default_burst_fraction, samples.len() as i64));
    }
    if samples.is_empty() { return Err(Error::invalid("division by zero")); }
    Ok((samples.iter().sum::<f64>() / samples.len() as f64, samples.len() as i64))
}

fn sum_i64(values: impl IntoIterator<Item = i64>) -> Result<i64> {
    let mut total = 0i64;
    for value in values { total = checked_add(total, value)?; }
    Ok(total)
}

/// Whether `new_vms` fit beside what is in use.
///
/// `measured_pool_mib` is the pools' own non-reclaimable total when both roots are
/// readable. It also holds residue no record owns, so the larger of it and the per-VM
/// sum is used, plus every guarantee not yet filled.
pub fn plan(existing_vms: &[VmUse], harness_mib: i64, new_vms: &[VmUse], new_harness_mib: i64, pool_mib: i64,
            headroom: i64, pool_overhead_mib: i64, measured_pool_mib: Option<f64>) -> Result<Plan> {
    let (fraction, measured) = expected_burst_fraction(existing_vms, &multiplet_config::get().resources)?;
    let per_vm = existing_vms.iter().map(VmUse::charge_mib).sum::<f64>() + harness_mib as f64 + pool_overhead_mib as f64;
    let mut used = per_vm;
    if let Some(pool_measured) = measured_pool_mib {
        let unfilled = existing_vms.iter().filter(|vm| vm.working_set_mib.is_some())
            .map(|vm| (vm.floor_mib() as f64 - vm.working_set_mib.unwrap_or(0.0)).max(0.0)).sum::<f64>();
        used = per_vm.max(pool_measured + unfilled);
    }
    // A new VM is expected to burst like the VMs already here. One of this plan that is
    // already running is charged what it holds.
    let mut need = new_harness_mib as f64;
    for vm in new_vms {
        need += if vm.holds() { vm.charge_mib() } else { vm.floor_mib() as f64 + fraction * vm.burst_mib() as f64 };
    }
    // A plan that adds burst may not take the node past the cap. A resize or harness
    // restart, which adds none, is never held by it.
    let burst = sum_i64(existing_vms.iter().chain(new_vms).map(VmUse::burst_mib))?;
    let adds_burst = new_vms.iter().any(|vm| vm.burst_mib() != 0 && !vm.holds());
    let within_cap = !adds_burst || burst <= burst_cap_mib(pool_mib);
    let limit = pool_mib.checked_sub(headroom).ok_or_else(|| Error::invalid("memory value is out of range"))?;
    Ok(Plan { fits: used + need <= limit as f64 && within_cap, pool_mib, headroom_mib: headroom, used_mib: used,
              need_mib: need, burst_fraction: fraction, measured_vms: measured, burst_mib: burst })
}

fn vm_use(vm: &Value, overhead_default: i64, held: Option<f64>) -> Result<VmUse> {
    let guarantee = mib_field(vm, "memoryMiB")?;
    Ok(VmUse { guarantee_mib: guarantee, limit_mib: mib_or(vm, "memoryLimitMiB", guarantee)?,
               overhead_mib: mib_or(vm, "vmmOverheadMiB", overhead_default)?,
               grant_mib: Some(mib_or(vm, "memoryGrantMiB", guarantee)?), working_set_mib: held })
}

fn placed_cgroup(vm: &Value) -> Result<bool> {
    match edge::opt(vm, "cgroup")? {
        Some(Value::String(path)) if !path.is_empty() => Ok(true),
        Some(Value::String(_)) | None => Ok(false),
        Some(_) => Err(Error::invalid("cgroup must be a path")),
    }
}

/// Raise Capacity("memory_queue: ...") when the new plan does not fit beside what
/// running fleets use. Returns the Plan otherwise.
///
/// A VM of this plan that is already running is charged what it holds, and is taken out
/// of the measured pool total so it is not counted twice.
pub fn admit(uid: &str, plan_record: &Value, records: &Map<String, Value>, config: &Value, profile: &Profile,
             vm_root: &Path, harness_root: &Path) -> Result<Plan> {
    let begun = crate::host::monotonic();
    let configured_pool = match edge::opt(config, "capacity")? {
        Some(capacity) => mib_or(capacity, "memoryMiB", 0)?,
        None => 0,
    };
    let headroom = burst_headroom_mib(configured_pool)?;
    let (mut existing, mut harness) = (Vec::new(), 0i64);
    for (uid, record) in records {
        harness = checked_add(harness, mib_or(record, "harnessMemoryMiB", 0)?)?;
        for vm in crate::enforce::vm_records(record)? {
            if edge::opt(vm, "memoryMiB")?.is_none() { continue; }
            let mut entry = vm_use(vm, 64, None)?;
            let handle = vm_handle(vm_root, uid, vm)?;
            entry.working_set_mib = working_set_mib(&handle)?;
            existing.push(entry);
        }
    }
    let overhead_default = multiplet_config::get().resources.vm_overhead_mib as i64;
    let mut new = Vec::new();
    let vms = edge::field(plan_record, "vms")?.as_array().ok_or_else(|| Error::invalid("vms must be an array"))?;
    for vm in vms {
        let held = if placed_cgroup(vm)? { working_set_mib(&vm_handle(vm_root, uid, vm)?)? } else { Some(0.0) };
        new.push(vm_use(vm, overhead_default, held)?);
    }
    let roots = [stats(vm_root), stats(harness_root)];
    let measure_s = crate::host::monotonic() - begun;
    if measure_s > 1.0 {
        // Log stalls over 1 s so slow cgroup measurement is immediately visible.
        std::io::stderr().write_all(format!("memory admission: measuring {} VMs took {measure_s:.1} s\n", existing.len()).as_bytes())?;
    }
    let mut measured = None;
    if roots.iter().all(Option::is_some) {
        let total = roots.iter().map(|root| stranded_mib(root.as_ref().unwrap())).sum::<Result<f64>>()?;
        let own = new.iter().map(|vm| match vm.working_set_mib { Some(held) if held != 0.0 => held, _ => 0.0 }).sum::<f64>();
        measured = Some((total - own).max(0.0));
    }
    let new_harness = mib_or(plan_record, "harnessMemoryMiB", 0)?;
    let pool = mib_field(edge::field(config, "capacity")?, "memoryMiB")?;
    let result = plan(&existing, harness, &new, new_harness, pool, headroom, profile.pool_overhead_mib, measured)?;
    if !result.fits { return Err(Error::capacity(result.reason()?)); }
    Ok(result)
}
