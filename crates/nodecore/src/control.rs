//! Durable control inputs and pure fleet policy, independent of physical effects.
//!
//! The fleet spec remains customer intent. Constraints belong to their issuer;
//! effective state is a decision, never another editable spec.

pub const VERSION: i64 = 1;

use crate::{storage::encode, Error, Result};
use sha2::{Digest, Sha256};
// The action lists and the rules over them are the host check's (meter::authority).
pub use meter::authority::{CLEANUP_ACTIONS, RUN_ACTIONS};

fn valid_amount(value: Option<f64>) -> bool {
    value.map_or(true, |n| n.is_finite() && n >= 0.0)
}

/// The digest an effect receipt binds: every field of the operation but its permission
/// (a renewed permission is the same operation), in the stored encoding.
pub fn plan_digest(request: &impl Serialize) -> Result<String> {
    let mut params = serde_json::to_value(request).map_err(|e| Error::value(e.to_string()))?;
    let params = params.as_object_mut().ok_or_else(|| Error::type_error("an operation request is an object"))?;
    params.shift_remove("permission");
    Ok(format!("{:x}", Sha256::digest(encode(&serde_json::Value::Object(std::mem::take(params)))?.as_bytes())))
}

use crate::intents::{self, FleetIntent, Intent, Requested};
use crate::storage::Database;
use serde::{Deserialize, Serialize};
use std::path::Path;



fn one() -> i64 {
    VERSION
}

/// A constraint as the authority snapshot and the control state carry it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldConstraint {
    pub key: String,
    pub owner: String,
    pub cause: String,
    pub scope: String,
    pub latched: bool,
    #[serde(default = "one")]
    pub version: i64,
    #[serde(default)]
    pub created_at: Option<f64>,
    #[serde(default)]
    pub request_id: Option<String>,
    /// Who may clear it (its owner unless given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_authority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl HeldConstraint {
    fn of(c: &intents::Constraint) -> Self {
        HeldConstraint { key: c.key.clone(), owner: c.owner.clone(), cause: c.cause.clone(), scope: c.scope.clone(),
                         latched: c.latched, version: VERSION, created_at: c.created_at, request_id: c.request_id.clone(),
                         clear_authority: Some(c.owner.clone()), reason: c.reason.clone() }
    }
    fn recovery_hold(key: String, scope: String) -> Self {
        HeldConstraint { key, owner: "recovery".into(), cause: "recovery_exhausted".into(), scope, latched: true,
                         version: VERSION, created_at: None, request_id: None, clear_authority: Some("recovery".into()), reason: None }
    }

    fn validate(&self) -> Result<()> {
        if [&self.key, &self.owner, &self.cause, &self.scope].iter().any(|s| s.is_empty()) {
            return Err(Error::control("invalid constraint identity"));
        }
        if self.version != VERSION {
            return Err(Error::control("unsupported constraint version"));
        }
        if !valid_amount(self.created_at) {
            return Err(Error::control("invalid constraint creation time"));
        }
        if [&self.request_id, &self.clear_authority, &self.reason].iter().any(|s| s.as_deref() == Some("")) {
            return Err(Error::control("invalid constraint provenance"));
        }
        Ok(())
    }
}

/// A fleet's control state: its L1 head and the outbox sequence published for it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ControlState {
    pub version: i64,
    pub mode: &'static str,
    pub epoch: i64,
    pub sequence: i64,
    pub constraints: Vec<HeldConstraint>,
    pub effective: Requested,
    pub requested: Requested,
    pub funding: Option<f64>,
    pub stop_reason: Option<String>,
    pub stopped_at: Option<f64>,
}

pub fn read(db: &Database, name: &str) -> kernel::Result<ControlState> {
    let f = intents::head(db, name)?;
    let sequence: Option<i64> = store::outbox::staged(db, name)?.map(|staged| staged.sequence);
    Ok(ControlState {
        version: VERSION, mode: "managed", epoch: f.epoch, sequence: sequence.unwrap_or(0),
        constraints: f.constraints.values().map(HeldConstraint::of).collect(),
        effective: f.effective, requested: f.requested, funding: f.ceiling_s,
        stop_reason: f.stop_reason, stopped_at: f.stopped_at,
    })
}

/// The intents that set (or, `clear`, remove) `item` on the fleet whose head is `f`; none
/// when nothing changes. Only the constraint's owner (`owner`, else the item's) may change it.
pub fn constraint_change(f: &FleetIntent, item: &intents::Constraint, clear: bool, owner: Option<&str>) -> kernel::Result<Vec<Intent>> {
    let old = f.constraints.get(&item.key);
    if let Some(old) = old {
        if old.owner != owner.unwrap_or(&item.owner) {
            return Err(kernel::Error::control("constraint may only be changed by its owner"));
        }
    }
    if clear {
        return Ok(old.map(|_| Intent::ConstraintCleared { key: item.key.clone() }).into_iter().collect());
    }
    let new = intents::Constraint { created_at: None, request_id: None, ..item.clone() };
    let same = old.is_some_and(|o| (&o.owner, &o.cause, &o.scope, o.latched, &o.reason) == (&new.owner, &new.cause, &new.scope, new.latched, &new.reason));
    Ok(if same { vec![] } else { vec![Intent::ConstraintSet(new)] })
}

/// A fleet spec's lifetime (`spec.lifetime`).
pub use multiplet_spec::normalized::Lifetime;

/// The execution ceiling: the funding when the fleet has one, else a finite lifetime's seconds.
pub fn ceiling(lifetime: &Lifetime, funding: Option<f64>) -> Option<f64> {
    if funding.is_some() {
        return funding;
    }
    if lifetime.is_manual() { None } else { lifetime.seconds_f64() }
}

/// The recovery gates the host reads (recovery::host_gates).
pub use crate::recovery::Gates;

/// The execution allowance of a snapshot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub ceiling_seconds: Option<f64>,
    pub remaining_seconds: Option<f64>,
    pub deadline: Option<f64>,
}

/// The authority snapshot of a fleet (its `control_outbox` body), the host's input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: i64,
    pub mode: String,
    pub epoch: i64,
    pub sequence: i64,
    pub effective: Requested,
    #[serde(default)]
    pub requested: Requested,
    #[serde(default)]
    pub stopped_at: Option<f64>,
    pub constraints: Vec<HeldConstraint>,
    pub uid: String,
    pub workspace: String,
    pub generation: i64,
    #[serde(default)]
    pub vms: Vec<serde_json::Value>,
    #[serde(default)]
    pub bindings: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub recovery: Gates,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub layout_digest: Option<String>,
    /// `build` for an image build's own snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The execution permission a snapshot grants (frozen into operations).
pub use kernel::permission::Permission;

impl Snapshot {
    /// The permission this snapshot grants (a negative epoch or generation reads as 0,
    /// which `Permission::validate` refuses).
    pub fn permission(&self) -> Permission {
        let count = |n: i64| u64::try_from(n).unwrap_or(0);
        Permission { version: kernel::permission::VERSION, epoch: count(self.epoch), uid: self.uid.clone(),
                     workspace: self.workspace.clone().into(), generation: count(self.generation),
                     layout_digest: self.layout_digest.clone() }
    }

    /// Whether the requested state and the constraints let the fleet run (each constraint
    /// validated first).
    pub fn running(&self) -> Result<bool> {
        for c in &self.constraints {
            c.validate()?;
        }
        Ok(self.requested == Requested::Running && !self.constraints.iter().any(|c| c.scope == "fleet"))
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(Error::control("invalid execution authority projection"));
        }
        self.permission().validate()?;
        if self.mode != "managed" || self.sequence < 1 {
            return Err(Error::control("invalid authority mode/sequence"));
        }
        let effective = if self.running()? { Requested::Running } else { Requested::Stopped };
        if self.effective != effective {
            return Err(Error::control("authority decision does not match its inputs"));
        }
        let b = &self.budget;
        if ![b.ceiling_seconds, b.remaining_seconds, b.deadline].into_iter().all(valid_amount) {
            return Err(Error::control("invalid execution allowance"));
        }
        Ok(())
    }
}

/// The snapshot as the one authority check reads it (meter::authority::decide).
impl meter::authority::Published for Snapshot {
    fn uid(&self) -> &str {
        &self.uid
    }
    fn epoch(&self) -> Option<u64> {
        u64::try_from(self.epoch).ok()
    }
    fn layout_digest(&self) -> Option<&str> {
        self.layout_digest.as_deref()
    }
    fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
    fn requested_running(&self) -> bool {
        self.requested == Requested::Running
    }
    fn constraint_fault(&self) -> Option<String> {
        self.constraints.iter().find_map(|c| c.validate().err()).map(|e| e.to_string())
    }
    fn held(&self, scope: &str) -> bool {
        self.constraints.iter().any(|c| c.scope == scope)
    }
    fn has_vm(&self, vm: &str) -> bool {
        self.vms.iter().any(|member| member.as_str() == Some(vm))
    }
    fn binding(&self, agent: &str) -> Option<Option<&str>> {
        match self.bindings.get(agent)? {
            serde_json::Value::Null => Some(None),
            serde_json::Value::String(vm) => Some(Some(vm)),
            _ => None,
        }
    }
}

/// The fields of a snapshot a permission is made of.
#[derive(Deserialize)]
struct Grant {
    mode: String,
    epoch: u64,
    uid: String,
    workspace: std::path::PathBuf,
    generation: u64,
    #[serde(default)]
    layout_digest: Option<String>,
}

/// The execution permission a published snapshot (its outbox body) grants, if it is managed.
pub fn managed_permission(body: &str) -> kernel::Result<Option<Permission>> {
    let grant: Grant = serde_json::from_str(body).map_err(|e| kernel::Error::invalid(format!("authority snapshot: {e}")))?;
    Ok((grant.mode == "managed").then_some(Permission { version: kernel::permission::VERSION, epoch: grant.epoch, uid: grant.uid,
        workspace: grant.workspace, generation: grant.generation, layout_digest: grant.layout_digest }))
}

#[derive(Deserialize)]
struct Agent {
    id: serde_json::Value,
    vm: serde_json::Value,
}

#[derive(Default, Deserialize)]
struct Layout {
    #[serde(default)]
    vms: Vec<serde_json::Value>,
    #[serde(default)]
    agents: Vec<Agent>,
    #[serde(default)]
    lifetime: Lifetime,
}

/// Publish the fleet's authority snapshot to its outbox (and a `control.changed` event)
/// when it differs from the published one but for its sequence; the current snapshot.
pub fn stage(db: &Database, fleet: &store::fleets::Accounted, workspace: &Path, spec: &serde_json::Value, recovery: Gates, now: f64) -> kernel::Result<Snapshot> {
    let layout = Layout::deserialize(spec)
        .map_err(|e| kernel::Error::invalid(format!("fleet {}: {e}", fleet.name)))?;
    let state = read(db, &fleet.name)?;
    let mut constraints = state.constraints;
    for vm in &recovery.blocked_vms {
        constraints.push(HeldConstraint::recovery_hold(format!("recovery:vm:{vm}"), format!("vm:{vm}")));
    }
    if recovery.blocked_runtime {
        constraints.push(HeldConstraint::recovery_hold("recovery:runtime".into(), "runtime".into()));
    }
    let blocked = state.requested == Requested::Stopped || constraints.iter().any(|c| c.scope == "fleet");
    if blocked != (state.effective == Requested::Stopped) {
        return Err(kernel::Error::control("recovery constraints changed the fleet's effective state"));
    }
    let limit = ceiling(&layout.lifetime, state.funding);
    let remaining = limit.map(|l| (l - fleet.active_seconds).max(0.0));
    let mut deadline = fleet.accounted_at.zip(remaining).map(|(at, left)| at + left);
    let old: Option<String> = store::outbox::staged(db, &fleet.name)?.map(|staged| staged.body);
    let old: Option<Snapshot> = old.and_then(|text| serde_json::from_str(&text).ok());
    if let (Some(published), Some(due), Some(0.0)) = (old.as_ref().and_then(|o| o.budget.deadline), deadline, remaining) {
        if published < due {
            deadline = Some(published);
        }
    }
    let mut bindings = serde_json::Map::new();
    for agent in layout.agents {
        let id = match agent.id { serde_json::Value::String(id) => id, other => other.to_string() };
        bindings.insert(id, agent.vm);
    }
    let digest = kernel::json::canonical_text(&serde_json::json!({"vms": layout.vms, "bindings": bindings}))?;
    let mut snapshot = Snapshot {
        version: VERSION, mode: "managed".into(), epoch: state.epoch, sequence: state.sequence, effective: state.effective,
        requested: state.requested, stopped_at: state.stopped_at, constraints,
        uid: fleet.uid.clone(), workspace: workspace.to_string_lossy().into_owned(), generation: fleet.generation,
        vms: layout.vms.iter().map(|vm| vm.get("id").cloned().unwrap_or_default()).collect(), bindings,
        recovery,
        budget: Budget { ceiling_seconds: limit, remaining_seconds: remaining, deadline },
        layout_digest: Some(format!("{:x}", Sha256::digest(digest.as_bytes()))), kind: None,
    };
    if let Some(old) = old {
        if (Snapshot { sequence: snapshot.sequence, ..old.clone() }) == snapshot {
            return Ok(old);
        }
    }
    snapshot.sequence += 1;
    let body = kernel::json::canonical_text(&snapshot)?;
    store::outbox::stage(db, &fleet.name, &snapshot.workspace, snapshot.sequence, &body)?;
    let event = serde_json::json!({"epoch": snapshot.epoch, "sequence": snapshot.sequence, "requested": snapshot.requested,
                                   "effective": snapshot.effective, "constraints": snapshot.constraints});
    store::events::append(db, Some(&fleet.name), "control.changed", &event, now)?;
    Ok(snapshot)
}
