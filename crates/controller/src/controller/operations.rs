use super::*;

pub(super) const RUN_OPERATIONS: [&str; 3] = ["start", "reconcile", "recover"];
impl<E: OperationEffects> Controller<E>
{
    // A provider timeout is ambiguous; reuse the same operation id on every retry.
    //
    // Take the writer lock ONLY to freeze the operation row as running,
    // then release it. ``backend.call`` below runs against this frozen row with
    // the lock NOT held, so a slow driver call on one fleet cannot block another
    // fleet's mutation or the queue.
    // Claimed by compare-and-set on the row as read: a concurrent
    // _perform of the same operation finds it changed and polls instead.
    //
    // OFF the writer lock: this is the driver subprocess call.
    //
    // A node dependency outage is not a failed fleet attempt. Keep the
    // same durable operation id for recovery, without consuming retries.
    //
    // The host refused a permission that is still current: not a
    // stop. The caller returns a start's fleet to the queue with the cause.
    //
    // The driver stopped before the boot finished. Do not force RUNNING,
    // do not clear the requested stop, and do not clear recovery gates.
    //
    // "Doesn't fit yet": the provider placed nothing (it raises before writing
    // any receipt). This is NOT a failure to be parked for explicit retry.
    // Drop the no-op operation and return a starting fleet to the queue so the
    // capacity-gated admission loop re-admits it (priority, then FIFO) when
    // capacity frees. A reconcile (live resize) stays running; only its op is
    // dropped and re-created next tick once the delta fits.
    //
    // An unexpected exception is the node's fault, never the caller's.
    pub fn perform(&self, id: &str) -> Result<Value> {
        let op = self.connect(|db| whole(db, ops::get(db, id)?.into_iter().collect()))?
            .into_iter()
            .next()
            .ok_or_else(|| Error::index("operation not found"))?;
        let op = &op;
        let status = &op.status;
        if matches!(status, OperationStatus::Done | OperationStatus::Superseded) {
            return decode_json(op.result.as_deref().unwrap_or("null"));
        }
        if status == &OperationStatus::Failed {
            return Err(Error::control(format!(
                "operation {id} needs explicit retry: {}",
                op.error.as_deref().unwrap_or("None")
            )));
        }
        let at = self.now();
        if status == &OperationStatus::Retry {
            if let Some(message) = retry_message(&op.kind, op.attempts, op.error.as_deref(), op.updated, at) {
                return Err(Error::control(message));
            }
        }
        // One caller of this process at a time drives an operation: a second one (the
        // lane beside a tick) would dispatch it again while the first still waits on it.
        static PERFORMING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);
        let key = format!("{}\n{id}", self.root().display());
        let performing = || PERFORMING.lock().unwrap_or_else(|p| p.into_inner());
        let first = performing().insert(key.clone());
        let _performing = Restore(first.then_some(|| { let _ = performing().remove(&key); }));
        // Claim against the frozen status AND update time. Only
        // the SQLite transition holds the writer lock, never provider I/O.
        let claimed = if !first { 0 } else { self.write_lock(||self.connect(|db| {
            let claimed = usize::from(ops::claim(db, op, at)?);
            if claimed > 0 && op.kind == "stop" { // the fleet's stop job (phases)
                if let Some(fleet) = &op.fleet { ::store::fleets::stop_claimed(db, fleet)?; }
            }
            Ok(claimed)
        }))? };
        if claimed == 0 {
            return Err(Error::class(
                "Pending",
                ErrorKind::Control,
                format!("operation {id} is being performed by another worker"),
            ));
        }
        let fleet = self.fleet(op.fleet.as_deref().ok_or_else(|| Error::control("a fleet name is text"))?)?;
        let request = operation_request(op)?;
        let spec = Value::Object(request.spec.spec.clone());
        let start = op.kind == "start";
        // A start's authority is checked by the host, which releases what the start holds before
        // it answers a refusal (`observed` below).
        let host_checks = start;
        let drive = || -> std::result::Result<OperationResult, DriverError> {
            self.publish(&[&fleet.name])?;
            if !host_checks {
                self.authorize(&request, request.operation.kind())?;
            }
            if RUN_OPERATIONS.contains(&op.kind.as_str()) {
                self.sync_recovery(&fleet, Some(&spec))?
            }
            let result = self.effects.call(&request)?;
            self.validate_result(&request, &result)?;
            Ok(result)
        };
        let DriverError { error, cause } = match drive() {
            Ok(result) => return self.apply_operation_result(op, &request, &fleet, &result, at),
            Err(e) => e,
        };
        if error.is_pending() {
            self.effects.watch(&request, &fleet.name);
            return Err(error);
        }
        if error.is_unavailable() {
            self.write_lock(|| self.connect(|db| {
                Ok(ops::restore(db, op, at)?)
            }))?;
            return Err(error);
        }
        match error.class.as_str() {
            "GateRefused" | "StopPreempted" | "PermissionStale" => {
                let refused = error.class == "GateRefused";
                let result = to_value(&Cancelled { cancelled_by_stop: true, gate_refused: Some(&cause).filter(|_| refused), error: Some(&error.text), ..Default::default() })?;
                self.write_lock(||self.connect(|db|{
                    ops::supersede(db, id, &kernel::json::canonical_text(&result)?, ops::Superseding { clear_error: true, at: Some(at), ..Default::default() })?;
                    if refused && start { // the host released what the start held before it answered
                        ::store::fleets::start_ended(db, &fleet.name, ::store::fleets::StartEnded { released: true, requeued: false })?;
                    }
                    Ok(())
                }))?;
                let name = &fleet.name;
                if refused {
                    self.operation_event(name, &OperationEvent::GateRefused { operation: id, cause: &cause, error: &error.text })?;
                    if !start {
                        self.waiting(name, &format!("{} refused by the host: {}", op.kind, error.text))?
                    }
                } else {
                    self.operation_event(name, &OperationEvent::CancelledByStop { operation: id, error: &error.text })?;
                }
                Ok(result)
            }
            "Capacity" | "Deferred" | "BurstHeld" => {
                // The operation stays as the record that returned the fleet to the queue; its key
                // is freed for the next attempt.
                self.write_lock(||self.connect(|db|{
                    ops::supersede(db, id, &kernel::json::canonical_text(&serde_json::json!({"capacity": error.text}))?, ops::Superseding { free_key: true, at: Some(at), ..Default::default() })?;
                    if start { // back to the queue; no room: the host released what it held
                        ::store::fleets::start_ended(db, &fleet.name, ::store::fleets::StartEnded { released: error.class == "Capacity", requeued: true })?;
                    }
                    Ok(())
                }))?;
                self.operation_event(&fleet.name, &OperationEvent::CapacityWait { operation: id, kind: &op.kind, detail: &error.text })?;
                Err(error)
            }
            _ => {
                // A run operation's failure is read for provider refusals.
                let (error, platform) = if matches!(op.kind.as_str(), "start" | "recover" | "reconcile") {
                    crate::refusals::from_driver(error, &spec)?
                } else {
                    (error, Vec::new())
                };
                let message = self.record_operation_failure(op, &request, &fleet, &error, &platform, at)?;
                if error.is_control() {
                    Err(Error::control(message).from_cause(error))
                } else {
                    Err(
                        Error::class("ProviderFailure", ErrorKind::Control, message)
                            .from_cause(error),
                    )
                }
            }
        }
    }
    /// The fleet's published authority lets `action` run under the request's permission now
    /// (nodecore::authority over the workspace's authority files).
    pub(super) fn authorize(&self, request: &Operation, action: &str) -> std::result::Result<(), DriverError> {
        let scope = nodecore::authority::Scope { now: Some(self.now()), ..Default::default() };
        nodecore::authority::check(&nodecore::authority::NodeHost, &request.workspace, action, request.permission.as_ref(), &scope)
            .map_err(Error::from)?;
        Ok(())
    }
    /// A managed operation's result carries the host's receipt for it.
    pub(super) fn validate_result(&self, request: &Operation, result: &OperationResult) -> std::result::Result<(), DriverError> {
        if request.permission.is_some() {
            if let Some(receipt) = &result.execution_receipt {
                nodecore::authority::validate_receipt(&to_value(request)?, &to_value(receipt)?).map_err(Error::from)?
            } else {
                return Err(
                    Error::control("managed driver returned no causal effect receipt").into(),
                );
            }
        }
        Ok(())
    }
    // Commit the failed attempt and any recovery/runtime restriction together: a crash
    // between them must not create a new automatic retry cycle.
    //
    // One retry rule for every kind: an error that needs the customer, a VM that cannot
    // boot in its memory and a start this node's runtime cannot run fail at once, with
    // their message; any other error is retried with bounded backoff (`retry_backoff`),
    // `controller.operation_attempts` attempts in all (about a minute, past an infrastructure blip),
    // then fails. Nothing retries forever. A VM that cannot boot in its memory is held out
    // by its recovery gate while its peers run, and the start retried without it.
    //
    // A start that failed for good: the fleet stops, start_failed (runtime_incompatible
    // when the host stopped what it launched), and its stop releases what the start
    // provisioned; resume starts it again. A failed build stops it, build_failed. A
    // failed stop stays stopping with its error until `retry` runs its attempts again.
    //
    // Tenant-visible: the readable reason, never internal paths or argv.
    pub(super) fn record_operation_failure(
        &self,
        op: &crate::store::OperationRow,
        request: &Operation,
        fleet: &Fleet,
        exc: &Error,
        platform: &[crate::refusals::PlatformRefusal],
        now: f64,
    ) -> Result<String> {
        let id = op.id.as_str();
        let kind = op.kind.as_str();
        let attempts = op.attempts + i64::from(op.status != OperationStatus::Running);
        let incompatible = exc.class == "NotResumable"
            && kind == "start"
            && matches!(&request.operation, hostbase::hostops::Lifecycle::Start(p) if p.resume == Some(true));
        let mut described = nodecore::failures::FAILURES.describe(&exc.text);
        let class = described.class.name();
        // A refusal or a start's storage or setup failure needs the customer: one attempt.
        // So does a start whose model server did not answer: a retry waits on it again.
        let needs_customer = class == "model_provider"
            || (kind == "start"
                && (matches!(class, "storage" | "setup") || nodecore::failures::is_model_server_silent(&exc.text)
                    || nodecore::failures::is_fleet_over_model_budget(&exc.text)));
        let memory = class == "memory";
        let spent = attempts >= i64::from(operation_attempts());
        let mut failed = incompatible || needs_customer || memory || spent;
        let mut held = None;
        if memory && !spent && kind == "start" {
            if let Some(vm) = nodecore::failures::boot_memory_vm(&exc.text) {
                if fleet.shape()?.vms.iter().any(|m| m.id == vm) && self.vms_running(fleet, Some(&vm))? {
                    failed = false;
                    held = Some(vm);
                }
            }
        }
        let status = if failed { "failed" } else { "retry" };
        kernel::metrics::OPERATIONS.inc(&[kind, status]);
        let exhausted = failed && kind == "recover";
        let failure = |kind: RecoveryKind, vm: Option<String>| Component {
            kind, vm, status: Some(RecoveryStatus::Failed), operation_id: Some(id.into()), attempts: Some(attempts),
            error: Some(exc.text.clone()), failed_at: Some(now), retry_at: None,
        };
        // The components this failure adds to the fleet's recovery state. They are merged
        // with the state as it stands inside the write below, not as it stood before the
        // lock was taken (another pass may have changed it in between).
        let mut failures: Vec<(String, Component)> = vec![];
        if exhausted {
            let payload = decode_json(&op.payload)?;
            for (scope, component) in nodecore::recovery::scopes(&observed_issues(payload.find("observation")?)?) {
                failures.push((scope, failure(component.kind, component.vm)));
            }
        }
        if let Some(vm) = &held {
            failures.push((format!("vm:{vm}"), failure(RecoveryKind::Vm, Some(vm.clone()))));
        }
        // A refusal on a platform profile opens that profile's incident (at most once per
        // REOPEN_S), which covers this failure.
        let mut message = exc.text.clone();
        let recovery = self.write_lock(|| {
            self.connect(|db| {
                let mut recovery = Recovery::new();
                if !platform.is_empty() {
                    db.begin_immediate().map_err(kernel::Error::from)?;
                    let answered_at = self.now();
                    let uid = &fleet.uid;
                    for (index, group) in platform.iter().enumerate() {
                        let names = group.agents.iter().map(String::as_str);
                        let opened = crate::refusals::refused(
                            db, &group.profile, group.refusal.status, uid, names, answered_at, answered_at,
                        )?;
                        if opened && index == 0 {
                            message.push_str(crate::refusals::ALERTED);
                            described.reason = kernel::PublicText::from_scrubbed(message.clone(), kernel::ScrubWitness::audited());
                        }
                    }
                }
                ops::fail(db, id, status, &message, now)?;
                // The start job ends; what it provisioned is held until a stop, unless the host
                // stopped what the incompatible start launched.
                if failed && kind == "start" {
                    ::store::fleets::start_ended(db, &fleet.name, ::store::fleets::StartEnded { released: incompatible, requeued: false })?;
                }
                if exhausted || held.is_some() {
                    recovery = crate::node_state::recovery_in(db, &fleet.uid)?;
                    recovery.extend(failures.iter().cloned());
                    self.save_recovery(db, fleet, &recovery)?
                }
                if incompatible {
                    self.record_stop(
                        db,
                        &fleet.name,
                        "runtime_incompatible",
                        Some(&RUNTIME_INCOMPATIBLE.intent()),
                    )?;
                    ::store::fleets::stop_accounting(db, &fleet.name)?;
                } else if failed && kind == "start" {
                    self.record_stop(
                        db,
                        &fleet.name,
                        "start_failed",
                        None,
                    )?;
                } else if kind == "reconcile" && class == "model_provider" {
                    // A membership change or restart-harness can also launch the runtime.
                    let mut gate = RECOVERY_FAILED.intent();
                    gate.reason = Some(described.reason.as_str().to_owned());
                    self.record_stop(db, &fleet.name, "recovery_failed", Some(&gate))?;
                } else if failed && kind == "build" {
                    let mut gate = BUILD_FAILED.intent();
                    gate.reason = Some(described.reason.as_str().to_owned());
                    self.record_stop(
                        db,
                        &fleet.name,
                        "build_failed",
                        Some(&gate),
                    )?;
                }
                Ok(recovery)
            })
        })?;
        if !platform.is_empty() {
            if exhausted {
                self.sync_recovery(fleet, None)?;
            }
            return Ok(message); // the profile incident covers this failure
        }
        self.operation_event(&fleet.name, &OperationEvent::Failed { operation: id, kind, attempts, error: &described.reason, class, severity: if failed { "critical" } else { "error" } })?;
        if exhausted {
            self.exhausted_recovery(fleet, id, exc, &recovery)?
        }
        Ok(message)
    }
    // Its runtime or egress proxy: parked (_park_failed_recovery); a VM: degraded.
    pub fn exhausted_recovery(
        &self,
        fleet: &Fleet,
        operation: &str,
        error: &Error,
        state: &Recovery,
    ) -> Result<()> {
        self.sync_recovery(fleet, None)?;
        let name = &fleet.name;
        let stopped = state.values().any(fleet_wide_failure);
        let view = nodecore::recovery::view(state);
        let body = RecoveryExhausted { severity: "critical", error: &error.text, operation, recovery: view, stopped };
        self.event(name, "incident.recovery_exhausted", &body)
    }
    // Commit a causal receipt with exactly the lifecycle/usage it proves.
    //
    // The result/transition commit is a short locked SQLite write.
    // A stop that committed while the driver was in flight wins.
    // The receipt must not force RUNNING or clear recovery gates.
    //
    // Commit the provider acknowledgement and its observed state together.
    // A later desired revision must never be mistaken for this operation's revision.
    //
    // A start/reconcile/recover acknowledgement is definitional
    // -- the fleet is now RUNNING, unless a stop already won.
    //
    // In-transaction settings writes (atomic with the receipt); key
    // names come from the Gates facade.
    //
    // An intervention (message, clone) that was pending on an earlier tick
    // left a PROGRESS status_note; completion retires exactly that note.
    // This replaces clearing by ``error LIKE '% in progress'``.
    pub(super) fn apply_operation_result(
        &self,
        op: &crate::store::OperationRow,
        request: &Operation,
        fleet: &Fleet,
        result: &OperationResult,
        at: f64,
    ) -> Result<Value> {
        let id = op.id.as_str();
        let kind = op.kind.as_str();
        let run = RUN_OPERATIONS.contains(&kind);
        let encoded = kernel::json::canonical_text(result)?;
        let mut effect_at = self.now();
        if let Some(receipt) = &result.execution_receipt {
            let at = receipt.at;
            let floor = fleet.accounted_at.filter(|a| *a != 0.0).unwrap_or(at);
            let receipt_at = if at > floor { at } else { floor };
            if receipt_at < effect_at {
                effect_at = receipt_at;
            }
        }
        self.account(&self.fleet(&fleet.name)?, effect_at)?;
        let name = &fleet.name;
        let superseded=self.write_lock(||self.connect(|db|{
            let current = self.fleet(name)?;
            let superseded = crate::effects::receipt_superseded(request, result, current.desired(), current.epoch());
            if superseded {
                let receipt = Cancelled { cancelled_by_stop: true, disposition: Some("superseded"), receipt: Some(result), ..Default::default() };
                ops::supersede(db, id, &kernel::json::canonical_text(&receipt)?, ops::Superseding { free_key: true, clear_error: true, at: Some(at), ..Default::default() })?;
                // Nothing was done: the fleet's job ends as every completion ends it, so the
                // ordinary pass acts on the current intent.
                ::store::fleets::job_dropped(db, name, kind)?;
            } else {
                if run {
                    let state = self.recovery_state(&fleet.uid)?;
                    let present: Vec<&str> = request.spec.spec.get("vms").and_then(Value::as_array).into_iter().flatten()
                        .filter_map(|vm| vm.get("id").and_then(Value::as_str)).collect();
                    let (kept, gone): (Recovery, Recovery) = state.into_iter().partition(|(_, c)| {
                        let retried = c.operation_id.as_deref() == Some(id) && c.status == Some(RecoveryStatus::Retrying);
                        let removed = c.kind == RecoveryKind::Vm && !c.vm.as_deref().is_some_and(|vm| present.contains(&vm));
                        !retried && !removed
                    });
                    self.save_recovery(db, fleet, &kept)?;
                    for old in operation_ids(gone.values()).difference(&operation_ids(kept.values())) {
                        ops::supersede(db, old.as_str(), &kernel::json::canonical_text(&serde_json::json!({"resolved_by_revision": request.generation}))?, ops::Superseding { failed_only: true, ..Default::default() })?;
                    }
                }
                ops::finish(db, id, &encoded, at, false)?;
                kernel::metrics::OPERATIONS.inc(&[kind, "done"]);
                kernel::metrics::OPERATION_SECONDS.observe(&[kind], at - op.created);
                if run { // the runtime is up: the start job is done
                    let generation = request.generation.ok_or_else(|| conflict("a start that names no generation cannot be recorded as running"))?;
                    ::store::fleets::started(db, name, generation, self.now())?;
                    ::store::kept::clear(db, Kept::StartCancels(&fleet.uid))?;
                    if ::store::settings::get::<String>(db, "run_next")?.as_deref() == Some(name) {
                        ::store::settings::clear(db, "run_next")?;
                    }
                } else if kind == "stop" {
                    // The row first: the snapshot the cleared gate stages is the final one (no
                    // budget deadline once accounting stops), staged and published once.
                    ::store::fleets::stopped(db, name)?;
                    self.constrain(
                        db,
                        name,
                        &gate("cleanup-pending", "host", "cleanup_pending", false),
                        true,
                    )?;
                } else {
                    ::store::fleets::clear_note(db, name, ::store::fleets::Note::Kind("progress"))?;
                }
                // The result, the control snapshot it leaves and its events are one commit.
                self.stage_control(db, name, None)?;
                let at = self.now();
                let completed = OperationEvent::Completed { operation: id, kind };
                ::store::events::append(db, Some(name), completed.kind(), &completed, at)?;
                if kind == "stop" {
                    // The reason on the stop's own row; a stop the previous release queued has
                    // none: the control head's, as that release recorded it.
                    let asked = match &request.operation { hostbase::hostops::Lifecycle::Stop(p) => p.reason.clone(), _ => None };
                    let reason = asked.or_else(|| current.control.as_ref().and_then(|c| c.stop_reason.clone()));
                    ::store::events::append(db, Some(name), "fleet.stopped", &serde_json::json!({"reason": reason}), at)?;
                }
            }
            Ok(superseded)
        }))?;
        if superseded {
            self.operation_event(name, &OperationEvent::CancelledByStop { operation: id, error: "stop intent won before the receipt" })?;
            return to_value(&Cancelled { cancelled_by_stop: true, ..Default::default() });
        }
        if run {
            self.sync_recovery(&self.fleet(name)?, None)?
        }
        self.publish(&[name])?;
        if kind == "start" {
            self.stage(fleet, "booted", None, self.start_waits(fleet, id)?)?;
            self.first_model_call(fleet)?;
            // How many tunnels the fleet's egress has, and the configs that did not handshake.
            if let Some(report) = self.effects.wireguard_report(&self.work(fleet)) {
                self.event(name, "network.wireguard", &report)?;
            }
        }
        if kind == "stop" {
            // Its run folder is a new revision: the record archives it (a passing hold aside).
            if let Err(e) = self.storage_stopped(&self.fleet(name)?) {
                self.log(&format!("{} stop not told to storage: {e}", name))?;
            }
        }
        Ok(to_value(result)?)
    }
    // Resolve uncertain effects against their frozen inputs before newer intent.
    //
    // Returns the set of fleets to leave untouched for the rest of the tick.
    // ``only_pending`` performs operations just queued (a recovery sample) and
    // does not re-enter retry backoff for operations this tick already handled.
    //
    // The provider cleans partial effects; capacity remains reserved
    // until the stop is acknowledged. Host cleanup serializes behind
    // any surviving worker even if its previous reply was lost.
    //
    // An open recovery gate is explicit degraded health, not a
    // lifecycle blocker: warnings, the lifetime stop and stops still run.
    //
    // Do not start a boot the stop already won. A running call is
    // still performed so that worker can return and release its lock.
    //
    // The worker has not exited yet. Do not block the stop
    // step; it takes the lifecycle lock after this worker drops it.
    pub(super) fn step_operation_resolution(&self, at: f64, only_pending: bool, only: Option<&str>) -> Result<Vec<String>> {
        let mut blocked = vec![];
        let wanted = if only_pending {
            ops::Filter { fleet: only, kinds: &ops::LIFECYCLE, statuses: &["pending"], ..Default::default() }
        } else {
            ops::Filter { fleet: only, kinds: &ops::LIFECYCLE, not_statuses: &["done", "superseded"], ..Default::default() }
        };
        for op in self.connect(|db| whole(db, ops::find(db, &wanted, ops::Order::Created, None)?))? {
            let name = op.fleet.as_deref().ok_or_else(|| Error::control("a fleet name is text"))?;
            if blocked.iter().any(|b| b == name) { continue }
            let target = self.fleet(name)?;
            let (status, kind) = (&op.status, op.kind.as_str());
            let run = RUN_OPERATIONS.contains(&kind);
            let cancel = || -> Result<()> {
                self.write_lock(|| self.connect(|db| Ok(ops::supersede(db, &op.id, &kernel::json::canonical_text(&serde_json::json!({"cancelled_by_stop": true}))?, ops::Superseding { at: Some(at), ..Default::default() }).map(drop)?)))?;
                self.event(&target.name, "operation.cancelled_by_stop", &serde_json::json!({"operation": op.id, "error": op.error}))
            };
            if status == &OperationStatus::Failed && matches!(kind, "start" | "reconcile") && target.desired() == RunState::Stopped { cancel()?; continue }
            if matches!(kind, "recover" | "stop") && status == &OperationStatus::Failed { continue } // a failed stop waits for its retry
            if matches!(status, OperationStatus::Pending | OperationStatus::Retry) && run && target.desired() == RunState::Stopped { cancel()?; continue }
            match self.perform(&op.id) {
                Err(e) if e.is_control() => {
                    if e.class == "Pending" && run && self.fleet(name)?.desired() == RunState::Stopped { continue }
                    blocked.push(name.to_owned());
                    self.fault(name, &e)?;
                }
                r => { r?; }
            }
        }
        Ok(blocked)
    }
}
impl<E: OperationEffects> Controller<E>
{
    pub(super) fn effect(&self, fleet: &Fleet, kind: &str, payload: &Value, key: &str) -> Result<Value> {
        let id = self.enqueue(&fleet.name, kind, &truth_or(payload, empty()), Some(key), None, None)?;
        self.perform(&id)
    }
}
impl<E: OperationEffects> Controller<E>
{
    // Perform one queued clone or message when its fleet can take it.
    //
    // A message only writes the agents' durable mailbox, so a failed
    // lifecycle operation does not hold it back: telling agents to save
    // their work is exactly what recovering from one needs.
    //
    // The outbox request is derived and written without an fsync when the
    // message is accepted; a crash can lose it. Restore it (idempotent).
    pub(super) fn deliver(&self, op: &OperationRow, blocked: &[String]) -> Result<()> {
        let fleet = self.fleet(op.fleet.as_deref().ok_or_else(|| Error::control("a fleet name is text"))?)?;
        let message = op.kind == "message";
        if !message && blocked.contains(&fleet.name) {
            return Ok(());
        }
        if message {
            if fleet.phase == Phase::Stopped && fleet.desired() == RunState::Stopped {
                let at = self.now();
                self.write_lock(|| self.connect(|db| {
                    ops::supersede(db, &op.id, &kernel::json::canonical_text(&serde_json::json!({"cancelled_by_stop": true}))?, ops::Superseding { clear_error: true, at: Some(at), ..Default::default() })?;
                    ::store::fleets::clear_note(db, &fleet.name, ::store::fleets::Note::Kind("progress"))?;
                    Ok(())
                }))?;
                self.event(&fleet.name, "operation.cancelled_by_stop", &serde_json::json!({"operation": op.id, "error": op.error}))?;
                return Ok(());
            }
            let message: Message = serde_json::from_str(&op.payload).map_err(kernel::Error::from)?;
            let key = op.request_key.as_deref().filter(|k| !k.is_empty()).unwrap_or(&op.id);
            self.record_one_request(&fleet, &message, key)?;
            if fleet.observed_generation != 0 && !targets_observed(op, &self.observed_agent_ids(&fleet)?)? {
                return Ok(());
            }
        }
        let phase_ok = if message {
            fleet.phase == Phase::Running
        } else {
            matches!(fleet.phase, Phase::Running | Phase::Stopped)
        };
        if fleet.prepared && fleet.observed_generation > 0 && phase_ok {
            match self.perform(&op.id) {
                Err(e) if e.is_control() => self.fault(&fleet.name, &e)?,
                r => {
                    r?;
                }
            }
        }
        Ok(())
    }
    // Deliver every accepted message now rather than on the next reconciler tick
    // (once a second), so it reaches agents' mailboxes in well under a second.
    //
    // Delivery commits are synchronous, not group-committed: delivering publishes the
    // fleet's authority snapshot and writes receipts (fsynced files), which must never
    // describe database state a power loss could take back. Delivery is idempotent
    // (one mailbox file per operation), so a tick that performs the same operation
    // concurrently writes nothing twice.
    pub fn deliver_messages(&self) -> Result<()> {
        let ops = self.connect(|db| whole(db, ops::find(db, &ops::Filter { kinds: &["message"], statuses: &["pending"], ..Default::default() }, ops::Order::Queued, None)?))?;
        for ops in message_batches(ops) {
            self.deliver_batch(ops)?
        }
        Ok(())
    }
    // Messages of one fleet (same frozen inputs) in one driver call, operation
    // ``messages``: one publication, one receipt and one result commit for the batch,
    // so a burst is delivered in about the time of one. Each message keeps its own
    // operation (and the mailbox file the driver writes is still per message, so a
    // batch delivered twice writes nothing twice). A driver without capability
    // ``message_batch``, or a batch that fails, falls back to one call per message,
    // which records its own failure.
    //
    // No accounting pass here: a message changes no usage (the reconciler accounts
    // every tick).
    pub fn deliver_batch(&self, ops: Vec<OperationRow>) -> Result<()> {
        use sha2::{Digest, Sha256};
        let first = ops.first().ok_or_else(|| Error::index("empty operation batch"))?;
        let fleet = self.fleet(first.fleet.as_deref().ok_or_else(|| Error::control("a fleet name is text"))?)?;
        if fleet.phase == Phase::Stopped && fleet.desired() == RunState::Stopped {
            let at = self.now();
            self.write_lock(|| self.connect(|db| {
                for op in &ops {
                    ops::supersede(db, &op.id, &kernel::json::canonical_text(&serde_json::json!({"cancelled_by_stop": true}))?, ops::Superseding { clear_error: true, at: Some(at), ..Default::default() })?;
                }
                ::store::fleets::clear_note(db, &fleet.name, ::store::fleets::Note::Kind("progress"))?;
                Ok(())
            }))?;
            for op in &ops {
                self.event(&fleet.name, "operation.cancelled_by_stop", &serde_json::json!({"operation": op.id, "error": op.error}))?;
            }
            return Ok(());
        }
        let ready = fleet.prepared
            && fleet.observed_generation > 0
            && fleet.phase == Phase::Running;
        let mut ops = ops;
        if fleet.observed_generation != 0 {
            let known = self.observed_agent_ids(&fleet)?;
            let mut filtered = vec![];
            for op in ops {
                if targets_observed(&op, &known)? {
                    filtered.push(op)
                }
            }
            ops = filtered;
        }
        if ops.is_empty() || !ready {
            return Ok(());
        }
        if ops.len() == 1 || !self.effects.capabilities()?.iter().any(|s| s == "message_batch") {
            for op in &ops {
                self.deliver(op, &[])?
            }
            return Ok(());
        }
        let now = self.now();
        let claimed: Vec<String> = self.write_lock(|| self.connect(|db| {
            let ids: Vec<&str> = ops.iter().map(|op| op.id.as_str()).collect();
            let claimed = ops::claim_pending(db, &ids, now)?;
            Ok(claimed)
        }))?;
        ops.retain(|op| claimed.contains(&op.id));
        if ops.is_empty() {
            return Ok(());
        }
        let mut ids: Vec<&str> = ops.iter().map(|op| op.id.as_str()).collect();
        ids.sort_unstable();
        let batch = format!("{:x}", Sha256::digest(ids.join("|").as_bytes()))[..32].to_string();
        let mut request = operation_request(&ops[0])?;
        let mut messages = vec![];
        for op in &ops {
            let mut msg = serde_json::Map::new();
            msg.insert("operation_id".into(), op.id.as_str().into());
            msg.extend(serde_json::from_str::<serde_json::Map<String, Value>>(&op.payload).map_err(kernel::Error::from)?);
            messages.push(from_value(&Value::Object(msg))?);
        }
        request.operation_id = batch.clone();
        request.operation = hostbase::hostops::Lifecycle::Messages(hostbase::hostops::MessagesPayload { messages, rest: Default::default() });
        let drive = || -> std::result::Result<OperationResult, DriverError> {
            self.publish(&[&fleet.name])?;
            self.authorize(&request, "messages")?;
            let result = self.effects.call(&request)?;
            self.validate_result(&request, &result)?;
            Ok(result)
        };
        let result = match drive() {
            Ok(result) => result,
            Err(e) => {
                self.log(&format!(
                    "fleet {}: a batch of {} messages failed ({}); delivering one by one",
                    fleet.name,
                    ops.len(),
                    e.error.text
                ))?;
                self.write_lock(|| self.connect(|db| {
                    for op in &ops {
                        ops::unclaim(db, &op.id)?;
                    }
                    Ok(())
                }))?;
                let ids: Vec<&str> = ops.iter().map(|op| op.id.as_str()).collect();
                for op in self.connect(|db| whole(db, ops::among(db, &ids, &["pending"])?))? {
                    self.deliver(&op, &[])?
                }
                return Ok(());
            }
        };
        // No accounting pass on a message. A group receipt commits after the
        // synchronous authority publication and host mailbox write.
        self.write_lock(||self.connect(|db|{
            let mut done = to_value(&result)?.mapping()?.clone();
            done.insert("batch".into(), batch.into());
            let done = kernel::json::canonical_text(&done)?;
            for op in &ops {
                ops::finish(db, &op.id, &done, now, true)?;
            }
            ::store::fleets::clear_note(db, &fleet.name, ::store::fleets::Note::Kind("progress"))?;
            self.stage_control(db, &fleet.name, None)?;
            Ok(())
        }))
    }
    // Execute durable interventions (messages) before converging membership.
    //
    // Pending messages go out in batches, as the node API's delivery worker sends
    // them; messages being retried one at a time.
    pub fn step_interventions(&self, blocked: &[String]) -> Result<()> {
        // A failed message waits for an explicit retry: no pass does anything for it (each
        // pass once took its fleet's outbox lock and wrote its fleet's row again, for as
        // long as the node ran).
        let unfinished = ops::Filter { kinds: &["message"], not_statuses: &["done", "superseded", "failed"], ..Default::default() };
        let ops = self.connect(|db| whole(db, ops::find(db, &unfinished, ops::Order::Created, None)?))?;
        let (pending, others): (Vec<_>, Vec<_>) = ops.into_iter().partition(|op| op.status == OperationStatus::Pending);
        for op in &others {
            self.deliver(op, blocked)?
        }
        for ops in message_batches(pending) {
            self.deliver_batch(ops)?
        }
        Ok(())
    }
}
impl<E> Controller<E> {
    /// The fleet has an unfinished operation other than a message (a failed recovery aside).
    pub(super) fn busy(&self, name: &str) -> Result<bool> {
        self.connect(|db| Ok(ops::busy(db, name)?))
    }
}
pub(super) fn targets_observed(op: &OperationRow, known: &[String]) -> Result<bool> {
    #[derive(serde::Deserialize)]
    struct Targets { targets: Vec<Value> }
    let payload: Targets = serde_json::from_str(&op.payload).map_err(kernel::Error::from)?;
    Ok(payload.targets.iter().all(|t| t.as_str().is_some_and(|id| known.iter().any(|name| name == id))))
}
/// Pending messages grouped by fleet and frozen context, in order of their first.
pub(super) fn message_batches(ops: Vec<OperationRow>) -> Vec<Vec<OperationRow>> {
    let mut groups: Vec<Vec<OperationRow>> = Vec::new();
    for op in ops {
        match groups.iter_mut().find(|g| g[0].fleet == op.fleet && g[0].context == op.context) {
            Some(group) => group.push(op),
            None => groups.push(vec![op]),
        }
    }
    groups
}

impl<E> Controller<E> {
    // SQLite writes hold the writer lock. Project fsync does not: its temp
    // files are serialized per fleet, and a stop waiting on the global lock
    // must not sit behind another fleet's folder. The changed fleet is still
    // projected before this context returns.
    // Only the fleets this mutation changed are projected in full before it
    // returns; folders the tick left outstanding get a short budget, then wait
    // for its backfill.
    //
    // Baseline before mutation so the committed change remains dirty.
    //
    // A message accepted under deferred durability (nodeapi) leaves the derived
    // projection and publication to its delivery (_perform publishes) and the
    // reconciler's backfill: their fsyncs are not part of acknowledging it.
    // Fleet by fleet: one fleet's failure is reported with its name and never
    // stops another's publication or projection (e.g. a full workspace must not
    // fail maintenance for the whole node). A folder that cannot be
    // projected (the fleet's own view, in its workspace) is noted on the fleet,
    // as the tick's backfill does, and stays dirty for it: the change stands.
    // SQLite writes hold the writer lock; publication follows it, before this returns (the
    // host acts on it). The fleet folders derived from the journal (history, current.json,
    // launch.json) are the reconciler's backfill, at most a pass later: their fsyncs are not
    // part of a request (14 of a create's 22). A message accepted under deferred durability
    // leaves publication to its delivery too. One fleet's publication failure is reported
    // with its name and never stops another's.
    pub fn mutation<T>(
        &self,
        body: impl FnOnce() -> Result<T>,
    ) -> std::result::Result<T, FleetError> {
        let result = self.write_lock(body);
        let mut failures = None;
        if !nodecore::storage::deferred_durability_on() {
            match self.publish_all() {
                Err(e) if e.error.class == "FleetFailures" => failures = e.failures,
                Err(e) => return Err(e),
                Ok(()) => (),
            }
        }
        let value = result?;
        if let Some(failed) = failures.filter(|d| !d.is_empty()) {
            return Err(fleet_failure(
                "recorded; authority publication pending (the node retries it)",
                failed,
                Value::Null,
            ));
        }
        Ok(value)
    }
}
/// One error naming each fleet's failure.
pub fn fleet_failure(what: &str, failures: serde_json::Map<String, Value>, result: Value) -> FleetError {
    let mut messages = failures
        .iter()
        .map(|(k, v)| (k.clone(), v.str()))
        .collect::<Vec<_>>();
    messages.sort();
    let text = messages
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("; ");
    FleetError {
        error: Error::class(
            "FleetFailures",
            ErrorKind::Control,
            format!("{what}: {text}"),
        )
        .with_attr("what", what.into())
        .with_attr("failures", failures.clone().into())
        .with_attr("result", result.clone()),
        failures: Some(failures),
        result,
    }
}
impl<E: OperationEffects> Controller<E>
{
    // A fleet whose runtime or egress proxy could not be recovered does not run:
    // its fleet-wide recovery breaker stops it, recovery_failed, with the
    // ``recovery-failed`` gate (its time is not billed from the stop's request).
    // It never "starts" without them. The owner's resume re-arms one bounded recovery
    // cycle (_rearm_recovery). Level-triggered: the breaker is the source, so a
    // breaker committed before this rule (or before a crash) is parked too.
    pub fn park_failed_recovery(&self, fleet: &Fleet) -> Result<Fleet> {
        if fleet.constraint(RECOVERY_FAILED.key).is_some() {
            return Ok(fleet.clone());
        }
        let recovery = self.recovery_state(&fleet.uid)?;
        let failed: Vec<&Component> = recovery.values().filter(|c| fleet_wide_failure(c)).collect();
        let Some(first) = failed.first() else { return Ok(fleet.clone()) };
        let mut what: Vec<&str> = failed.iter().map(|c| if c.kind == RecoveryKind::Egress { "egress proxy" } else { "runtime" }).collect();
        what.sort();
        what.dedup();
        let attempts = failed.iter().map(|c| c.attempts.unwrap_or(0)).max().unwrap_or(0);
        let reason = nodecore::failures::FAILURES.reason(&format!(
            "the fleet's {} could not be recovered after {attempts} attempts: {}",
            what.join(" and "),
            first.error.as_deref().unwrap_or("None")
        ));
        let mut gate = RECOVERY_FAILED.intent();
        gate.reason = Some(reason.clone());
        let name = &fleet.name;
        self.stop_failed(name, "recovery_failed", &gate)?;
        self.event(name, "recovery.parked", &serde_json::json!({"reason": reason, "resume": "starts it again"}))?;
        self.log(&format!("{name} stopping: recovery_failed: {reason}"))?;
        Ok(self.fleet(name)?)
    }
    // The owner's resume re-arms the fleet-wide recovery breakers: the start
    // launches a fresh harness and proxy, and a failure after it gets one bounded
    // recovery cycle again (then parks again). VM breakers keep their explicit retry.
    pub fn rearm_recovery(&self, db: &Database, fleet: &Fleet) -> Result<bool> {
        let (rearmed, kept): (Recovery, Recovery) = self.recovery_state(&fleet.uid)?.into_iter().partition(|(_, c)| fleet_wide(c));
        if rearmed.is_empty() {
            return Ok(false);
        }
        for op in operation_ids(rearmed.values()).difference(&operation_ids(kept.values())) {
            ops::supersede(db, op, &kernel::json::canonical_text(&serde_json::json!({"rearmed_by_resume": true}))?, ops::Superseding { failed_only: true, at: Some(self.now()), ..Default::default() })?;
        }
        ::store::kept::set(db, Kept::Recovery(&fleet.uid), &kept)?;
        Ok(true)
    }
}
impl<E: OperationEffects>
    Controller<E>
{
    // Emit shutdown warnings, stop fleets whose lifetime is spent, and drive stops.
    //
    // Stops are processed even while admissions are held.
    //
    // One bound in every phase that runs anything (a start can run its agents
    // for hours): the funded seconds, else a finite lifetime (control.ceiling,
    // where the host meter and authority also stop). A spent lifetime stops the
    // fleet (reason lifetime): it stops, its run is saved and its usage settles;
    // resume is refused (lifetime_spent) until it is extended. A spent funding
    // lease is a passing hold: the fleet waits, queued, for the control plane's
    // renewal; only an explicit stop ends the fleet permanently.
    //
    // Logged and retried next tick; one fleet never stops the pass.
    //
    // Sent once: after a resize the agent list differs, and
    // re-queueing the same key raised "idempotency key reused"
    // every tick, which skipped this fleet's lifetime stop and
    // its stop below.
    pub fn lifetime_and_stop(&self, old: Fleet, blocked: &[String]) -> Result<bool> {
        let mut fleet = self.park_failed_recovery(&old)?;
        let funding = fleet.funding;
        let spec = fleet.body().clone();
        let limit = ceiling(&fleet_lifetime(&spec)?, funding.map(|f| f.ceiling_seconds));
        let candidate = limit.is_some()
            && fleet.requested() == RunState::Running
            && matches!(fleet.phase, Phase::Starting | Phase::Running | Phase::Stopping | Phase::Stopped);
        let used = if candidate { self.spent_seconds(&fleet, limit)? } else { fleet.active_seconds };
        let spent = limit.is_some_and(|limit| used >= limit);
        let name = fleet.name.clone();
        let limit_s = limit.unwrap_or_default();
        if let (true, true, Some(funding)) = (candidate, spent, funding) {
            if fleet.constraint("funding-stop").is_none() {
                self.constraint(&name, &gate("funding-stop", "funding", "authorization_exhausted", false), false)?;
                self.event(&name, "funding.authorization_exhausted",
                    &serde_json::json!({"funded_seconds": funding.ceiling_seconds, "resumable": true}))?;
                self.log(&format!("{name} funding lease spent ({used:.1}/{limit_s} s): waiting for its renewal"))?;
                fleet = self.fleet(&name)?;
            }
        } else if candidate && spent {
            // A publication can fail after the stop committed: the handler sees the
            // stopped fleet then.
            let change = || {
                self.stop(&name, "lifetime")?;
                fleet = self.fleet(&name)?;
                Ok(())
            };
            match self.mutation(change) {
                Err(e) if e.error.is_control() => {
                    self.log(&format!("{name} lifetime spent ({used:.1}/{limit_s} s) but its stop failed: {}", e.error.text))?;
                    self.fault(&name, &e.error)?;
                    return Ok(spent);
                }
                r => r.map_err(|e| e.error)?,
            }
            self.event(&name, "lifetime.exhausted", &empty())?;
            self.log(&format!("{name} stopping: lifetime ({used:.1}/{limit_s} s, was {})", fleet.phase.as_str()))?;
        }
        // A fleet whose run has left this node does not start again. Its resume is refused;
        // one accepted just before its release committed is stopped here with the reason,
        // not left waiting for a folder that is gone.
        if fleet.desired() == RunState::Running && matches!(fleet.phase, Phase::Queued | Phase::Building | Phase::Starting) && self.run_left(&fleet.workspace)? {
            // Under the writer lock, and published before the pass goes on (as the lifetime stop above).
            self.mutation(|| self.stop(&name, "start_failed")).map_err(|e| e.error)?;
            self.event(&name, "fleet.stopped", &serde_json::json!({"reason": "start_failed"}))?;
            self.log(&format!("{name} stopping: start_failed (its run was saved and its files have left this node)"))?;
            return Ok(spent);
        }
        // A start not up within controller.start_timeout_s fails: the fleet stops
        // (start_failed) and resume starts it again. A start waiting for room is queued.
        if fleet.phase == Phase::Starting && fleet.desired() == RunState::Running {
            let timeout = multiplet_config::get().controller.start_timeout_s;
            let starts = ops::Filter { fleet: Some(name.as_str()), kinds: &["start"], ..Default::default() };
            let created: Option<f64> = self.connect(|db| Ok(ops::find(db, &starts, ops::Order::LastQueued, Some(1))?.first().map(|op| op.created)))?;
            if let Some(created) = created {
                let now = self.now();
                kernel::clock::slow(&format!("start of {name}"), now - created);
                if now - created >= timeout {
                    self.mutation(|| self.stop(&name, "start_failed")).map_err(|e| e.error)?;
                    self.event(&name, "fleet.stopped", &serde_json::json!({"reason": "start_failed"}))?;
                    self.log(&format!("{name} stopping: start_failed (starting since {})", Value::from(created).str()))?;
                    return Ok(spent);
                }
            }
        }
        if blocked.contains(&name) && !spent {
            return Ok(spent);
        }
        let step = || -> Result<()> {
            let shape = fleet.shape()?;
            if fleet.phase == Phase::Running
                && fleet.desired() == RunState::Running
                && shape.lifetime.mode != LifetimeMode::Manual
            {
                let life = &spec["lifetime"];
                let seconds = shape.lifetime.seconds.ok_or_else(|| Error::type_error("a finite lifetime has seconds"))?;
                let remaining = seconds - fleet.active_seconds;
                for (warning, at) in life["warnings"].as_array().into_iter().flatten().zip(&shape.lifetime.warnings) {
                    let key = format!("warning:{}:{}:{}", fleet.uid, life["seconds"].str(), warning.str());
                    if remaining <= *at
                        && self.effects.capabilities()?.iter().any(|s| s == "message")
                        && self.connect(|db| Ok(ops::by_key(db, &key)?))?.is_none()
                    {
                        #[derive(serde::Serialize)]
                        struct ShutdownWarning<'a> {
                            targets: Vec<&'a str>,
                            text: String,
                        }
                        let body = ShutdownWarning {
                            targets: shape.agent_ids().collect(),
                            text: format!("Shutdown warning: at most {} running seconds remain.", warning.str()),
                        };
                        self.effect(&fleet, "message", &to_value(&body)?, &key)?;
                    }
                }
            }
            // Stopping: cleanup-pending holds it until the stop completes. A queued or
            // building fleet holds nothing: it is stopped at once.
            if fleet.desired() == RunState::Stopped && matches!(fleet.phase, Phase::Running | Phase::Starting | Phase::Stopping) {
                self.write_lock(|| {
                    self.connect(|db| {
                        self.constrain(db, &name, &gate("cleanup-pending", "host", "cleanup_pending", false), false)?;
                        self.stage_control(db, &name, None)
                    })
                })?;
                self.stop_billing(&fleet)?;
                // Why it stops is kept on its own row, read back at its completion.
                let payload = serde_json::json!({"strategy": spec["lifetime"]["finish"], "reason": fleet.stop_cause()});
                let key = format!("stop:{}:c{}:{}", fleet.uid, fleet.epoch(), fleet.generation);
                // Its completion records fleet.stopped with the result (apply_operation_result).
                self.effect(&fleet, "stop", &payload, &key)?;
            }
            Ok(())
        };
        match step() {
            Err(e) if e.is_control() => self.fault(&name, &e)?,
            r => r?,
        }
        Ok(spent)
    }
}
/// The requests and answers of the node-wide queue commands, in their wire field order.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct HoldRequest { #[serde(deserialize_with = "boolean")] pub enabled: bool }
pub(super) fn boolean<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    <bool as serde::Deserialize>::deserialize(d).map_err(|_| serde::de::Error::custom("hold.enabled must be boolean"))
}
#[derive(serde::Serialize)] pub struct QueueHold { pub queue_hold: bool }
#[derive(serde::Serialize)] pub struct RunNext { pub run_next: Option<String> }
pub(super) type Failed = indexmap::IndexMap<String, String>;
#[derive(serde::Serialize)]
pub struct Maintenance { pub queue_hold: bool, pub stop_requested: Vec<String>, pub ready: bool, pub failed: Failed }
#[derive(serde::Serialize)] pub struct MaintenanceCleared { pub maintenance: bool, pub queue_hold: bool, pub failed: Failed }
#[derive(serde::Serialize)] struct FailedCount { failed: usize }
impl<E: OperationEffects> Controller<E>
{
    pub fn cmd_hold(&self, request: HoldRequest) -> Result<QueueHold> {
        let enabled = request.enabled;
        let intents = if self.operator_hold()? != enabled {
            vec![Intent::Hold { enabled }]
        } else {
            vec![]
        };
        self.node_record(&intents)?;
        self.emit(None, "queue.hold", &request)?;
        Ok(QueueHold { queue_hold: self.queue_hold()? })
    }
    pub fn cmd_run_next(&self, request: FleetRequest) -> Result<RunNext> {
        if let Some(name) = &request.name {
            let fleet = self.fleet(name)?;
            if fleet.desired() != RunState::Running
                || fleet.phase == Phase::Running
            {
                return Err(conflict(
                    "run-next requires a fleet that is to run; it does not resume a stopped fleet",
                ));
            }
        }
        self.set_run_next(request.name.as_deref())?;
        self.emit(None, "queue.run_next", &empty())?;
        Ok(RunNext { run_next: request.name })
    }
    // Apply a node-wide change fleet by fleet: ``{name: error}`` of the fleets it
    // failed for. One fleet's failure never stops or hides the others' change.
    pub(super) fn each_fleet(fleets: Vec<Fleet>, change: impl Fn(&Fleet) -> Result<()>) -> Result<Failed> {
        let mut failed = Failed::new();
        for fleet in fleets {
            match change(&fleet) {
                Err(e) if e.is_control() || e.is_os() || e.is_value() => {
                    failed.insert(fleet.name, e.text);
                }
                r => r?,
            }
        }
        Ok(failed)
    }
    // The queue is held while maintenance is on (Gates.queue_hold); clearing it
    // leaves an operator's own hold as it was.
    pub fn cmd_maintenance(&self) -> Result<Maintenance> {
        // Only fleets that run or are to run get the maintenance gate: the node-wide flag set
        // first already keeps every stopped fleet from starting (a gate for each of the ~3,500
        // stopped fleets of a large node, one transaction each, was most of a drain).
        let mut previous = vec![];
        let mut targets = vec![];
        for f in self.fleets()? {
            let to_run = f.desired() == RunState::Running;
            if to_run {
                previous.push(f.name.clone())
            }
            if to_run || f.phase != Phase::Stopped {
                targets.push(f);
            }
        }
        if !self.in_maintenance()? {
            self.node_record(&[Intent::Maintenance { on: true }])?;
        }
        let maintenance = gate("maintenance", "operator", "maintenance", false);
        let failed = Self::each_fleet(targets, |f| self.constraint(&f.name, &maintenance, false).and_then(|_| self.stop_billing(f)))?;
        // The event names no fleet: fleet ids in a node-wide record outlive the fleet's deletion.
        let body = if failed.is_empty() { empty() } else { to_value(&FailedCount { failed: failed.len() })? };
        self.emit(None, "maintenance.requested", &body)?;
        Ok(Maintenance { queue_hold: true, stop_requested: previous, ready: false, failed })
    }
    pub fn cmd_maintenance_clear(&self) -> Result<MaintenanceCleared> {
        // Only fleets that carry the hold: a writer-lock transaction for every
        // fleet the node ever had (about 900, nearly all stopped) took 169 s of a deploy.
        // Their control state is read without the lock; the result is the same. One
        // unreadable here is cleared as before, and its error reported.
        let held = self.connect(|db| {
            let mut held = vec![];
            for f in self.fleets()? {
                let carries = match nodecore::intents::head(db, &f.name) {
                    Ok(head) => head.constraints.contains_key("maintenance"),
                    Err(e) if e.kind == kernel::Kind::Control => true,
                    Err(e) => return Err(e.into()),
                };
                if carries { held.push(f); }
            }
            Ok(held)
        })?;
        let maintenance = gate("maintenance", "operator", "maintenance", false);
        let failed = Self::each_fleet(held, |f| {
            self.constraint(&f.name, &maintenance, true)?;
            self.resume_billing(&f.name, None)
        })?;
        if self.in_maintenance()? {
            self.node_record(&[Intent::Maintenance { on: false }])?;
        }
        self.emit(None, "maintenance.cleared", &empty())?;
        Ok(MaintenanceCleared { maintenance: false, queue_hold: self.queue_hold()?, failed })
    }
}

