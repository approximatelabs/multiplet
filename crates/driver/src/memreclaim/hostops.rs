//! The node's side effects of a reclaim pass: balloon moves, notices, restarts at the
//! guarantee, records and per-VM state.

use std::path::Path;
use std::time::Instant;

use crate::memreclaim::deps::Env;
use crate::memreclaim::firecracker::{set_balloon as patch_balloon, Admission};
use crate::memreclaim::ledger::flock;
use crate::memreclaim::errors::{Error, Result};
use crate::memreclaim::runtime;
use crate::memreclaim::system::{atomic_json, replace_json};
use crate::memreclaim::views::VMView;

/// What a restart took, as the ledger reports it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Restart {
    pub sync_confirmed: Option<bool>,
    pub stop_s: f64,
    pub boot_to_ready_s: f64,
    pub total_s: f64,
}

fn work_of(view: &VMView) -> Result<&Path> {
    view.work.as_deref().ok_or_else(|| Error::value(format!("VM {} has no fleet directory", view.vm_id)))
}

/// Move the balloon of ``view``'s VMM; a managed fleet's move passes its authority.
pub fn set_balloon(env: &Env, view: &VMView, mib: i64) -> Result<()> {
    let work = work_of(view)?;
    let socket = view.socket.clone().unwrap_or_default();
    match runtime::authority_read(work)? {
        Some(snapshot) if snapshot.mode == "managed" => {
            let incarnation = resources::vms::record::read(work, &view.vm_id).map_err(runtime::vm_err)?.incarnation;
            let permission = runtime::permission_of(incarnation.map(|i| i.permission).unwrap_or_default())?;
            let cleanup = view.balloon_actual_mib.is_some_and(|actual| mib >= actual);
            let action = if cleanup { "reclaim" } else { "grow" };
            let admission = |body: &mut dyn FnMut() -> Result<()>| {
                runtime::authority_effect(work, action, permission.as_ref(), &view.vm_id, body)
            };
            let admission: Admission = &admission;
            patch_balloon(env.vmm.as_ref(), &socket, mib, Some(admission))
        }
        _ => patch_balloon(env.vmm.as_ref(), &socket, mib, None),
    }
}

pub fn set_oom_score(view: &VMView, score: i64) -> Result<()> {
    let identity = view.process_identity.as_ref().ok_or_else(|| Error::value("the VMM has no identity"))?;
    runtime::set_oom_score(identity.pid, score)
}

/// Tell the bound agents; the message's operation id, None when there is nobody to tell.
pub fn notify(view: &VMView, kind: &str, text: &str, at: f64) -> Result<Option<String>> {
    if view.agents.is_empty() {
        return Ok(None);
    }
    let operation = resources::system::sha256_hex(&format!("memreclaim:{}:{}:{kind}:{at:?}", view.uid, view.vm_id));
    runtime::message(work_of(view)?, &operation, &view.agents, text)?;
    Ok(Some(operation))
}

/// Tier 3: stop (sync first) and restart from disk with the balloon at ``balloon_mib``.
///
/// ``announce`` (the agents' message) runs only once the preemption is certain to
/// proceed, so a deferred attempt never notifies. The VM's record says it is preempted
/// (`preempting_until`) from just before the stop until the restart ends, ready or failed:
/// the reclaimer holds the fleet's lifecycle lock all along, so it is the VM's one writer. ``config`` is read again before the start: this pass's
/// kernel and Firecracker settings.
pub fn preempt(
    env: &Env,
    config: &dyn Fn() -> std::sync::Arc<crate::memreclaim::Config>,
    view: &VMView,
    balloon_mib: i64,
    announce: &mut dyn FnMut() -> Result<()>,
) -> Result<Restart> {
    let work = work_of(view)?;
    let (handle, _) = crate::memreclaim::system::append_file(&work.join("runtime/lifecycle.lock"))?;
    let mut marked = false;
    let mut restart = || -> Result<Restart> {
        if let Err(error) = flock(&handle, libc::LOCK_EX | libc::LOCK_NB) {
            if matches!(error.errno, Some(libc::EAGAIN | libc::EINPROGRESS | libc::EALREADY)) {
                return Err(Error::control("fleet lifecycle operation in progress; preemption deferred"));
            }
            return Err(error);
        }
        let gates = nodecore::recovery::read_gates(work).map_err(hostbase::errors::Error::from)?;
        if gates.blocked_vms.contains(&view.vm_id) {
            return Err(Error::control("VM automatic recovery is exhausted; preemption deferred"));
        }
        if !runtime::fleet_running(work)? {
            return Err(Error::control("fleet is no longer running; preemption skipped"));
        }
        let platform = config();
        if platform.get("resourceContract").is_some_and(spec::json::truthy) {
            runtime::verify_borrower(&runtime::manager(&platform)?, view)?;
        }
        let permission = match runtime::authority_read(work)? {
            Some(snapshot) => Some(snapshot.permission()),
            None => None,
        };
        runtime::authority_check(work, "restart", permission.as_ref(), &view.vm_id)?;
        announce()?;
        let at = crate::memreclaim::system::now();
        resources::vms::record::update(work, &view.vm_id, |held| Ok(held.preempting_until = Some(at + multiplet_config::get().reclaim.restart_marker_s))).map_err(runtime::vm_err)?;
        marked = true;
        let begun = Instant::now();
        let address = view.address.as_ref().ok_or_else(|| Error::value(format!("VM {} has no address", view.vm_id)))?;
        let stopped = env.vmm.stop(work, &view.vm_id, address)?;
        let stop_s = begun.elapsed().as_secs_f64();
        runtime::authority_check(work, "restart", permission.as_ref(), &view.vm_id)?;
        let plan = view.plan.as_ref().ok_or_else(|| Error::value(format!("VM {} has no plan", view.vm_id)))?;
        let image = plan.rest.get("image").and_then(serde_json::Value::as_str)
            .ok_or_else(|| Error::value("the VM's plan names no image"))?;
        let image = work.join("images").join(image).join("prepared.ext4");
        env.vmm.start(&view.uid, work, plan, address, &config(), &image, balloon_mib, permission.as_ref())?;
        let boot_begun = Instant::now();
        env.vmm.ready(work, plan, address, multiplet_config::get().reclaim.restart_ready_timeout_s)?;
        env.vmm.settle_cpu(&view.uid, plan)?;
        let sync_confirmed = match stopped {
            resources::vms::records::StopReport::Stopped(record) => Some(record.sync_confirmed),
            resources::vms::records::StopReport::Already(_) => None,
        };
        Ok(Restart {
            sync_confirmed,
            stop_s: round3(stop_s),
            boot_to_ready_s: round3(boot_begun.elapsed().as_secs_f64()),
            total_s: round3(begun.elapsed().as_secs_f64()),
        })
    };
    let result = restart();
    // Done or not, the preemption is over: an exit from now on is ordinary recovery's.
    let cleanup = if marked { resources::vms::record::update(work, &view.vm_id, |held| Ok(held.preempting_until = None)).map_err(runtime::vm_err) } else { Ok(()) };
    kernel::fs::unlock(&handle);
    crate::memreclaim::system::close(handle)?;
    cleanup?; // an error while cleaning up replaces the restart's own
    result
}

/// The VM's reclaim state, written to its memory.json. ``durable``: with fsyncs.
pub fn save_state(view: &VMView, durable: bool) -> Result<()> {
    // ``preempting`` marks this process's in-flight thread and is never persisted: a
    // restarted reclaimer would skip the VM forever.
    let mut state = view.state.clone();
    state.vmm = view.process_identity.clone();
    let path = work_of(view)?.join("vms").join(&view.vm_id).join("memory.json");
    if durable {
        return atomic_json(&path, &state);
    }
    // Accounting samples only: an atomic replace without fsyncs so large VM counts
    // do not stall the reclaimer pass under memory pressure.
    replace_json(&path, &state)
}

/// Seconds to the millisecond, as the restart record reports them.
fn round3(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}
