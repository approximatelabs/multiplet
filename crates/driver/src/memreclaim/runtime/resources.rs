//! The resource ledger and manager as the reclaimer uses them.
use super::*;
pub use resources::manager::Manager;
use crate::memreclaim::views::{VMView, ViewRef};

pub(super) fn resource_class(kind: resources::Kind) -> &'static str {
    use resources::Kind::*;
    match kind {
        Control => "ControlError",
        Capacity => "Capacity",
        ReclaimNeeded => "ReclaimNeeded",
        AwaitingReclaim => "AwaitingReclaim",
        Deferred => "Deferred",
        BurstHeld => "BurstHeld",
        Unavailable => "Unavailable",
        StopPreempted => "StopPreempted",
        PermissionStale => "PermissionStale",
        GateRefused => "GateRefused",
        Busy => "Busy",
        Io => "IoError",
        NotFound => "NotFound",
        WouldBlock => "WouldBlock",
        Denied => "PermissionDenied",
        Invalid => "InvalidValue",
        Other => "Runtime",
    }
}

pub(crate) fn resource_err(e: resources::Error) -> Error {
    peer_error(resource_class(e.kind), &e.message, e.errno)
}

fn projection(v: &VMView) -> resources::manager::VmView {
    resources::manager::VmView {
        uid: v.uid.clone(),
        vm_id: v.vm_id.clone(),
        guarantee_mib: v.guarantee_mib,
        limit_mib: v.limit_mib,
        alive: v.alive,
        running: v.running,
        balloon_target_mib: v.balloon_target_mib,
        balloon_actual_mib: v.balloon_actual_mib,
        guest_available_mib: v.guest_available_mib,
        stats_failed: v.stats_failed,
        preempting: v.state.preempting,
        process_identity: v.process_identity.as_ref().and_then(|i| serde_json::to_value(i).ok()),
        work: v.work.clone().unwrap_or_default(),
    }
}

/// The largest live demand on the node (MiB): ``kind`` "grants", "headroom" or None for any.
pub fn demanded(config: &crate::memreclaim::Config, kind: Option<&str>) -> Result<i64> {
    let ledger = resources::ledger::Ledger::new(&crate::memreclaim::system::host_root(config)?).map_err(resource_err)?;
    ledger.demanded(kind, &[]).map_err(resource_err)
}

pub fn manager(config: &crate::memreclaim::Config) -> Result<Manager> {
    Manager::new(serde_json::Value::Object(config.clone()), resources::host::Host::default()).map_err(resource_err)
}

/// Where the node keeps grants: the host's capacity, the grants each balloon settled, and
/// ``(owed, lend room)``: pool MiB waiting fleets need backed less grants already being
/// returned, and what lending may still grant.
pub fn settle(manager: &Manager, cgroup_root: &Path, capacity_mib: impl FnOnce() -> Result<f64>, views: &[ViewRef]) -> Result<(f64, f64)> {
    let health = manager.capacity_health(cgroup_root).map_err(resource_err)?;
    let key = format!("{}degraded-capacity", crate::memreclaim::GRANT_DEMAND);
    if health.get("state").ok_or_else(|| Error::key("state"))? != "available" {
        // The host lost capacity: every grant above a guarantee comes back.
        manager.demand_reclaim(&key, capacity_mib()?).map_err(resource_err)?;
    } else {
        manager.ledger.clear_demand(&key).map_err(resource_err)?;
    }
    let projected: Vec<_> = views.iter().map(|v| projection(&v.get())).collect();
    manager.settle_grants(&projected).map_err(resource_err)?;
    let (owed, room) = manager.pool().map_err(resource_err)?;
    Ok((owed as f64, room as f64))
}

/// Before a kill: the VM is still the one that was lent to, above its guarantee.
pub fn verify_borrower(manager: &Manager, v: &VMView) -> Result<()> {
    manager.verify_borrower(&projection(v)).map_err(resource_err)
}

/// Prepare or fence a grant before growing it; free it only after the return is verified.
pub fn burst(manager: &Manager, v: &VMView, target: i64, body: &mut dyn FnMut() -> Result<()>) -> Result<()> {
    let mut original = None;
    let result = manager.burst(&projection(v), target, &mut || {
        body().map_err(|err| {
            let e = resources::Error::control(err.text.clone());
            original = Some(err);
            e
        })
    });
    result.map_err(|e| original.unwrap_or_else(|| resource_err(e)))
}
