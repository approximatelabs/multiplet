//! Capacity, admission and the queue: which waiting fleets start, in what order, and
//! the public words of a fleet's lifecycle.
//!
use nodecore::storage::Database;
use crate::effects::*;
use driver::doc::DocExt as _;
use crate::fleet::{Fleet, Note, Phase, RunState};
use crate::{Controller, Value};
use kernel::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value as Json};
use std::collections::{BTreeMap, BTreeSet};

pub use crate::orchestration::reservations::{Capacity, NumaNode, Resources};

/// `{capacity, committed, over_budget, over_by}` (`capacity`, `capacity-set`), with
/// `headroom` for the node API.
#[derive(Serialize)]
pub struct CapacityStatus {
    pub capacity: Capacity,
    pub committed: Resources,
    pub over_budget: bool,
    pub over_by: Resources,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headroom: Option<BTreeMap<String, Resources>>,
}

/// At most this many fleets, or this many VMs, start at once (one may always start
/// when none is); the `start_concurrency` setting overrides either.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct StartBound {
    pub fleets: u64,
    pub vms: u64,
}
pub const START_CONCURRENCY: StartBound = StartBound { fleets: 8, vms: 2048 };
impl Default for StartBound {
    fn default() -> Self {
        START_CONCURRENCY
    }
}

/// Setting `resource_queue_waits`: when each waiting fleet (by uid) began to wait for
/// room and how many younger fleets were admitted past it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Wait {
    pub since: f64,
    #[serde(default)]
    pub bypasses: u64,
}
type Waits = BTreeMap<String, Wait>;

/// How long a fleet waits, or how often it is bypassed, before it is protected (no
/// younger fleet starts before it): `controller.queue_max_bypass` and
/// `controller.queue_max_wait_s`.
struct QueuePolicy {
    max_bypass: u64,
    max_wait_s: f64,
}
impl QueuePolicy {
    fn configured() -> Self {
        let config = multiplet_config::get();
        QueuePolicy { max_bypass: config.controller.queue_max_bypass, max_wait_s: config.controller.queue_max_wait_s }
    }
}

/// The oldest waiting fleet (by uid) owed its turn, among those that can start now.
fn protected(startable: &[&Fleet], waits: &Waits, now: f64, policy: &QueuePolicy) -> Option<String> {
    let mut best: Option<(&str, f64)> = None;
    for f in startable {
        let Some(w) = waits.get(&f.uid) else { continue };
        let due = w.bypasses >= policy.max_bypass || now - w.since >= policy.max_wait_s;
        if due && best.is_none_or(|(_, since)| w.since < since) {
            best = Some((&f.uid, w.since));
        }
    }
    best.map(|(uid, _)| uid.to_owned())
}

/// Setting `start_cancels:<uid>`: the backoff of a start that was cancelled or refused.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct StartCancels {
    key: Option<String>,
    #[serde(deserialize_with = "kernel::lenient::int_or_zero")]
    attempts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<bool>,
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<Json>,
}

impl StartCancels {
    fn read(db: &nodecore::storage::Database, uid: &str, convergence: &str) -> Result<Option<Self>> {
        Ok(::store::kept::get(db, ::store::kept::Kept::StartCancels(uid))?.filter(|s: &Self| s.key.as_deref() == Some(convergence)))
    }

    fn advance(
        &mut self, convergence: String, operation: &str, reason: &str, cause: Option<&Json>, now: f64,
    ) -> Result<Option<i64>> {
        if self.operation.as_deref() == Some(operation) {
            return Ok(None);
        }
        let attempt = self.attempts.checked_add(1).ok_or_else(|| kernel::Error::invalid("start attempt count overflow"))?;
        self.operation = Some(operation.to_owned());
        self.reason = Some(reason.to_owned());
        if attempt >= i64::from(crate::operation_attempts()) {
            self.blocked = Some(true);
            return Ok(Some(attempt));
        }
        let delay = crate::retry_backoff(attempt);
        self.key = Some(convergence);
        self.attempts = attempt;
        self.retry_at = Some(now + delay);
        self.blocked = None;
        self.refused = cause.is_some().then_some(true);
        self.cause = cause.cloned();
        Ok(Some(attempt))
    }
}

#[derive(Serialize)]
struct StartRetry<'a> {
    operation: &'a str,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<&'a Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_in_s: Option<f64>,
}

const INFERENCE_ADMISSION: &str = "inference_admission";
fn inference_sample_key(profile: &str) -> String {
    format!("inference_sample:{profile}")
}

#[derive(Deserialize, Serialize)]
pub struct InferencePolicy {
    max_age_s: Number,
    max_queue_p95_s: Number,
    #[serde(flatten)]
    details: serde_json::Map<String, Json>,
}
#[derive(Deserialize, Serialize)]
pub struct InferenceSample {
    at: f64,
    queue_p95_s: Number,
}

#[derive(Serialize)]
struct InferenceEvent<'a, T> {
    profile: &'a str,
    #[serde(flatten)]
    conditions: &'a T,
}

fn inference_seconds(number: &Number) -> Result<f64> {
    number.as_f64().ok_or_else(|| kernel::Error::invalid("inference seconds are outside the supported range"))
}

/// What admission decided for a fleet.
#[derive(Debug, PartialEq)]
pub enum Admission {
    /// It does not fit now, or it changed since it was read.
    Refused,
    Fits,
    /// Its start or reconcile is queued: the operation's id.
    Reserved(String),
}

/// Why a queued fleet waits, as the public lifecycle says it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingFor {
    Room,
    Maintenance,
    Funding,
}

/// Who stopped a fleet, by its stop reason.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedBy {
    Customer,
    Operator,
    Edge,
    Control,
    Node,
}
impl StoppedBy {
    fn of(reason: &str) -> StoppedBy {
        match reason {
            "requested" => StoppedBy::Customer,
            "operator" => StoppedBy::Operator,
            "credits" => StoppedBy::Edge,
            "placement_failed" => StoppedBy::Control,
            _ => StoppedBy::Node,
        }
    }
}

#[derive(Serialize)]
pub struct Stop {
    pub at: Option<String>,
    pub by: StoppedBy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub reason: String,
}

#[derive(Serialize)]
pub struct NotResumable {
    pub message: String,
    pub reason: String,
}

/// A fleet's lifecycle as the API reports it: `{state, phase, resumable}`, with
/// `waiting_for` while queued and that is known, `stop` while stopping or stopped, and
/// `not_resumable` when a stopped fleet cannot be resumed.
#[derive(Serialize)]
pub struct Lifecycle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_resumable: Option<NotResumable>,
    pub phase: &'static str,
    pub resumable: bool,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<WaitingFor>,
}

/// Priority then submission sequence, as used for admission and the standing queue.
fn order(left: (&serde_json::Value, i64), right: (&serde_json::Value, i64)) -> std::cmp::Ordering {
    let priority = |body: &serde_json::Value| body["priority"].as_f64().unwrap_or(0.0);
    priority(right.0).total_cmp(&priority(left.0)).then(left.1.cmp(&right.1))
}

impl<E> Controller<E> {
    fn setting_of<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        Ok(self.connect(|db| Ok(::store::settings::get(db, key)?))?)
    }
    /// The fleets with a start job in flight: what holds a boot slot.
    pub fn live_starts(&self) -> Result<BTreeSet<String>> {
        let starting = ::store::operations::Filter { kinds: &["start"], statuses: &["pending", "running"], ..Default::default() };
        Ok(self.connect(|db| Ok(::store::operations::fleets_with(db, &starting)?.into_iter().collect()))?)
    }
    fn start_cancels(&self, fleet: &Fleet) -> Result<Option<StartCancels>> {
        Ok(self.connect(|db| Ok(StartCancels::read(db, &fleet.uid, &fleet.converge_key())?))?)
    }
    /// The start for the fleet's current revision; each fresh start after a cancelled
    /// one is a new operation.
    pub fn start_key_of(&self, fleet: &Fleet) -> Result<String> {
        let base = fleet.converge_key();
        Ok(match self.start_cancels(fleet)? {
            Some(s) if s.attempts > 0 => format!("{base}:r{}", s.attempts),
            _ => base,
        })
    }
    /// Why the fleet's next fresh start waits, while a cancelled one backs off.
    pub fn start_wait(&self, fleet: &Fleet, now: f64) -> Result<Option<String>> {
        let Some(s) = self.start_cancels(fleet)? else { return Ok(None) };
        let Some(retry_at) = s.retry_at.filter(|at| s.blocked != Some(true) && now < *at) else { return Ok(None) };
        let (reason, wait, attempts) = (s.reason.unwrap_or_default(), retry_at - now, s.attempts);
        Ok(Some(if s.refused == Some(true) {
            format!("start refused by the host: {reason}; trying again in {wait:.0} s (attempt {attempts})")
        } else {
            format!("start cancelled ({reason}); a fresh start in {wait:.0} s (retry {attempts}/{})", crate::operation_attempts() - 1)
        }))
    }
}

impl<E> Controller<E> {
    /// Queue a fresh start after a gate refusal or cancellation, by the one retry rule: it
    /// parks after `controller.operation_attempts` starts.
    fn start_interrupted(&self, name: &str, operation: &str, result: &Value, cause: Option<&Value>, now: f64) -> crate::Result<()> {
        let fleet = self.fleet(name)?;
        let refused = cause.is_some();
        if fleet.desired() != RunState::Running
            || !(fleet.phase == Phase::Starting || refused && fleet.phase == Phase::Queued)
        {
            return Ok(());
        }
        let error = crate::values::get(result, "error")?;
        let reason = (!error.is_null()).then(|| nodecore::failures::FAILURES.reason(&if error.truthy() { error.str() } else { String::new() }));
        let reason = reason.as_deref().filter(|s| !s.is_empty()).unwrap_or(if refused {
            "the host refused the start"
        } else {
            "the start was cancelled"
        });
        let convergence = fleet.converge_key();
        let outcome = self.write_lock(|| self.connect(|db| {
            let mut state = StartCancels::read(db, &fleet.uid, &convergence)?.unwrap_or_default();
            let Some(attempt) = state.advance(convergence, operation, reason, cause, now)? else {
                return Ok(None);
            };
            let message = if state.blocked == Some(true) {
                let message = format!("start failed: {reason} (cancelled {attempt} times; resume starts it again once the cause is fixed)");
                ::store::operations::fail_superseded(db, &operation, &message, now)?;
                self.record_stop(db, name, "start_failed", None)?;
                Some(message)
            } else {
                if refused {
                    ::store::fleets::stop_accounting(db, name)?;
                }
                None
            };
            ::store::kept::set(db, ::store::kept::Kept::StartCancels(&fleet.uid), &state)?;
            Ok(Some((attempt, state.retry_at, message)))
        }))?;
        let Some((attempt, retry_at, message)) = outcome else { return Ok(()) };
        let mut event = StartRetry { operation, reason, cause, attempt: None, retry_in_s: None };
        if let Some(message) = message {
            self.note_as(name, Note::Failure, Some(&message))?;
            self.emit(Some(name), "fleet.start_blocked", &event)?;
            self.log(&format!("{name} {message}"))?;
        } else {
            self.note_as(name, Note::Waiting, self.start_wait(&fleet, now)?.as_deref())?;
            event.attempt = Some(attempt);
            event.retry_in_s = retry_at.map(|at| kernel::json::round_decimals(at - now, 3));
            let kind = if refused { "fleet.start_refused" } else { "fleet.start_retry" };
            self.emit(Some(name), kind, &event)?;
        }
        Ok(())
    }
}

#[test]
fn start_backoff_replays_an_old_record_and_parks_after_its_attempts() {
    let mut state: StartCancels = serde_json::from_str(r#"{"key":"revision","attempts":4.0,"operation":"old","retry_at":40,"reason":"cancelled"}"#).unwrap();
    let cause = Json::from("control_policy");
    assert_eq!(state.advance("revision".into(), "old", "stopped", None, 50.0).unwrap(), None);
    assert_eq!(state.advance("revision".into(), "next", "stopped", Some(&cause), 50.0).unwrap(), Some(5));
    assert_eq!((state.retry_at, state.blocked), (Some(82.0), None));
    assert_eq!(state.advance("revision".into(), "last", "refused", Some(&cause), 82.0).unwrap(), Some(6));
    assert_eq!((state.blocked, state.attempts), (Some(true), 5));
}

impl<E> Controller<E> {
    pub fn capacity_status(&self, fleets: &[Fleet], headroom: bool) -> Result<CapacityStatus> {
        let capacity = self.capacity()?;
        let allocated: Vec<_> = fleets.iter().filter(|f| nodecore::phases::RESERVED.contains(&f.phase))
            .map(crate::node_state::reservation_for).collect();
        let reservations = crate::orchestration::reservations::Reservations { store: &self.store, config: self.platform()? };
        let committed = reservations.occupied(&allocated)?;
        let over_by = committed.over(capacity.totals());
        let nodes = if headroom { Some(reservations.headroom(&allocated, &capacity)?) } else { None };
        Ok(CapacityStatus {
            capacity,
            committed,
            over_budget: over_by != Resources::default(),
            over_by,
            headroom: nodes.map(|nodes| nodes.into_iter().map(|node| (node.id.to_string(), node.totals())).collect()),
        })
    }

}

impl<E> Controller<E> {
    /// Replace the admission budget (command() holds the writer lock admissions commit
    /// under). No backend call: a failed host must not prevent closing admission.
    pub(crate) fn cmd_capacity_set(&self, requested: &Value) -> crate::Result<CapacityStatus> {
        if self.platform()?.find("capacity")?.is_some() {
            return Err(kernel::Error::control("this node's capacity is platform.json capacity: edit it there and restart the node services (hold admission to stop new starts)").into());
        }
        let capacity = crate::orchestration::reservations::validate(requested)?;
        let previous = self.setting_of::<Capacity>("capacity")?.unwrap_or_default();
        if previous != capacity {
            let at = self.now();
            self.connect(|db| {
                ::store::settings::set(db, "capacity", &capacity)?;
                #[derive(Serialize)]
                struct Changed<'a> {
                    previous: &'a Capacity,
                    capacity: &'a Capacity,
                }
                Ok(::store::events::append(db, None, "capacity.changed", &Changed { previous: &previous, capacity: &capacity }, at)?)
            })?;
        }
        Ok(self.capacity_status(&self.reserved_fleets()?, false)?)
    }
}

#[derive(Serialize)]
pub(crate) struct Queue {
    held: bool,
    run_next: Option<String>,
    maintenance_fleet_names: Vec<String>,
    fleets: Vec<crate::effects::FleetView>,
    node_headroom: Vec<NumaNode>,
    queued: Vec<Queued>,
}

#[derive(Serialize)]
struct Queued {
    position: usize,
    name: String,
    priority: Value,
    phase: Phase,
    seq: i64,
    waiting_for: Option<String>,
}

impl<E> Controller<E> {
    /// The standing queue in admission order, with per-node NUMA headroom.
    pub(crate) fn cmd_queue(&self) -> crate::Result<Queue> {
        let mut fleets = self.views()?.list()?;
        fleets.sort_by(|a, b| order((&a.spec["spec"], a.seq), (&b.spec["spec"], b.seq)));
        let mut allocated = Vec::new();
        let mut maintenance_fleet_names = Vec::new();
        let mut queued = Vec::new();
        for fleet in &fleets {
            let (_, control) = Fleet::view_policy(fleet)?;
            let state = crate::fleet::document_state(&fleet.spec);
            let control = control.as_ref();
            if control.and_then(|c| c.requested).unwrap_or(state) == RunState::Running
                && control.and_then(|c| c.constraint("maintenance")).is_some() {
                maintenance_fleet_names.push(fleet.name.clone());
            }
            if control.and_then(|c| c.effective).unwrap_or(state) == RunState::Running && matches!(fleet.phase, Phase::Queued | Phase::Starting) {
                queued.push(Queued { position: queued.len() + 1, name: fleet.name.clone(), priority: fleet.spec["spec"]["priority"].clone(),
                    phase: fleet.phase, seq: fleet.seq, waiting_for: fleet.error.clone() });
            }
            if nodecore::phases::RESERVED.contains(&fleet.phase) {
                allocated.push(crate::orchestration::reservations::Fleet { name: &fleet.name, phase: fleet.phase, workspace: std::path::Path::new(&fleet.workspace),
                    observed_generation: fleet.stored.as_ref().map_or(0, |s| s.observed_generation), spec: &fleet.spec["spec"] });
            }
        }
        maintenance_fleet_names.sort();
        let capacity = self.capacity()?;
        let node_headroom = crate::orchestration::reservations::Reservations { store: &self.store, config: self.platform()? }.headroom(&allocated, &capacity)?;
        let run_next = self.run_next()?;
        Ok(Queue { held: self.queue_hold()?, run_next, maintenance_fleet_names, fleets, node_headroom, queued })
    }
}

impl<E> Controller<E> {
    /// Why the fleet waits for its models (every profile it uses), else None.
    pub fn start_dependency_reason(&self, fleet: &Fleet, now: f64) -> Result<Option<String>> {
        let policies = self.setting_of::<BTreeMap<String, Option<InferencePolicy>>>(INFERENCE_ADMISSION)?.unwrap_or_default();
        let routes = nodecore::failures::Routes::deserialize(fleet.body())?;
        for profile in routes.profiles() {
            let Some(Some(policy)) = policies.get(profile) else { continue };
            let fresh = match self.setting_of::<InferenceSample>(&inference_sample_key(profile))? {
                Some(sample) => now - sample.at <= inference_seconds(&policy.max_age_s)?
                    && inference_seconds(&sample.queue_p95_s)? <= inference_seconds(&policy.max_queue_p95_s)?,
                None => false,
            };
            if !fresh {
                return Ok(Some(format!("waiting for fresh inference headroom for model {profile}")));
            }
        }
        Ok(None)
    }
}

impl<E> Controller<E> {
    pub(crate) fn inference_sample(&self, profile: &str, queue_p95_s: Number) -> crate::Result<InferenceSample> {
        let sample = InferenceSample { at: self.now(), queue_p95_s };
        self.write_lock(|| self.connect(|db| {
            ::store::settings::set(db, &inference_sample_key(profile), &sample)?;
            ::store::events::append(db, None, "inference.sample", &InferenceEvent { profile, conditions: &sample }, self.now())?;
            Ok(())
        }))?;
        Ok(sample)
    }

    pub(crate) fn inference_policy(&self, profile: &str, max_queue_p95_s: Number, max_age_s: Number)
        -> crate::Result<BTreeMap<String, Option<InferencePolicy>>> {
        let policy = InferencePolicy { max_age_s, max_queue_p95_s, details: Default::default() };
        self.write_lock(|| self.connect(|db| {
            let mut policies: BTreeMap<String, Option<InferencePolicy>> =
                ::store::settings::get(db, INFERENCE_ADMISSION)?.unwrap_or_default();
            ::store::events::append(db, None, "inference.policy", &InferenceEvent { profile, conditions: &policy }, self.now())?;
            policies.insert(profile.to_owned(), Some(policy));
            ::store::settings::set(db, INFERENCE_ADMISSION, &policies)?;
            Ok(policies)
        }))
    }
}

impl<E: OperationEffects> Controller<E> {
    /// Check fresh capacity under the writer lock; `reserve` queues the start (or a
    /// running fleet's reconcile) in the same transaction, so a concurrent budget
    /// replacement observes it. False when the fleet changed since it was read.
    pub fn admission_fits(&self, fleet: &Fleet, reserve: bool) -> Result<Admission> {
        Ok(self.write_lock(|| {
            let current = self.fleet(&fleet.name)?;
            if current.generation != fleet.generation || current.phase != fleet.phase || current.desired() != RunState::Running {
                return Ok(Admission::Refused);
            }
            // The fleets holding reservations, unmetered: stopped fleets add no charge.
            let allocated = self.reserved_fleets()?;
            if let Err(reason) = self.fits_beside(fleet, &allocated)? {
                self.note_as(&fleet.name, Note::Waiting, Some(&reason))?;
                return Ok(Admission::Refused);
            }
            if !reserve {
                return Ok(Admission::Fits);
            }
            let start = fleet.phase != Phase::Running;
            let started: bool = self.connect(|db| {
                Ok(::store::operations::any(db, &::store::operations::Filter { fleet: Some(&fleet.name), kinds: &["start"], statuses: &["done"], ..Default::default() })?)
            })?;
            let (kind, payload, key) = if start {
                ("start", serde_json::json!({"resume": started}), self.start_key_of(fleet)?)
            } else {
                ("reconcile", serde_json::json!({}), fleet.converge_key())
            };
            let op = self.connect(|db| {
                let op = self.enqueue(&fleet.name, kind, &payload, Some(&key), Some(db), None)?;
                if start { // the fleet's start job: the host may hold what it provisions (phases)
                    ::store::fleets::start_held(db, &fleet.name)?;
                }
                Ok(op)
            })?;
            Ok(Admission::Reserved(op))
        })?)
    }
}

impl<
        E: BuildEffects + Exports + ColdStore,
    > Controller<E>
{
    /// Admit queued and resumed fleets within capacity, priority then FIFO. A stopped
    /// fleet starts again only once it is resumed. A request larger than the empty node
    /// says so, with the numbers. Only a fleet that can start now is protected
    /// (Admission.tla AdmittedOrRefused): one waiting out a backoff or its restore keeps
    /// its wait entry, not the protection. Starts run alongside the ones booting up to
    /// the boot bound; a boot slot is a start job in flight. A held queue says
    /// why instead of skipping silently.
    pub fn step_admission(&self, now: f64, blocked: &[String]) -> Result<()> {
        let blocked: BTreeSet<&str> = blocked.iter().map(String::as_str).collect();
        let held = self.queue_hold()?;
        let mut forced = self.run_next()?;
        let fleets = self.live_fleets()?;
        let mut candidates: Vec<_> = fleets.iter().collect();
        candidates.sort_by(|a, b| order((a.body(), a.seq), (b.body(), b.seq)));
        let mut waits: Waits = self.setting_of("resource_queue_waits")?.unwrap_or_default();
        let budget = self.capacity()?;
        let waiting: Vec<&Fleet> = candidates
            .iter().copied()
            .filter(|f| {
                !blocked.contains(f.name.as_str())
                    && f.desired() == RunState::Running
                    && !matches!(f.phase, Phase::Running | Phase::Starting | Phase::Stopping | Phase::Building)
            })
            .collect();
        let mut never = BTreeMap::new();
        for f in &waiting {
            if let Some(reason) = self.never_fits(f, &budget)? {
                never.insert(f.name.clone(), reason);
            }
        }
        let mut eligible = vec![];
        for f in waiting {
            if !never.contains_key(&f.name) && self.start_dependency_reason(f, now)?.is_none() {
                eligible.push(f);
            }
        }
        let policy = QueuePolicy::configured();
        let mut startable = vec![];
        for f in &eligible {
            if self.start_wait(f, now)?.is_none() && !nodecore::run_storage::read(&self.work(f))?.local.released() {
                startable.push(*f);
            }
        }
        let mut protected = protected(&startable, &waits, now, &policy);
        let bound: StartBound = self.setting_of("start_concurrency")?.unwrap_or_default();
        let live = self.live_starts()?;
        let vms_of = |f: &Fleet| f.shape().map(|s| s.vms.len() as u64);
        let (mut boot_fleets, mut boot_vms) = (0u64, 0u64);
        for f in fleets.iter().filter(|f| f.phase == Phase::Starting && live.contains(&f.name)) {
            boot_fleets += 1;
            boot_vms += vms_of(f)?;
        }
        let original = waits.clone();
        let add_wait = |waits: &mut Waits, f: &Fleet| {
            waits.entry(f.uid.clone()).or_insert(Wait { since: now, bypasses: 0 });
        };
        let wait = |name: &str, message: &str| self.note_as(name, Note::Waiting, Some(message));
        for fleet in candidates {
            let name = fleet.name.as_str();
            if blocked.contains(name) || fleet.desired() != RunState::Running {
                continue;
            }
            match fleet.phase {
                Phase::Stopping | Phase::Building => continue,
                Phase::Running if fleet.generation == fleet.observed_generation => continue,
                _ => {}
            }
            let starting = !matches!(fleet.phase, Phase::Running | Phase::Starting);
            if let Some(reason) = never.get(name) {
                wait(name, reason)?;
                continue;
            }
            if fleet.phase != Phase::Running {
                if let Some(retry) = self.start_wait(fleet, now)? {
                    wait(name, &retry)?;
                    continue;
                }
            }
            let vms = vms_of(fleet)?;
            if starting {
                if let Some(cold) = self.storage_wait_for(fleet)? {
                    wait(name, &cold)?;
                    continue;
                }
                if held {
                    wait(name, "admission held: queue hold is on (multiplet node hold off)")?;
                    continue;
                }
                if let Some(other) = forced.as_deref().filter(|f| *f != name) {
                    wait(name, &format!("admission held: run-next is reserved for {other}"))?;
                    continue;
                }
                if let Some(reason) = self.start_dependency_reason(fleet, now)? {
                    wait(name, &reason)?;
                    continue;
                }
                if protected.as_ref().is_some_and(|uid| *uid != fleet.uid) && forced.is_none() {
                    wait(name, "waiting for reserved queue turn")?;
                    continue;
                }
                if boot_fleets != 0 && (boot_fleets >= bound.fleets || boot_vms + vms > bound.vms) {
                    wait(name, &format!("waiting for a boot slot ({boot_fleets} fleets, {boot_vms} VMs starting)"))?;
                    continue;
                }
            }
            if self.admission_fits(fleet, false)? == Admission::Refused {
                if starting {
                    add_wait(&mut waits, fleet);
                }
                continue;
            }
            let cloning: bool = self.connect(|db| {
                Ok(::store::operations::any(db, &::store::operations::Filter { fleet: Some(name), kinds: &["clone"], not_statuses: &["done", "superseded"], ..Default::default() })?)
            })?;
            if cloning {
                continue;
            }
            let mut admitted = false;
            let attempt = (|| -> Result<()> {
                if !fleet.prepared {
                    self.build_images(fleet)?;
                }
                let Admission::Reserved(operation) = self.admission_fits(fleet, true)? else { return Ok(()) };
                if starting {
                    self.stage(fleet, "admitted", None, None)?;
                    admitted = true;
                    boot_fleets += 1;
                    boot_vms += vms;
                }
                let result = self.perform(&operation)?;
                let flag = |key: &str| result.find(key).ok().flatten().is_some_and(Value::truthy);
                let cause = result.find("gate_refused").ok().flatten().filter(|v| v.truthy());
                if (cause.is_some() && fleet.phase != Phase::Running) || flag("cancelled_by_stop") {
                    if fleet.phase != Phase::Running {
                        self.start_interrupted(name, &operation, &result, cause, now)?;
                    }
                    return Ok(());
                }
                let done: bool = self.connect(|db| {
                    let operation = ::store::operations::get(db, &operation)?.ok_or_else(|| kernel::Error::new(kernel::Kind::Io, "control database: the operation is gone"))?;
                    Ok(operation.status == ::store::operations::OperationStatus::Done)
                })?;
                if !done {
                    return Ok(());
                }
                self.emit(Some(name), "fleet.converged", &serde_json::json!({"generation": fleet.generation}))?;
                if starting {
                    waits.remove(&fleet.uid);
                    for older in &eligible {
                        if older.uid == fleet.uid {
                            break;
                        }
                        if let Some(w) = waits.get_mut(&older.uid) {
                            w.bypasses += 1;
                        }
                    }
                    if protected.as_ref() == Some(&fleet.uid) {
                        protected = None;
                    }
                }
                if forced.as_deref() == Some(name) {
                    self.set_run_next(None)?;
                    forced = None;
                }
                Ok(())
            })();
            let handled = match attempt {
                Err(e) if e.kind == kernel::Kind::Capacity => {
                    if starting {
                        add_wait(&mut waits, fleet);
                    }
                    wait(name, &format!("waiting for host capacity: {}", e.message))
                }
                Err(e) if e.is_control() => self.fault_on(name, &e),
                r => r,
            };
            if admitted && !self.live_starts()?.contains(name) {
                boot_fleets -= 1;
                boot_vms -= vms;
            }
            handled?;
        }
        let active: BTreeSet<&str> = eligible.iter().map(|f| f.uid.as_str()).collect();
        waits.retain(|uid, _| active.contains(uid.as_str()));
        if waits != original {
            self.connect(|db| Ok(::store::settings::set_fleet_uid_map(db, "resource_queue_waits", &waits)?))?;
        }
        Ok(())
    }
}

impl<
        E: OperationEffects
            + FleetBuilds<Database>
            + ColdStore,
    > Controller<E>
{
    /// The public lifecycle, using the maintenance state already read for a page.
    pub fn lifecycle(&self, fleet: &nodecore::fleet_view::FleetView, maintenance: Option<bool>) -> Result<Lifecycle> {
        let (mode, control) = Fleet::view_policy(fleet)?;
        let requested = control.as_ref().and_then(|c| c.requested).unwrap_or_else(|| crate::fleet::document_state(&fleet.spec));
        let constraint = |key: &str| control.as_ref().and_then(|c| c.constraint(key));
        let waiting = if constraint("maintenance").is_some() || maintenance.map_or_else(|| self.in_maintenance(), Ok)? {
            Some(WaitingFor::Maintenance)
        } else if constraint("funding-stop").is_some()
            || constraint("host-stop").is_some_and(|c| c.cause.as_deref() == Some("authorization_exhausted"))
        {
            Some(WaitingFor::Funding)
        } else if fleet.phase == Phase::Queued {
            Some(WaitingFor::Room)
        } else {
            None
        };
        let degraded = fleet.recovery.is_some();
        let (state, phase, shows_waiting_for) = nodecore::phases::reported(
            fleet.phase, requested == RunState::Stopped, degraded,
        );
        let mut view_out = Lifecycle {
            state,
            phase,
            resumable: false,
            waiting_for: if shows_waiting_for { waiting } else { None },
            stop: None,
            not_resumable: None,
        };
        if requested == RunState::Running {
            return Ok(view_out);
        }
        let reason = control.as_ref().and_then(|c| c.stop_reason.clone()).filter(|r| !r.is_empty()).unwrap_or_else(|| "requested".into());
        let at = match control.as_ref().and_then(|c| c.stopped_at) {
            Some(at) => Some(kernel::clock::utc_iso(at).map_err(|e| kernel::Error::invalid(e.to_string()))?),
            None => None,
        };
        let gate = match reason.as_str() {
            "build_failed" => Some(crate::BUILD_FAILED.key),
            "recovery_failed" => Some(crate::RECOVERY_FAILED.key),
            _ => None,
        };
        let mut error = gate.and_then(|k| constraint(k)).and_then(|c| c.reason.clone());
        let reason_for = |error: &str| Some(nodecore::failures::FAILURES.reason_for(error, Some(&fleet.spec["spec"]), None));
        if error.is_none() && matches!(reason.as_str(), "start_failed" | "runtime_incompatible") {
            if let Some(index) = &fleet.index {
                error = index.start_error.as_deref().and_then(reason_for);
            } else {
                let stored: Option<String> = self.connect(|db| Ok(::store::operations::latest_start_error(db, &fleet.name)?))?;
                if let Some(stored) = stored {
                    error = reason_for(&stored);
                }
            }
        }
        view_out.stop = Some(Stop { by: StoppedBy::of(&reason), reason, at, error: error.filter(|e| !e.is_empty()) });
        let refusal = self.resume_refusal(&fleet.workspace, control.as_ref(), mode, fleet.remaining_seconds)?;
        view_out.resumable = refusal.is_none();
        view_out.not_resumable = refusal.map(|(reason, message)| NotResumable {
            reason,
            message,
        });
        Ok(view_out)
    }
}

#[cfg(test)]
mod queue_policy_tests {
    use super::*;

    fn fleet(uid: &str) -> Fleet {
        serde_json::from_value(serde_json::json!({
            "name": uid, "uid": uid, "generation": 1, "phase": "stopped", "workspace": format!("projects/{uid}"),
            "spec": {"spec": {"state": "running", "vms": [], "agents": []}},
        }))
        .unwrap()
    }

    /// The protection of a waiting fleet follows `controller.queue_max_bypass` and
    /// `controller.queue_max_wait_s` (there is no other source).
    #[test]
    fn the_configured_keys_decide_when_a_waiting_fleet_is_protected() {
        let config = multiplet_config::config_with(serde_json::json!({"controller.queue_max_bypass": 3, "controller.queue_max_wait_s": 100.0}));
        multiplet_config::with(config, || {
            let policy = QueuePolicy::configured();
            let (old, young) = (fleet("old"), fleet("young"));
            let startable = [&old, &young];
            let waits = |bypasses: u64| -> Waits {
                [("old".to_string(), Wait { since: 10.0, bypasses }), ("young".to_string(), Wait { since: 50.0, bypasses: 0 })].into()
            };
            assert_eq!(protected(&startable, &waits(2), 109.0, &policy), None, "bypassed twice, waited 99 s");
            assert_eq!(protected(&startable, &waits(3), 109.0, &policy).as_deref(), Some("old"), "bypassed three times");
            assert_eq!(protected(&startable, &waits(0), 110.0, &policy).as_deref(), Some("old"), "waited 100 s");
        });
    }
}
