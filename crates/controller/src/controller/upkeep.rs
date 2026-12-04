use super::*;

#[derive(serde::Deserialize, serde::Serialize)]
pub struct DiskSample(f64, i128);

#[derive(serde::Serialize)]
pub(super) struct DiskPressureStop {
    pub(super) percent: f64,
    pub(super) bytes_per_s: serde_json::Number,
}

impl<E: Backend> Controller<E> {
    /// Every 30 s, raise one incident when a fleet's infrastructure files pass another
    /// growth step. Only fleets that are not settled (`phases::unsettled_sql`) grow: a
    /// settled fleet's records were complete when it settled. The check read every
    /// fleet's quota view on every pass (its timer lived in the controller, which each
    /// pass makes anew): 3,845 file reads a second on a node with 3,500 old fleets.
    pub fn step_overhead_growth(&self, now: f64) -> Result<()> {
        let due = self.connect(|db| {
            let at: Option<f64> = ::store::settings::get(db, OVERHEAD_CHECKED).ok().flatten();
            if now - at.unwrap_or(0.0) < OVERHEAD_CHECK_S {
                return Ok(false);
            }
            ::store::settings::set(db, OVERHEAD_CHECKED, &now)?;
            Ok(true)
        })?;
        if !due {
            return Ok(());
        }
        let platform_json = self.platform()?.to_string();
        let mut raised: std::collections::BTreeMap<String, i128> = self.connect(|db| {
            Ok(::store::settings::get(db, "overhead_growth")?.unwrap_or_default())
        })?;
        let fleets: Vec<(String, String)> = self.connect(|db| {
            Ok(::store::fleets::select(db, ::store::fleets::Which::Unsettled { now })?.into_iter().map(|fleet| (fleet.name, fleet.uid)).collect())
        })?;
        let mut changed = false;
        for (name, uid) in fleets {
            let Some(notice) = self.effects.fleet_disk_growth(&platform_json, &name, &uid)? else { continue };
            if notice.steps <= raised.get(&uid).copied().unwrap_or_default() {
                continue;
            }
            raised.insert(uid, notice.steps);
            changed = true;
            self.emit(Some(&name), "incident.storage_growth", &notice)?;
            self.log(&notice.summary)?;
        }
        if changed {
            self.connect(|db| Ok(::store::settings::set_fleet_uid_map(db, "overhead_growth", &raised)?))?;
        }
        Ok(())
    }

    /// At the stop watermark, stop the running fleet whose disk usage is growing fastest.
    pub fn stop_fastest_growing(
        &self,
        now: f64,
        percent: f64,
        command: impl FnOnce(&str, &Value) -> Result<Value>,
    ) -> Result<()> {
        let platform_json = self.platform()?.to_string();
        let previous: std::collections::BTreeMap<String, DiskSample> = self.connect(|db| {
            Ok(::store::settings::get(db, "cold_growth")?.unwrap_or_default())
        })?;
        let mut latest = std::collections::BTreeMap::new();
        let mut fastest: Option<(f64, String)> = None;
        for fleet in self.reserved_fleets()? {
            if fleet.phase != crate::fleet::Phase::Running || fleet.desired() != Requested::Running {
                continue;
            }
            let Some(used) = self.effects.fleet_disk_footprint(&platform_json, &fleet.uid)? else { continue };
            if let Some(&DiskSample(at, before)) = previous.get(&fleet.uid).filter(|sample| now > sample.0) {
                let growth = used.checked_sub(before).ok_or_else(|| kernel::Error::invalid("disk usage delta is out of range"))?;
                let rate = growth as f64 / (now - at);
                if rate > 0.0 && fastest.as_ref().is_none_or(|(best, name)| {
                    rate > *best || rate == *best && fleet.name > *name
                }) {
                    fastest = Some((rate, fleet.name));
                }
            }
            latest.insert(fleet.uid, DiskSample(now, used));
        }
        self.connect(|db| Ok(::store::settings::set_fleet_uid_map(db, "cold_growth", &latest)?))?;
        let Some((rate, name)) = fastest else { return Ok(()) };
        let stopped = (|| -> Result<()> {
            command("stop", &serde_json::json!({"name":name, "reason":"disk_full"}))?;
            let rounded = driver::doc::float_integer(rate.round_ties_even())?;
            let bytes_per_s = integer_number(&rounded)?;
            let percent = kernel::json::round_decimals(percent, 1);
            Ok(self.emit(Some(&name), "storage.pressure_stop", &DiskPressureStop { percent, bytes_per_s })?)
        })();
        match stopped {
            Ok(()) => {},
            Err(error) if error.is_control() => self.log(&format!(
                "cold storage: could not stop {name} at {percent:.1}%: {}", error.text
            ))?,
            Err(error) => return Err(error),
        }
        Ok(())
    }
}
impl<E: OperationEffects + FleetBuilds<Database>> Controller<E>
{
    // Clear a host safety latch only at a verified stop boundary.
    //
    // Never resets a usage counter, changes a foreign constraint, or grants run
    // permission. A subsequent explicit resume creates a fresh execution epoch.
    //
    // No requested stop is needed: a host stop already holds the fleet
    // stopped, and the requested state is left as it is.
    //
    // A host runs the stop as a job and answers "pending" until it finishes; poll the
    // same operation instead of failing (every retry used to queue another stop).
    //
    // Clearing cleanup-pending completes a stop (stopping -> stopped); any other phase stays.
    pub fn cmd_authority_reconcile(&self, request: FleetRequest) -> Result<Option<nodecore::fleet_view::ControlView>> {
        let fleet = self.fleet(request.fleet()?)?;
        if fleet.control.as_ref().and_then(|c| c.mode.as_deref()) != Some("managed") {
            return Err(conflict("authority reconciliation requires a managed fleet"));
        }
        if fleet.constraint("host-stop").is_none() {
            return Err(conflict("no host stop to reconcile"));
        }
        let name = &fleet.name;
        let operation = self.enqueue(
            name,
            "stop",
            &serde_json::json!({"strategy": "cold", "reason": fleet.constraint("host-stop").and_then(|c| c.cause.as_deref())}),
            None,
            None,
            None,
        )?;
        let deadline = kernel::clock::monotonic() + 120.;
        let result = loop {
            match self.perform(&operation) {
                Err(e) if e.class == "Pending" => {
                    if kernel::clock::monotonic() > deadline {
                        return Err(e);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500))
                }
                r => break r?,
            }
        };
        if !matches!(get(&result, "retirement_verified")?, Value::Bool(true)) {
            return Err(conflict("physical retirement is not verified"));
        }
        let billed = fleet.active_seconds;
        if !self.measured(&self.work(&fleet), &fleet.uid)?.is_some_and(|m|
            m.quality == "exact" && !m.running && m.active_seconds >= billed
        ) {
            return Err(conflict(
                "restore and reconcile exact usage history before clearing host safety",
            ));
        }
        self.mutation(||self.connect(|db|{
            let current = self.fleet(name)?;
            if current.generation != fleet.generation {
                return Err(conflict("intent changed during reconciliation; repeat it"));
            }
            for (key, cause, latched) in [
                ("host-stop", "reconciled", true),
                ("cleanup-pending", "cleanup_pending", false),
            ] {
                self.constrain(
                    db,
                    name,
                    &gate(key, "host", cause, latched),
                    true,
                )?;
            }
            ::store::fleets::clear_note(db, name, ::store::fleets::Note::AnyAndAccounting)?;
            self.stage_control(db, name, None)?;
            ::store::events::append(db, Some(name), "control.reconciled", &serde_json::json!({"retirement_operation": operation}), self.now())?;
            Ok(())
        })).map_err(|e|e.error)?;
        Ok(self.view(name)?.control)
    }
}

impl<E: ControllerEffects> Controller<E>
{
    /// One pass on the calling thread. The second operation pass runs only
    /// already-accepted work queued by sampling, without re-entering backoff.
    // ``tick`` is "apply these steps in order", nothing more. Each step
    // is a function of ``now`` (and the shared ``blocked`` set) that reads state,
    // may call the driver OFF the writer lock, and records the facts the
    // phase is read from (nodecore::phases). The order of the steps is the only thing
    // that lives here.
    //
    // Accepted lifecycle work runs before health sampling. Observation of
    // every running fleet (health.json, resources.jsonl, rollup.json) ahead of
    // operation resolution and admission would make queued starts wait out
    // the whole sampling pass.
    //
    // Recovery queued by the sample above is already-accepted work. Run it
    // in this tick, still on this thread, without a second pass over retry
    // backoff (that would fault the fleet again).
    pub fn tick(&self) -> Result<Vec<FleetView>> {
        let now = self.now();
        self.retry_pending_publications()?;
        self.step_accounting(now)?;
        self.lifecycle_all(now, true)?;
        self.upkeep(now)?;
        self.step_operation_resolution(now, true, None)?;
        self.backfill_projections(|name, error| self.fault(name, error))?;
        Ok(self.views()?.list()?)
    }
    /// A served node's full pass, beside its lifecycle lane: accounting, upkeep and
    /// observation, then every fleet's lifecycle asked of the lane (`lane`), which
    /// also runs what sampling queued.
    pub fn pass(&self) -> Result<()> {
        let now = self.now();
        self.retry_pending_publications()?;
        self.step_accounting(now)?;
        self.upkeep(now)?;
        self.backfill_projections(|name, error| self.fault(name, error))?;
        wake::all(self.root());
        Ok(())
    }
    /// The lifecycle lane's turn (the only thread of a served node that performs fleet
    /// lifecycle): the fleets woken by a command or a finished host job, stops first,
    /// then, if the full pass asked, every fleet, still serving new wakes between fleets.
    /// `swept` is when the lane last looked at every fleet, kept by its caller (the
    /// lifecycle thread) across turns, 0 at its start: the turn that finds it
    /// `FULL_SWEEP_S` old does, and sets it to now.
    pub fn lane(&self, woken: wake::Woken, swept: &mut f64) -> Result<()> {
        let now = self.now();
        self.serve(woken.fleets, now)?;
        if !woken.all {
            return Ok(());
        }
        let prior = self.set_lane(true);
        let _restore = Restore(Some(move || { self.set_lane(prior); }));
        // Every pass: the fleets that are not settled (nodecore::phases::settled_sql).
        // Every FULL_SWEEP_S: every fleet that may have work (nodecore::phases::swept),
        // settled ones whose record drifted included, in case something changed one
        // without waking it.
        let everything = now - *swept >= FULL_SWEEP_S;
        if everything {
            *swept = now;
        }
        self.lifecycle_all(now, everything)
    }
    /// The names of the fleets a lifecycle pass looks at: the unsettled ones, or with
    /// `everything` (the full sweep) every fleet that may have work
    /// (`nodecore::phases::swept`): never a settled stopped one, found from the database.
    pub(super) fn lifecycle_names(&self, at: f64, everything: bool) -> Result<Vec<String>> {
        use ::store::fleets::Which;
        let which = if everything { Which::Swept { now: at } } else { Which::UnsettledInOrder { now: at } };
        self.connect(|db| Ok(::store::fleets::select(db, which)?.into_iter().map(|fleet| fleet.name).collect()))
    }

    /// At most every DATASET_IMAGES_RELEASE_S: unmount the images of cached dataset versions no fleet
    /// that is not stopped references and nobody used for DATASET_IMAGES_IDLE_S. A failure is said
    /// and the next pass tries again.
    pub(super) fn step_dataset_images(&self, now: f64) -> Result<()> {
        let at: Option<f64> = self.connect(|db| Ok(::store::settings::get(db, "datasets_released_at").ok().flatten()))?;
        if now - at.unwrap_or(0.0) < DATASET_IMAGES_RELEASE_S {
            return Ok(());
        }
        self.connect(|db| Ok(::store::settings::set(db, "datasets_released_at", &now)?))?;
        let released = self.dataset_pins().and_then(|pins| {
            let pins = pins.into_iter().collect();
            let images = self.effects.dataset_images();
            Ok(nodecore::datasets::release_idle(self.root(), &pins, &*images, DATASET_IMAGES_IDLE_S, kernel::clock::wall_time())?)
        });
        match released {
            Ok(0) => Ok(()),
            Ok(n) => Ok(self.log(&format!("idle images: unmounted {n} cached dataset versions"))?),
            Err(e) => Ok(self.log(&format!("idle dataset images: {e}"))?),
        }
    }
    pub(super) fn upkeep(&self, now: f64) -> Result<()> {
        self.step_storage(now, |action, payload| {
            self.command(action, Some(payload), None)
                .map(|_| Value::Null)
                .map_err(|e| e.error)
        })?;
        self.step_dataset_images(now)?;
        self.step_image_store(now)?;
        self.step_retention(now)?;
        self.step_overhead_growth(now)?;
        self.step_secrets(now)?;
        self.step_observation(now)
    }
    // Every fleet's lifecycle, fleet by fleet (its operations, its lifetime and stop,
    // its build), then the node's interventions and admission. A changed golden image
    // is hashed before build steps resolve image tags under the writer lock (B15).
    pub(super) fn lifecycle_all(&self, now: f64, everything: bool) -> Result<()> {
        self.effects.digests()?;
        self.effects.build_tick(now)?;
        let mut blocked = vec![];
        for name in self.lifecycle_names(now, everything)? {
            self.preempt()?;
            self.reconcile_fleet(&name, now, &mut blocked)?;
        }
        self.step_interventions(&blocked)?;
        Ok(self.step_admission(now, &blocked)?)
    }
    // ``names``, stops first, then admission once (a stop frees what a queued fleet waits for).
    pub(super) fn serve(&self, names: std::collections::BTreeSet<String>, now: f64) -> Result<()> {
        let mut order = vec![];
        for name in names {
            match self.fleet(&name).map_err(Error::from) {
                Ok(fleet) => order.push((fleet.desired() != RunState::Stopped, name)),
                Err(e) if e.is_control() || e.class == "MissingKey" => continue, // deleted
                Err(e) => return Err(e),
            }
        }
        if order.is_empty() {
            return Ok(());
        }
        order.sort_by_key(|(starting, _)| *starting);
        let mut blocked = vec![];
        self.effects.build_tick(now)?;
        for (_, name) in &order {
            self.reconcile_fleet(name, now, &mut blocked)?;
        }
        self.step_interventions(&blocked)?;
        Ok(self.step_admission(now, &blocked)?)
    }
    // One fleet: its uncertain effects resolved first, then its lifetime and stop, then
    // its build. A fleet whose operation faulted is left for the rest of the turn.
    pub(super) fn reconcile_fleet(&self, name: &str, now: f64, blocked: &mut Vec<String>) -> Result<()> {
        if self.connect(|db| Ok(::store::fleets::identity(db, name)?))?.is_none() {
            return Ok(());
        }
        blocked.extend(self.step_operation_resolution(now, false, Some(name))?);
        let fleet = self.fleet(name)?;
        let spent = self.lifetime_and_stop(fleet, blocked)?;
        if blocked.iter().any(|b| b == name) && !spent {
            return Ok(());
        }
        let fleet = self.fleet(name)?;
        if fleet.phase == Phase::Building {
            self.advance_build(&fleet)?;
        }
        Ok(())
    }
    // On the lane, between fleets of a long turn: serve fleets woken meanwhile first.
    pub(super) fn preempt(&self) -> Result<()> {
        if !self.in_lane() {
            return Ok(());
        }
        let prior = self.set_lane(false);
        let _restore = Restore(Some(move || { self.set_lane(prior); }));
        self.serve(wake::take_fleets(self.root()), self.now())
    }

}
pub const READ_ONLY: &[&str] = &[
    "capabilities",
    "get",
    "list",
    "queue",
    "events",
    "operations",
    "summary",
    "incidents",
    "losses",
    "builds",
    "build-get",
    "build-resolve",
    "tags",
    "capacity",
    "overview",
    "health",
    "inspect",
];
pub const NODE_WIDE: &[&str] = &["maintenance", "maintenance-clear"];
// Return {action: (allowed_fields, handler)}, memoized on the instance.
//
/// A verb's name and its payload (an absent or null payload is empty), once both are known
/// to the node: unknown actions and payload fields are refused.
pub fn command_payload<'a>(action: &str, payload: Option<&'a Value>) -> Result<&'a Value> {
    static EMPTY: std::sync::LazyLock<Value> = std::sync::LazyLock::new(empty);
    let payload = payload.filter(|p| !p.is_null()).unwrap_or(&EMPTY);
    let fields = verbs(action).ok_or_else(|| Error::control(format!("unknown action {}", Value::from(action).repr())))?;
    crate::manifest::object_keys(payload, fields, &[], &format!("{action} payload"))?;
    Ok(payload)
}
// The standalone build-queue surface, independent of fleet
// launch. build-submit enqueues (or reuses) a content tag; builds/
// build-get inspect the queue; tags lists the available built images.
pub fn verbs(action: &str) -> Option<&'static [&'static str]> {
    Some(match action {
        "apply" => &[
            "manifest",
            "assets",
            "funded_seconds",
            "authority_version",
            "placement",
        ],
        "submit" => &[
            "manifest",
            "assets",
            "funded_seconds",
            "authority_version",
            "placement",
        ],
        "fund" => &["name", "ceiling_seconds"],
        "placement" => &["name", "placement", "action"],
        "list" => &[],
        "get" => &["name"],
        "capabilities" => &[],
        "capacity" => &[],
        "capacity-set" => &["capacity"],
        "tick" => &[],
        "incidents" => &[],
        "losses" => &["name"],
        "hold" => &["enabled"],
        "run-next" => &["name"],
        "maintenance" => &[],
        "maintenance-clear" => &[],
        "authority-reconcile" => &["name"],
        "queue" => &[],
        "retry" => &["operation"],
        "inference-sample" => &["profile", "queue_p95_s"],
        "inference-policy" => &["profile", "max_queue_p95_s", "max_age_s"],
        "project" => &["name"],
        "stop" => &["name", "reason"],
        "resume" => &["name"],
        "restart-harness" => &["name", "requestKey"],
        "priority" => &["name", "priority"],
        "extend" => &["name", "seconds"],
        "prepare" => &["name"],
        "message" => &["name", "targets", "text", "requestKey", "replyId"],
        "events" => &["name", "after"],
        "operations" => &["name"],
        "summary" => &["name"],
        "build-submit" => &[
            "base",
            "setup",
            "seeds",
            "sizeMiB",
            "assets",
            "funded_seconds",
        ],
        "build-resolve" => &["base", "setup", "seeds", "sizeMiB"],
        "build-get" => &["tag"],
        "builds" => &[],
        "tags" => &[],
        "overview" => &[],
        "health" => &[],
        "inspect" => &["name"],
        _ => return None,
    })
}
impl<E: ControllerEffects> Controller<E>
{
    /// Submit a fleet to the host and wake its lifecycle lane after the attempt.
    pub fn submit(&self, request: Submit) -> Result<FleetView> {
        let name = request.manifest.as_ref().and_then(|doc| doc["metadata"]["name"].as_str()).map(str::to_owned);
        let outcome = (|| {
            self.effects.advertised()?;
            self.effects.digests()?;
            self.cmd_submit(request)
        })();
        match name {
            Some(name) => wake::fleet(self.root(), &name),
            None => wake::all(self.root()),
        }
        outcome
    }

    pub fn submit_build(&self, request: &BuildRequest<'_>, assets: nodecore::assets::InlineAssets, funding: Option<u64>) -> Result<crate::orchestration::builds::BuildStatus> {
        let outcome = (|| {
            self.effects.advertised()?;
            self.effects.digests()?;
            self.cmd_build_submit(request, assets, funding)
        })();
        wake::all(self.root());
        outcome
    }

    pub(super) fn handle_command(&self, action: &str, payload: &Value) -> Result<Value> {
        match action {
            "apply" | "submit" => to_value(&self.submit(request(payload)?)?),
            "fund" => self.cmd_fund(request(payload)?).and_then(|a| to_value(&a)),
            "placement" => to_value(&self.cmd_placement(request(payload)?)?),
            "list" => to_value(&self.views()?.list()?),
            "get" => to_value(&self.view(request::<FleetRequest>(payload)?.fleet()?)?),
            "capabilities" => self.capabilities(),
            "capacity" => to_value(&self.capacity_status(&self.reserved_fleets()?, false)?),
            "capacity-set" => to_value(&self.cmd_capacity_set(get(payload, "capacity")?)?),
            "tick" => to_value(&self.tick()?),
            "losses" => to_value(&self.cmd_losses(request(payload)?)?),
            "incidents" => self.cmd_incidents().and_then(|rows| to_value(&rows)),
            "hold" => self.cmd_hold(request(payload)?).and_then(|a| to_value(&a)),
            "run-next" => self.cmd_run_next(request(payload)?).and_then(|a| to_value(&a)),
            "maintenance" => self.cmd_maintenance().and_then(|a| to_value(&a)),
            "maintenance-clear" => self.cmd_maintenance_clear().and_then(|a| to_value(&a)),
            "authority-reconcile" => to_value(&self.cmd_authority_reconcile(request(payload)?)?),
            "queue" => to_value(&self.cmd_queue()?),
            "retry" => self.cmd_retry(request(payload)?).and_then(|a| to_value(&a)),
            "inference-sample" | "inference-policy" => {
                let field = |key: &str| payload.get(key).ok_or_else(|| Error::control(format!("missing field `{key}`")));
                let number = |key: &str, minimum| -> Result<serde_json::Number> {
                    let value = field(key)?;
                    nodecore::fleetfile::number(value, key, minimum, false)?;
                    from_value(value)
                };
                let profile = crate::manifest::ident(field("profile")?, Some("model name"))?;
                if action == "inference-sample" {
                    to_value(&self.inference_sample(profile, number("queue_p95_s", 0.0)?)?)
                } else {
                    to_value(&self.inference_policy(profile, number("max_queue_p95_s", 0.0)?, number("max_age_s", 1.0)?)?)
                }
            }
            "project" => to_value(&self.cmd_project(request(payload)?)?),
            "stop" => to_value(&self.cmd_stop(request(payload)?)?),
            "resume" => to_value(&self.cmd_resume(request(payload)?)?),
            "restart-harness" => self.cmd_restart_harness(request(payload)?).and_then(|a| to_value(&a)),
            "priority" => to_value(&self.cmd_priority(request(payload)?)?),
            "extend" => to_value(&self.cmd_extend(request(payload)?)?),
            "prepare" => self.cmd_prepare(request(payload)?),
            "message" => self.cmd_message(request(payload)?).and_then(|a| to_value(&a)),
            "events" => {
                let fleet = self.fleet(intent_name(get(payload, "name")?)?)?;
                let after = payload.find("after")?.and_then(Value::as_f64).unwrap_or(0.0) as i64;
                let events = self.connect(|db| Ok(::store::events::of_fleet(db, &fleet.name, after, 1000)?))?;
                to_value(&events)
            }
            "operations" => self.cmd_operations(request(payload)?).and_then(|rows| to_value(&rows)),
            "summary" => to_value(&self.run_summary(payload.find("name")?.and_then(Value::as_str).unwrap_or_default())?),
            "build-submit" => {
                let assets = nodecore::assets::decode_assets(&payload["assets"])?;
                let funding = payload.get("funded_seconds").map(request::<u64>).transpose()?;
                to_value(&self.submit_build(&BuildRequest::read(payload)?, assets, funding)?)
            }
            "build-resolve" => to_value(&self.cmd_build_resolve(&BuildRequest::read(payload)?)?),
            "build-get" => {
                let tag = payload.get("tag").ok_or_else(|| Error::control("missing field `tag`"))?;
                to_value(&self.effects.build_status(&tag.str(), None)?)
            }
            "builds" => self.cmd_builds(),
            "tags" => self.cmd_tags(),
            "overview" | "health" | "inspect" => Err(Error::control(format!("{action} is answered by the node"))),
            _ => unreachable!("checked by command"),
        }
    }
}
impl<E: ControllerEffects> Controller<E>
{
    // Run one verb. ``caller`` names who asked, for the lifecycle authority
    // (nodecore::lifecycle_authority): ``local`` from the CLI and the admin API. The node's own
    // calls (the node API's handlers, already admitted; the reconciler) pass none.
    //
    // A caller's command is judged and runs to its record under the authority lock
    // (``lifecycle_authority::admitted``), which ``join`` and ``unlink`` take too: the mode
    // cannot move between the decision and the record.
    // The node answers its own reports (health, overview, inspect) after `verb`.
    pub fn command(
        &self,
        action: &str,
        payload: Option<&Value>,
        caller: Option<&str>,
    ) -> std::result::Result<Value, FleetError> {
        let payload = command_payload(action, payload)?;
        let handler = || self.run_command(action, payload, || self.handle_command(action, payload));
        let answer = match caller {
            Some(caller) => {
                let name = get(payload, "name")?.as_str();
                let _held = nodecore::lifecycle_authority::admitted(self.root(), caller, action, name, None, Some(&self.store))
                    .map_err(Error::from)?;
                handler()
            }
            None => handler(),
        };
        // A changed intent wakes the lane: for the fleet named, or every fleet.
        if !READ_ONLY.contains(&action) && !matches!(action, "tick" | "apply" | "submit" | "build-submit") {
            let manifest = get(payload, "manifest").and_then(|m| get(m, "metadata")).and_then(|m| get(m, "name"));
            match get(payload, "name")?.as_str().or(manifest.ok().and_then(Value::as_str)) {
                Some(name) => wake::fleet(self.root(), name),
                None => wake::all(self.root()),
            }
        }
        answer
    }
    // Tick and explicit projection manage their own locks. Project fsync
    // must not run under the global mutation lock.
    //
    // A node-wide change reports, fleet by fleet, what it could not apply
    // (``failed``) and what was recorded but not yet published; the rest of its
    // result stands.
    pub fn run_command(
        &self,
        action: &str,
        payload: &Value,
        handler: impl FnOnce() -> Result<Value>,
    ) -> std::result::Result<Value, FleetError> {
        if matches!(
            action,
            "priority"
                | "extend"
                | "prepare"
        ) {
            self.effects.advertised()?;
            self.effects.digests()?;
        }
        // A message checks that the host can deliver one: asked here, before the writer
        // lock, so that a host slow to answer holds no other command.
        if action == "message" {
            self.effects.advertised()?;
        }
        // A resume resolves the fleet's image tags, which reads the platform's image
        // digests: computed here when they are stale (a hash of the golden images), not
        // under the writer lock.
        if action == "resume" {
            self.effects.digests()?;
        }
        if matches!(
            action,
            "tick"
                | "project"
                | "prepare"
                | "authority-reconcile"
                | "apply"
                | "submit"
                | "priority"
                | "extend"
                | "build-submit"
        ) {
            return Ok(handler()?);
        }
        payload.find("name")?;
        if READ_ONLY.contains(&action) {
            return match handler() {
                Err(e) if e.class == "FleetFailures" => {
                    let failures = FleetError::from(e).failures.unwrap_or_default();
                    if failures.is_empty() { Ok(Value::Null) } else {
                        Err(fleet_failure(&format!("{action}: {} fleet(s) failed", failures.len()), failures, Value::Null))
                    }
                }
                outcome => Ok(outcome?),
            };
        }
        let mut result = Value::Null;
        let mut failures = serde_json::Map::new();
        let run = || {
            result = handler()?;
            Ok(())
        };
        let ran = self.mutation(run);
        if let Err(e) = ran {
            if e.error.class == "FleetFailures" {
                failures = e.failures.unwrap_or_default()
            } else {
                return Err(e);
            }
        }
        if NODE_WIDE.contains(&action) && result.as_dict().is_some() {
            let mut merged = truth_or(get(&result, "failed")?, empty()).mapping()?.clone();
            merged.extend(failures);
            failures = merged;
        }
        if !failures.is_empty() {
            if let Some(d) = result.as_dict_mut() {
                d.insert("failed".into(), failures.clone().into());
            }
            return Err(fleet_failure(
                &format!("{action}: {} fleet(s) failed", failures.len()),
                failures,
                result,
            ));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod request_context_tests {
    use super::*;
    use std::{
        sync::{mpsc, Arc},
        thread,
    };

    #[test]
    fn a_controller_dropped_by_another_thread_releases_its_request_marker() {
        let c = Arc::new(Controller::new(nodecore::storage::Store::unopened("never-opened".into()), ()));
        let worker = c.clone();
        let (recorded, ready) = mpsc::channel();
        let (dropped, check) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(move || {
                worker.remember_request("worker-request".into());
                assert!(worker.already_recorded("worker-request"));
                drop(worker);
                recorded.send(()).unwrap();
                check.recv().unwrap();
                let fresh = Controller::new(nodecore::storage::Store::unopened("never-opened".into()), ());
                assert!(!fresh.already_recorded("worker-request"));
            });
            ready.recv().unwrap();
            assert!(!c.already_recorded("worker-request"));
            drop(c);
            dropped.send(()).unwrap();
        });
    }
}


/// How often the lifecycle lane looks at every fleet, settled ones too.
pub const FULL_SWEEP_S: f64 = 600.0;
/// The setting holding when the overhead growth check last ran, and how often it runs.
pub const OVERHEAD_CHECKED: &str = "overhead_checked_at";
pub(super) const OVERHEAD_CHECK_S: f64 = 30.0;


/// The recovery operations a recovery state names.
pub(super) fn operation_ids<'a>(state: impl IntoIterator<Item = &'a Component>) -> std::collections::BTreeSet<String> {
    state.into_iter().filter_map(|c| c.operation_id.clone()).collect()
}
/// The issues of an observation (none without one).
pub(super) fn observed_issues(observation: Option<&Value>) -> Result<Vec<serde_json::Value>> {
    match observation.and_then(|o| o.as_object()).and_then(|o| o.get("issues")) {
        Some(issues) if !issues.is_null() => from_value(issues),
        _ => Ok(vec![]),
    }
}

/// The host-side recovery gates of a fleet's recovery state for the agents of `spec`.
pub(super) fn host_gates(state: &Recovery, spec: &Value) -> Result<nodecore::recovery::Gates> {
    Ok(nodecore::recovery::host_gates(state.values(), &agents_of(spec)?))
}

/// The agents' VMs of a spec body.
pub(super) fn agents_of(spec: &Value) -> Result<Vec<nodecore::recovery::Binding>> {
    match spec.as_object().and_then(|d| d.get("agents")) {
        Some(agents) if !agents.is_null() => from_value(agents),
        _ => Ok(vec![]),
    }
}

/// A component whose recovery stops and starts the whole fleet.
pub(super) fn fleet_wide(component: &Component) -> bool {
    ::store::FLEET_WIDE.contains(&component.kind)
}
/// A fleet-wide component whose recovery failed: the fleet cannot run without it.
pub(super) fn fleet_wide_failure(component: &Component) -> bool {
    fleet_wide(component) && component.failed()
}
/// The incident of a recovery's last failed attempt, in its recorded field order.
#[derive(serde::Serialize)]
pub(super) struct RecoveryExhausted<'a> {
    pub(super) severity: &'a str,
    pub(super) error: &'a str,
    pub(super) operation: &'a str,
    pub(super) recovery: nodecore::recovery::View,
    pub(super) stopped: bool,
}

/// Operation rows with their frozen inputs whole (`crate::orchestration::operations::resolved`).
pub(super) fn whole(db: &Database, mut rows: Vec<OperationRow>) -> Result<Vec<OperationRow>> {
    for row in &mut rows {
        if let Some(context) = &row.context {
            row.context = Some(crate::orchestration::operations::resolved(db, row.fleet.as_deref(), context)?);
        }
    }
    Ok(rows)
}
/// The host request an operation row stands for (its id, kind, frozen context and payload).
/// What an operation that lost to a stop or a refusal stores and answers.
#[derive(Default, serde::Serialize)]
pub(super) struct Cancelled<'a> {
    pub(super) cancelled_by_stop: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) gate_refused: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) disposition: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) receipt: Option<&'a OperationResult>,
}
/// An operation's event body; each variant is one event kind.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub(super) enum OperationEvent<'a> {
    GateRefused { operation: &'a str, cause: &'a Value, error: &'a str },
    CancelledByStop { operation: &'a str, error: &'a str },
    CapacityWait { operation: &'a str, kind: &'a str, detail: &'a str },
    Failed { operation: &'a str, kind: &'a str, attempts: i64, error: &'a str, class: &'a str, severity: &'a str },
    Completed { operation: &'a str, kind: &'a str },
}
impl OperationEvent<'_> {
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::GateRefused { .. } => "operation.gate_refused",
            Self::CancelledByStop { .. } => "operation.cancelled_by_stop",
            Self::CapacityWait { .. } => "fleet.capacity_wait",
            Self::Failed { .. } => "incident.operation_failed",
            Self::Completed { .. } => "operation.completed",
        }
    }
}
pub(super) fn operation_request(operation: &crate::store::OperationRow) -> Result<Operation> {
    Ok(Operation::from_row(&operation.id, &operation.kind, operation.context.as_deref().unwrap_or_default(), &operation.payload).map_err(kernel::Error::from)?)
}

/// An outbox append that failed: an OutboxError (with its code and retry delay) when
/// the outbox refused it, else the harness error.
pub(super) fn outbox_error(error: harness::outbox::PostError) -> Error {
    match error {
        harness::outbox::PostError::Failed(error) => Error::from(driver::runtime::harness_error(error)),
        harness::outbox::PostError::Refused { code, message, retry_after_s } => {
            let mut error = driver::errors::Error::from_rendered("OutboxError", message);
            error.attrs.set("code", Value::from(code));
            if let Some(delay) = retry_after_s {
                error.attrs.set("retry_after_s", Value::from(delay));
            }
            Error::from(error)
        }
    }
}

/// Published disk quota settings built directly from the central config table.
pub(super) fn disk_quota_settings() -> Value {
    let config = multiplet_config::get();
    let (l, q) = (&config.limits, &config.quota);
    serde_json::json!({
        "fleetMiB": l.default_fleet_disk_mib,
        "vmMiB": l.default_vm_disk_mib,
        "fleetInodes": l.default_fleet_inodes,
        "vmInodes": l.default_vm_inodes,
        "maxMiB": l.max_fleet_disk_mib,
        "maxInodes": l.max_fleet_inodes,
        "stopHeadroomMiB": q.stop_headroom_mib,
        "stopHeadroomInodes": q.stop_headroom_inodes,
        "journalMiB": q.journal_mib,
        "journalAgentMiB": q.journal_agent_mib,
        "growthIncidentGB": q.growth_incident_gb,
        "buildMiB": q.build_mib.unwrap_or(l.default_fleet_disk_mib),
        "buildInodes": q.build_inodes.unwrap_or(l.default_fleet_inodes),
        "reserveMiB": q.reserve_mib,
    })
}

/// What the controller reads of a host observation (the rest is kept whole for recovery):
/// which VMs are up and ready, the issues as the host wrote them, the agents that failed,
/// a replaced tunnel's report and new memory events.
#[derive(serde::Deserialize)]
pub(super) struct Health {
    pub(super) healthy: bool,
    #[serde(default)]
    pub(super) revoked: bool,
    #[serde(default)]
    pub(super) vms: Vec<MachineHealth>,
    #[serde(default)]
    pub(super) issues: Vec<Value>,
    #[serde(default)]
    pub(super) failed_agents: Vec<String>,
    #[serde(default)]
    pub(super) wireguard: Option<serde_json::Map<String, Value>>,
}
#[derive(serde::Deserialize)]
pub(super) struct MachineHealth {
    pub(super) id: String,
    #[serde(default)]
    pub(super) process_alive: bool,
    #[serde(default)]
    pub(super) ready: bool,
}

/// A meter error keeping its class and errno (its text unrendered).
pub(super) fn meter_failure(e: kernel::Error) -> Error {
    let mut error = driver::errors::Error::new(e.class(), e.message);
    error.errno = e.errno;
    if let Some(cause) = e.cause {
        error.attrs.set("cause", cause.into())
    }
    Error::from(error)
}
