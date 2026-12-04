use super::*;
use std::collections::HashMap;

pub fn h_list_fleets(c: &Node, p: &Params) -> JsonReply {
    params(p, &["cursor", "limit", "ids", "view", "active"])?;
    if p.get("view").is_some_and(|v| v != "console") {
        return Err(bad("view must be console"));
    }
    let mut items = vec![];
    if let Some(ids) = p.get("ids") {
        if p.len() != 1 {
            return Err(bad("ids cannot be combined with cursor or limit"));
        }
        let ids = ids.split(',').collect::<Vec<_>>();
        if ids.len() > MAX_PAGE as usize
            || ids
                .iter()
                .any(|id| multiplet_spec::fleet::canonical_uuid(id).is_none())
        {
            return Err(bad(format!(
                "ids must be 1..{MAX_PAGE} comma-separated fleet ids"
            )));
        }
        // A missing or since-removed fleet is left out (404, or "unknown fleet").
        let gone = |e: &Error| matches!(e, Error::Api(a) if a.status == 404)
            || (e.is_control() && e.message().starts_with("unknown fleet"));
        let name = |id: &&str| match resolve_name(c, id) {
            Ok(n) => Ok(Some(n)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        };
        let item = |_: &str, n: &str| match c.get(n).and_then(|f| summary(c, &f)) {
            Ok(v) => Ok(Some(v)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        };
        fenced_page(c, &mut ids.into_iter(), &name, &item, &mut items)?;
        return Ok((200, json!({"items":items,"next_cursor":null})));
    }
    let limit = int_param(p, "limit", DEFAULT_PAGE, 1, MAX_PAGE)?;
    let after = if p.get("cursor").is_some_and(|s| !s.is_empty()) {
        int_param(p, "cursor", 0, 0, 1 << 62)?
    } else {
        0
    };
    if p.contains_key("view") {
        // The console page: one indexed query, each kept fleet's compact summary.
        let (entries, next) = c.index_page(after, limit as usize)?;
        let name = |e: &(FleetView, Counts)| Ok(Some(e.0.name.clone()));
        let each = |(f, counts), _: &str| Ok(Some(console_summary(c, f, counts)?));
        fenced_page(c, &mut entries.into_iter(), &name, &each, &mut items)?;
        return Ok((200, json!({"items":items,"next_cursor":next})));
    }
    // ``active=1``: only fleets that are running, changing or recently stopped. Callers
    // that look for running fleets (the queue's estimates) asked for every fleet's full
    // summary, thousands on a node that held many.
    let active = p.get("active").is_some_and(|v| v == "1" || v == "true");
    let (rows, next) = c.page_rows(after, limit as usize, active)?;
    let name = |r: &FleetRow| Ok(Some(r.name.clone()));
    let each = |row, _: &str| Ok(Some(summary(c, &c.decode_row(row)?)?));
    fenced_page(c, &mut rows.into_iter(), &name, &each, &mut items)?;
    Ok((200, json!({"items":items,"next_cursor":next})))
}

pub(super) fn mapping(v: &Value) -> Result<&Map<String, Value>> {
    v.as_object().ok_or_else(|| resources::Error::invalid("expected a JSON object").into())
}
// When the fleet reached each stage of its last start (controller.STAGES):
// ``{stage: {"at", "since_submitted_s"}}``, the ones reached so far.
pub(super) fn stages(c: &Node, f: &FleetView) -> Result<Map<String, Value>> {
    let rows = c.c.effects.store.connect(|db| Ok(::store::kept::get::<Value>(db, ::store::kept::Kept::Stages(&f.name))?))
        .map_err(crate::api::api_error)?;
    let Some(rows) = rows else { return Ok(Default::default()) };
    let rows = mapping(&rows)?;
    let mut times: Vec<_> = rows.iter().collect();
    let mut error = None;
    times.sort_by(|a, b| {
        if error.is_none() {
            match ordered(a.1, b.1, "<") {
                Ok(true) => return std::cmp::Ordering::Less,
                Err(e) => error = Some(e),
                Ok(false) => {}
            }
        }
        std::cmp::Ordering::Equal
    });
    if let Some(error) = error { return Err(error) }
    let mut stages = Map::new();
    for (name, raw) in times {
        let at = numeric(raw)?;
        let time = at.iso()?;
        let submitted = rows.get("submitted").map_or_else(|| required_time(f.created).map(Num::F), numeric)?;
        let since_submitted_s = match at.sub(submitted) {
            Num::F(f) => Num::F(round_n(f, 3)),
            n => n,
        };
        stages.insert(name.clone(), json!({"at":time,"since_submitted_s":since_submitted_s}));
    }
    Ok(stages)
}
// ``last_build`` while the fleet waits on (or was stopped by) the shared image
// build of one of its tags: that build's status, times and readable error. The
// fleet's own build record only exists once every image is built, so a fleet
// whose image build failed would otherwise show ``last_build: null``.
pub fn image_build_timing(c: &Node, f: &FleetView) -> Result<Value> {
    let tags = (|| {
        let spec = item(&f.spec, "spec")?;
        c.resolve_tags(spec)
    })();
    let tags = match tags {
        Err(e) if e.is_control() || matches!(&e,Error::Dependency(p) if p.is(Kind::Io)) => {
            return Ok(Value::Null)
        }
        v => v?,
    };
    let mut chosen = None;
    for (image, tag) in tags {
        if let Some(row) = c.build_row(&tag)? {
            if row.phase != BuildPhase::Built && (chosen.is_none() || row.phase == BuildPhase::Failed) {
                chosen = Some((image, row));
            }
        }
    }
    let Some((image, build)) = chosen else { return Ok(Value::Null) };
    let times = c.build_times(&build)?;
    let start = times.started_at.filter(|t| t.is_finite() && *t != 0.0).or(times.queued_at.filter(|t| t.is_finite()));
    let end = times.finished_at.filter(|t| *t != 0.0).unwrap_or_else(|| c.c.effects.clock());
    let failed = build.phase == BuildPhase::Failed;
    let own = build.submitted_by.as_deref() == Some(f.name.as_str());
    Ok(json!({"status":if failed {"failed"} else {"incomplete"}, "image":image, "tag":build.tag, "build_status":build.phase,
        "attempts":i128::from(build.attempts) + 1, "started_at":iso(start)?, "total_seconds":null,
        "elapsed_seconds":start.filter(|t| *t != 0.0).map(|t| (end-t).max(0.0)), "phases":[],
        "error":build.error.as_deref().map(|e| nodecore::failures::FAILURES.shared_reason(e, own)),
        "retrying":failed && c.c.effects.buildqueue_redrive_at(build.error.as_deref(), build.attempts, 0.0).is_some()}))
}
// The fleet's build step failed before the driver recorded any timing.
pub fn timings(c: &Node, f: &FleetView) -> Result<Value> {
    let rows = c.operation_rows(&::store::operations::Filter { fleet: Some(&f.name), kinds: &["build", "start", "stop"], ..Default::default() }, ::store::operations::Order::Queued, None)?;
    use nodecore::inspection::{lifecycle_timings, Status, TimingKind};
    let records = lifecycle_timings(&c.c.workspace(&f.workspace), &rows).map_err(crate::api::typed_api_error)?;
    let pick = |kind| -> Result<Value> {
        let Some(timing) = records.iter().find(|r| r.measurement.kind == Some(kind)) else { return Ok(Value::Null) };
        let m = &timing.measurement;
        let mut view = json!({"status":m.status, "started_at":iso(Some(m.started_at))?,
            "total_seconds":m.total_seconds, "elapsed_seconds":timing.elapsed_seconds, "phases":timing.phases});
        if kind == TimingKind::Build && m.status == Some(Status::Failed) {
            view["error"] = json!(m.error.as_deref().map(|e| nodecore::failures::FAILURES.reason(e)));
        }
        Ok(view)
    };
    let mut last = pick(TimingKind::Build)?;
    if !f.stored.as_ref().is_some_and(|stored| stored.prepared != 0) {
        let shared = image_build_timing(c, f)?;
        if nonempty_object(&shared) {
            last = shared
        }
    }
    if last.is_null() {
        let ops=c.operation_rows(&::store::operations::Filter { fleet: Some(&f.name), kinds: &["build"], ..Default::default() }, ::store::operations::Order::Newest, Some(1))?;
        if let Some(op) = ops.first() {
            if matches!(op.status, OperationStatus::Failed | OperationStatus::Retry) {
                last = json!({"status":if op.status == OperationStatus::Failed{"failed"}else{"incomplete"},"started_at":iso(Some(op.created))?,"total_seconds":null,
                "elapsed_seconds":(required_time(op.updated)? - required_time(op.created)?).max(0.0),"phases":[],"attempts":op.attempts,
                "error":op.error.as_deref().map(|e| nodecore::failures::FAILURES.reason(e)),"retrying":op.status == OperationStatus::Retry})
            }
        }
    }
    Ok(
        json!({"last_build":last,"last_start":pick(TimingKind::Start)?,"last_stop":pick(TimingKind::ColdStop)?,"stages":stages(c,f)?}),
    )
}
pub fn h_get_fleet(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &[])?;
    let f = resolve(c, id)?;
    let mut v = summary(c, &f)?;
    v["timings"] = timings(c, &f)?;
    if let Some(held) = c.c.placement(&f.name).map_err(crate::api::from_controller)? {
        v["placement"] = json!({"confirmed":held.confirmed, "epoch":held.epoch});
    }
    let h = c.read_json(&c.c.workspace(&f.workspace).join("health.json"))?;
    if h.is_object() && h["resources"].is_object() {
        let mut r = h["resources"].clone();
        r["observed_at"] = h["at"].clone();
        r["stale"] = (f.phase != Phase::Running
            || subtract(&c.time().into(), h.get("at").unwrap_or(&json!(0)))?
                .to_f64()
                >= 60.)
            .into();
        v["resource_contract"] = r;
    }
    let work = c.c.workspace(&f.workspace);
    let spec = item(&f.spec, "spec")?;
    let agents = field(spec, "agents")?.and_then(|a| Vec::deserialize(a).ok()).unwrap_or_default();
    if let Some(lost) = nodecore::memory_failures::summary(&work, &agents) {
        v["out_of_memory"] = serde_json::to_value(lost).map_err(json_error)?
    }
    // Model calls outstanding with none completing, while it lasts (model_stall).
    if f.phase == Phase::Running {
        if let Some(stall) = nodecore::model_stall::view(&work, c.time()) {
            v["model_stall"] = stall
        }
    }
    // Agents a model provider refused (agent_stops.STATE_FILE records each stop): the
    // tenant sees which agents stopped and the provider's reason.
    if c.c.workspace(&f.workspace).join("runtime/agent-stops.json").is_file() {
        let members: Vec<Value> = array(item(spec, "agents")?)?
            .iter()
            .map(|a| item(a, "id").cloned())
            .collect::<Result<_>>()?;
        let observed = c.observed(&f)?;
        let mut refused = vec![];
        for a in array(field(&observed, "agents")?.unwrap_or(&json!([])))?.iter() {
            let member = field(a, "id")?.is_some_and(|id| members.contains(id));
            let stop = or_empty(field(a, "stop")?.unwrap_or(&Value::Null));
            if member && field(stop, "cause")?.is_some_and(|c| c == "model_provider") {
                refused.push(json!({"agent":item(a, "id")?,"state":item(a, "state")?,"reason":item(item(a, "stop")?, "error")?}));
            }
        }
        if !refused.is_empty() {
            v["model_provider_refusals"] = Value::Array(refused)
        }
    }
    Ok((200, v))
}
pub const BUILD_LOG_TAIL: i64 = 65536;
pub const BUILD_LOG_MAX: i64 = 1024 * 1024;
// ``(text, size, truncated)`` of a file's last ``limit`` bytes, progress rows
// (curl/apt progress bars, carriage-return redraws) removed.
pub fn tail(
    path: &Path,
    limit: usize,
    visible: impl FnOnce(&str) -> Result<Vec<String>>,
) -> Result<(Option<String>, u64, bool)> {
    use std::io::{Read, Seek};
    let read = || -> std::io::Result<(u64, Vec<u8>)> {
        let mut file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        file.seek(std::io::SeekFrom::Start(size.saturating_sub(limit as u64)))?;
        let mut bytes = Vec::with_capacity(limit.min(1 << 20));
        file.take(limit as u64).read_to_end(&mut bytes)?;
        Ok((size, bytes))
    };
    let (size, bytes) = match read() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, 0, false)),
        r => r.map_err(|e| Error::from(resources::Error::from(kernel::Error::os(&e, Some(path)))))?,
    };
    let lines = visible(&String::from_utf8_lossy(&bytes))?;
    let mut text = lines.join("\n");
    if !lines.is_empty() {
        text.push('\n')
    }
    Ok((Some(text), size, size > limit as u64))
}
// The image build log of each image the fleet uses: the setup script's output
// (setup.log, progress rows removed) and the build's readable failure reasons
// (failures.log), from the shared content-addressed build of that image.
//
// ``submitted_by`` says whom the latest attempt ran for (a fleet id, or
// ``request:<node request id>``) and ``built_at`` when the image was stored:
// the control plane shows log and reasons only to that attempt's org.
pub fn h_build_log(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &["image", "tail_bytes"])?;
    let f = resolve(c, id)?;
    let limit = int_param(p, "tail_bytes", BUILD_LOG_TAIL, 1, BUILD_LOG_MAX)? as usize;
    let spec = item(&f.spec, "spec")?;
    let images = item(spec, "images")?;
    let wanted = p.get("image").map(String::as_str);
    let fields = mapping(images)?;
    if wanted.is_some_and(|name| !fields.contains_key(name)) {
        return Err(not_found("the fleet has no such image"));
    }
    let tags = c.resolve_tags(spec)?;
    let mut items = Vec::new();
    let names: BTreeSet<_> = fields.keys().map(String::as_str).collect();
    for name in names.into_iter().filter(|name| wanted.is_none_or(|w| w == *name)) {
        let tag = tags.get(name).ok_or_else(|| resources::Error::invalid(format!("missing field {name:?}")))?;
        let found = c.build_row(tag)?;
        let stored = c.image_get(tag)?;
        let (status, submitter) = match &found {
            Some(row) => (Some(row.phase), row.submitted_by.as_deref()),
            None => (stored.as_ref().map(|_| BuildPhase::Built), stored.as_ref().and_then(|r| r.built_by.as_deref())),
        };
        let error = found.as_ref().and_then(|r| r.error.as_deref()).filter(|e| !e.is_empty());
        let built_at = stored.as_ref().and_then(|r| r.at).or_else(|| found.as_ref().map(|r| r.updated));
        let work = c.root().join(controller::orchestration::builds::workspace(tag));
        let (setup, size, truncated) = tail(&work.join("images/image/setup.log"), limit, |s| {
            Ok(nodecore::failures::visible_lines(s))
        })?;
        let (reasons, _, _) = tail(&work.join("failures.log"), limit, |s| Ok(nodecore::failures::visible_lines(s)))?;
        items.push(json!({"image":name,"tag":tag,"status":status,"error":error.map(|e| nodecore::failures::FAILURES.reason(e)),
            "setup":field(item(images,name)?,"setup")?.is_some(),"log":setup,"log_size":size,"truncated":truncated,"failures":reasons,"submitted_by":submitter,
            "built_at":iso(built_at)?}))
    }
    Ok((
        200,
        json!({"fleet_id":fleet_id(&f.name, Some(&f.uid))?,"items":items}),
    ))
}
// Receipts retain private physical evidence in the node, never in API replies.
pub fn public_result(v: &Value) -> Result<Value> {
    if let Some(a) = v.as_array() {
        return Ok(Value::Array(
            a.iter().map(public_result).collect::<Result<Vec<_>>>()?,
        ));
    }
    let Some(d) = v.as_object() else {
        return Ok(v.clone());
    };
    let mut out = json!({});
    for (k, v) in d {
        match k.as_str() {
            "execution_receipt" => {
                let mut r = json!({});
                for field in ["version", "operation_id", "action", "input_digest", "at"] {
                    if v.get(field).is_some() {
                        r[field] = item(v, field)?.clone();
                    }
                }
                if v.get("permission").is_some_and(Value::is_object) {
                    r["control_epoch"] = v["permission"]["epoch"].clone()
                }
                out[k] = r
            }
            "permission" | "workspace" | "timing_path" => {}
            _ => out[k] = public_result(v)?,
        }
    }
    Ok(out)
}
pub(super) fn acknowledgment(c: &Node, f: &FleetView, row: &requests::Request, status: OperationStatus) -> Result<Value> {
    let target = request_target(row)?;
    let control = f.control.as_ref();
    let epoch = target.control_epoch.as_ref();
    let seq = target.control_sequence.as_ref();
    let superseded = match (epoch, control) {
        (Some(epoch), Some(control)) => {
            let current = control.epoch.ok_or_else(|| resources::Error::invalid("expected a number, got null"))?;
            Num::I(current) > Num::from_number(epoch)?
        }
        (Some(epoch), None) => { Num::from_number(epoch)?; false }
        (None, _) => false,
    };
    let managed = control.and_then(|c| c.mode.as_deref()) == Some("managed");
    let constraints = control.map(|c| &c.constraints);
    let k = row.kind.as_str();
    let config = k == "extend";
    let mut verified = status == OperationStatus::Done && !superseded && !config && managed;
    if k == "stop" && verified {
        verified = execution_evidence(c, f)?.retired
    }
    let disp = if superseded {
        "superseded"
    } else if status == OperationStatus::Done && config {
        "configuration_applied"
    } else if verified {
        "verified"
    } else if status == OperationStatus::Failed {
        "failed"
    } else if status != OperationStatus::Done && constraints.is_some_and(nonempty_array) {
        "blocked"
    } else if status == OperationStatus::Done {
        "unverified"
    } else {
        "pending"
    };
    Ok(
        json!({"control_epoch":epoch,"control_sequence":seq,"disposition":disp,
        "acknowledgment":{"accepted":target.accepted || row.status != RequestStatus::Applying,"recorded":seq.is_some(),
            "enforced":managed && seq.map(Num::from_number).transpose()?.is_some_and(|n| Num::I(control.map_or(0, |c| c.enforced_sequence)) >= n),"effect_verified":verified},
        "blocking_causes":constraints.cloned().unwrap_or_else(||json!([])),"completion_kind":if config{"configuration"}else{"execution"}}),
    )
}
pub(super) fn operation_view(f: &FleetView, row: &requests::Request, state: State) -> Result<Value> {
    Ok(json!({
        "operation_id": row.request_id,
        "op": row.kind,
        "fleet_id": fleet_id(&f.name, Some(&f.uid))?,
        "status": state.status,
        "result": public_result(&state.result)?,
        "error": ({
            let spec = inner_spec(f)?;
            (!state.error.is_null()).then(|| nodecore::failures::FAILURES.reason_for(&display_value(&state.error), Some(spec), None))
        }),
        "created_at": iso(Some(row.created))?,
    }))
}

// A stop intent can already be committed while the request row says applying.
pub(super) fn stop_applying_view(c: &Node, f: &FleetView, row: &requests::Request) -> Result<Value> {
    let id = &row.request_id;
    let state = if requested_stop(f)? {
        let target = OperationTarget { generation: Some(f.generation.into()), ..OperationTarget::default() };
        let fleet = row.fleet.as_deref().unwrap_or_default();
        let s = operation_state(c, &row.kind, &fleet, &target)?;
        if !apply_in_flight(c, id) {
            c.write_lock(|| adopt_stop_intent(c, id, &fleet))?;
        }
        s
    } else if apply_in_flight(c, id) {
        state(OperationStatus::Pending)
    } else {
        state(OperationStatus::Running)
    };
    operation_view(f, row, state)
}

pub fn h_get_operation(c: &Node, p: &Params, id: &str, rid: &str) -> JsonReply {
    params(p, &[])?;
    let f = resolve(c, id)?;
    let name = f.name.as_str();
    let unknown = || not_found("unknown operation");
    let mut row = c.request_of_fleet(rid, name)?.ok_or_else(unknown)?;
    if row.status == RequestStatus::Applying && request_target(&row)?.accepted && !apply_in_flight(c, rid) {
        idempotent_claim(c, rid, row.fleet.as_deref(), &row.kind, &row.body_sha256, None)?;
        c.c.publish(&[name]).map_err(crate::api::from_controller)?;
        row = c.request(rid)?.ok_or_else(unknown)?;
    }
    if row.status == RequestStatus::Applying && row.kind == "stop" {
        return Ok((200, stop_applying_view(c, &f, &row)?));
    }
    let s = if row.status == RequestStatus::Applying {
        state(OperationStatus::Running)
    } else {
        let s = request_operation_state(&row, c)?;
        let finished = match s.status { OperationStatus::Done => Some(RequestStatus::Done), OperationStatus::Failed => Some(RequestStatus::Failed), _ => None };
        if let Some(status) = finished.filter(|_| !matches!(row.status, RequestStatus::Done | RequestStatus::Failed)) {
            let mut stored = response_or_empty(&row)?;
            mapping(&stored)?;
            stored["result"] = s.result.clone();
            c.request_finish(rid, Some(RequestStatus::Recorded), &RequestOutcome { status, response: &encode_json(&stored)?, target: None, error: Some(s.error.as_str()) })?;
        }
        s
    };
    let status = s.status.clone();
    let mut v = operation_view(&f, &row, s)?;
    update_dict(&mut v, acknowledgment(c, &f, &row, status)?)?;
    Ok((200, v))
}

pub fn h_messages(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &["limit", "channel", "cursor", "q", "summary"])?;
    let limit = int_param(p, "limit", 25, 1, 200)?;
    let channel = p.get("channel");
    if channel.is_some_and(|s| s.chars().count() > 128) {
        return Err(bad("invalid channel filter"));
    }
    let cursor = p.get("cursor").filter(|s| !s.is_empty())
        .map(|s| nodecore::message_view::Cursor::parse(s)).transpose().map_err(|_| bad("invalid message cursor"))?;
    let q = p.get("q").cloned().unwrap_or_default();
    if q.chars().count() > 256 {
        return Err(bad("message search must be at most 256 characters"));
    }
    let query = nodecore::message_view::Query { limit: Some(limit as usize), channel: channel.cloned(),
        cursor, q, summary: int_param(p, "summary", 0, 0, 1)? != 0 };
    let f = resolve(c, id)?;
    let w = c.c.workspace(&f.workspace);
    let agents = item(item(&f.spec, "spec")?, "agents")?;
    let ids = array(agents)?.iter().map(|a| item(a, "id").map(display_value)).collect::<Result<Vec<_>>>()?;
    let mut agents: Vec<nodecore::message_view::Agent> = Deserialize::deserialize(agents)
        .map_err(|e: serde_json::Error| crate::api::api_error(kernel::Error::from(e).into()))?;
    let hub = harness::harness::channel_hub(&ids);
    if std::fs::metadata(kernel::run_layout::file(&w, &hub, "journal.jsonl")).is_ok_and(|m| m.is_file()) {
        agents.insert(0, nodecore::message_view::Agent { id: hub, app: Some("channel-hub".into()) });
    }
    let snapshot = nodecore::message_view::snapshot(kernel::clock::wall_time(), &w, &agents, &query, nodecore::message_view::BUDGET)
        .map_err(|e| crate::api::api_error(e.into()))?;
    Ok((200, serde_json::to_value(snapshot).map_err(json_error)?))
}
use crate::outbox_read::OutboxFailure;
pub(super) fn outbox_error(e: OutboxFailure) -> Error {
    match e {
        OutboxFailure::Other(e) => crate::api::api_error(e.into()),
        OutboxFailure::Outbox(e) => {
            let code = match e.code.as_str() {
                "bad_request" => Code::BadRequest,
                "rate_limited" => Code::RateLimited,
                _ => Code::Outbox(e.code),
            };
            let details = match e.retry_after_s {
                Value::Null => ErrorDetails::Empty {},
                retry_after_s => ErrorDetails::Retry { retry_after_s },
            };
            api_error(code, e.message, details)
        }
    }
}
pub(super) static OUTBOX_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(8);
pub(super) struct WaitPermit;
impl Drop for WaitPermit {
    fn drop(&mut self) {
        OUTBOX_WAITERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
pub fn h_outbox(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(
        p,
        &["after", "limit", "agent", "kind", "reply_to", "wait_s"],
    )?;
    let after = int_param(p, "after", 0, 0, 1 << 62)?;
    let limit = int_param(p, "limit", 100, 1, 1000)?;
    let wait = int_param(p, "wait_s", 0, 0, 20)?;
    let f = resolve(c, id)?;
    let index = crate::outbox_read::index_for(&c.c.workspace(&f.workspace).join("outbox"));
    use std::sync::atomic::Ordering::SeqCst;
    let permit = (wait > 0
        && OUTBOX_WAITERS
            .try_update(SeqCst, SeqCst, |v| v.checked_sub(1))
            .is_ok())
    .then_some(())
    .map(|_| WaitPermit);
    Ok((
        200,
        crate::outbox_read::page(
            &index,
            after,
            limit,
            &json!(p.get("agent")),
            &json!(p.get("kind")),
            &json!(p.get("reply_to")),
            if permit.is_some() { wait } else { 0 },
        )
        .map_err(outbox_error)?,
    ))
}
pub fn h_outbox_request(c: &Node, p: &Params, id: &str, rid: &str) -> JsonReply {
    params(p, &["limit"])?;
    let limit = int_param(p, "limit", 1000, 1, 4096)?;
    let f = resolve(c, id)?;
    let index = crate::outbox_read::index_for(&c.c.workspace(&f.workspace).join("outbox"));
    let empty = json!([]);
    let agents =
        array(field(item(&f.spec, "spec")?, "agents")?.unwrap_or(&empty))?
            .iter()
            .map(|v| item(v, "id").cloned())
            .collect::<Result<Vec<_>>>()?;
    let view = crate::outbox_read::collect(&index, rid, &agents, limit)
        .map_err(outbox_error)?;
    if item(&view, "request")?.is_null() {
        return Err(not_found("no such request in this fleet's outbox"));
    }
    Ok((200, view))
}
pub fn h_agents(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &["cursor", "limit", "state", "q", "light"])?;
    let light = int_param(p, "light", 0, 0, 1)? != 0;
    let selected = p.get("state").map(String::as_str).unwrap_or("");
    let q = p.get("q").map(String::as_str).unwrap_or("");
    if q.chars().count() > 256 || selected.chars().count() > 40 {
        return Err(bad("agent filter is too long"));
    }
    let f = resolve(c, id)?;
    let spec = item(&f.spec, "spec")?;
    let agents = item(spec, "agents")?;
    let observed = serde_json::from_value(c.observed(&f)?).unwrap_or_default();
    let empty = json!({});
    let model = field(spec, "model")?.unwrap_or(&empty);
    let profile = field(model, "profile")?.map_or(Some("default"), Value::as_str);
    let agents: Vec<nodecore::agent_overview::Agent> = serde::Deserialize::deserialize(agents)
        .map_err(|e: serde_json::Error| crate::api::api_error(kernel::Error::from(e).into()))?;
    let (mut rows, summary) = nodecore::agent_overview::overview(&nodecore::failures::FAILURES, kernel::clock::wall_time(),
        &agents, &observed, f.phase == Phase::Running, profile).map_err(|e| crate::api::api_error(e.into()))?;
    if !selected.is_empty() {
        rows.retain(|r| if selected == "attention" { !r.attention.is_empty() } else { r.category == selected });
    }
    if !q.is_empty() {
        let q = q.to_lowercase();
        rows.retain(|r| format!("{} {} {} {}", r.agent_id, r.vm.as_deref().unwrap_or_default(), r.app,
            r.model.as_deref().unwrap_or_default()).to_lowercase().contains(&q));
    }
    let count = rows.len();
    let (start, end, cursor) = page(p, count as i64)?;
    let work = c.c.workspace(&f.workspace);
    let mut items = vec![];
    let mut dirs = None;
    for row in rows.into_iter().take(end as usize).skip(start as usize) {
        let mut view = json!(row);
        if !light {
            let dir = dirs.get_or_insert_with(|| kernel::run_layout::Dirs::of(&work)).get(&row.agent_id);
            let parts = dir.split('/').chain(["trace.jsonl"]).collect::<Vec<_>>();
            let trace = nodecore::inspection::read_tail_json(&work, &parts, 16 * 1024).map_err(crate::api::typed_api_error)?;
            let find_trace = |kind: &str| -> Result<Option<&Value>> {
                for event in trace.iter().rev() {
                    if get(event, "t")? == kind {
                        return Ok(Some(event));
                    }
                }
                Ok(None)
            };
            let render = find_trace("render")?;
            let last = trace.last();
            let at = &row.last_activity_ms;
            let tool = |v: &Value| {
                if nonempty_text(&v["tool"]) {
                    v["tool"].clone()
                } else {
                    v["name"].clone()
                }
            };
            view["current_tool"] = if is_tool_activity(&row.state) {
                last.filter(|e| e["t"] == "tool")
                    .map(tool)
                    .unwrap_or_default()
            } else {
                Value::Null
            };
            view["last_turn_at"] = if num(at).is_some_and(|n| n > Num::I(0)) {
                numeric(at)?.div(Num::I(1000))?.iso()?.into()
            } else {
                Value::Null
            };
            view["last_tool"] = find_trace("tool")?.map(tool).unwrap_or_default();
            view["prompt_tokens"] = render
                .map(|r| r["prompt_tokens"].clone())
                .unwrap_or_default();
        }
        items.push(view)
    }
    Ok((
        200,
        json!({"items":items,"next_cursor":cursor,"filtered_count":count,"summary":summary}),
    ))
}
pub(super) fn reserved(vm: &Value) -> Result<nodecore::utilization::Reserved> {
    use multiplet_spec::fleet::{vcpu_of, quota_of, limit_of, memory_limit_of};
    let memory = item(vm, "memoryMiB")?;
    let invalid = |e: serde_json::Error| crate::api::api_error(kernel::Error::from(e).into());
    Ok(nodecore::utilization::Reserved {
        vcpu: kernel::lenient::int(vcpu_of(vm)).map_err(invalid)?,
        quota: f64::deserialize(quota_of(vm)).map_err(invalid)?,
        cpu_limit: f64::deserialize(limit_of(vm)).map_err(invalid)?,
        memory: kernel::lenient::int(memory).map_err(invalid)?,
        memory_limit: kernel::lenient::int(memory_limit_of(vm)).map_err(invalid)?,
    })
}
pub(super) fn inner_spec(f: &FleetView) -> Result<&Value> {
    item(&f.spec, "spec")
}
pub fn fleet_utilization(c: &Node, f: &FleetView, window: i64, now: f64) -> Result<Value> {
    let work = c.c.workspace(&f.workspace);
    let samples = nodecore::utilization::read(&work, window as f64);
    let mut reservations = Vec::new();
    for vm in item(inner_spec(f)?, "vms")?.as_array().into_iter().flatten() {
        let reservation = reserved(vm)?;
        reservations.push((vm["id"].as_str().unwrap_or_default().to_owned(), reservation));
    }
    let Some(view) = nodecore::utilization::fleet_utilization(&reservations, &samples, window as f64, now)
        .map_err(|e| crate::api::api_error(e.into()))? else { return Ok(Value::Null) };
    let mut result = json!(view);
    result["as_of"] = iso(Some(view.as_of))?.into();
    Ok(result)
}

pub(super) struct VmSample {
    pub(super) alive: bool,
    pub(super) used_mib: Option<f64>,
    pub(super) quota_pct: Option<f64>,
    pub(super) memory: Value,
}

pub fn vm_memory(vm: &Value, used: &Value, burst: &Value) -> Result<Value> {
    let limit = multiplet_spec::fleet::memory_limit_of(vm);
    let guarantee = item(vm, "memoryMiB")?;
    let can = ordered(&limit, guarantee, ">")?;
    Ok(
        json!({"guarantee_mib":guarantee,"limit_mib":limit,"preemptible":can,"used_mib":used,
        "ballooned_mib":if nonempty_object(burst){get(burst,"balloon_actual_mib")?.clone()}else if can{0.into()}else{Value::Null},
        "preemptions":burst.get("preemptions").cloned().unwrap_or(0.into()),"reclaims":burst.get("reclaims").cloned().unwrap_or(0.into())}),
    )
}
pub(super) fn fresh_vms(c: &Node, f: &FleetView) -> Result<HashMap<String, VmSample>> {
    let mut samples = HashMap::new();
    if f.phase != Phase::Running { return Ok(samples) }
    let h = c.read_json(&c.c.workspace(&f.workspace).join("health.json"))?;
    if !h.is_object() || !(c.time() - get_num(&h, "at", Num::I(0))?.to_f64() < 60.0) { return Ok(samples) }
    for row in array(h.get("vms").unwrap_or(&json!([])))? {
        let Some(id) = row["id"].as_str() else { continue };
        samples.insert(id.to_owned(), VmSample {
            alive: row["process_alive"].as_bool() == Some(true),
            used_mib: num(&row["memory_current_bytes"]).map(|n| round_n(n.to_f64() / 1048576.0, 1)),
            quota_pct: num(&row["cpu_quota_utilization_pct"]).map(Num::to_f64), memory: row["memory"].clone(),
        });
    }
    Ok(samples)
}


pub fn h_vms(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &["cursor", "limit", "window_s"])?;
    let window = int_param(p, "window_s", 300, 10, 86400)?;
    let f = resolve(c, id)?;
    let spec = inner_spec(&f)?;
    let raw_vms = item(spec, "vms")?;
    let (start, end, cursor) = page(p, array(raw_vms)?.len() as i64)?;
    let work = c.c.workspace(&f.workspace);
    let samples = nodecore::utilization::read(&work, window as f64);
    let running = f.phase == Phase::Running;
    let latest = fresh_vms(c, &f)?;
    let mut quotas = HashMap::new();
    for vm in array(raw_vms)? {
        quotas.insert(text(item(vm, "id")?)?, num(&multiplet_spec::fleet::quota_of(vm)));
    }
    let mut bound: HashMap<&str, u64> = HashMap::new();
    for a in array(item(spec, "agents")?)?.iter() {
        if let Some(vm) = item(a, "vm")?.as_str() {
            *bound.entry(vm).or_default() += 1;
        }
    }
    let mut items = vec![];
    for vm in array(raw_vms)?
        .iter()
        .take(end as usize)
        .skip(start as usize)
    {
        let id = item(vm, "id")?;
        let vm_id = text(id)?;
        let sample = latest.get(vm_id);
        let failure = f.recovery.as_ref().and_then(|recovery| recovery.components.iter()
            .find(|component| component.vm.as_deref() == Some(vm_id)));
        let burst = sample.map_or(&Value::Null, |s| &s.memory);
        let vm_rec = running
            .then(|| resources::vms::record::read(&work, vm_id).ok())
            .flatten();
        let is_sleeping = vm_rec.as_ref().is_some_and(|r| r.is_sleeping());
        let is_alive = vm_rec.as_ref().is_some_and(|r| r.alive());
        let state = match (running, failure, sample) {
            (false, _, _) => "stopped",
            (_, Some(component), _) => match &component.status {
                None => return Err(resources::Error::invalid("missing field \"status\"").into()),
                Some(nodecore::recovery::RecoveryStatus::Failed) => "failed",
                Some(_) => "recovering",
            },
            _ if is_sleeping => "sleeping",
            _ if is_alive => "running",
            (_, _, Some(s)) if s.alive => "running",
            (_, _, Some(_)) if burst["preempting"].as_bool() == Some(true) => "preempting",
            (_, _, Some(_)) => "exited",
            _ => "unknown",
        };
        let quota = multiplet_spec::fleet::quota_of(vm);
        let mem = sample.and_then(|s| s.used_mib);
        let cpu = sample.and_then(|s| s.quota_pct).zip(quotas.get(vm_id).copied().flatten().filter(|n| *n != Num::I(0)))
            .map(|(pct, quota)| round_n(pct / 100.0 * quota.to_f64(), 3));
        let mut v = json!({"vm_id":id,"image":item(vm,"image")?,"ports":field(item(vm,"network")?,"ports")?.cloned().unwrap_or_else(||json!([])),"state":state});
        if let Some(reason) = vm_rec.as_ref().and_then(|r| r.sleep_blocked_reason.as_deref()) {
            v["sleep_blocked_reason"] = reason.into();
        }
        if let Some(component) = failure {
            v["recovery"] = nodecore::failures::FAILURES.public(&json!(component))
        }
        v["memory_mib"] = item(vm, "memoryMiB")?.clone();
        v["cpu"] = quota;
        v["vcpu"] = multiplet_spec::fleet::vcpu_of(vm);
        v["agents"] = bound.get(vm_id).copied().unwrap_or_default().into();
        v["used"] = json!({"memory_mib":mem,"cpu":cpu});
        v["memory"] = vm_memory(vm, &json!(mem), burst)?;
        v["utilization"] = json!(nodecore::utilization::vm_utilization(vm_id, &samples, window as f64, &reserved(vm)?));
        items.push(v)
    }
    Ok((200, json!({"items":items,"next_cursor":cursor})))
}
pub fn fleet_memory(c: &Node, f: &FleetView) -> Result<Value> {
    let raw_vms = item(inner_spec(f)?, "vms")?;
    let samples = fresh_vms(c, f)?;
    let vms = array(raw_vms)?;
    let mut counts = [Num::I(0), Num::I(0), Num::I(0)];
    for vm in vms.iter() {
        let id = item(vm, "id")?;
        if let Some(sample) = samples.get(text(id)?) {
            for (total, key) in counts.iter_mut().zip(["balloon_actual_mib", "preemptions", "reclaims"]) {
                if sample.memory[key].as_f64().is_some_and(|n| n != 0.0) {
                    *total = total.add(numeric(&sample.memory[key])?);
                }
            }
        }
    }
    let guarantee = sum_values(vms.iter().map(|v| item(v, "memoryMiB").cloned()))?;
    let limit = sum_values(vms.iter().map(|v| Ok(multiplet_spec::fleet::memory_limit_of(v))))?;
    let mut preemptible = 0;
    for vm in vms.iter() {
        if ordered(&multiplet_spec::fleet::memory_limit_of(vm), item(vm, "memoryMiB")?, ">")? {
            preemptible += 1
        }
    }
    Ok(
        json!({"guarantee_mib":guarantee.value(),"limit_mib":limit.value(),"preemptible_vms":preemptible,"ballooned_mib":counts[0].value(),"preemptions":counts[1].value(),"reclaims":counts[2].value()}),
    )
}

pub fn percentile(sorted: &mut [f64], q: f64) -> Result<Option<f64>> {
    if sorted.is_empty() { return Ok(None) }
    sorted.sort_by(f64::total_cmp);
    let last = sorted.len() - 1;
    let index = Num::F(last as f64 * q).trunc()?.min(Num::I(last as i64));
    let Num::I(index) = index else { return Err(resources::Error::other("integer out of range").into()) };
    let at = if index < 0 { sorted.len().checked_add_signed(index as isize) } else { Some(index as usize) };
    at.and_then(|at| sorted.get(at)).copied().map(Some)
        .ok_or_else(|| resources::Error::other("quantile index out of range").into())
}

pub(super) fn work_usage(c: &Node, f: &FleetView) -> Option<multiplet_meter::effects::fold::WorkUsage> {
    use multiplet_meter::{effects::capture, execution_meter};
    let work = c.c.workspace(&f.workspace);
    let root = execution_meter::root_of(&work);
    let key = capture::fleet_key(&root, &work).ok()?;
    execution_meter::fleet_projection(&root, &key).ok()?.snapshot().works.get(&key).cloned()
}

pub(super) fn vm_usage(work: &multiplet_meter::effects::fold::WorkUsage, since: f64) -> Result<Value> {
    let ticks = work.recent.iter().filter(|tick| tick.at >= since);
    let mut mem: Vec<_> = ticks.clone().map(|t| t.memory_mib).collect();
    let mut cpu: Vec<_> = ticks.filter_map(|t| t.cpu_cores).collect();
    let memory_p50 = percentile(&mut mem, 0.5)?;
    let cpu_p50 = percentile(&mut cpu, 0.5)?;
    Ok(json!({"memory_mib_p50":memory_p50,"memory_mib_max":mem.last(),
        "cpu_p50":cpu_p50,"cpu_max":cpu.last(),"samples":mem.len()}))
}
pub(super) type TokenHistory = std::collections::HashMap<String, Vec<(Num, Num)>>;
pub(super) static TOKEN_SAMPLES: LazyLock<Mutex<TokenHistory>> = LazyLock::new(Mutex::default);
pub struct ModelActivity {
    pub(super) at: Option<Num>,
    pub(super) agents: Vec<nodecore::agent_overview::Sample>,
    pub(super) counts: AgentCounts,
    pub(super) stall: Option<Value>,
}

impl ModelActivity {
    pub fn read(mut observed: Value) -> Result<Self> {
        let mut agents = Vec::new();
        let mut counts = AgentCounts::default();
        if let Some(value) = observed.get_mut("agents").filter(|v| !v.is_null()) {
            let Value::Array(rows) = value.take() else { return Err(resources::Error::invalid("expected a JSON array").into()) };
            for row in rows {
                let agent: nodecore::agent_overview::Sample = if row.is_object() {
                    serde_json::from_value(row).map_err(json_error)?
                } else { Default::default() };
                let count = match nodecore::fleet_stats::canonical(agent.state.as_deref().unwrap_or_default()) {
                    "in_model" => &mut counts.model,
                    "queued_for_admission" => &mut counts.queued_for_model,
                    "tool" => &mut counts.tool,
                    "wait" => &mut counts.waiting,
                    "stopped" => &mut counts.stopped,
                    "failed" => &mut counts.failed,
                    _ => &mut counts.other,
                };
                *count += 1;
                agents.push(agent);
            }
        }
        let queued = &observed["model_queued"];
        let queued = if positive_int(queued) || queued.as_bool() == Some(true) { numeric(queued)? } else { Num::I(0) };
        let moved = queued.min(Num::I(counts.model as i64)).to_f64() as u64;
        counts.model -= moved;
        counts.queued_for_model += moved;
        Ok(Self { at: num(&observed["at"]), agents, counts,
            stall: observed.get("model_stall").filter(|s| s.is_object()).cloned() })
    }

    pub fn output_rate(&self, uid: &str, window: i64) -> Result<Option<f64>> {
        let Some(at) = self.at.filter(|_| !self.agents.is_empty()) else { return Ok(None) };
        let total = self.agents.iter().try_fold(Num::I(0), |sum, a| {
            if a.generated_tokens.is_null() { Ok(sum) } else { numeric(&a.generated_tokens).map(|n| sum.add(n)) }
        })?;
        let first = {
            let mut all = TOKEN_SAMPLES.lock().unwrap();
            let samples = all.entry(uid.to_owned()).or_default();
            if samples.last().is_some_and(|(_, n)| total < *n) {
                samples.clear()
            }
            if samples.last().is_none_or(|(t, _)| at > *t) {
                samples.push((at, total))
            }
            let min = at.sub(Num::I(window.max(60)));
            samples.retain(|(t, _)| t >= &min);
            if samples.len() > 1000 {
                samples.drain(..samples.len() - 1000);
            }
            samples
                .iter()
                .find(|(t, _)| t >= &at.sub(Num::I(window)))
                .cloned()
        };
        let Some((time, n)) = first else {
            return Ok(None);
        };
        let dt = at.sub(time);
        if dt <= Num::I(0) {
            return Ok(None);
        }
        Ok(Some(round_n(total.sub(n).to_f64() / dt.to_f64(), 2)))
    }
}
#[derive(Default, Serialize)]
pub(super) struct AgentCounts {
    pub(super) model: u64,
    pub(super) queued_for_model: u64,
    pub(super) tool: u64,
    pub(super) waiting: u64,
    pub(super) folding: Option<u64>,
    pub(super) stopped: u64,
    pub(super) failed: u64,
    pub(super) other: u64,
}
// Per named model of a hybrid fleet: its agents and their observed turns and
// generated tokens (cumulative, from the harness observation).
pub(super) fn profile_usage(c: &Node, f: &FleetView, observed: &ModelActivity) -> Result<Value> {
    let spec = inner_spec(f)?;
    let seen: HashMap<_, _> = observed.agents.iter().filter_map(|a| Some((a.id.as_deref()?, a))).collect();
    #[derive(Serialize)]
    struct ProfileUsage {
        agents: u64,
        turns: i64,
        generated_tokens: i64,
    }
    let mut out = BTreeMap::new();
    for name in multiplet_spec::fleet::profiles_of(spec) {
        out.insert(text(&name)?.to_owned(), ProfileUsage {
            agents: 0, turns: 0, generated_tokens: 0,
        });
    }
    for agent in array(item(spec, "agents")?)? {
        let name = c.profile_of(spec, agent)?;
        let entry = out.get_mut(&name)
            .ok_or_else(|| resources::Error::invalid(format!("missing model {name:?}")))?;
        entry.agents += 1;
        let id = text(item(agent, "id")?)?;
        if let Some(sample) = seen.get(id) {
            let overflow = || resources::Error::other("integer out of range");
            if let Some(Num::I(n)) = num(&sample.turns) {
                entry.turns = entry.turns.checked_add(n).ok_or_else(overflow)?;
            }
            if let Some(Num::I(n)) = num(&sample.generated_tokens) {
                entry.generated_tokens = entry.generated_tokens.checked_add(n).ok_or_else(overflow)?;
            }
        }
    }
    serde_json::to_value(out).map_err(json_error)
}
pub fn metrics(c: &Node, f: &FleetView, window: i64) -> JsonReply {
    use multiplet_meter::effects::fold::{quantile_ms, ToolTotals};
    let now = c.time();
    let observed = ModelActivity::read(c.observed(f)?)?;
    // Model calls and tool calls: the L2 fold's, over every agent.
    let work = work_usage(c, f).unwrap_or_default();
    let mut totals = std::collections::BTreeMap::<&str, ToolTotals>::new();
    for (name, t) in work.agents.values().flat_map(|a| a.tools.iter()) {
        let e = totals.entry(name).or_default();
        (e.calls, e.duration_ns, e.timeouts) = (e.calls + t.calls, e.duration_ns + t.duration_ns, e.timeouts + t.timeouts);
        e.duration_ns_max = e.duration_ns_max.max(t.duration_ns_max);
    }
    let mut tools = json!({});
    for (k, t) in totals {
        let s = t.summary();
        tools[k] = json!({"calls":t.calls,"mean_s":s.mean_seconds,"max_s":s.max_seconds,"timeouts":t.timeouts});
    }
    let seconds = |ms: Option<f64>| ms.map(|ms| ms / 1000.0);
    let spec = inner_spec(f)?;
    let vms = item(spec, "vms")?;
    let running = f.phase == Phase::Running;
    let mut view = json!({"at":iso(Some(now))?,"window_s":window,"agents":observed.counts});
    let mut model = json!({"output_tokens_per_s":if running { observed.output_rate(&f.uid, window)? } else { None },
        "requests":work.agents.values().map(|a| a.calls.calls).sum::<u64>(),
        "ttft_p50_s":seconds(quantile_ms(&work.ttft_hist, 0.5)),"latency_p95_s":seconds(quantile_ms(&work.latency_hist, 0.95)),
        "admitted_immediately_pct":(work.admissions > 0).then(|| (10000.0 * work.admitted_immediately as f64 / work.admissions as f64).round() / 100.0)});
    if array(item(spec, "agents")?)?
        .iter()
        .any(|a| a.get("model").is_some())
    {
        model["models"] = profile_usage(c, f, &observed)?
    }
    // Seconds the fleet's model calls have been outstanding with none completing (0 while they
    // complete) and that stall itself (nodecore::model_stall; its fleet event is model.stalled).
    let stall = observed.stall;
    model["stalled_s"] = stall.as_ref().and_then(|s| s.get("seconds").cloned()).unwrap_or(json!(0));
    model["stall"] = stall.unwrap_or(Value::Null);
    view["model"] = model;
    let vms = array(vms)?;
    view["vms"] = json!({"allocated":{"memory_mib":sum_values(vms.iter().map(|v|item(v,"memoryMiB").cloned()))?.value(),
        "cpu":sum_values(vms.iter().map(|v|Ok(multiplet_spec::fleet::quota_of(v))))?.value()},"used":vm_usage(&work,now-window as f64)?,"memory":fleet_memory(c,f)?,
        "utilization":fleet_utilization(c,f,window,now)?});
    view["tools"] = tools;
    Ok((200, view))
}
pub(super) type MetricsKey = (String, i64);
pub(super) type CachedMetric = (f64, (u16, Value));
#[derive(Default)]
pub(super) struct MetricsCache {
    pub(super) entries: indexmap::IndexMap<MetricsKey, CachedMetric>,
    pub(super) locks: std::collections::HashMap<MetricsKey, std::sync::Arc<Mutex<()>>>,
}
pub(super) static METRICS_CACHE: LazyLock<Mutex<MetricsCache>> = LazyLock::new(Mutex::default);
/// The metrics cache forgets a fleet: every cached
/// metrics answer of fleet ``uid`` dropped; Conflict while one is being computed.
pub fn forget_metrics(uid: &str) -> Result<()> {
    let mut cache = METRICS_CACHE.lock().unwrap();
    let keys: Vec<MetricsKey> = cache.locks.keys().filter(|k| k.0 == uid).cloned().collect();
    for k in keys {
        if cache.locks[&k].try_lock().is_err() {
            return Err(Error::Conflict("fleet metrics are still being read".into()));
        }
        cache.entries.shift_remove(&k);
        cache.locks.remove(&k);
    }
    TOKEN_SAMPLES.lock().unwrap().remove(uid);
    Ok(())
}
pub(super) fn cached_metrics_in(
    cache: &Mutex<MetricsCache>,
    key: MetricsKey,
    cache_s: f64,
    now: impl Fn() -> Result<f64>,
    compute: impl FnOnce() -> JsonReply,
) -> JsonReply {
    let stale_s = multiplet_config::get().api.metrics_stale_s;
    let (hit, key_lock) = {
        let mut cache = cache.lock().unwrap();
        let hit = cache.entries.get(&key).cloned();
        if let Some((at, v)) = &hit {
            if now()? - at < cache_s {
                return Ok(v.clone());
            }
        }
        (hit, cache.locks.entry(key.clone()).or_default().clone())
    };
    let _guard = match key_lock.try_lock() {
        Ok(g) => g,
        Err(_) => {
            if let Some((at, v)) = hit {
                if now()? - at < stale_s {
                    return Ok(v);
                }
            }
            key_lock.lock().unwrap()
        }
    };
    let hit = cache.lock().unwrap().entries.get(&key).cloned();
    if let Some((at, v)) = hit {
        if now()? - at < cache_s {
            return Ok(v);
        }
    }
    let v = compute()?;
    let mut cache = cache.lock().unwrap();
    cache.entries.insert(key, (now()?, v.clone()));
    // The complete list is built before any entry is deleted: a clock
    // failure during that pass leaves even the earlier stale entries in place.
    let mut expired = std::collections::HashSet::new();
    for (key, (at, _)) in &cache.entries {
        if now()? - at > stale_s.max(10. * cache_s) {
            expired.insert(key.clone());
        }
    }
    cache.entries.retain(|key, _| !expired.contains(key));
    let MetricsCache { entries, locks } = &mut *cache;
    locks.retain(|k, lock| entries.contains_key(k) || std::sync::Arc::strong_count(lock) > 1);
    Ok(v)
}
