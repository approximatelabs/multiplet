//! What the VM lifecycle asks of the crates above it (network, authority,
//! metering, images, resources), and the pure decisions it shares with them:
//! addresses, vCPU count, and the memory shape a bursting VM is allowed to have.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::vms::errors::{Error, Result};
use crate::vms::model::{Address, Platform, VmNetwork, VmSpec, Volume};

/// `run(snapshot)` under the authority gate. The snapshot is the authority's document.
pub type Admission = Box<dyn FnOnce(&Value) -> Result<()> + Send>;

/// The crates this one cannot depend on, implemented by the node. The launch
/// runs on the authority's thread, so an implementation is cloned into it.
pub trait Peers: Clone + Send + Sync + 'static {
    fn guest_features(&self, image: &Path) -> BTreeSet<String>;
    fn renew_guest_boot(&self, image: &Path, config: &Platform) -> Result<bool>;
    fn tap_ready(&self, address: &Address) -> Result<bool>;
    fn tap(&self, address: &Address) -> Result<()>;
    fn shape(&self, address: &Address, net: &VmNetwork) -> Result<()>;
    fn authority_check(&self, work: &Path, action: &str, permission: &Value, vm: Option<&str>) -> Result<()>;
    fn authority_effect(&self, work: &Path, action: &str, permission: &Value, vm: Option<&str>, body: &mut dyn FnMut() -> Result<()>) -> Result<()>;
    fn authority_admit(&self, work: &Path, action: &str, permission: &Value, vm: Option<&str>, run: Admission) -> Result<()>;
    fn execution_meter_ensure(&self, work: &Path, vm: &VmSpec, permission: &Value) -> Result<()>;
    fn stop_requested(&self, work: &Path) -> Result<bool>;
    fn inherit_off(&self, path: &Path) -> Result<bool>;
    fn enforce_guest(&self, group: &Path, vm: &VmSpec, booting: bool) -> Result<PathBuf>;
    fn enforce_cpu(&self, group: &Path, vm: &VmSpec) -> Result<()>;
    fn safe_memory_cap(&self, group: &Path, amount_mib: i64) -> Result<()>;
    fn harness_place(&self, root: &Path, uid: &str) -> Result<(PathBuf, PathBuf)>;
    fn harness(&self, root: &Path, uid: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)>;
    fn release_harness(&self, root: &Path, uid: &str) -> Result<bool>;
    fn profile(&self, config: &Platform) -> Result<Profile>;
    fn root_cpuset(&self) -> Result<(Vec<i64>, Vec<i64>)>;
}

pub const GUEST_BOOT_PATH: &str = "/usr/local/sbin/agent-boot";
pub const REQUIRED_GUEST_FEATURE: &str = "volume-mounts";
pub const HARNESS_SLOT: &str = "slot-";

/// What vms reads from a resource profile.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Profile {
    pub enabled: bool,
    pub harness_cpus: Vec<i64>,
}

pub const NETNS: &str = "/run/netns";

/// The fleet NFS server. Group gateways are 10.<slot>.<1..254>.1, so 10.<slot>.0.1 is free.
pub fn nfs_address(slot: impl std::fmt::Display) -> String {
    format!("10.{slot}.0.1")
}

pub fn netns_path(address: &Address) -> PathBuf {
    Path::new(NETNS).join(&address.tap)
}

pub fn slot_of(address: &Address) -> Result<i64> {
    address.slot()
}

pub const PROXY_PORT_BASE: i64 = 28000;
pub const PROXY_PORT_SPAN: i64 = 1000;

pub fn proxy_port(slot: i64) -> Result<i64> {
    if !(0..PROXY_PORT_SPAN).contains(&slot) {
        return Err(Error::control("network slot out of range for proxy port"));
    }
    Ok(PROXY_PORT_BASE + slot)
}

/// Volumes the fleet's NFS server exports. A missing file is no volumes.
pub fn volume_mounts(work: &Path) -> Result<Vec<Volume>> {
    match multiplet_kernel::fs::read::<Vec<Volume>>(&work.join("network/nfs/volumes.json"))? {
        Some(volumes) => Ok(volumes),
        None => Ok(Vec::new()),
    }
}

/// Recorded cgroup, or `root/uid/id`. Only an operator-owned plan sets `cgroup`.
pub fn vm_handle(root: &Path, uid: &str, vm: &VmSpec) -> Result<PathBuf> {
    if let Some(recorded) = vm.cgroup.as_deref().filter(|p| !p.is_empty()) {
        if recorded.as_bytes().contains(&0) {
            return Err(Error::invalid("cgroup path contains a null byte"));
        }
        return Ok(PathBuf::from(recorded));
    }
    if vm.id.as_bytes().contains(&0) || uid.as_bytes().contains(&0) {
        return Err(Error::invalid("VM id contains a null byte"));
    }
    Ok(root.join(uid).join(&vm.id))
}

pub const MIN_VM_MEMORY_MIB: i64 = 512;
pub const MIN_VM_MEMORY_MIB_PER_CEILING_GIB: i64 = 32;
pub const MAX_VM_MEMORY_BURST_RATIO: i64 = 8;

/// Whole vCPUs for a VM that omits `vcpu`: its burst ceiling, else its
/// reservation, else one. `None` when that basis is not a finite number.
pub fn default_vcpu(vm: &VmSpec) -> Option<i64> {
    let basis = vm.cpu_limit.unwrap_or_else(|| vm.cpu_quota.unwrap_or(1.0));
    // A present non-finite cpuLimit does not fall through to cpuQuota.
    if vm.cpu_limit.is_some_and(|n| !n.is_finite()) {
        return None;
    }
    if !basis.is_finite() {
        return None;
    }
    Some((basis.ceil() as i64).max(1))
}

pub fn vcpu_of(vm: &VmSpec) -> i64 {
    vm.vcpu.or_else(|| default_vcpu(vm)).unwrap_or(1)
}

pub fn memory_limit_of(vm: &VmSpec) -> i64 {
    vm.memory_limit_mib.unwrap_or(vm.memory_mib)
}

/// MiB above the guarantee that the host may reclaim. Zero is not preemptible.
pub fn burst_of(vm: &VmSpec) -> i64 {
    (memory_limit_of(vm) - vm.memory_mib).max(0)
}

fn ceil_mul_div(ceiling: i64, multiplier: i64, divisor: i64) -> i64 {
    let product = i128::from(ceiling.max(0)) * i128::from(multiplier);
    let divisor = i128::from(divisor);
    ((product + divisor - 1) / divisor) as i64
}

/// Least guarantee a VM with burst ceiling `ceiling` may have.
pub fn min_guarantee_mib(ceiling: i64) -> i64 {
    let overhead = ceil_mul_div(ceiling, MIN_VM_MEMORY_MIB_PER_CEILING_GIB, 1024) + MIN_VM_MEMORY_MIB;
    let ratio = ceil_mul_div(ceiling, 1, MAX_VM_MEMORY_BURST_RATIO);
    overhead.max(ratio)
}

/// Why `guarantee` cannot support `ceiling`, or `None` when the shape is allowed.
pub fn memory_shape_error(guarantee: i64, ceiling: i64) -> Option<String> {
    if ceiling <= guarantee {
        return None;
    }
    let need = min_guarantee_mib(ceiling);
    if guarantee >= need {
        return None;
    }
    let overhead = ceil_mul_div(ceiling, MIN_VM_MEMORY_MIB_PER_CEILING_GIB, 1024) + MIN_VM_MEMORY_MIB;
    let why = if need > overhead {
        format!(
            "1/{MAX_VM_MEMORY_BURST_RATIO} of its ceiling: a VM bursts to at most {MAX_VM_MEMORY_BURST_RATIO} times its guarantee"
        )
    } else {
        format!(
            "{MIN_VM_MEMORY_MIB} plus {MIN_VM_MEMORY_MIB_PER_CEILING_GIB} MiB per GiB of ceiling: the guest kernel's overhead for its ceiling comes out of the guarantee"
        )
    };
    Some(format!(
        "VM memoryMiB {guarantee} is too small for its memoryLimitMiB {ceiling}: a VM that bursts guarantees at least {need} MiB ({why}); raise memoryMiB or lower memoryLimitMiB"
    ))
}
