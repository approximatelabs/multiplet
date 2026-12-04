//! A fleet as the views give it (crate::orchestration::views): its row, its folded phase, its
//! stored document with L1's requested state, the authority snapshot and its funding.
use nodecore::fleet_view::{FleetView, Funding};
use crate::orchestration::views::FleetViews;
use crate::Controller;
use kernel::Result;
use serde::{Deserialize, Deserializer, Serialize};
use std::path::PathBuf;

pub use nodecore::phases::Phase;

pub use nodecore::intents::Requested as RunState;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifetimeMode {
    #[default]
    Finite,
    Manual,
}

/// A stored integer that older rows may hold as a float (`2.0`).
use kernel::lenient::int_or_zero as int;
/// SQLite's 0/1 (or a JSON boolean).
fn flag<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Bool(b) => b,
        serde_json::Value::Number(n) => n.as_f64() != Some(0.0),
        _ => false,
    })
}

/// The snapshot's constraints: a list, or (in some older documents) an object by key.
fn constraints<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<ConstraintView>, D::Error> {
    read_constraints(&serde_json::Value::deserialize(d)?).map_err(serde::de::Error::custom)
}
fn read_constraints(value: &serde_json::Value) -> serde_json::Result<Vec<ConstraintView>> {
    match value {
        serde_json::Value::Array(items) => items.iter().map(ConstraintView::deserialize).collect(),
        serde_json::Value::Object(by_key) => by_key.iter()
            .map(|(key, c)| Ok(ConstraintView { key: key.clone(), ..ConstraintView::deserialize(c)? }))
            .collect(),
        _ => Ok(vec![]),
    }
}

/// One constraint of the authority snapshot (`control.constraints`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConstraintView {
    pub key: String,
    pub owner: Option<String>,
    pub cause: Option<String>,
    pub latched: bool,
    pub reason: Option<String>,
    pub scope: Option<String>,
}

/// The fleet's authority snapshot (the control outbox) and its L1 stop.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlView {
    pub mode: Option<String>,
    #[serde(deserialize_with = "int")]
    pub epoch: i64,
    #[serde(deserialize_with = "int")]
    pub sequence: i64,
    pub requested: Option<RunState>,
    pub effective: Option<RunState>,
    #[serde(deserialize_with = "constraints")]
    pub constraints: Vec<ConstraintView>,
    pub stop_reason: Option<String>,
    pub stopped_at: Option<f64>,
}
impl ControlView {
    pub fn constraint(&self, key: &str) -> Option<&ConstraintView> {
        self.constraints.iter().find(|c| c.key == key)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fleet {
    pub name: String,
    pub uid: String,
    #[serde(default, deserialize_with = "int")]
    pub seq: i64,
    #[serde(default)]
    pub workspace: String,
    pub phase: Phase,
    #[serde(deserialize_with = "int")]
    pub generation: i64,
    #[serde(default, deserialize_with = "int")]
    pub observed_generation: i64,
    #[serde(default, deserialize_with = "flag")]
    pub prepared: bool,
    #[serde(default)]
    pub created: f64,
    #[serde(default)]
    pub active_seconds: f64,
    #[serde(default)]
    pub remaining_seconds: Option<f64>,
    #[serde(default)]
    pub accounted_at: Option<f64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub lifetime_mode: LifetimeMode,
    /// The stored fleet document (`fleet/v1alpha1`), passed on as it is; `shape` reads it.
    pub spec: serde_json::Value,
    #[serde(default)]
    pub control: Option<ControlView>,
    #[serde(default)]
    pub funding: Option<Funding>,
}

/// An agent or a VM of the fleet's document.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Member {
    pub id: String,
    pub vm: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Lifetime {
    pub mode: LifetimeMode,
    pub seconds: Option<f64>,
    pub warnings: Vec<f64>,
    pub finish: Option<String>,
}

/// Images declared by a fleet document; fleets without images have an empty map.
pub(crate) fn image_specs(value: &serde_json::Value) -> Result<&serde_json::Map<String, serde_json::Value>> {
    static EMPTY: std::sync::LazyLock<serde_json::Map<String, serde_json::Value>> = std::sync::LazyLock::new(Default::default);
    if value.is_null() { return Ok(&EMPTY); }
    value.as_object().ok_or_else(|| kernel::Error::invalid("expected a mapping").into())
}

/// The fields of a fleet document's body the controller decides on.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Shape {
    pub agents: Vec<Member>,
    pub vms: Vec<Member>,
    pub state: Option<RunState>,
    pub lifetime: Lifetime,
}
impl Shape {
    pub fn agent_ids(&self) -> impl Iterator<Item = &str> {
        self.agents.iter().map(|a| a.id.as_str())
    }
    pub fn vm_ids(&self) -> impl Iterator<Item = &str> {
        self.vms.iter().map(|v| v.id.as_str())
    }
}

pub(crate) fn document_state(spec: &serde_json::Value) -> RunState {
    match spec["spec"]["state"].as_str() {
        Some("stopped") => RunState::Stopped,
        _ => RunState::Running,
    }
}

impl Fleet {
    pub(crate) fn view_policy(view: &FleetView) -> Result<(LifetimeMode, Option<ControlView>)> {
        let mode = match view.lifetime_mode.as_str() {
            "manual" => Some(LifetimeMode::Manual),
            "finite" => Some(LifetimeMode::Finite),
            _ => None,
        };
        let constraints = view.control.as_ref().map(|c| read_constraints(&c.constraints)).transpose();
        let (Some(lifetime_mode), Ok(constraints)) = (mode, constraints) else {
            // The wire representation supplies the field position for an invalid stored view.
            let text = driver::doc::try_dumps(&serde_json::to_value(view)?).map_err(kernel::Error::from)?;
            let fleet: Self = serde_json::from_str(&text).map_err(|e| kernel::Error::invalid(format!("a fleet view: {e}")))?;
            return Ok((fleet.lifetime_mode, fleet.control));
        };
        let constraints = constraints.unwrap_or_default();
        let control = view.control.as_ref().map(|c| ControlView {
            mode: c.mode.clone(),
            epoch: c.epoch.unwrap_or_default(),
            sequence: c.sequence.unwrap_or_default(),
            requested: c.requested,
            effective: c.effective,
            constraints,
            stop_reason: c.stop_reason.clone(),
            stopped_at: c.stopped_at.filter(|t| t.is_finite()),
        });
        Ok((lifetime_mode, control))
    }

    pub fn desired_in(view: &FleetView) -> Result<RunState> {
        let (_, control) = Self::view_policy(view)?;
        Ok(control.and_then(|c| c.effective).unwrap_or_else(|| document_state(&view.spec)))
    }

    pub fn from_view(view: FleetView) -> Result<Self> {
        let (lifetime_mode, control) = Self::view_policy(&view)?;
        Ok(Self {
            seq: view.seq,
            name: view.name,
            uid: view.uid,
            workspace: view.workspace,
            phase: view.phase,
            generation: view.generation,
            observed_generation: view.stored.as_ref().map_or(0, |stored| stored.observed_generation),
            prepared: view.stored.as_ref().is_some_and(|stored| stored.prepared != 0),
            created: view.created,
            active_seconds: view.active_seconds,
            remaining_seconds: view.remaining_seconds,
            accounted_at: view.stored.as_ref().and_then(|stored| stored.accounted_at),
            error: view.error,
            lifetime_mode,
            spec: view.spec,
            control,
            funding: view.funding,
        })
    }

    /// The document's body (`spec.spec`).
    pub fn body(&self) -> &serde_json::Value {
        &self.spec["spec"]
    }
    pub fn shape(&self) -> Result<Shape> {
        Shape::deserialize(self.body()).map_err(|e| kernel::Error::invalid(format!("fleet {}: {e}", self.name)))
    }
    /// What the fleet is to do: its effective state (the authority snapshot), else its document's.
    pub fn desired(&self) -> RunState {
        self.control.as_ref().and_then(|c| c.effective).unwrap_or_else(|| document_state(&self.spec))
    }
    /// What its owner asked for (L1's requested state).
    pub fn requested(&self) -> RunState {
        self.control.as_ref().and_then(|c| c.requested).unwrap_or_else(|| document_state(&self.spec))
    }
    /// Whether a fleet whose machines stopped stays stopped: a stop was requested (by its
    /// owner, an operator or the node, with a reason). Only such a stop is packed and
    /// released to object storage; a fleet held by a passing hold (a maintenance drain, the
    /// funding brake, a cleanup) is about to run again.
    pub fn lasting_stop(&self) -> bool {
        self.requested() == RunState::Stopped
    }
    /// Why the fleet stops: the reason its stop was asked with, else the cause of the hold
    /// that stops it (the funding brake, the host's latch, a maintenance drain).
    pub fn stop_cause(&self) -> Option<String> {
        let control = self.control.as_ref()?;
        if self.lasting_stop() {
            return control.stop_reason.clone();
        }
        let hold = control.constraints.iter().find(|c| c.scope.as_deref() == Some("fleet") && c.key != "cleanup-pending");
        hold.and_then(|c| c.cause.clone())
    }
    pub fn epoch(&self) -> i64 {
        self.control.as_ref().map_or(0, |c| c.epoch)
    }
    pub fn constraint(&self, key: &str) -> Option<&ConstraintView> {
        self.control.as_ref().and_then(|c| c.constraint(key))
    }
    /// The start key of the fleet's current revision (`converge:<uid>:c<epoch>:<generation>`).
    pub fn converge_key(&self) -> String {
        format!("converge:{}:c{}:{}", self.uid, self.epoch(), self.generation)
    }
}

/// How a fleet's transient status note reads: waiting on room or the host, progress of
/// a durable operation, or a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    Waiting,
    Progress,
    Failure,
}
impl Note {
    pub fn of(e: &kernel::Error) -> Note {
        match e.kind {
            kernel::Kind::Unavailable => Note::Waiting,
            kernel::Kind::Pending => Note::Progress,
            _ => Note::Failure,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Note::Waiting => "waiting",
            Note::Progress => "progress",
            Note::Failure => "failure",
        }
    }
}

impl<E> Controller<E> {
    /// The fleets as `crate::orchestration::views` decodes them, with the physical usage of this
    /// controller's meter and the backend kind of the node's `backend` setting.
    pub fn views(&self) -> Result<FleetViews<'_>> {
        let backend_kind = self.backend()?.kind.clone();
        Ok(FleetViews { store: &self.store, backend_kind, meter: Some(self.meter.clone()) })
    }
    /// The fleet as the views decode it: what commands answer with.
    pub fn view(&self, name: &str) -> Result<FleetView> {
        self.views()?.get(name)
    }
    pub fn fleet(&self, name: &str) -> Result<Fleet> {
        Fleet::from_view(self.view(name)?)
    }
    pub fn fleets(&self) -> Result<Vec<Fleet>> {
        Self::decoded(self.views()?.list()?)
    }
    /// The fleets that are not stopped, metered.
    pub fn live_fleets(&self) -> Result<Vec<Fleet>> {
        Self::decoded(self.views()?.list_live(true)?)
    }
    /// The starting and running fleets, metered: what the observation step samples.
    pub fn observed_fleets(&self) -> Result<Vec<Fleet>> {
        Self::decoded(self.views()?.list_in(&[Phase::Starting, Phase::Running], true)?)
    }
    /// The fleets holding reservations, unmetered (admission's reservation check).
    pub fn reserved_fleets(&self) -> Result<Vec<Fleet>> {
        Self::decoded(self.views()?.list_in(&nodecore::phases::RESERVED, false)?)
    }
    fn decoded(views: Vec<FleetView>) -> Result<Vec<Fleet>> {
        views.into_iter().map(Fleet::from_view).collect()
    }
    /// The fleet's workspace folder.
    pub fn work(&self, fleet: &Fleet) -> PathBuf {
        self.workspace(&fleet.workspace)
    }
    /// The folder of a workspace relative to the node state.
    pub fn workspace(&self, relative: &str) -> PathBuf {
        driver::system::lexical(&self.store.root.join(relative))
    }
}

impl<E> Controller<E> {
    /// The wall clock (a caller that must control time passes it in).
    pub fn now(&self) -> f64 {
        kernel::clock::wall_time()
    }
}

impl<E> Controller<E> {
    /// One event (`fleet` None for a node event), now, in its own transaction.
    pub fn emit(&self, fleet: Option<&str>, kind: &str, body: &impl Serialize) -> Result<()> {
        let at = self.now();
        Ok(self.connect(|db| Ok(::store::events::append(db, fleet, kind, body, at)?))?)
    }
}

impl<E> Controller<E> {
    /// Set the fleet's transient status note: the message on `error` (what `get` and the
    /// queue's `waiting_for` show), its kind on `status_note`, so completion clears
    /// exactly the right notes.
    pub fn note_as(&self, name: &str, kind: Note, message: Option<&str>) -> Result<()> {
        Ok(self.write_lock(|| {
            self.connect(|db| {
                ::store::fleets::note(db, name, message, kind.as_str())?;
                Ok(())
            })
        })?)
    }
    /// A mid-flight durable operation (Pending) is progress, waiting (Unavailable) is
    /// admission deferring the fleet, anything else a failure.
    pub fn fault_on(&self, name: &str, e: &kernel::Error) -> Result<()> {
        self.note_as(name, Note::of(e), Some(&e.message))
    }
}

#[cfg(test)]
mod tests {
    /// Every view the views golden records reads as a typed fleet.
    #[test]
    fn the_recorded_views_read_as_fleets() {
        let golden = include_str!("../tests/golden/views.txt");
        let mut read = 0;
        for line in golden.lines() {
            let Some((what, json)) = line.split_once('\t') else { continue };
            if !(what.starts_with("get ") || what == "list") {
                continue;
            }
            let fleet: super::Fleet = serde_json::from_str(json).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert!(fleet.shape().is_ok(), "{what}");
            read += 1;
        }
        assert!(read > 5);
    }
}
