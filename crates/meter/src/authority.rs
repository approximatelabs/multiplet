//! A fleet's execution authority as the host reads it: the published snapshot
//! (`execution-authority.json`), its gate (`execution-authority.lock`) and the check a
//! host effect runs holding the gate.
//!
//! Where it lives: a fleet's authority state is Multiplet's, not the fleet's, so it is
//! kept outside the fleet's workspace: `<controlRoot>/fleet-control/NAME` for the
//! workspace `<controlRoot>/projects/NAME` (`home`). The workspace is the fleet's XFS
//! project (disk_quota); a fleet that filled its quota would make every write of its
//! authority fail with ENOSPC, preventing node-wide `maintenance` and
//! `maintenance-clear` from publishing its stop.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::errors::{Error, Result};

pub const NAME: &str = "execution-authority.json";
pub const LOCK: &str = "execution-authority.lock";
pub const HOME: &str = multiplet_kernel::fleet_record::HOME; // under controlRoot, beside projects/: outside every fleet's quota
pub use multiplet_kernel::permission::{Permission, VERSION};

/// One control constraint (a stop, a pause) published with the snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constraint {
    pub key: String,
    pub owner: String,
    pub cause: String,
    pub scope: String,
    pub latched: bool,
    /// Absent: version 1. An explicit null is refused.
    #[serde(default, deserialize_with = "present")]
    pub version: Option<u64>,
    #[serde(default)]
    pub created_at: Option<f64>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub clear_authority: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default)]
    pub ceiling_seconds: Option<f64>,
    #[serde(default)]
    pub remaining_seconds: Option<f64>,
    #[serde(default)]
    pub deadline: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Intent {
    Running,
    Stopped,
    #[serde(untagged)]
    Unknown(String),
}

impl<'de> Deserialize<'de> for Intent {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(de)?;
        Ok(match text.as_str() {
            "running" => Self::Running,
            "stopped" => Self::Stopped,
            _ => Self::Unknown(text),
        })
    }
}

impl Default for Intent {
    fn default() -> Self { Self::Unknown(String::new()) }
}

/// The published authority of one fleet (what the controller's outbox wrote).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u64,
    pub mode: String,
    pub epoch: u64,
    pub sequence: u64,
    pub generation: u64,
    pub uid: String,
    pub workspace: PathBuf,
    pub requested: Intent,
    pub effective: Intent,
    pub constraints: Vec<Constraint>,
    #[serde(default)]
    pub layout_digest: Option<String>,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub vms: Vec<String>,
    #[serde(default)]
    /// Agent to VM; null for an agent bound to no VM.
    pub bindings: std::collections::BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub stopped_at: Option<f64>,
}

impl Snapshot {
    pub fn stopped(&self) -> bool {
        self.effective == Intent::Stopped
    }

    pub fn permission(&self) -> Permission {
        Permission {
            version: VERSION,
            epoch: self.epoch,
            generation: self.generation,
            uid: self.uid.clone(),
            workspace: self.workspace.clone(),
            layout_digest: self.layout_digest.clone(),
        }
    }

    /// `(running, runtime_blocked)`: what the requested state and constraints decide.
    pub fn decision(&self) -> Result<(bool, bool)> {
        let mut running = match self.requested {
            Intent::Running => true,
            Intent::Stopped => false,
            _ => return Err(Error::control("invalid fleet intent")),
        };
        let mut runtime_blocked = false;
        for c in &self.constraints {
            if [&c.key, &c.owner, &c.cause, &c.scope].iter().any(|s| s.is_empty()) {
                return Err(Error::control("invalid constraint identity"));
            }
            if c.version.is_some_and(|v| v != VERSION) {
                return Err(Error::control("unsupported constraint version"));
            }
            if c.created_at.is_some_and(|t| !valid_amount(t)) {
                return Err(Error::control("invalid constraint creation time"));
            }
            if [&c.request_id, &c.clear_authority, &c.reason].iter().any(|s| s.as_ref().is_some_and(String::is_empty)) {
                return Err(Error::control("invalid constraint provenance"));
            }
            if running {
                match c.scope.as_str() {
                    "fleet" => running = false,
                    "runtime" => runtime_blocked = true,
                    _ => {}
                }
            }
        }
        Ok((running, runtime_blocked))
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(Error::control("invalid execution authority projection"));
        }
        self.permission().validate()?;
        if self.mode != "managed" || self.sequence < 1 {
            return Err(Error::control("invalid authority mode/sequence"));
        }
        let (running, _) = self.decision()?;
        if self.effective != if running { Intent::Running } else { Intent::Stopped } {
            return Err(Error::control("authority decision does not match its inputs"));
        }
        let b = &self.budget;
        if [b.ceiling_seconds, b.remaining_seconds, b.deadline].into_iter().flatten().any(|n| !valid_amount(n)) {
            return Err(Error::control("invalid execution allowance"));
        }
        Ok(())
    }
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

fn valid_amount(n: f64) -> bool {
    n.is_finite() && n >= 0.
}

/// The directory of `work`'s authority state: `<controlRoot>/fleet-control/NAME`
/// for `<controlRoot>/projects/NAME`; an image preparation's
/// (`projects/NAME/preparations/P`) is `fleet-control/NAME/preparations/P`.
pub fn home(work: &Path) -> Result<PathBuf> {
    multiplet_kernel::fleet_record::home(work)
}

pub fn path(work: &Path) -> Result<PathBuf> {
    Ok(home(work)?.join(NAME))
}

/// Since when the fleet at `work` has been stopped for good: its published authority asks
/// it stopped (requested and effective) and nothing of it runs or ever ran unrecorded
/// (`execution_meter::running`): the snapshot's `stopped_at`, the L1 time of the stop.
/// None while it runs, is to run, or never ran. Every host reader of a stop uses this.
pub fn stopped_since(work: &Path) -> Result<Option<f64>> {
    let Some(snapshot) = read(work)? else { return Ok(None) };
    if snapshot.requested != Intent::Stopped || !snapshot.stopped() || crate::execution_meter::running(work)? != Some(false) {
        return Ok(None);
    }
    Ok(snapshot.stopped_at)
}

/// The fleet's gate, held until dropped.
pub struct Gate {
    file: Option<multiplet_kernel::fs::Locked>,
}

impl Gate {
    pub fn finish<T>(self, result: Result<T>) -> Result<T> {
        if let Some(file) = self.file {
            file.finish()?;
        }
        result
    }

    /// A gate that holds nothing (a fake authority's).
    pub fn none() -> Self {
        Gate { file: None }
    }
}

/// The fleet's gate, waited for (at most driver.lock_wait_s).
pub fn gate(work: &Path) -> Result<Gate> {
    let lock = multiplet_kernel::fleet_record::made_home(work)?.join(LOCK);
    let file = multiplet_kernel::fs::open_append(&lock)?;
    match multiplet_kernel::fs::flock_within(&file, &lock, libc::LOCK_EX, multiplet_config::lock_wait()) {
        Ok(()) => Ok(Gate { file: Some(multiplet_kernel::fs::Locked::held(file)) }),
        Err(e) => multiplet_kernel::fs::close_file(file).and(Err(e)),
    }
}

/// The fleet's gate immediately, or Busy while another process holds it.
pub fn try_gate(work: &Path) -> Result<Gate> {
    use multiplet_kernel::fs;
    let lock = multiplet_kernel::fleet_record::made_home(work)?.join(LOCK);
    match fs::flocked(fs::open_append(&lock)?, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(file) => Ok(Gate { file: Some(file) }),
        Err(error) if error.is_blocking() => Err(Error::new(multiplet_kernel::Kind::Busy,
            format!("the execution authority gate of {} is held", work.display()))),
        Err(error) => Err(error),
    }
}

/// The published snapshot, validated; None when there is none.
pub fn read(work: &Path) -> Result<Option<Snapshot>> {
    let Some(value) = multiplet_kernel::fs::read::<Value>(&path(work)?)? else { return Ok(None) };
    let snapshot: Snapshot = serde_json::from_value(value).map_err(|e| Error::control(format!("invalid execution authority projection: {e}")))?;
    snapshot.validate()?;
    Ok(Some(snapshot))
}

/// The actions that run something: allowed only while the fleet may run.
pub const RUN_ACTIONS: &[&str] = &["start", "recover", "reconcile", "restart", "startup", "exec", "grow", "harness", "build"];
/// The actions that take things down: allowed under any snapshot, and without one.
pub const CLEANUP_ACTIONS: &[&str] = &["stop", "retire", "reclaim"];
/// The actions that only read or queue: allowed under any snapshot.
const READ_ACTIONS: &[&str] = &["message", "messages", "inspect"];
/// The actions bound to the layout (the membership and resources) their permission was given for.
const LAYOUT_ACTIONS: &[&str] = &["start", "recover", "reconcile", "grow", "harness"];

/// What an effect touches beyond its fleet: one VM, one agent; `now` for the allowance.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub vm: Option<String>,
    pub agent: Option<String>,
    pub now: Option<f64>,
}

/// A published authority snapshot as the check reads it. The node writes one type and the
/// host reads another; both are this, and the rules (`allows`, `decide`) are written once
/// over it.
pub trait Published {
    fn uid(&self) -> &str;
    /// None for an epoch no permission can carry.
    fn epoch(&self) -> Option<u64>;
    fn layout_digest(&self) -> Option<&str>;
    /// `build` for an image build's own snapshot.
    fn kind(&self) -> Option<&str>;
    fn requested_running(&self) -> bool;
    /// What is wrong with the first invalid constraint, if any is.
    fn constraint_fault(&self) -> Option<String>;
    /// Whether a constraint holds exactly `scope` (`fleet`, `runtime`, `vm:NAME`).
    fn held(&self, scope: &str) -> bool;
    fn has_vm(&self, vm: &str) -> bool;
    /// The VM `agent` is bound to: None for an agent the snapshot does not bind, Some(None)
    /// for one bound to no VM.
    fn binding(&self, agent: &str) -> Option<Option<&str>>;

    /// Whether the requested state and the constraints let the fleet run (every constraint
    /// validated first).
    fn may_run(&self) -> Result<bool> {
        match self.constraint_fault() {
            Some(fault) => Err(Error::control(fault)),
            None => Ok(self.requested_running() && !self.held("fleet")),
        }
    }

    /// Whether `action` may run on `target` (`vm:NAME`, `runtime`) under this snapshot.
    fn allows(&self, action: &str, target: Option<&str>) -> Result<bool> {
        if CLEANUP_ACTIONS.contains(&action) || READ_ACTIONS.contains(&action) {
            return Ok(true);
        }
        if !RUN_ACTIONS.contains(&action) || !self.may_run()? {
            return Ok(false);
        }
        Ok(!target.is_some_and(|target| self.held(target)))
    }
}

impl Published for Snapshot {
    fn uid(&self) -> &str {
        &self.uid
    }
    fn epoch(&self) -> Option<u64> {
        Some(self.epoch)
    }
    fn layout_digest(&self) -> Option<&str> {
        self.layout_digest.as_deref()
    }
    fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
    fn requested_running(&self) -> bool {
        self.requested == Intent::Running
    }
    fn constraint_fault(&self) -> Option<String> {
        self.decision().err().map(|e| e.message)
    }
    fn held(&self, scope: &str) -> bool {
        self.constraints.iter().any(|c| c.scope == scope)
    }
    fn has_vm(&self, vm: &str) -> bool {
        self.vms.iter().any(|member| member == vm)
    }
    fn binding(&self, agent: &str) -> Option<Option<&str>> {
        self.bindings.get(agent).map(|vm| vm.as_deref())
    }
}

/// Whether the fleet's allowance is used up: its measured time against the ceiling, or,
/// for a fleet never measured, the time against the deadline.
pub fn exhausted(work: &Path, snapshot: &Snapshot, now: Option<f64>) -> Result<bool> {
    let meter = crate::execution_meter::Meter::new();
    Ok(match meter.view(work, crate::execution_meter::View { live: true, ..Default::default() })? {
        Some(measured) => snapshot.budget.ceiling_seconds.is_some_and(|ceiling| measured.billable_seconds >= ceiling),
        None => snapshot.budget.deadline.is_some_and(|deadline| now.unwrap_or_else(multiplet_kernel::clock::wall_time) >= deadline),
    })
}

/// The one decision whether an effect on a fleet may run, made holding the fleet's gate:
/// every caller on the node (controller, driver, harness, VM exec, the resource governor,
/// the reclaimer) decides through this. `snapshot` is what is published for the fleet at
/// `work`; `exhausted` reads the allowance and is asked last, only when everything else
/// allows the effect.
///
/// In order: no snapshot allows only a cleanup; a permission must be for this fleet and
/// folder; cleanups, reads and a build under a fleet's own snapshot need no more; anything
/// else needs the permission of the current epoch, and of the current layout where the
/// layout matters; the policy must allow the action on its target; the VM must still be a
/// member and the agent still bound to it; and the allowance must not be used up.
pub fn decide<S: Published + ?Sized, E: From<Error>>(
    snapshot: Option<&S>,
    work: &Path,
    action: &str,
    permission: Option<&Permission>,
    scope: &Scope,
    exhausted: impl FnOnce(&S) -> std::result::Result<bool, E>,
) -> std::result::Result<(), E> {
    let stale = |message: &str| -> std::result::Result<(), E> { Err(Error::stale(message).into()) };
    let refused = |message: &str, cause: &str| -> std::result::Result<(), E> { Err(Error::refused(message, cause).into()) };
    let cleanup = CLEANUP_ACTIONS.contains(&action);
    let Some(snapshot) = snapshot else {
        return if cleanup { Ok(()) } else { refused("execution authority is unavailable", "authority_unavailable") };
    };
    if let Some(p) = permission {
        p.validate()?;
        if p.uid != snapshot.uid() || multiplet_kernel::fs::resolve(&p.workspace)? != multiplet_kernel::fs::resolve(work)? {
            return stale("execution permission belongs to another scope");
        }
    }
    if cleanup || READ_ACTIONS.contains(&action) || (action == "build" && snapshot.kind() != Some("build")) {
        return Ok(());
    }
    let Some(p) = permission else { return stale("managed execution requires an explicit permission") };
    if Some(p.epoch) != snapshot.epoch() {
        return stale("execution permission was revoked");
    }
    if LAYOUT_ACTIONS.contains(&action) && p.layout_digest.as_deref() != snapshot.layout_digest() {
        return stale("operation membership/resource dependencies changed");
    }
    let target = match scope.vm.as_deref().filter(|vm| !vm.is_empty()) {
        Some(vm) => Some(format!("vm:{vm}")),
        None => (action == "harness").then(|| "runtime".to_owned()),
    };
    if !snapshot.allows(action, target.as_deref())? {
        return refused("execution is blocked by current control policy", "control_policy");
    }
    if let Some(vm) = &scope.vm {
        if !snapshot.has_vm(vm) {
            return stale("VM membership was revoked");
        }
    }
    if let Some(agent) = &scope.agent {
        if snapshot.binding(agent) != Some(scope.vm.as_deref()) {
            return stale("agent binding was revoked");
        }
    }
    if exhausted(snapshot)? {
        return refused("local execution allowance is exhausted", "authorization_exhausted");
    }
    Ok(())
}

/// The check a host effect runs holding the gate: the snapshot, or the refusal.
pub fn check(work: &Path, action: &str, permission: Option<&Permission>, scope: &Scope) -> Result<Option<Snapshot>> {
    let snapshot = read(work)?;
    decide(snapshot.as_ref(), work, action, permission, scope, |snapshot| exhausted(work, snapshot, scope.now))?;
    Ok(snapshot)
}
