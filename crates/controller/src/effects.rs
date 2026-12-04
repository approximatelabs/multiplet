//! Ports of the collaborators at the controller's call sites. A transaction
//! closure receives the same connection for every statement until it returns.
use crate::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use crate::{Error, Result, Value};
use hostbase::hostops::{Operation, OperationResult};
pub use nodecore::fleet_view::FleetView;
use std::path::Path;
use nodecore::storage::Database;

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}
fn is_zero_f64(n: &f64) -> bool {
    *n == 0.0
}

/// Typed WireGuard setup/repair report emitted as `network.wireguard` events on host targets.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct WireguardReport {
    pub requested: usize,
    pub healthy: usize,
    pub dead: Vec<String>,
    pub pool: usize,
    pub unusable: usize,
    pub up_s: f64,
    pub handshake_s: f64,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub attempts: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub throttled: usize,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub waited_s: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub added: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Typed storage-growth incident notice reported by host disk-quota targets.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DiskGrowthNotice {
    #[serde(default, skip_serializing)]
    pub steps: i128,
    pub severity: String,
    pub fleet: String,
    pub bytes: serde_json::Number,
    pub passed_bytes: serde_json::Number,
    pub growing: indexmap::IndexMap<String, serde_json::Number>,
    pub summary: String,
}

#[derive(Default, serde::Deserialize)]
struct PublishPlatform {
    #[serde(default)]
    publish: PublishSection,
}

#[derive(Default, serde::Deserialize)]
struct PublishSection {
    #[serde(default)]
    addresses: Vec<String>,
}

pub trait Backend {
    fn name(&self) -> Result<String>;
    fn capabilities(&self) -> Result<Vec<String>>;
    /// Backend kind; defaults to local Firecracker host for legacy host drivers.
    fn target_kind(&self) -> kernel::target::TargetKind {
        kernel::target::TargetKind::FirecrackerHost
    }
    /// Backend-neutral target capabilities; overridden by [`crate::target::TargetAdapter`].
    fn target_capabilities(&self) -> Result<kernel::target::TargetCapabilities> {
        Ok(kernel::target::TargetCapabilities::firecracker(self.capabilities()?))
    }
    /// The driver's capabilities receipt (what `validate_capabilities` checks a fleet against).
    fn advertised(&self) -> Result<hostbase::hostops::Capabilities>;
    /// One observation of a running fleet (its VMs' health, issues, memory events).
    fn observe(&self, request: &hostbase::hostops::Observe) -> Result<Value>;
    /// Whether a VM process is currently alive on the host substrate (local Firecracker hosts).
    fn vm_alive(&self, _work: &Path, _vm_id: &str) -> Result<bool> {
        Ok(false)
    }
    /// Optional WireGuard egress report emitted when a fleet starts (host WireGuard targets).
    fn wireguard_report(&self, _work: &Path) -> Option<WireguardReport> {
        None
    }
    /// Validate spec disk/quota limits against the target's storage policy.
    fn check_disk_limits(&self, _spec_json: &str, _platform_json: &str) -> Result<()> {
        Ok(())
    }
    /// Typed storage-growth notice when a fleet crosses a host disk-overhead threshold.
    fn fleet_disk_growth(&self, _platform_json: &str, _fleet: &str, _uid: &str) -> Result<Option<DiskGrowthNotice>> {
        Ok(None)
    }
    /// Total byte footprint reported by host disk-quota accounting.
    fn fleet_disk_footprint(&self, _platform_json: &str, _uid: &str) -> Result<Option<i128>> {
        Ok(None)
    }
    /// Validate VM published ports against the target's port policy.
    /// Targets that do not configure `publish.addresses` refuse any `network.ports` request.
    fn check_ports(&self, vms_json: &str, platform_json: &str) -> Result<()> {
        let publish: PublishPlatform = serde_json::from_str(platform_json).unwrap_or_default();
        let vms = serde_json::from_str(vms_json)
            .map_err(|e| Error::value(e.to_string()))?;
        let max_ports = multiplet_config::get().limits.max_published_ports as usize;
        let problems = multiplet_spec::publish::errors(&vms, &publish.publish.addresses, &[], max_ports);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::control(problems.join("; ")))
        }
    }
}
pub(crate) fn meter_error(e: &Error) -> bool {
    e.is_control()
        || e.is_os()
        || e.is_value()
        || matches!(e.class.as_str(), "MissingKey" | "InvalidType")
}

pub use crate::storage::{StorageAction, StorageAnswer};
/// A fleet's run data on this node: the host service owns its storage record and runs
/// the archive, release and restore jobs as root. This is that privileged boundary; the
/// controller reads the record itself (nodecore::run_storage).
pub trait ColdStore {
    /// Tell the host service's storage record of a stop, start, resume or deletion, or
    /// ask its status; a start waits on its answer.
    fn storage(&self, action: StorageAction, work: &Path, key: &str) -> kernel::Result<StorageAnswer>;
}
/// Fleets' exports (the guest-written volumes) live in storage images that only root
/// mounts and unmounts: the host service does it on the controller's request. This is
/// that privileged boundary; whether an export can be read now is an unprivileged stat
/// (`storage::export_unavailable`).
pub trait Exports {
    /// Mount a stopped fleet's images again (as root): why each export still cannot be
    /// read, by path.
    fn mount_exports(&self, work: &Path) -> kernel::Result<std::collections::BTreeMap<String, String>>;
    /// What lets go of a reader's hold on the workspace's images (the host service
    /// unmounts them if nobody else holds them).
    fn let_go(&self, work: &Path) -> Box<dyn FnOnce() + Send>;
    /// Whether a stopped fleet's export directory is currently unmounted/unavailable.
    fn export_unavailable(&self, _path: &Path) -> Result<bool> {
        Ok(false)
    }
}

/// A GateRefused carries its cause alongside the ordinary exception text.
pub struct DriverError {
    pub error: Error,
    pub cause: Value,
}
impl From<Error> for DriverError {
    fn from(error: Error) -> Self {
        let cause = error
            .attrs
            .get("cause")
            .cloned()
            .unwrap_or_else(|| "refused".into());
        Self { error, cause }
    }
}
pub trait OperationDriver {
    fn call(&self, request: &Operation) -> std::result::Result<OperationResult, DriverError>;
    /// `request`'s host job is still running: wake `fleet` (`crate::wake`) when it ends,
    /// so its result is collected then rather than by the next full pass.
    fn watch(&self, _request: &Operation, _fleet: &str) {}
}
/// The operation's receipt lost to newer intent (orchestration's receipt rule), judged
/// against the fleet's current folded state inside the result transaction: the host
/// superseded it, a stop won before a run operation's receipt, or the authority epoch
/// moved past the permission it ran under.
pub fn receipt_superseded(request: &Operation, result: &OperationResult, effective: crate::fleet::RunState, epoch: i64) -> bool {
    use hostbase::hostops::Lifecycle::*;
    if result.disposition.as_deref() == Some("superseded") {
        return true;
    }
    match request.operation {
        Start(_) | Reconcile(_) | Recover(_) if effective == crate::fleet::RunState::Stopped => return true,
        Start(_) | Reconcile(_) | Recover(_) | Stop(_) => (),
        _ => return false,
    }
    let Some(permission) = &request.permission else { return false };
    if u64::try_from(epoch).ok() != Some(permission.epoch) {
        return true;
    }
    let reported = result.execution_receipt.as_ref().and_then(|r| r.permission.as_ref());
    reported.is_some_and(|reported| reported.epoch != permission.epoch)
}


pub trait OperationEffects: ColdStore + Backend + OperationDriver {}
impl<T> OperationEffects for T where T: ColdStore + Backend + OperationDriver {}

/// The publish call can fail for several fleets after publishing the others.
#[derive(Debug)]
pub struct FleetError {
    pub error: Error,
    pub failures: Option<serde_json::Map<String, Value>>,
    pub result: Value,
}
impl From<Error> for FleetError {
    fn from(error: Error) -> Self {
        let failures = error
            .attrs
            .get("failures")
            .and_then(Value::as_object)
            .cloned();
        let result = error
            .attrs
            .get("result")
            .cloned()
            .unwrap_or_default();
        Self {
            error,
            failures,
            result,
        }
    }
}
/// The node's queue gates (the node scope's L1 fold).

pub trait FleetBuilds<D> {
    /// The platform files' digests every image is built from (None without a platform),
    /// hashed once per controller: before build steps resolve image tags.
    fn digests(&self) -> Result<Value>;
    fn seeds_of(&self, spec: &Value) -> Result<Seeds>;
    fn enqueue_fleet(&self, db: &D, name: &str, images: &serde_json::Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>>;
    fn resolve_tags(&self, images: &serde_json::Map<String, Value>, seeds: &Seeds) -> Result<BTreeMap<String, String>>;
    fn requeue(&self, db: &D, tag: &str, submitter: Option<&str>, now: f64) -> Result<bool>;
    /// The image-build queue's turn in a pass.
    fn build_tick(&self, now: f64) -> Result<()>;
}
pub trait RevisionEffects:
    OperationEffects
    + FleetBuilds<Database>
{
}
impl<T> RevisionEffects for T where
    T: OperationEffects
                + FleetBuilds<Database>
{
}

/// The image and dataset mounts named by a standalone build.
pub struct BuildRequest<'a> {
    pub base: &'a str,
    pub setup: Option<&'a str>,
    pub size_mib: Option<i64>,
    pub seeds: Seeds,
}

impl<'a> BuildRequest<'a> {
    pub fn seeds(input: Option<&Value>) -> Result<Seeds> {
        let invalid = || Error::control("seeds must map volume names to {digest, mount}");
        let Some(value) = input else { return Ok(Seeds::new()) };
        value.as_object().ok_or_else(invalid)?.iter().map(|(name, seed)| {
            if !seed.as_object().is_some_and(|fields| fields.len() == 2) { return Err(invalid()); }
            Ok((name.clone(), serde::Deserialize::deserialize(seed).map_err(|_| invalid())?))
        }).collect()
    }

    pub(crate) fn read(payload: &'a Value) -> Result<Self> {
        let setup = payload.get("setup").map(|s| {
            multiplet_spec::fleet::asset(s, "image build setup").map_err(|e| Error::control(e.message))?;
            s["asset"].as_str().ok_or_else(|| Error::control("setup asset must be text"))
        }).transpose()?;
        let base = match payload.get("base") {
            None => "golden",
            Some(b) => b.as_str().ok_or_else(|| Error::control("only the platform golden base is supported initially"))?,
        };
        let size_mib = payload.get("sizeMiB").map(|v| v.as_i64().ok_or_else(|| Error::control("image sizeMiB must be an integer"))).transpose()?;
        Ok(Self { base, setup, size_mib, seeds: Self::seeds(payload.get("seeds").filter(|v| multiplet_spec::json::truthy(v)))? })
    }
}

pub trait Images<D> {
    fn build_status(&self, tag: &str, db: Option<&D>) -> Result<crate::orchestration::builds::BuildStatus>;
    fn shared_reason(&self, error: &str, own: bool) -> String;
    fn redrive_at(&self, error: Option<&str>, attempts: i64, updated: f64) -> Option<f64>;
    fn reflink_payload(&self, tags: &BTreeMap<String, String>) -> Result<Value>;
}
pub trait BuildEffects:
    RevisionEffects + Images<Database> + HostImages
{
}
impl<T> BuildEffects for T where
    T: RevisionEffects + Images<Database> + HostImages
{
}

/// The host service's side of the image store and the dataset cache: it deletes image bytes
/// and mounts dataset images as root. The builds index and the cache are the controller's.
pub trait HostImages {
    /// Delete an evicting image's bytes: the bytes freed.
    fn evict_image(&self, tag: &str) -> kernel::Result<u64>;
    /// The host answers image requests now.
    fn image_host_ready(&self) -> kernel::Result<()>;
    /// What makes, seals and unmounts the export images of this node's cached dataset
    /// versions (as root); a pull runs it later, from its own thread.
    fn dataset_images(&self) -> std::sync::Arc<nodecore::datasets::ImageFn>;
}

pub trait ControllerEffects:
    BuildEffects
    + Exports
    + ColdStore
{
}
impl<T> ControllerEffects for T where
    T: BuildEffects
        + Exports
        + ColdStore
{
}

impl From<driver::errors::Error> for DriverError {
    fn from(e: driver::errors::Error) -> Self { Error::from(e).into() }
}
impl From<driver::errors::Error> for FleetError {
    fn from(e: driver::errors::Error) -> Self { Error::from(e).into() }
}

