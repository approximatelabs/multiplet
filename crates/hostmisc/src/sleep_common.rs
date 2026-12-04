//! Shared sleep/wake/inhibit infrastructure for host daemons (`multiplet-host` and
//! remote/container host daemons): per-VM locks, mtime-cached normalized specs, inhibit
//! leases, ingress & agent activity probes, and sleep/wake target selection.

use hostbase::errors::{Error, Result};
use hostbase::hostops;
use hostbase::system;
use multiplet_kernel as kernel;
use multiplet_spec::normalized::{AgentSpec, NormalizedFleet, NormalizedFleetDoc, VmSpec};
use resources::vms::record;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-`(workspace, vm_id)` mutex table preventing concurrent sleep/wake operations on one VM.
#[derive(Default)]
pub struct VmLocks {
    inner: Mutex<HashMap<(PathBuf, String), Arc<Mutex<()>>>>,
}

impl VmLocks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock_for(&self, work: &Path, vm_id: &str) -> Arc<Mutex<()>> {
        let key = (work.to_path_buf(), vm_id.to_owned());
        let mut map = self.inner.lock().unwrap();
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn prune_missing_workspaces(&self) {
        self.inner.lock().unwrap().retain(|(w, _), _| w.exists());
    }

    pub fn retain_active_or_dir(&self, active: &std::collections::HashSet<&Path>) {
        self.inner
            .lock()
            .unwrap()
            .retain(|(w, _), _| active.contains(w.as_path()) || w.is_dir());
    }
}

struct CachedSpec {
    spec_mtime: Option<SystemTime>,
    /// `None` caches a negative result (no `sleep.mode == "idle"` VMs) so steady-state ticks
    /// skip non-idle fleets in O(1) with a single `stat()` and zero JSON parsing.
    spec: Option<Arc<NormalizedFleet>>,
}

/// Mtime-keyed cache of fleets that have at least one `sleep.mode == "idle"` VM.
#[derive(Default)]
pub struct SpecCache {
    inner: Mutex<HashMap<PathBuf, CachedSpec>>,
}

impl SpecCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn cached_idle_spec(&self, work: &Path) -> Option<Arc<NormalizedFleet>> {
        let mtime = spec_file_mtime(work);
        {
            let cache = self.inner.lock().unwrap();
            if let Some(entry) = cache.get(work) {
                if entry.spec_mtime == mtime {
                    return entry.spec.clone();
                }
            }
        }
        let parsed = read_fleet_spec(work).ok().and_then(|body| {
            body.vms
                .iter()
                .any(|v| v.sleep.as_ref().is_some_and(|s| s.mode == "idle"))
                .then(|| Arc::new(body))
        });
        self.inner.lock().unwrap().insert(
            work.to_path_buf(),
            CachedSpec {
                spec_mtime: mtime,
                spec: parsed.clone(),
            },
        );
        parsed
    }

    pub fn prune_missing_workspaces(&self) {
        self.inner.lock().unwrap().retain(|w, _| w.exists());
    }

    pub fn retain_active(&self, active: &std::collections::HashSet<&Path>) {
        self.inner
            .lock()
            .unwrap()
            .retain(|w, _| active.contains(w.as_path()));
    }
}

pub fn spec_file_mtime(work: &Path) -> Option<SystemTime> {
    fs::metadata(work.join("runtime/applied-spec.json"))
        .or_else(|_| fs::metadata(work.join("fleet.json")))
        .ok()
        .and_then(|m| m.modified().ok())
}

/// Read the canonical [`NormalizedFleet`] for `work`, preferring `runtime/applied-spec.json`
/// (latest reconciled spec) and falling back to `fleet.json`.
pub fn read_fleet_spec(work: &Path) -> Result<NormalizedFleet> {
    let applied = work.join("runtime/applied-spec.json");
    if let Ok(bytes) = fs::read(&applied) {
        if let Ok(body) = serde_json::from_slice::<NormalizedFleet>(&bytes) {
            if !body.vms.is_empty() {
                return Ok(body);
            }
        }
        if let Ok(doc) = serde_json::from_slice::<NormalizedFleetDoc>(&bytes) {
            if !doc.spec.vms.is_empty() {
                return Ok(doc.spec);
            }
        }
    }
    let fleet_file = work.join("fleet.json");
    if let Ok(bytes) = fs::read(&fleet_file) {
        if let Ok(doc) = serde_json::from_slice::<NormalizedFleetDoc>(&bytes) {
            if !doc.spec.vms.is_empty() {
                return Ok(doc.spec);
            }
        }
    }
    Err(Error::control(format!("no fleet spec found in {}", work.display())))
}

/// Read the fleet's UID from `current.json`, falling back to the workspace directory name.
pub fn read_fleet_uid(work: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Current {
        #[serde(default)]
        uid: String,
    }
    if let Ok(bytes) = fs::read(work.join("current.json")) {
        if let Ok(cur) = serde_json::from_slice::<Current>(&bytes) {
            if !cur.uid.is_empty() {
                return Some(cur.uid);
            }
        }
    }
    work.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn set_blocked_reason(work: &Path, vm_id: &str, reason: Option<String>) {
    let _ = record::update(work, vm_id, |r| {
        if r.sleep_blocked_reason != reason {
            r.sleep_blocked_reason = reason;
        }
        Ok(())
    });
}

pub fn write_inhibit_lease(
    work: &Path,
    vm_id: &str,
    ttl_s: u64,
    reason: &str,
) -> Result<hostops::VmInhibitAnswer> {
    let max_ttl = multiplet_config::get().sleep.inhibit_max_ttl_s.max(1);
    let clamped = ttl_s.clamp(1, max_ttl);
    let lease = hostops::VmInhibitAnswer {
        expires_at: kernel::clock::wall_time() + clamped as f64,
        reason: reason.chars().take(200).collect(),
    };
    record::update(work, vm_id, |r| {
        r.inhibit_until = Some(lease.expires_at);
        r.inhibit_reason = (!lease.reason.is_empty()).then(|| lease.reason.clone());
        Ok(())
    })
    .map_err(|e| Error::control(e.to_string()))?;
    Ok(lease)
}

pub fn clear_inhibit_lease(work: &Path, vm_id: &str) {
    let _ = record::update(work, vm_id, |r| {
        r.inhibit_until = None;
        r.inhibit_reason = None;
        Ok(())
    });
}

pub fn active_inhibit_reason(work: &Path, vm_id: &str) -> Option<String> {
    let rec = record::read(work, vm_id).ok()?;
    let until = rec.inhibit_until?;
    if until > kernel::clock::wall_time() {
        let reason = rec.inhibit_reason.unwrap_or_default();
        Some(if reason.is_empty() {
            "inhibit_lease".into()
        } else {
            format!("inhibit_lease: {reason}")
        })
    } else {
        let _ = record::update(work, vm_id, |r| {
            r.inhibit_until = None;
            r.inhibit_reason = None;
            Ok(())
        });
        None
    }
}

/// Typed reply for [`handle_inhibit`].
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum InhibitReply {
    Cleared { ok: bool },
    Lease(hostops::VmInhibitAnswer),
}

/// Handle a typed `hostops::VmInhibit` request (shared across multiple host backends).
pub fn handle_inhibit(req: &hostops::VmInhibit) -> Result<InhibitReply> {
    let work = system::lexical(&req.workspace);
    if req.ttl_s == 0 {
        clear_inhibit_lease(&work, &req.vm_id);
        return Ok(InhibitReply::Cleared { ok: true });
    }
    let lease = write_inhibit_lease(&work, &req.vm_id, req.ttl_s, &req.reason)?;
    Ok(InhibitReply::Lease(lease))
}

/// Select the VMs targeted by a `hostops::VmSleep` request.
pub fn select_sleep_targets<'a>(
    spec: &'a NormalizedFleet,
    req: &hostops::VmSleep,
) -> Result<Vec<&'a VmSpec>> {
    let targets: Vec<&VmSpec> = match &req.vm_id {
        Some(id) => spec.vms.iter().filter(|v| v.id == *id).collect(),
        None => spec.vms.iter().filter(|v| req.force || v.sleep.is_some()).collect(),
    };
    if targets.is_empty() {
        return Err(Error::control("no matching VM to sleep"));
    }
    Ok(targets)
}

/// Select the VMs targeted by a `hostops::VmWake` request.
pub fn select_wake_targets<'a>(
    spec: &'a NormalizedFleet,
    req: &hostops::VmWake,
) -> Result<Vec<&'a VmSpec>> {
    let targets: Vec<&VmSpec> = if !req.vm_ids.is_empty() {
        spec.vms
            .iter()
            .filter(|v| req.vm_ids.iter().any(|id| id == &v.id))
            .collect()
    } else {
        match &req.vm_id {
            Some(id) => spec.vms.iter().filter(|v| v.id == *id).collect(),
            None => spec.vms.iter().collect(),
        }
    };
    if targets.is_empty() {
        return Err(Error::control("no matching VM to wake"));
    }
    Ok(targets)
}

pub fn file_age_s(path: &Path) -> Option<f64> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    let age = SystemTime::now().duration_since(mtime).ok()?;
    Some(age.as_secs_f64())
}

/// Record recent inbound ingress activity for `vm_id` outside archived workspace paths.
pub fn touch_ingress_activity(work: &Path, vm_id: &str) {
    let dir = work.join("ingress-last-seen");
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(dir.join(vm_id), b"1");
    }
}

pub fn recent_ingress_activity(work: &Path, vm_id: &str, window_s: f64) -> bool {
    let path = work.join("ingress-last-seen").join(vm_id);
    file_age_s(&path).is_some_and(|age| age < window_s)
}

#[derive(Deserialize)]
struct ObservedDoc {
    #[serde(default)]
    agents: Vec<ObservedAgentRow>,
}

#[derive(Deserialize)]
struct ObservedAgentRow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    state: String,
}

/// Fail-safe check: true if any agent bound to `vm_id` is actively working in `observed.json`
/// or wrote to its journal/trace/state within `window_s`.
pub fn recent_agent_activity(work: &Path, vm_id: &str, agents: &[AgentSpec], window_s: f64) -> bool {
    let vm_agents: Vec<&str> = agents
        .iter()
        .filter(|a| a.vm.as_deref() == Some(vm_id))
        .map(|a| a.id.as_str())
        .collect();
    if vm_agents.is_empty() {
        return false;
    }
    let obs_path = work.join("agents/observed.json");
    if file_age_s(&obs_path).is_some_and(|age| age < 60.0) {
        if let Ok(bytes) = fs::read(&obs_path) {
            if let Ok(obs) = serde_json::from_slice::<ObservedDoc>(&bytes) {
                for row in obs.agents {
                    if vm_agents.contains(&row.id.as_str())
                        && !matches!(
                            row.state.as_str(),
                            "waiting" | "idle" | "stopped" | "done" | "exited" | ""
                        )
                    {
                        return true;
                    }
                }
            }
        }
    }
    for agent_id in vm_agents {
        let rel = kernel::run_layout::dir(work, agent_id);
        let dir = work.join(rel);
        for name in ["journal.jsonl", "trace.jsonl", "state.json"] {
            if file_age_s(&dir.join(name)).is_some_and(|age| age < window_s) {
                return true;
            }
        }
    }
    false
}
