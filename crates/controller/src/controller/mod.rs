//! Fleet lifecycle coordination and atomic state transitions.
use ::store::operations::OperationStatus;
use nodecore::storage::Database;
use hostbase::hostops::{Operation, OperationResult};
use crate::{effects::*, errkind::*, values::*, Error, Result, Value};
use crate::node_state::Recovery;
use nodecore::fleet_view::FleetView;
use nodecore::recovery::{Component, RecoveryStatus};
use ::store::RecoveryKind;
use crate::fleet::{Fleet, LifetimeMode, Phase, RunState};
use crate::store::OperationRow;
use ::store::kept::Kept;
use ::store::operations as ops;
use driver::doc::DocExt as _;
use nodecore::{
    control::{ceiling, constraint_change, Lifetime},
    intents::{Constraint as IntentConstraint, Intent, Requested},
    wake,
};
use std::collections::HashMap;

// Fresh replacements per original agent before it is left failed.
pub const AGENT_REPLACEMENT_LIMIT: i32 = 3;
                                            // A tick must get back to accepted work even when every running fleet is due for
                                            // a health sample. One sample that is already in progress still finishes (the
                                            // alternative is a second observer, which would race the single writer). Further
                                            // samples wait for later ticks. One second is far inside the 30s control-plane
                                            // write timeout, so admission and stops are reached again before that POST gives up.
pub const OBSERVATION_BUDGET_S: f64 = 1.0;
/// Cached dataset versions no running fleet pins are unmounted after this idle time, at
/// most once per DATASET_IMAGES_RELEASE_S (the dataset cache, not a fleet's run data).
pub const DATASET_IMAGES_IDLE_S: f64 = 6.0 * 3600.0;
pub const DATASET_IMAGES_RELEASE_S: f64 = 3600.0;
// Per-stage timing (fleet.stage events, timings.stages). A stage that takes longer
// than its budget after the previous one is a slow path: flagged and logged.
pub const STAGES: [&str; 5] = [
    "submitted",
    "built",
    "admitted",
    "booted",
    "first_model_call",
];
pub const STAGE_BUDGET_S: [(&str, f64); 2] = [("booted", 120.0), ("first_model_call", 60.0)];
// The one retry rule (record_operation_failure): attempts of an operation, or starts of a fleet
// whose start was cancelled or refused, whose error can pass; `retry_backoff` apart.
/// `controller.operation_attempts`: how many times an operation is tried before it fails for good.
pub fn operation_attempts() -> i32 {
    multiplet_config::get().controller.operation_attempts as i32
}
// Observation fields an incident event keeps whole; any other list or object is
// replaced by its size so large fleets do not write full per-VM payloads into
// both the events table and the project journal. The recover operation still
// carries the full observation.
const INCIDENT_KEEP: [&str; 2] = ["issues", "failed_agents"];
const INCIDENT_ISSUES_MAX: usize = 200;
pub const LOSSES_MAX: i32 = 1000;
// A control plane's placement of a fleet (placement fencing): its epoch, a
// setting, and the constraint that holds the fleet unstarted until that control
// plane confirms the epoch.
// Who stops a fleet for a reason, as a view's ``stop.by`` says (else the node).
pub const STOPPED_BY: [(&str, &str); 4] = [
    ("requested", "customer"),
    ("operator", "operator"),
    ("credits", "edge"),
    ("placement_failed", "control"),
];

/// Static constraint parameters passed when creating a fleet constraint (remaining fields use defaults).
#[derive(Clone, Copy, Debug)]
pub struct Constraint {
    pub key: &'static str,
    pub owner: &'static str,
    pub cause: &'static str,
    pub latched: bool,
}
pub const PLACEMENT: Constraint = Constraint {
    key: "placement",
    owner: "control-plane",
    cause: "placement_unconfirmed",
    latched: false,
};
// The latched gates the node's own failure stops set beside their stop intent; resume
// lifts them (with the host's fence of a spent allowance or a start that timed out).
pub const BUILD_FAILED: Constraint = Constraint {
    key: "build-failed",
    owner: "build",
    cause: "build_failed",
    latched: true,
};
pub const RECOVERY_FAILED: Constraint = Constraint {
    key: "recovery-failed",
    owner: "recovery",
    cause: "recovery_exhausted",
    latched: true,
};
pub const RUNTIME_INCOMPATIBLE: Constraint = Constraint {
    key: "runtime-incompatible",
    owner: "runtime",
    cause: "not_resumable",
    latched: true,
};

pub(crate) fn retry_backoff(attempts: i64) -> f64 {
    (2_f64.powi(attempts.clamp(i64::from(i32::MIN), 6) as i32)).min(60.0)
}

pub fn retry_message(kind: &str, attempts: i64, error: Option<&str>, updated: f64, now: f64) -> Option<String> {
    let due = updated + retry_backoff(attempts);
    if !(now < due) { return None }
    let described = nodecore::failures::FAILURES.describe(error.unwrap_or_default());
    let class = described.class.name();
    let reason = if described.reason.is_empty() { "no error was recorded" } else { described.reason.as_str() };
    let lead = format!("{class}: ");
    let (lead, reason) = reason.strip_prefix(&lead).map_or(("", reason), |rest| (lead.as_str(), rest));
    let wait = 0.0f64.max(due - now);
    Some(format!("{lead}{kind} attempt {attempts} failed; trying again in {wait:.0} s: {reason}"))
}

pub fn incident_summary(observation: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    // Keep only bounded summary fields in incident events; recovery retains the full observation.
    let mut out = serde_json::Map::new();
    for (key, value) in observation {
        let length = match value {
            Value::Array(l) => Some(l.len()),
            Value::Object(d) => Some(d.len()),
            _ => None,
        };
        let suffix = |s: &str| format!("{key}{s}");
        if let Value::Array(l) = value {
            if INCIDENT_KEEP.contains(&key.as_str()) {
                out.insert(
                    key.clone(),
                    l[..l.len().min(INCIDENT_ISSUES_MAX)].to_vec().into(),
                );
                if l.len() > INCIDENT_ISSUES_MAX {
                    out.insert(suffix("_total"), (l.len() as i64).into());
                }
                continue;
            }
        }
        if let Some(n) = length {
            out.insert(suffix("_count"), (n as i64).into());
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

pub(crate) struct BackendSetting {
    pub kind: Option<String>,
    platform: Option<String>,
}

pub struct Controller<E> {
    /// The node's control database (control.sqlite under the node state).
    pub store: nodecore::storage::Store,
    pub effects: E,
    /// The execution meter the fleets' physical usage is read from and told of stops
    /// and resumes (its state is on disk, under the fleets' workspaces).
    pub meter: multiplet_meter::execution_meter::Meter,
    /// The node's `backend` setting (its kind and platform file), read once per controller.
    backend: std::sync::OnceLock<BackendSetting>,
    /// The platform file the `backend` setting names, read once per controller.
    platform: std::sync::OnceLock<Value>,
    /// What this controller has staged for publication and the failures it recorded.
    pub(crate) publications: crate::publications::Publications,
    /// Per-thread active API request IDs, recorded intent markers, and lane flags (owned by
    /// the Controller instance rather than process-global `thread_local!` state).
    active_requests: std::sync::Mutex<HashMap<std::thread::ThreadId, String>>,
    recorded_requests: std::sync::Mutex<HashMap<std::thread::ThreadId, String>>,
    lane_threads: std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>,
    /// The VM readings of this node's ticks, summarized over a window before they are appended.
    samples: std::sync::Mutex<multiplet_meter::effects::ingest::SampleWindow>,
}
struct Restore<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Drop for Restore<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f()
        }
    }
}

impl<E> Controller<E> {
    pub fn new(store: nodecore::storage::Store, effects: E) -> Self {
        Self {
            store,
            effects,
            meter: multiplet_meter::execution_meter::Meter::new(),
            backend: std::sync::OnceLock::new(),
            platform: std::sync::OnceLock::new(),
            publications: Default::default(),
            active_requests: Default::default(),
            recorded_requests: Default::default(),
            lane_threads: Default::default(),
            samples: Default::default(),
        }
    }
    /// The node state directory.
    pub fn root(&self) -> &std::path::Path {
        &self.store.root
    }
    /// One transaction on the node's control database: committed when `body` succeeds,
    /// rolled back when it fails (its error is returned as it was).
    pub fn connect<T>(&self, body: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
        crate::store::connect(&self.store, body)
    }
    /// Hold the store's writer flock for `body` (see `write_lock` for reentrancy).
    fn locked<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::store::locked(&self.store, body)
    }
    pub fn accepting_request<T>(
        &self,
        request_id: String,
        body: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let tid = std::thread::current().id();
        let prior = self.active_requests.lock().unwrap().insert(tid, request_id);
        let _restore = Restore(Some(|| {
            let mut map = self.active_requests.lock().unwrap();
            if let Some(id) = prior {
                map.insert(tid, id);
            } else {
                map.remove(&tid);
            }
        }));
        body()
    }
}

impl<E> Controller<E> {
    /// Hold the database's writer lock for `body`. A call made while this thread holds it
    /// takes nothing more (the store counts what a thread holds), so a decision made of
    /// several guarded steps holds the lock once, and host calls between two separate
    /// guarded steps stay off it.
    pub fn write_lock<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        self.locked(body)
    }
    /// Admission is deferring this fleet (capacity, health, headroom), not failing it.
    pub fn waiting(&self, name: &str, message: &str) -> Result<()> {
        Ok(self.note_as(name, crate::fleet::Note::Waiting, Some(message))?)
    }
    /// A mid-flight durable operation (Pending) is progress, waiting (Unavailable) is
    /// admission deferring the fleet, anything else a failure.
    pub fn fault(&self, name: &str, exc: &Error) -> Result<()> {
        use crate::fleet::Note;
        let kind = if exc.is_unavailable() { Note::Waiting }
            else if exc.is_pending() { Note::Progress }
            else { Note::Failure };
        Ok(self.note_as(name, kind, Some(&exc.text))?)
    }
}

impl<E> Controller<E> {
    /// The node's `backend` setting (`Null` when none is set). Read once per controller.
    pub(crate) fn backend(&self) -> Result<&BackendSetting> {
        if let Some(cached) = self.backend.get() {
            return Ok(cached);
        }
        let record = self.store.setting("backend", Value::Null)?;
        Ok(self.backend.get_or_init(|| BackendSetting {
            kind: record.get("kind").and_then(Value::as_str).map(str::to_owned),
            platform: record.get("platform").and_then(Value::as_str).map(str::to_owned),
        }))
    }
    /// The node's platform file (paths, identity, capacity), as the `backend` setting's
    /// `platform` names it; `{}` when none is set. Read once per controller.
    pub fn platform(&self) -> Result<&Value> {
        if let Some(cached) = self.platform.get() {
            return Ok(cached);
        }
        let backend = self.backend()?;
        let path = backend.platform.as_deref().filter(|p| !p.is_empty());
        let config = match path {
            None => Value::Object(Default::default()),
            Some(path) => {
                let cannot = |e: String| Error::control(format!("cannot read platform config {path}: {e}"));
                driver::system::read_platform(std::path::Path::new(path))
                    .map_err(|e| cannot(e.to_string()))?
                    .ok_or_else(|| cannot("no such file".into()))?
            }
        };
        Ok(self.platform.get_or_init(|| config))
    }
    /// What a fleet document's spec asks of this node: [`crate::node_state::demand`].
    pub fn resources(&self, doc: &Value) -> Result<Value> {
        crate::node_state::demand(doc, self.platform()?)
    }
}
impl<E: Backend> Controller<E> {
    /// The fleet document asks only for what the driver advertises.
    pub fn validate_capabilities(&self, doc: &Value) -> Result<()> {
        Ok(nodecore::backends::validate_capabilities(doc, &self.effects.advertised()?)?)
    }
    pub fn capabilities(&self) -> Result<Value> {
        let backend = self.effects.name()?;
        let mut capabilities = self.effects.capabilities()?;
        capabilities.sort();
        Ok(serde_json::json!({"apiVersion": "fleet/v1alpha1", "backend": backend, "capabilities": capabilities,
            "limitations": ["single admin", "one controller writer", "64 MiB compressed input bundle", "cold stop only unless driver advertises hot_stop"]}))
    }
}
impl<E> Controller<E> {
    /// One line in the node journal (stderr) for a lifecycle transition.
    pub fn log(&self, message: &str) -> Result<()> {
        stderr_line(&format!("lifecycle: {message}"))
    }
}

/// One write to stderr followed by a flush, the newline included.
fn stderr_line(line: &str) -> Result<()> {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    let newline = if line.ends_with('\n') { "" } else { "\n" };
    stderr.write_all(format!("{line}{newline}").as_bytes()).and_then(|_| stderr.flush())
        .map_err(|e| Error::from(driver::errors::Error::io(e, None)))
}
impl<E> Controller<E> {
    /// One event of the fleet `name`, now.
    pub fn event(&self, name: &str, kind: &str, body: &impl serde::Serialize) -> Result<()> {
        let at = self.now();
        self.connect(|db| Ok(::store::events::append(db, Some(name), kind, body, at)?))
    }
    /// An operation's event, of the kind its body is.
    fn operation_event(&self, name: &str, event: &OperationEvent) -> Result<()> {
        self.event(name, event.kind(), event)
    }
}
impl<E> Controller<E> {
    fn measured(&self, work: &std::path::Path, uid: &str) -> Result<Option<multiplet_meter::usage::UsageView>> {
        Ok(self.meter.view(work, multiplet_meter::execution_meter::View { uid: Some(uid), ..Default::default() })?)
    }
    /// The fleet's physical meter is readable and exact (or there is none).
    pub fn meter_exact(&self, fleet: &Fleet) -> bool {
        self.measured(&self.work(fleet), &fleet.uid).is_ok_and(|m| m.is_none_or(|m| m.quality == "exact"))
    }
    /// Billable seconds to judge `limit` by.
    ///
    /// A view carries the stored clock, which only advances while a fleet is starting,
    /// running or stopping. A fleet stopped at its ceiling between two controller ticks
    /// can store a clock stopped short, so a stopped fleet short of `limit` on the stored
    /// clock is judged by the exact host meter too.
    fn spent_seconds(&self, fleet: &Fleet, limit: Option<f64>) -> Result<f64> {
        let used = fleet.active_seconds;
        if limit.is_none_or(|limit| used >= limit) || !matches!(fleet.phase, Phase::Stopping | Phase::Stopped) {
            return Ok(used);
        }
        Ok(match self.measured(&self.work(fleet), &fleet.uid)? {
            Some(m) if m.quality == "exact" => used.max(m.billable_seconds),
            _ => used,
        })
    }
}

impl<E: Backend> Controller<E> {
    /// The fleet's physical meter shows VMs of it running. `besides`: a VM that failed to
    /// boot; then whether a VM of the fleet other than it has a live process, and that
    /// answer stands. The meter still counted a one-VM fleet whose only VM had been killed
    /// at boot, so its start, which must not be retried, was retried for ever. Only when the
    /// VMs' records cannot be read is the meter asked.
    pub fn vms_running(&self, fleet: &Fleet, besides: Option<&str>) -> Result<bool> {
        let work = self.work(fleet);
        if let (Some(besides), Ok(shape)) = (besides, fleet.shape()) {
            let others = || -> Result<bool> {
                for id in shape.vm_ids().filter(|id| *id != besides) {
                    if self.effects.vm_alive(&work, id)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            match others() {
                Err(e) if e.is_os() || e.is_value() || matches!(e.class.as_str(), "MissingKey" | "InvalidType") => {}
                answer => return answer,
            }
        }
        Ok(self.measured(&work, &fleet.uid).is_ok_and(|usage| usage.is_some_and(|m| m.running)))
    }
}
impl<E> Controller<E> {
    /// A stop was asked for (a requested stop, a constraint, maintenance): from now the
    /// fleet's time is Multiplet's, not the client's, though its drain (a checkpoint of up
    /// to 180 s) runs on. Written at the request
    /// and again on every pass while the stop runs, so a crash between them, or a start
    /// that completes during it, bills at most one pass.
    pub fn stop_billing(&self, fleet: &Fleet) -> Result<()> {
        match self.meter.not_ready(&self.work(fleet)).map_err(Error::from) {
            Err(e) if meter_error(&e) => self.fault(
                &fleet.name,
                &Error::unavailable(format!("the meter could not be told of the stop: {}", e.text)),
            ),
            result => result,
        }
    }
    /// The stop asked for was withdrawn before it reached the fleet (still running): its
    /// agents' time is the client's again. Under the writer lock, so a pass that has begun
    /// the stop (stopping) is seen; with `work` (every pass), only when the meter withholds
    /// it, read without any lock.
    pub fn resume_billing(&self, name: &str, work: Option<&std::path::Path>) -> Result<()> {
        if let Some(work) = work {
            match self.meter.withheld(work).map_err(Error::from) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) if meter_error(&e) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.write_lock(|| {
            let f = self.fleet(name)?;
            if f.phase != Phase::Running || f.desired() != RunState::Running {
                return Ok(());
            }
            let exhausted = |remaining: Option<f64>| remaining.is_some_and(|r| r <= 0.0);
            if f.funding.is_some_and(|funding| funding.remaining_seconds <= 0.0)
                || f.lifetime_mode != LifetimeMode::Manual && exhausted(f.remaining_seconds)
            {
                return Ok(());
            }
            match self.meter.ready_again(&self.work(&f)).map_err(Error::from) {
                Err(e) if meter_error(&e) => self.fault(
                    name,
                    &Error::unavailable(format!("the meter could not be told of the resume: {}", e.text)),
                ),
                result => result,
            }
        })
    }
}

type StageTimes = std::collections::BTreeMap<String, f64>;

#[derive(serde::Serialize)]
struct StageEvent<'a> {
    stage: &'a str,
    since_submitted_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    reclaim_wait_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    since_previous_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slow: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_s: Option<f64>,
}

impl<E> Controller<E> {
    /// Record the time and elapsed seconds of a stage. A new admission starts a
    /// new cycle and clears the later stages in the same transaction as its event.
    pub fn stage(&self, fleet: &Fleet, stage: &str, at: Option<f64>, reclaim_wait_s: Option<f64>) -> Result<()> {
        self.write_lock(|| self.connect(|db| self.stage_in(db, fleet, stage, at, reclaim_wait_s)))
    }

    fn stage_in(&self, db: &Database, fleet: &Fleet, stage: &str, at: Option<f64>, reclaim_wait_s: Option<f64>) -> Result<()> {
        let name = fleet.name.as_str();
        let at = at.unwrap_or_else(|| self.now());
        let mut stages: StageTimes = ::store::kept::get(db, Kept::Stages(name))?.unwrap_or_default();
        if stages.is_empty() {
            let submitted = Some(fleet.created).filter(|at| *at != 0.0).unwrap_or(at);
            stages.insert("submitted".into(), submitted);
        }
        let index = STAGES.iter().position(|name| *name == stage)
            .ok_or_else(|| kernel::Error::invalid(format!("unknown lifecycle stage {stage}")))?;
        let earlier = &STAGES[..index];
        if stage == "admitted" {
            stages.retain(|name, _| earlier.contains(&name.as_str()));
        } else if stages.contains_key(stage) {
            return Ok(());
        }
        let rounded = |seconds| kernel::json::round_decimals(seconds, 3);
        let (previous, since_previous_s) = earlier.iter().rev().find_map(|&prior| {
            stages.get(prior).filter(|&&when| when <= at).map(|when| (prior, rounded(at - when)))
        }).unzip();
        stages.insert(stage.into(), at);
        if let Some(elapsed) = since_previous_s {
            kernel::metrics::FLEET_STAGE.observe(&[stage], elapsed);
        }
        let submitted = stages.get("submitted")
            .ok_or_else(|| kernel::Error::invalid("lifecycle stages are missing submitted time"))?;
        let budget_s = STAGE_BUDGET_S.iter().find_map(|(name, budget)| {
            (*name == stage && since_previous_s.is_some_and(|elapsed| elapsed > *budget)).then_some(*budget)
        });
        ::store::kept::set(db, Kept::Stages(name), &stages)?;
        if let (Some(previous), Some(elapsed), Some(budget)) = (previous, since_previous_s, budget_s) {
            stderr_line(&format!(
                "slow-path: fleet {name} {previous} -> {stage} took {elapsed:.1} s (budget {budget:.0} s)"
            ))?;
        }
        ::store::events::append(db, Some(name), "fleet.stage", &StageEvent {
            stage, since_submitted_s: rounded(at - submitted), reclaim_wait_s, previous,
            since_previous_s, slow: budget_s.map(|_| true), budget_s,
        }, at)?;
        Ok(())
    }
}

impl<E> Controller<E> {
    /// How long the host waited for other fleets' memory before reserving this start.
    fn start_waits(&self, fleet: &Fleet, operation_id: &str) -> Result<Option<f64>> {
        let path = self.work(fleet).join("runtime/lifecycle")
            .join(format!("{}-start.json", operation_id));
        match crate::fileio::read_text(&path) {
            Ok(raw) => Ok(serde_json::from_str::<driver::driver::StartTiming>(&raw).ok()
                .and_then(|timing| timing.reclaim_wait())
                .map(|wait| kernel::json::round_decimals(wait, 3))),
            Err(error) if error.is_os() || error.is_value() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Captures are timestamped just before dispatch. Use the earliest capture since
    /// admission even if the model was called while VM readiness was still checked.
    pub fn first_model_call(&self, fleet: &Fleet) -> Result<()> {
        let name = fleet.name.as_str();
        let stages: StageTimes = self.connect(|db| {
            Ok(::store::kept::get(db, Kept::Stages(name))?.unwrap_or_default())
        })?;
        let Some(&since) = stages.get("admitted").filter(|_| !stages.contains_key("first_model_call")) else {
            return Ok(());
        };
        if let Some(earliest) = crate::fileio::earliest_capture(&self.work(fleet), since, self.now()) {
            self.stage(fleet, "first_model_call", Some(earliest), None)?;
        }
        Ok(())
    }
}

impl<E> Controller<E> {
    // Anchor request completion atomically with its primary durable mutation.
    pub fn accept_request(&self, db: &Database, name: &str, operation: Option<&str>) -> Result<()> {
        let Some(request_id) = current_request(self) else { return Ok(()) };
        let Some(request) = ::store::requests::get(db, &request_id)? else {
            return Ok(());
        };
        let (target, kind) = (request.target, request.kind);
        let mut target: serde_json::Map<String, Value> =
            serde_json::from_str(target.as_deref().filter(|t| !t.is_empty()).unwrap_or("{}")).map_err(kernel::Error::from)?;
        let generation: Option<i64> = ::store::fleets::identity(db, name)?.map(|fleet| fleet.generation);
        let state = nodecore::control::read(db, name)?;
        if let Some(generation) = generation {
            target.insert("generation".into(), generation.into());
            target.insert("control_epoch".into(), state.epoch.into());
            target.insert("control_sequence".into(), state.sequence.into());
            target.insert("_accepted".into(), true.into());
        }
        if let Some(operation) = operation.filter(|o| !o.is_empty()) {
            target.insert("operation".into(), operation.into());
        }
        let response = if kind == "create" {
            let phase: Option<String> = ::store::fleets::list(db, ::store::fleets::Which::Named(name))?.into_iter().next().and_then(|fleet| fleet.phase);
            nodecore::phases::Phase::of(name, phase.as_deref())?;
            serde_json::json!({"fleet_id": name, "phase": phase, "operation_id": request_id, "control_epoch": state.epoch})
        } else {
            serde_json::json!({"operation_id": request_id, "status": "pending", "control_epoch": state.epoch})
        };
        ::store::requests::anchor(db, &request_id, &kernel::json::canonical_text(&response)?, &kernel::json::canonical_text(&target)?, self.now())?;
        Ok(())
    }
}
impl<E> Controller<E> {
    pub fn enqueue(
        &self,
        fleet: &str,
        kind: &str,
        payload: &Value,
        key: Option<&str>,
        connection: Option<&Database>,
        effect_id: Option<&str>,
    ) -> Result<String> {
        let enqueue = |db: &Database| {
            let (op, created) = crate::orchestration::operations::enqueue(&self.store, db, self.now(), fleet, kind, payload, key, None, effect_id)?;
            if created {
                self.accept_request(db, fleet, Some(&op))?;
            }
            Ok(op)
        };
        self.write_lock(|| match connection {
            Some(db) => enqueue(db),
            None => self.connect(enqueue),
        })
    }
}

/// The `message` verb: text for some of a fleet's agents (all of them by default).
/// `requestKey` is the node's request key; `replyId` the caller-facing id agents
/// answer with, else the request key.
#[derive(serde::Deserialize)]
pub struct MessageRequest {
    #[serde(default, deserialize_with = "fleet_name")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "message_text")]
    pub text: String,
    #[serde(default, deserialize_with = "message_targets")]
    pub targets: Option<Vec<String>>,
    #[serde(default, rename = "replyId")]
    pub reply_id: Option<String>,
    #[serde(default, rename = "requestKey")]
    pub request_key: Option<String>,
}
/// One request of the node API's message intake.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct MessageItem {
    pub request_id: String,
    pub name: String,
    pub text: String,
    pub digest: String,
    #[serde(default, deserialize_with = "message_targets", skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_id: Option<String>,
}
/// The membership change read from a completed clone's stored payload.
#[derive(serde::Deserialize)]
pub struct ClonedAgent { id: String }

/// A `message` operation's payload: who it is for, the text and the id agents answer
/// with (absent when the operation id is that id).
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Message {
    pub targets: Vec<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}
/// The `message` verb's answer.
#[derive(serde::Serialize)]
pub struct MessageQueued {
    pub operation: String,
    pub delivery: &'static str,
    pub request_id: String,
    pub targets: Vec<String>,
}
const NO_TARGETS: &str = "message targets must be nonempty and refer to active agent identities";
fn fleet_name<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    <Option<String> as serde::Deserialize>::deserialize(d).map_err(|_| serde::de::Error::custom("a fleet name is text"))
}
/// A verb about a fleet: its name (`losses` may leave it out, or null, for every fleet).
#[derive(serde::Deserialize)]
pub struct FleetRequest { #[serde(default, deserialize_with = "fleet_name")] pub name: Option<String> }
impl FleetRequest { fn fleet(&self) -> Result<&str> { self.name.as_deref().ok_or_else(|| Error::control("a fleet name is text")) } }
fn message_text<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    <String as serde::Deserialize>::deserialize(d).map_err(|_| serde::de::Error::custom("message text must be nonempty"))
}
fn message_targets<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Vec<String>>, D::Error> {
    <Vec<String> as serde::Deserialize>::deserialize(d).map(Some).map_err(|_| serde::de::Error::custom(NO_TARGETS))
}
/// The agents a message is for, sorted and once each: those named, which must be the
/// fleet's, else all of them.
fn message_targets_of(fleet: &Fleet, targets: Option<Vec<String>>) -> Result<Vec<String>> {
    let agents: Vec<String> = fleet.shape()?.agents.into_iter().map(|a| a.id).collect();
    let mut targets = targets.unwrap_or_else(|| agents.clone());
    if targets.is_empty() || !targets.iter().all(|t| agents.contains(t)) {
        return Err(Error::control(NO_TARGETS));
    }
    targets.sort_unstable();
    targets.dedup();
    Ok(targets)
}
fn no_messaging() -> Error {
    Error::class("Unsupported", ErrorKind::Control, "backend has no external messaging support")
}
pub type AcceptedMessage = Option<Result<(Value, String)>>;
impl<E: Backend> Controller<E> {
    // The outbox request is recorded by the caller once the writer lock is released
    // (record_request), and again, idempotently, when it is delivered.
    pub fn cmd_message(&self, request: MessageRequest) -> Result<MessageQueued> {
        let name = request.name.ok_or_else(|| Error::control("a fleet name is text"))?;
        let fleet = self.fleet(&name)?;
        if !self.effects.capabilities()?.iter().any(|c| c == "message") {
            return Err(no_messaging());
        }
        let targets = message_targets_of(&fleet, request.targets)?;
        if request.text.is_empty() {
            return Err(Error::control("message text must be nonempty"));
        }
        let key = request.request_key.filter(|k| !k.is_empty());
        let reply = request.reply_id.filter(|r| !r.is_empty()).or_else(|| key.clone());
        let message = Message { targets, text: request.text, request_id: reply };
        let operation = self.enqueue(&name, "message", &to_value(&message)?, key.as_deref(), None, None)?;
        Ok(MessageQueued { request_id: message.request_id.unwrap_or_else(|| operation.clone()), operation, delivery: "pending", targets: message.targets })
    }

    /// Each accepted request and its message operation commit together. A
    /// ControlError is a per-item result; other errors roll back the batch.
    // Accept a batch of new message requests in one writer-lock hold and one
    // transaction (the node API's message intake; the caller group-commits it).
    //
    // ``items``: ``[{request_id, name, text, targets?, reply_id?, digest}]``. Returns,
    // per item, ``(response, operation_id)``, an error for it, or None for a request_id
    // this node already knows (the caller replays it the ordinary way). Each is
    // recorded exactly as the ordinary path records it: a ``node_requests`` row
    // (``recorded``, accepted) and a ``message`` operation keyed by the request id.
    pub fn accept_messages(&self, items: &[MessageItem]) -> Result<Vec<AcceptedMessage>> {
        let mut results = vec![None; items.len()];
        if !self.effects.capabilities()?.iter().any(|c| c == "message") {
            results.fill(Some(Err(no_messaging())));
            return Ok(results);
        }
        let now = self.now();
        self.write_lock(|| self.connect(|db| {
            let mut fleets: HashMap<String, (Fleet, String)> = HashMap::new();
            for (i, item) in items.iter().enumerate() {
                if ::store::requests::get(db, &item.request_id)?.is_some() {
                    continue;
                }
                let mut accept = || -> Result<(Value, String)> {
                    let name = item.name.as_str();
                    if !fleets.contains_key(name) {
                        let fleet = self.fleet(name)?;
                        let context = crate::orchestration::operations::context(&self.store, db, name, None)?;
                        fleets.insert(name.to_owned(), (fleet, context));
                    }
                    let (fleet, context) = &fleets[name];
                    let message = Message {
                        targets: message_targets_of(fleet, item.targets.clone())?,
                        text: item.text.clone(),
                        request_id: Some(item.reply_id.clone().filter(|r| !r.is_empty()).unwrap_or_else(|| item.request_id.clone())),
                    };
                    let (op, _) = crate::orchestration::operations::enqueue(&self.store, db, self.now(), name, "message", &to_value(&message)?, Some(&item.request_id), Some(context.clone()), None)?;
                    let state = nodecore::control::read(db, name)?;
                    let generation: i64 = ::store::fleets::identity(db, name)?.map(|fleet| fleet.generation)
                        .ok_or_else(|| Error::type_error(format!("fleet {name} has no row")))?;
                    let response = serde_json::json!({"operation_id": item.request_id, "status": "pending", "control_epoch": state.epoch});
                    let target = serde_json::json!({"operation": &op, "generation": generation, "control_epoch": state.epoch, "control_sequence": state.sequence, "_accepted": true});
                    ::store::requests::insert(db, &::store::requests::New {
                        request_id: &item.request_id,
                        fleet: Some(name),
                        kind: "message",
                        body_sha256: &item.digest,
                        status: ::store::requests::RequestStatus::Recorded,
                        response: Some(&kernel::json::canonical_text(&response)?),
                        target: Some(&kernel::json::canonical_text(&target)?),
                        now,
                    })?;
                    Ok((response, op))
                };
                match accept() {
                    Err(e) if !e.is_control() => return Err(e),
                    r => results[i] = Some(r),
                }
            }
            Ok(())
        }))?;
        Ok(results)
    }
}
impl<E> Controller<E> {
    // Record queued messages' requests in their fleets' outboxes (outside the writer
    // lock): one append and one fsync per fleet, so they are durable with the batch.
    pub fn record_request(&self, operation_ids: &[&str]) -> Result<()> {
        let mut by_fleet: indexmap::IndexMap<String, Vec<harness::doc::OperatorRequest>> = indexmap::IndexMap::new();
        for chunk in operation_ids.chunks(500) {
            let rows = self.connect(|db| Ok(::store::operations::among(db, chunk, &[])?))?;
            for ::store::operations::Operation { fleet, payload, request_key, id: op_id, kind, .. } in rows {
                if kind != "message" {
                    continue;
                }
                let message: Message = serde_json::from_str(&payload).map_err(kernel::Error::from)?;
                let Some(name) = fleet else { continue };
                let request_id = message.request_id.filter(|r| !r.is_empty())
                    .unwrap_or_else(|| request_key.filter(|k| !k.is_empty()).unwrap_or(op_id));
                by_fleet.entry(name).or_default().push(harness::doc::OperatorRequest { request_id, text: message.text, targets: message.targets });
            }
        }
        for (name, requests) in by_fleet {
            let workspace: Option<Option<String>> = self.connect(|db| {
                Ok(::store::fleets::identity(db, &name)?.map(|fleet| fleet.workspace))
            })?;
            let Some(workspace) = workspace else { continue };
            let workspace = workspace.ok_or_else(|| Error::type_error("missing fleet workspace path"))?;
            let path = self.workspace(&workspace).join("outbox");
            match harness::outbox::append_operator_requests(&path, &requests, true).map(drop).map_err(outbox_error) {
                Err(e) if e.is_os() || e.class == "OutboxError" => self.log(&format!(
                    "fleet {}: {} message requests not recorded in the outbox: {}",
                    name,
                    requests.len(),
                    e.text
                ))?,
                result => result?,
            }
        }
        Ok(())
    }
    /// A message as a request in the fleet outbox (multiplet_archive::outbox): agents
    /// answer it with reply_to = its id, and who has not answered is derived from the
    /// log. Keyed by the id, so recording it again changes nothing.
    pub fn record_one_request(&self, fleet: &Fleet, message: &Message, fallback_id: &str) -> Result<()> {
        let id = message.request_id.as_deref().filter(|r| !r.is_empty()).unwrap_or(fallback_id);
        let data = serde_json::json!({"targets": message.targets});
        match harness::outbox::append_request(&self.work(fleet).join("outbox"), &message.text, &data, id, &format!("request:{id}"))
            .map(drop)
            .map_err(outbox_error)
        {
            Err(e) if e.is_os() || e.class == "OutboxError" => {
                self.log(&format!("fleet {}: message {id} not recorded in the outbox: {}", fleet.name, e.text))
            }
            result => result,
        }
    }
}

impl<E> Controller<E> {
    fn cmd_operations(&self, request: FleetRequest) -> Result<Vec<crate::store::OperationRow>> {
        let fleet = self.fleet(request.fleet()?)?;
        self.connect(|db| whole(db, ops::find(db, &ops::Filter { fleet: Some(&fleet.name), ..Default::default() }, ops::Order::Created, None)?))
    }

}
impl<E> Controller<E> {
    // Agents lost (incident.agent_lost, agent_stops), newest first: of one fleet
    // (``name``) or of every fleet, with the count by cause.
    pub fn cmd_losses(&self, request: FleetRequest) -> Result<crate::observe::Losses> {
        self.connect(|db| crate::observe::losses(db, request.name.as_deref(), LOSSES_MAX.into()))
    }
    pub fn cmd_incidents(&self) -> Result<Vec<crate::store::Event>> {
        self.connect(|db| Ok(::store::events::incidents(db, 1000)?))
    }
    /// The fleet's agents as observed: those of its observed revision, and clones done
    /// since (cloning works while stopped too, before a membership reconcile).
    fn observed_agent_ids(&self, fleet: &Fleet) -> Result<Vec<String>> {
        let (revision, clones) = self.connect(|db| {
            let revision: Option<String> = if fleet.observed_generation == 0 { None } else {
                Some(::store::revisions::document(db, &fleet.name, fleet.observed_generation)?
                    .ok_or_else(|| Error::index("observed revision document missing"))?)
            };
            let done_clones = ops::Filter { fleet: Some(&fleet.name), kinds: &["clone"], statuses: &["done"], ..Default::default() };
            let clones: Vec<String> = ops::find(db, &done_clones, ops::Order::Queued, None)?.into_iter().map(|op| op.payload).collect();
            Ok((revision, clones))
        })?;
        let mut known: Vec<String> = match revision {
            Some(text) => {
                let doc: serde_json::Value = decode_json(&text)?;
                <crate::fleet::Shape as serde::Deserialize>::deserialize(&doc["spec"]).map_err(kernel::Error::from)?
                    .agents.into_iter().map(|a| a.id).collect()
            }
            None => vec![],
        };
        for payload in clones {
            known.push(serde_json::from_str::<ClonedAgent>(&payload).map_err(kernel::Error::from)?.id);
        }
        known.sort_unstable();
        known.dedup();
        Ok(known)
    }
}

impl<E> Controller<E> {
    fn already_recorded(&self, id: &str) -> bool {
        let tid = std::thread::current().id();
        self.recorded_requests.lock().unwrap().get(&tid).is_some_and(|prior| prior == id)
    }
    fn remember_request(&self, id: String) {
        let tid = std::thread::current().id();
        self.recorded_requests.lock().unwrap().insert(tid, id);
    }
    fn set_lane(&self, active: bool) -> bool {
        let tid = std::thread::current().id();
        let mut set = self.lane_threads.lock().unwrap();
        let prior = set.contains(&tid);
        if active {
            set.insert(tid);
        } else {
            set.remove(&tid);
        }
        prior
    }
    fn in_lane(&self) -> bool {
        let tid = std::thread::current().id();
        self.lane_threads.lock().unwrap().contains(&tid)
    }
}
fn current_request<E>(c: &Controller<E>) -> Option<String> {
    let tid = std::thread::current().id();
    c.active_requests.lock().unwrap().get(&tid).cloned()
}
fn gate(key: &str, owner: &str, cause: &str, latched: bool) -> IntentConstraint {
    IntentConstraint {
        key: key.into(),
        owner: owner.into(),
        cause: cause.into(),
        scope: "fleet".into(),
        latched,
        reason: None,
        created_at: None,
        request_id: None,
    }
}
impl Constraint {
    fn intent(self) -> IntentConstraint {
        gate(self.key, self.owner, self.cause, self.latched)
    }
}
fn conflict(message: impl Into<String>) -> Error {
    Error::class("Conflict", ErrorKind::Control, message)
}
fn intent_name(name: &Value) -> Result<&str> {
    name.as_str().ok_or_else(|| Error::control("a fleet name is text"))
}
fn fleet_lifetime(spec: &Value) -> Result<Lifetime> {
    match get(spec, "lifetime")? {
        Value::Null => Ok(Lifetime::default()),
        lifetime => <Lifetime as serde::Deserialize>::deserialize(lifetime).map_err(|e| Error::value(e.to_string())),
    }
}
impl<E> Controller<E>
{
    /// Stage the fleet's authority snapshot for its host from its stored row, in the
    /// caller's transaction (`recovery_state`: the recovery state just saved, else read).
    pub fn stage_control(&self, db: &Database, name: &str, recovery_state: Option<&Recovery>) -> Result<()> {
        let Some(fleet) = ::store::fleets::accounted(db, name)? else { return Ok(()) };
        let stored;
        let state = match recovery_state {
            Some(state) => state,
            None => {
                stored = crate::node_state::recovery_in(db, &fleet.uid)?;
                &stored
            }
        };
        let doc = decode_json(&fleet.document)?;
        let spec = &doc["spec"];
        let recovery = host_gates(state, spec)?;
        nodecore::control::stage(db, &fleet, &self.workspace(&fleet.workspace), spec, recovery, self.now())?;
        self.mark_dirty(name);
        Ok(())
    }
    pub fn save_recovery(&self, db: &Database, fleet: &Fleet, state: &Recovery) -> Result<()> {
        ::store::kept::set(db, Kept::Recovery(&fleet.uid), state)?;
        self.stage_control(db, &fleet.name, Some(state))
    }
    /// Append intents for `name` to L1 (the only control state) and publish the authority
    /// snapshot of the new fold, in the caller's transaction. A request's first row
    /// carries its id; later rows of the same request follow it.
    fn record(&self, db: &Database, name: &str, intents: &[Intent]) -> Result<()> {
        let scoped_request = current_request(self);
        let request_id = scoped_request.as_deref();
        let (id, follows) = match request_id {
            Some(id) if self.already_recorded(id) => (None, Some(id)),
            _ => (request_id, None),
        };
        match nodecore::intents::record(db, name, intents, self.now(), id, follows) {
            Err(e) if e.cause.as_deref() == Some("duplicate_request") && id.is_some() => {
                nodecore::intents::record(db, name, intents, self.now(), None, id)?;
            }
            other => { other?; }
        }
        if let Some(id) = id.filter(|_| !intents.is_empty()) {
            self.remember_request(id.to_owned());
        }
        self.stage_control(db, name, None)
    }
    fn node_record(&self, intents: &[Intent]) -> Result<()> {
        self.write_lock(|| {
            self.connect(|db| {
                nodecore::intents::record_node(db, intents, self.now(), current_request(self).as_deref())?;
                Ok(())
            })
        })
    }
    /// A stopped fleet keeps its first reason. The stop and any gate are one intent row.
    pub fn record_stop(&self, db: &Database, name: &str, reason: &str, gate: Option<&IntentConstraint>) -> Result<()> {
        let head = nodecore::intents::head(db, name)?;
        let mut intents = match gate {
            Some(item) => constraint_change(&head, item, false, None)?,
            None => vec![],
        };
        if head.requested != Requested::Stopped {
            intents.push(Intent::Stopped { reason: reason.into() });
        }
        self.record(db, name, &intents)
    }
    /// Set or clear a constraint in the caller's transaction.
    fn constrain(&self, db: &Database, name: &str, item: &IntentConstraint, clear: bool) -> Result<()> {
        let head = nodecore::intents::head(db, name)?;
        self.record(db, name, &constraint_change(&head, item, clear, None)?)
    }
    fn publish_unlocked(&self, name: &str) -> Result<()> {
        if !self.store.holds_writer() {
            self.publish(&[name])?
        }
        Ok(())
    }
    fn constraint(&self, name: &str, item: &IntentConstraint, clear: bool) -> Result<()> {
        self.write_lock(|| self.connect(|db| self.constrain(db, name, item, clear)))?;
        self.publish_unlocked(name)
    }
    /// The node's own failure stop of `name` (its own transaction), published.
    fn stop_failed(&self, name: &str, reason: &str, gate: &IntentConstraint) -> Result<()> {
        self.write_lock(|| self.connect(|db| self.record_stop(db, name, reason, Some(gate))))?;
        self.publish_unlocked(name)
    }
    /// Repair a committed stop through the durable publication path.
    pub fn ensure_stop_intent(&self, name: &str) -> Result<()> {
        self.connect(|db| self.stage_control(db, name, None))?;
        self.publish_unlocked(name)
    }
    // ``{"epoch", "confirmed"}`` of the control plane's placement of ``name``, or
    // None for a fleet created without one.
    pub fn placement(&self, name: &str) -> Result<Option<HeldPlacement>> {
        self.connect(|db| {
            let Some(epoch) = ::store::kept::get::<serde_json::Number>(db, Kept::Placement(name))? else {
                return Ok(None);
            };
            let confirmed = !nodecore::intents::head(db, name)?.constraints.contains_key(PLACEMENT.key);
            Ok(Some(HeldPlacement { epoch, confirmed }))
        })
    }
    // The L1 row of a spec revision: its creation (requested state, lifetime,
    // and the node's maintenance), or a new generation and lifetime, and a changed
    // requested state only when `mode` is `ApplyRequested`.
    fn revision_intents(
        &self,
        db: &Database,
        name: &str,
        spec: &RevisionBody,
        generation: i64,
        created: bool,
        mode: RevisionIntentMode,
    ) -> Result<Vec<Intent>> {
        let lifetime_s = ceiling(&spec.lifetime.clone().unwrap_or_default(), None);
        let requested = spec.state;
        let mut intents = Vec::new();
        if created {
            intents.push(Intent::Created { name: name.into(), generation, requested, lifetime_s });
            if nodecore::intents::node_in(db)?.maintenance {
                intents.push(Intent::ConstraintSet(gate("maintenance", "operator", "maintenance", false)));
            }
        } else {
            let head = nodecore::intents::head(db, name)?;
            if generation != head.generation || lifetime_s != head.lifetime_s {
                intents.push(Intent::Updated { generation, lifetime_s });
            }
            if mode == RevisionIntentMode::ApplyRequested && requested != head.requested {
                intents.push(match requested {
                    Requested::Running => Intent::Resumed,
                    Requested::Stopped => Intent::Stopped { reason: "requested".into() },
                });
            }
        }
        Ok(intents)
    }
}
impl<E> Controller<E> {
    /// Write the host's recovery gates: no write on the healthy path, but a previous
    /// gate is cleared. `spec`: the document body to bind (else the fleet's own).
    pub fn sync_recovery(&self, fleet: &Fleet, spec: Option<&Value>) -> Result<()> {
        let state = self.recovery_state(&fleet.uid)?;
        if let Some(path) = nodecore::recovery::gates_path(&self.work(fleet)) {
            if !state.is_empty() || path.exists() {
                let spec = spec.filter(|s| s.as_object().is_some_and(|m| !m.is_empty())).unwrap_or(fleet.body());
                nodecore::storage::atomic_json(&path, &to_value(&host_gates(&state, spec)?)?)?;
            }
        }
        Ok(())
    }
}
impl<E: Backend> Controller<E> {
    /// Mirror the fleet's billable seconds into `fleets.active_seconds`, a cache written
    /// only here. The meter is the effects log's fold (execution_meter.view): time with an
    /// agent at work after its start completed is the client's; boot, restore, failed
    /// starts and stops are Multiplet's and are never counted. Reading root-owned driver
    /// diagnostics is allowed; this commit must not require writing them.
    pub fn account(&self, fleet: &Fleet, at: f64) -> Result<()> {
        self.account_at(&fleet.name, &fleet.uid, &self.work(fleet), at)
    }
    fn account_at(&self, name: &str, uid: &str, work: &std::path::Path, at: f64) -> Result<()> {
        let Some(measured) = self.measured(work, uid)? else { return Ok(()) };
        let active = measured.billable_seconds;
        self.write_lock(|| self.connect(|db| {
            let previous: Option<f64> = ::store::fleets::active_seconds(db, name)?;
            if !previous.is_some_and(|previous| (previous - active).abs() >= 1e-6) {
                return Ok(());
            }
            ::store::fleets::account(db, name, active, Some(at))?;
            Ok(())
        }))
    }
    /// Charge elapsed running time to each active fleet. A running fleet that should run
    /// has its agents' time billed again if a stop asked for was withdrawn before it
    /// reached it (`resume_billing`).
    pub fn step_accounting(&self, at: f64) -> Result<()> {
        // One narrow read of every unsettled fleet to avoid decoding every stored spec
        // on each tick. Settled fleets (stopped for a while,
        // nothing pending) are skipped: their seconds no longer change. The same read
        // counts the fleets by phase (metric multiplet_fleets).
        let unsettled = self.connect(|db| Ok(::store::fleets::list(db, ::store::fleets::Which::Unsettled { now: at })?))?;
        let mut phases = std::collections::HashMap::new();
        for fleet in unsettled {
            if let Some(phase) = fleet.phase.as_deref().and_then(Phase::parse) {
                *phases.entry(phase).or_insert(0usize) += 1;
            }
            let work = self.workspace(fleet.workspace.as_deref().unwrap_or_default());
            let accounted = (|| {
                if Phase::of(&fleet.name, fleet.phase.as_deref())? == Phase::Running {
                    self.resume_billing(&fleet.name, Some(&work))?
                }
                self.account_at(&fleet.name, &fleet.uid, &work, at)
            })();
            // A file this service may not use (a lock or record the root host made) fails
            // that fleet, shown on it and logged once, not the pass for every fleet.
            match accounted {
                Err(e) if matches!(e.errno, Some(libc::EACCES | libc::EPERM)) => {
                    if fleet.error.as_deref() != Some(e.text.as_str()) {
                        eprintln!("accounting {}: {}", fleet.name, e.text);
                        self.fault(&fleet.name, &e)?;
                    }
                }
                other => other?,
            }
        }
        // The stopped ones are the rest, counted when the metrics are read
        // (`healthz::scrape`): counting every fleet here read the whole table every pass.
        for phase in nodecore::phases::Phase::ALL.into_iter().filter(|p| *p != nodecore::phases::Phase::Stopped) {
            kernel::metrics::FLEETS.set(&[phase.as_str()], phases.get(&phase).copied().unwrap_or(0) as f64);
        }
        Ok(())
    }
}
impl<E> Controller<E> {
    // The control plane's word on its placement of a fleet here:
    //
    // * ``confirm`` the epoch it created: the hold is lifted and the fleet starts;
    // * ``adopt`` a newer epoch: the same fleet placed here again while this node
    //   held an unconfirmed copy of an epoch given up on;
    // * ``release`` a copy it gave up on: stopped here (placement_failed), never started.
    //
    // Any other epoch is stale (409): this node is not where the fleet runs.
    pub fn cmd_placement(&self, request: Placement) -> Result<Option<HeldPlacement>> {
        let fleet = self.fleet(request.name.as_deref().ok_or_else(|| Error::control("a fleet name is text"))?)?;
        let Placement { placement, action, .. } = request;
        let epoch = placement
            .filter(positive_integer_text)
            .ok_or_else(|| Error::control("placement must be a positive integer epoch"))?;
        let action = action.ok_or_else(|| Error::control("placement action must be confirm, adopt or release"))?;
        self.connect(|db| {
            let Some(held) = ::store::kept::get::<serde_json::Number>(db, Kept::Placement(&fleet.name))? else {
                return Err(conflict("this fleet was not placed by a control plane"));
            };
            let f = nodecore::intents::head(db, &fleet.name)?;
            let unconfirmed = f.constraints.contains_key(PLACEMENT.key);
            let released = unconfirmed
                && f.requested == Requested::Stopped
                && f.stop_reason.as_deref() == Some("placement_failed");
            let stale = || conflict(format!("stale placement: this node holds epoch {held}, not {epoch}"));
            match action {
                PlacementAction::Confirm => {
                    if epoch != held {
                        return Err(stale());
                    }
                    if released {
                        return Err(conflict("this placement was released"));
                    }
                    self.record(db, &fleet.name, &constraint_change(&f, &PLACEMENT.intent(), true, None)?)?;
                }
                PlacementAction::Adopt => {
                    // Positive integers as JSON writes them: a longer one is larger.
                    let order = |n: &serde_json::Number| (n.as_str().len(), n.as_str().to_owned());
                    if !unconfirmed || released || order(&epoch) < order(&held) {
                        return Err(stale());
                    }
                    ::store::kept::set(db, Kept::Placement(&fleet.name), &epoch)?;
                }
                PlacementAction::Release => {
                    if !unconfirmed {
                        return Err(conflict("a confirmed placement is not released; stop the fleet"));
                    }
                    self.record_stop(db, &fleet.name, "placement_failed", None)?;
                }
            }
            self.accept_request(db, &fleet.name, None)
        })?;
        self.placement(&fleet.name)
    }
}
/// A fleet placement held by this node.
#[derive(serde::Serialize)]
pub struct HeldPlacement {
    pub epoch: serde_json::Number,
    pub confirmed: bool,
}
/// What a control plane does with its placement of a fleet here.
#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum PlacementAction { Confirm, Adopt, Release }
/// The `placement` verb's epoch and action, refused only once the fleet is found.
#[derive(serde::Deserialize)]
pub struct Placement {
    #[serde(default, deserialize_with = "fleet_name")] name: Option<String>,
    #[serde(default, deserialize_with = "or_none")] placement: Option<serde_json::Number>,
    #[serde(default, deserialize_with = "or_none")] action: Option<PlacementAction>,
}
fn or_none<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> std::result::Result<Option<T>, D::Error> {
    Ok(T::deserialize(<Value as serde::Deserialize>::deserialize(d)?).ok())
}
/// The `stop` verb: a fleet and why (one of the spec's stop reasons; `requested` by default).
#[derive(serde::Deserialize)]
pub struct StopRequest {
    #[serde(default, deserialize_with = "fleet_name")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "stop_reason")]
    pub reason: Option<String>,
}
fn stop_reasons() -> String {
    let reasons: Vec<&str> = multiplet_spec::phases::STOP_REASONS.iter().map(|r| r.name).collect();
    format!("stop reason must be one of {}", reasons.join(", "))
}
fn stop_reason<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    <String as serde::Deserialize>::deserialize(d).map(Some).map_err(|_| serde::de::Error::custom(stop_reasons()))
}
/// The `fund` verb: a cloud-funded manual fleet's new ceiling, a positive integer of seconds.
#[derive(serde::Deserialize)]
pub struct FundRequest {
    #[serde(default, deserialize_with = "fleet_name")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "positive_integer")]
    pub ceiling_seconds: Option<serde_json::Number>,
}
const NOT_POSITIVE: &str = "ceiling_seconds must be a positive integer";
fn positive_integer<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<serde_json::Number>, D::Error> {
    <serde_json::Number as serde::Deserialize>::deserialize(d).ok()
        .filter(positive_integer_text)
        .map(Some).ok_or_else(|| serde::de::Error::custom(NOT_POSITIVE))
}
/// The `fund` verb's answer.
#[derive(serde::Serialize)] pub struct Funding { pub ceiling_seconds: serde_json::Number, pub remaining_seconds: serde_json::Number }
impl<E: Backend> Controller<E>
{
    /// A stopped fleet keeps the reason recorded by its first stop.
    pub fn stop(&self, name: &str, reason: &str) -> Result<()> {
        let fleet = self.fleet(name)?;
        self.account(&fleet, self.now())?;
        self.connect(|db| {
            self.record_stop(db, name, reason, None)?;
            self.accept_request(db, name, None)
        })?;
        self.stop_billing(&fleet)?;
        if self.run_next()?.as_deref() == Some(name) {
            self.set_run_next(None)?
        }
        Ok(())
    }
    pub fn cmd_stop(&self, request: StopRequest) -> Result<FleetView> {
        let name = request.name.ok_or_else(|| Error::control("a fleet name is text"))?;
        let reason = request.reason.unwrap_or_else(|| "requested".into());
        if !multiplet_spec::phases::STOP_REASONS.iter().any(|r| r.name == reason) {
            return Err(Error::control(stop_reasons()));
        }
        self.stop(&name, &reason)?;
        Ok(self.view(&name)?)
    }
    // A renewed lease lifts the funding stop it caused, and the
    // host's fence at the old ceiling with it: the fleet runs again.
    pub fn cmd_fund(&self, request: FundRequest) -> Result<Funding> {
        let fleet = self.fleet(&request.name.ok_or_else(|| Error::control("a fleet name is text"))?)?;
        let ceiling_seconds = request.ceiling_seconds.ok_or_else(|| Error::control(NOT_POSITIVE))?;
        let limit = ceiling_seconds.as_str().parse::<f64>().ok().filter(|l| l.is_finite())
            .ok_or_else(|| Error::other("Overflow", "int too large to convert to float"))?;
        let remaining = 0.0f64.max(limit - fleet.active_seconds);
        let remaining_seconds = if remaining == 0.0 { 0.into() } else {
            serde_json::Number::from_f64(remaining).ok_or_else(|| kernel::Error::invalid("remaining funding is out of range"))? };
        self.connect(|db| {
            let name = fleet.name.as_str();
            let head = nodecore::intents::head(db, name)?;
            let manual = fleet.lifetime_mode == LifetimeMode::Manual;
            let old = head.ceiling_s.filter(|_| manual)
                .ok_or_else(|| Error::control("funding renewal requires a cloud-funded manual fleet"))?;
            if limit < old && fleet.phase != Phase::Stopped {
                return Err(conflict("funding ceiling cannot decrease"));
            }
            let mut intents = vec![Intent::Funded { ceiling_s: Some(limit) }];
            if self.spent_seconds(&fleet, Some(limit))? < limit {
                for (key, owner) in [("funding-stop", "funding"), ("host-stop", "host")] {
                    if let Some(found) = head.constraints.get(key).filter(|c| c.cause == "authorization_exhausted") {
                        intents.extend(constraint_change(&head, found, true, Some(owner))?);
                    }
                }
            }
            self.record(db, name, &intents)?;
            self.accept_request(db, name, None)
        })?;
        Ok(Funding { ceiling_seconds, remaining_seconds })
    }
}



mod operations;
mod revisions;
mod upkeep;

#[allow(unused_imports)]
pub use operations::*;

#[allow(unused_imports)]
pub use revisions::*;

#[allow(unused_imports)]
pub use upkeep::*;
