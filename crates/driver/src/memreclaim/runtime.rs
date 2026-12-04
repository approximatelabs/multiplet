//! The reclaimer's live calls into the resource, authority, VM and harness crates.
use crate::memreclaim::errors::ErrorKind;
use crate::memreclaim::{Env, Error, Paths, Result, Vmm, VmmSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod peers;
#[path = "runtime/resources.rs"]
mod resource;
use peers::Node;

fn peer_error(class: &str, message: &str, errno: Option<i32>) -> Error {
    let kind = match class {
        "BurstHeld" => ErrorKind::BurstHeld,
        "Deferred" => ErrorKind::Deferred,
        "CommandTimeout" => ErrorKind::CommandTimeout,
        "ControlError" | "Capacity" | "Unavailable" | "BootMemory" | "StopPreempted"
        | "PermissionStale" | "GateRefused" => ErrorKind::Control,
        "InvalidType" => ErrorKind::Type,
        "InvalidValue" | "InvalidUtf8" | "InvalidJson" => {
            ErrorKind::Value
        }
        "MissingKey" => ErrorKind::Key,
        "OutOfBounds" => ErrorKind::Index,
        "IoError"
        | "Timeout"
        | "NotFound"
        | "WouldBlock"
        | "PermissionDenied"
        | "AlreadyExists"
        | "IsDirectory"
        | "NotDirectory"
        | "ConnectionRefused"
        | "BrokenPipe"
        | "ConnectionClosed" => ErrorKind::Os,
        _ if errno.is_some() => ErrorKind::Os,
        _ => ErrorKind::Other,
    };
    let mut error = Error::class(class, kind, message);
    error.errno = errno;
    error
}
pub(crate) fn vm_err(e: resources::vms::Error) -> Error {
    let mut err = peer_error(resources::vms::recovery_class(&e), &e.message, e.errno);
    if let Some(status) = resources::vms::firecracker_status(&e) {
        err.status = Some(i64::from(status));
    }
    err
}
fn core_err(e: nodecore::Error) -> Error {
    peer_error(&e.class, &e.to_string(), e.errno)
}

/// The node's VMMs and VMs.
pub struct NodeVmm;

impl Default for Env {
    fn default() -> Self {
        Env { vmm: Arc::new(NodeVmm), paths: Paths::default() }
    }
}

impl Vmm for NodeVmm {
    fn connect(&self, path: &Path, timeout: f64) -> Result<VmmSocket> {
        resources::vms::jail::connect(path, timeout).map(VmmSocket::Jailed).map_err(vm_err)
    }
    fn stop(&self, work: &Path, id: &str, address: &resources::vms::Address) -> Result<resources::vms::records::StopReport> {
        resources::vms::lifecycle::stop(&Node, work, id, address, "sync", &serde_json::Value::Null).map_err(vm_err)
    }
    fn start(
        &self,
        uid: &str,
        work: &Path,
        vm: &resources::vms::VmSpec,
        address: &resources::vms::Address,
        config: &crate::memreclaim::Config,
        image: &Path,
        balloon_mib: i64,
        permission: Option<&meter::authority::Permission>,
    ) -> Result<()> {
        let options = resources::vms::lifecycle::StartOptions {
            balloon_mib: Some(balloon_mib),
            permission: serde_json::to_value(permission).map_err(|e| Error::value(e.to_string()))?,
            ..Default::default()
        };
        let platform = resources::vms::Platform::parse(&serde_json::Value::Object(config.clone())).map_err(vm_err)?;
        resources::vms::lifecycle::start(&Node, uid, work, vm, address, &platform, image, &options)
            .map(|_| ())
            .map_err(vm_err)
    }
    fn ready(&self, work: &Path, vm: &resources::vms::VmSpec, address: &resources::vms::Address, timeout: f64) -> Result<()> {
        resources::vms::lifecycle::ready(&Node, work, vm, address, timeout).map(|_| ()).map_err(vm_err)
    }
    fn settle_cpu(&self, uid: &str, vm: &resources::vms::VmSpec) -> Result<()> {
        resources::vms::cgroups::settle_cpu(&Node, uid, vm).map_err(vm_err)
    }
}

/// The fleet's execution authority snapshot; None when it has none.
pub(crate) fn authority_read(work: &Path) -> Result<Option<nodecore::control::Snapshot>> {
    nodecore::authority::read(work).map_err(core_err)
}

pub(crate) fn permission_of(value: serde_json::Value) -> Result<Option<meter::authority::Permission>> {
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value).map(Some).map_err(|e| Error::value(format!("permission: {e}")))
}

/// Why the fleet lost its permission to run; None while it holds one.
pub(crate) fn authority_revoked(work: &Path) -> Result<Option<String>> {
    let reason = nodecore::authority::revoked(&Node, work, None).map_err(core_err)?;
    Ok(reason.map(str::to_owned))
}

/// Run ``body`` as the effect ``action`` on ``vm`` under the fleet's authority.
pub(crate) fn authority_effect(
    work: &Path,
    action: &str,
    permission: Option<&meter::authority::Permission>,
    vm: &str,
    body: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    nodecore::authority::effect(&Node, work, action, permission, &peers::scope(Some(vm)), true, |_| Ok(body()))
        .map_err(core_err)?
}

/// The fleet's authority admits ``action`` on ``vm`` now.
pub(crate) fn authority_check(work: &Path, action: &str, permission: Option<&meter::authority::Permission>, vm: &str) -> Result<()> {
    nodecore::authority::check(&Node, work, action, permission, &peers::scope(Some(vm)))
        .map(|_| ())
        .map_err(core_err)
}

/// Whether anything of the fleet at ``work`` runs now.
pub(crate) fn fleet_running(work: &Path) -> Result<bool> {
    Ok(meter::execution_meter::running(work).map_err(|e| Error::other(e.class(), e.message))? == Some(true))
}

/// Write a VMM's oom_score_adj; a VMM that already exited has no score to set.
pub(crate) fn set_oom_score(pid: i64, score: i64) -> Result<()> {
    match crate::memreclaim::system::write_text(Path::new(&format!("/proc/{pid}/oom_score_adj")), &score.to_string()) {
        Err(error) if error.kind == ErrorKind::Os => Ok(()),
        result => result,
    }
}

/// One message to the agents bound to a VM.
pub(crate) fn message(work: &Path, operation: &str, targets: &[String], text: &str) -> Result<()> {
    harness::harness::message(work, operation, targets, &serde_json::json!({"text": text}))
        .map_err(|e| peer_error(harness::errors::public_class(&e), &e.message, e.errno))
}

pub(crate) use resource::{resource_err, burst, demanded, manager, settle, verify_borrower};
