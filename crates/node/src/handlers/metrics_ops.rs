use super::*;

pub fn h_metrics(c: &Node, p: &Params, id: &str) -> JsonReply {
    metrics_route(
        p,
        id,
        |id| resolve(c, id),
        multiplet_config::get().api.metrics_cache_s,
        || Ok(c.time()),
        |f, w| metrics(c, f, w),
    )
}
pub(super) fn metrics_route(
    p: &Params,
    id: &str,
    resolve_fleet: impl FnOnce(&str) -> Result<FleetView>,
    cache_s: f64,
    now: impl Fn() -> Result<f64>,
    compute: impl FnOnce(&FleetView, i64) -> JsonReply,
) -> JsonReply {
    metrics_route_in(&METRICS_CACHE, p, id, resolve_fleet, cache_s, now, compute)
}

/// `metrics_route` over `cache` (a test's own: the process-wide one is pruned by every test
/// that computes metrics, with its own clock).
pub(super) fn metrics_route_in(
    cache: &Mutex<MetricsCache>,
    p: &Params,
    id: &str,
    resolve_fleet: impl FnOnce(&str) -> Result<FleetView>,
    cache_s: f64,
    now: impl Fn() -> Result<f64>,
    compute: impl FnOnce(&FleetView, i64) -> JsonReply,
) -> JsonReply {
    params(p, &["window_s"])?;
    let w = int_param(p, "window_s", 300, 10, 86400)?;
    let f = resolve_fleet(id)?;
    let uid = &f.uid;
    cached_metrics_in(cache, (uid.to_owned(), w), cache_s, now, || compute(&f, w))
}

pub const MAX_BATCH: usize = 512;
pub(crate) enum Accepted {
    New(Value, String),
    Replay,
    Error(Error),
}
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar},
    thread,
    time::Duration,
};
#[derive(Default)]
pub(super) struct Slot {
    pub(super) result: Mutex<Option<Result<Option<Value>>>>,
    pub(super) done: Condvar,
}
impl Slot {
    pub(super) fn finish(&self, result: Result<Option<Value>>) {
        let mut value = self.result.lock().unwrap();
        if value.is_none() {
            *value = Some(result);
            self.done.notify_all()
        }
    }
}
#[derive(Default)]
pub(super) struct IntakeState {
    pub(super) queue: VecDeque<(controller::MessageItem, Arc<Slot>)>,
    pub(super) committer: bool,
    pub(super) committing: bool,
}
#[derive(Default)]
pub struct Intake {
    pub(super) state: Mutex<IntakeState>,
    pub(super) cond: Condvar,
}
#[derive(Default)]
pub(super) struct Delivery {
    pub(super) wake: Mutex<bool>,
    pub(super) event: Condvar,
}
#[derive(Default)]
pub(super) struct Workers {
    pub(super) intakes: HashMap<std::ffi::OsString, Arc<Intake>>,
    pub(super) delivery: HashMap<std::ffi::OsString, Arc<Delivery>>,
    pub(super) busy: HashMap<std::ffi::OsString, usize>,
}
pub(super) static WORKERS: LazyLock<Mutex<Workers>> = LazyLock::new(Mutex::default);
pub fn intake(root: &Path) -> Arc<Intake> {
    WORKERS
        .lock()
        .unwrap()
        .intakes
        .entry(root.as_os_str().into())
        .or_default()
        .clone()
}
impl Intake {
    pub(super) fn submit(
        self: &Arc<Self>,
        root: &Path,
        item: controller::MessageItem,
    ) -> Result<Option<Value>> {
        self.submit_with(item, Duration::from_secs_f64(multiplet_config::get().api.message_intake_wait_s), || {
            let root = root.to_path_buf();
            let intake = self.clone();
            thread::Builder::new()
                .name("message-intake".into())
                .spawn(move || intake.run(&root))
                .map(|_| ())
        })
    }
    pub(super) fn submit_with(
        &self,
        item: controller::MessageItem,
        timeout: Duration,
        start: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<Option<Value>> {
        let slot = Arc::new(Slot::default());
        {
            let mut state = self.state.lock().unwrap();
            state.queue.push_back((item, slot.clone()));
            if !state.committer {
                state.committer = true;
                start().map_err(|_| {
                    resources::Error::other("can't start new thread")
                })?;
            }
            self.cond.notify_all();
        }
        let (mut result, _) = slot
            .done
            .wait_timeout_while(slot.result.lock().unwrap(), timeout, |r| r.is_none())
            .unwrap();
        result.take().unwrap_or_else(|| {
            Err(resources::Error::unavailable(
                "the message intake did not answer in time; retry with the same request_id",
            )
            .into())
        })
    }
    pub(super) fn run(&self, root: &Path) {
        self.run_batches(Duration::from_secs_f64(multiplet_config::get().database.batch_thread_idle_s), |items, slots| {
            commit_batch(root, items, slots)
        });
    }
    pub(super) fn run_batches(&self, idle: Duration, mut commit: impl FnMut(&[controller::MessageItem], &[Arc<Slot>]) -> Result<()>) {
        loop {
            let (items, slots): (Vec<_>, Vec<_>) = {
                let (mut s, _) = self
                    .cond
                    .wait_timeout_while(self.state.lock().unwrap(), idle, |s| s.queue.is_empty())
                    .unwrap();
                if s.queue.is_empty() {
                    s.committer = false;
                    return;
                }
                let n = s.queue.len().min(MAX_BATCH);
                s.queue.drain(..n).unzip()
            };
            self.state.lock().unwrap().committing = true;
            let result = commit(&items, &slots);
            self.state.lock().unwrap().committing = false;
            if let Err(e) = result {
                let failed = if matches!(e, Error::Api(_)) {
                    e
                } else {
                    resources::Error::unavailable(format!("message intake failed: {}", e.message()))
                        .into()
                };
                for slot in slots {
                    slot.finish(Err(failed.clone()))
                }
            }
        }
    }
}
pub(super) fn durable(result: Result<()>) -> Result<()> {
    result.map_err(|e| match e {
        Error::Dependency(p) if p.is(Kind::Io) => resources::Error::unavailable(format!(
            "the message was not made durable: {}",
            p.message
        ))
        .into(),
        other => other,
    })
}
pub(super) fn commit_batch(root: &Path, items: &[controller::MessageItem], slots: &[Arc<Slot>]) -> Result<()> {
    let c = crate::api::open(root)?;
    commit_batch_with(items, slots, BatchSteps {
        accept: &|items| c.deferred_durability(|| c.accept_messages(items)),
        durable: &|| c.durable(),
        record: &|operations| c.c.record_request(operations).map_err(crate::api::from_controller),
        kick: &|| kick_delivery(root),
    })
}
/// The steps of one intake commit, in order: accept the batch (its commits deferred), make it
/// durable (one fsync), record the requests, wake delivery.
pub(super) struct BatchSteps<'a> {
    pub(super) accept: &'a dyn Fn(&[controller::MessageItem]) -> Result<Vec<Accepted>>,
    pub(super) durable: &'a dyn Fn() -> Result<()>,
    pub(super) record: &'a dyn Fn(&[&str]) -> Result<()>,
    pub(super) kick: &'a dyn Fn() -> Result<()>,
}
pub(super) fn commit_batch_with(items: &[controller::MessageItem], slots: &[Arc<Slot>], steps: BatchSteps<'_>) -> Result<()> {
    let results = (steps.accept)(items)?;
    durable((steps.durable)())?;
    let operations = results
        .iter()
        .filter_map(|r| match r {
            Accepted::New(_, op) => Some(op.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    (steps.record)(&operations)?;
    if !operations.is_empty() {
        (steps.kick)()?
    }
    for (slot, r) in slots.iter().zip(results) {
        slot.finish(match r {
            Accepted::New(v, _) => Ok(Some(v)),
            Accepted::Replay => Ok(None),
            Accepted::Error(Error::Unsupported(m)) => {
                Err(api_error(Code::Unsupported, m, ErrorDetails::Empty {}))
            }
            Accepted::Error(Error::Conflict(m)) => Err(api_error(Code::Conflict, m, ErrorDetails::Empty {})),
            Accepted::Error(e) if e.is_control() => Err(bad(e.message())),
            Accepted::Error(e) => Err(e),
        })
    }
    Ok(())
}
pub fn kick_delivery(root: &Path) -> Result<()> {
    kick_delivery_with(root, |key, wake| {
        thread::Builder::new()
            .name("message-delivery".into())
            .spawn(move || deliveries(&key, wake))
            .map(|_| ())
    })
}
pub(super) fn kick_delivery_with(
    root: &Path,
    start: impl FnOnce(PathBuf, Arc<Delivery>) -> std::io::Result<()>,
) -> Result<()> {
    let mut workers = WORKERS.lock().unwrap();
    if !workers.delivery.contains_key(root.as_os_str()) {
        let wake = Arc::new(Delivery::default());
        let key = root.to_owned();
        start(key.clone(), wake.clone())
            .map_err(|_| resources::Error::other("can't start new thread"))?;
        workers.delivery.insert(key.into_os_string(), wake);
    }
    let worker = &workers.delivery[root.as_os_str()];
    *worker.wake.lock().unwrap() = true;
    worker.event.notify_all();
    Ok(())
}
pub(super) fn deliveries(root: &Path, worker: Arc<Delivery>) {
    delivery_loop(
        root,
        worker,
        Duration::from_secs_f64(multiplet_config::get().database.batch_thread_idle_s),
        || {
            if let Err(e) = crate::api::open(root).and_then(|c| c.deliver_messages()) {
                eprintln!("node api: immediate message delivery deferred to the reconciler: {}", e.message())
            }
        },
    )
}
pub(super) fn delivery_loop(root: &Path, worker: Arc<Delivery>, idle: Duration, mut drain: impl FnMut()) {
    loop {
        let (wake, _) = worker
            .event
            .wait_timeout_while(worker.wake.lock().unwrap(), idle, |v| !*v)
            .unwrap();
        let fired = *wake;
        drop(wake);
        {
            let mut workers = WORKERS.lock().unwrap();
            let mut wake = worker.wake.lock().unwrap();
            if !fired {
                if *wake {
                    continue;
                }
                workers.delivery.remove(root.as_os_str());
                return;
            }
            *wake = false;
            *workers.busy.entry(root.as_os_str().into()).or_default() += 1;
        }
        drain();
        *WORKERS
            .lock()
            .unwrap()
            .busy
            .get_mut(root.as_os_str())
            .unwrap() -= 1;
    }
}
// Wait until a node root's message intake and delivery are idle (nothing queued,
// nothing being delivered): a test removing the root, or a node stopping. Returns
// whether they went idle in time.
pub fn quiesce(
    root: &Path,
    timeout: f64,
    resolve: impl Fn(&Path) -> Result<PathBuf>,
    monotonic: impl Fn() -> f64,
    sleep: impl Fn(f64),
) -> Result<bool> {
    quiesce_with_clock(
        root,
        timeout,
        resolve,
        || Ok(monotonic()),
        |seconds| {
            sleep(seconds);
            Ok(())
        },
    )
}
pub fn quiesce_with_clock(
    root: &Path,
    timeout: f64,
    resolve: impl Fn(&Path) -> Result<PathBuf>,
    monotonic: impl Fn() -> Result<f64>,
    sleep: impl Fn(f64) -> Result<()>,
) -> Result<bool> {
    let root = resolve(&kernel::fs::normalize(root))?.into_os_string();
    let end = monotonic()? + timeout;
    while monotonic()? < end {
        let busy = {
            let w = WORKERS.lock().unwrap();
            w.busy.get(&root).copied().unwrap_or(0) > 0
                || w.delivery
                    .get(&root)
                    .is_some_and(|d| *d.wake.lock().unwrap())
                || w.intakes.get(&root).is_some_and(|i| {
                    let s = i.state.lock().unwrap();
                    !s.queue.is_empty() || s.committing
                })
        };
        if !busy {
            return Ok(true);
        }
        sleep(0.01)?
    }
    Ok(false)
}

pub const OPERATIONS: &[(&str, &[&str], &[&str])] = &[
    ("stop", &["reason"], &[]),
    ("resume", &[], &[]),
    ("extend", &["seconds"], &["seconds"]),
    ("message", &["targets", "text", "reply_id"], &["text"]),
    ("restart_harness", &[], &[]),
    ("retry", &["operation_id"], &[]),
];
pub fn check_vm(vm: &Value, limits: &Value) -> Result<()> {
    let def = if nonempty_object(limits) {
        limits.clone()
    } else {
        Value::Object(multiplet_spec::limit_registry::node_limits())
    };
    if let Some(e) = multiplet_spec::limits::vm_errors(vm, &def).1.first() {
        return Err(bad(e));
    }
    Ok(())
}
// The failed VM recovery of a degraded fleet to retry: ``selected`` (a controller
// operation id) or its latest failed ``recover``. ``resume`` continues a stopped
// fleet; retry is only for this.
pub(super) fn retry_target(c: &Node, f: &FleetView, selected: Option<&str>) -> Result<String> {
    if phase(c, f)? != "degraded" {
        return Err(api_error(Code::Conflict,"retry is only for a degraded fleet's failed VM recovery; resume continues a stopped fleet",ErrorDetails::Empty {}));
    }
    c.failed_recovery(&f.name, selected)?
        .ok_or_else(|| api_error(Code::Conflict, "fleet has no failed recovery to retry", ErrorDetails::Empty {}))
}
// Before fleet lookup and before the idempotency row, so a blank or oversized
// message is a 400 the caller can correct, and an unknown fleet with valid
// text stays 404.
//
// Re-run one failed controller operation as stored. The row's kind
// is the authority: retry args accept operation_id only, and the
// operations route cannot look a 32-hex controller id up (it
// addresses the customer request UUID).
//
// The message intake: concurrent message requests are accepted together, in one
// transaction and one WAL fsync (group commit). A request_id this node already
// knows is replayed the ordinary way. A failed fsync is a 503: nothing is
// acknowledged that is not on disk.
pub fn h_post_operation(c: &Node, p: &Params, b: &Value, id: &str) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &["request_id", "op", "args"],
        &["request_id", "op"],
        "body",
    )?;
    let rid = uuid_field(b["request_id"].as_str(), "request_id")?;
    let op = b["op"].as_str().ok_or_else(|| bad("op must be a command name"))?;
    let (op,allowed,required)=OPERATIONS.iter().find(|(k,_,_)|op==*k).ok_or_else(||bad("unknown op; expected one of ['extend', 'message', 'restart_harness', 'resume', 'retry', 'stop']"))?;
    let empty = json!({});
    let a = b.get("args").unwrap_or(&empty);
    if !a.is_object() {
        return Err(bad("args must be an object"));
    }
    if *op == "stop" && a.get("mode").is_some() {
        return Err(bad("stop args.mode was removed"));
    }
    fields(a, allowed, required, &format!("{op} args"))?;
    let reason = a
        .get("reason")
        .cloned()
        .unwrap_or_else(|| "requested".into());
    if *op == "stop" {
        if !reason
            .as_str()
            .is_some_and(|v| CALLER_STOP_REASONS.contains(&v))
        {
            return Err(bad(format!(
                "stop reason must be one of {}",
                format_args!("{CALLER_STOP_REASONS:?}")
            )));
        }
    }
    let message = (*op == "message").then(|| check_message_args(a)).transpose()?;
    let name = resolve_name(c, id)?;
    let mut delivered = None;
    let mut apply = || {
        let f = c.get(&name)?;
        let mut target = OperationTarget::default();
        match (*op, &message) {
            ("stop", _) => {
                c.command(
                    "stop",
                    &json!({"name":name,"reason":reason}),
                )?;
            }
            ("resume", _) => {
                c.command("resume", &json!({"name":name}))?;
            }
            ("extend", _) => {
                let sec = item(a, "seconds")?;
                if !positive_int(sec) {
                    return Err(bad("extend seconds must be a positive integer"));
                }
                let life = item(inner_spec(&f)?, "lifetime")?;
                if get(life, "mode")? == "manual" {
                    return Err(bad("manual lifetime has no deadline to extend"));
                }
                let limits = own_limits(c)?;
                let top = item(&limits, "max_lifetime_s")?;
                if ordered(
                    &numeric(item(life, "seconds")?)?.add(numeric(sec)?).value(),
                    top,
                    ">",
                )? {
                    return Err(bad(format!(
                        "lifetime would exceed {} seconds",
                        display_value(top)
                    )));
                }
                c.command("extend", &json!({"name":name,"seconds":sec}))?;
            }
            ("message", Some(message)) => {
                let payload = message.command_payload(&name, &rid);
                let operation = text(item(&c.command("message", &payload)?, "operation")?)?.to_owned();
                delivered = Some(operation.clone());
                target.operation = Some(operation);
            }
            ("retry", _) => {
                let selected = &a["operation_id"];
                if !selected.is_null()
                    && !selected.as_str().is_some_and(|s| {
                        s.len() == 32
                            && s.bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
                {
                    return Err(bad("operation_id must be a controller operation ID returned in recovery details"));
                }
                target.operation = Some(text(item(
                    &c.command(
                        "retry",
                        &json!({"operation":retry_target(c,&f,selected.as_str())?}),
                    )?,
                    "operation",
                )?)?.to_owned());
            }
            ("restart_harness", _) => {
                target.operation = Some(text(item(
                    &c.command(
                        "restart-harness",
                        &json!({"name":name,"requestKey":rid}),
                    )?,
                    "operation",
                )?)?.to_owned());
            }
            _ => unreachable!(),
        }
        let fleet = c.get(&name)?;
        target.generation = Some(fleet.generation.into());
        target.control_epoch = fleet.control.as_ref().and_then(|ctl| ctl.epoch).map(Number::from);
        target.control_sequence = fleet.control.as_ref().and_then(|ctl| ctl.sequence).map(Number::from);
        let status = operation_state(c, op, &name, &target)?.status;
        Ok((
            json!({"operation_id":rid,"status":status,"control_epoch":target.control_epoch}),
            json!(target),
            RequestStatus::Recorded,
        ))
    };
    let (response, _) = if let Some(message) = &message {
        let item = message.intake_item(&name, &rid, request_digest(b)?);
        if let Some(accepted) = intake(c.root()).submit(c.root(), item)? {
            return Ok((202, accepted));
        }
        let v = c.deferred_durability(|| idempotent(c, &rid, Some(&name), op, b, &mut apply))?;
        durable(c.durable())?;
        v
    } else {
        idempotent(c, &rid, Some(&name), op, b, &mut apply)?
    };
    if let Some(op) = delivered {
        c.c.record_request(&[&op]).map_err(crate::api::from_controller)?;
        kick_delivery(c.root())?
    }
    Ok((202, response))
}

/// Route `name` of the node with its query, body and path arguments.
pub(super) fn route(c: &Node, name: &str, p: &Params, body: Body<'_>, args: &[&str], steps: &mut StepTimer) -> Result<Answer> {
    let b = match &body {
        Body::Json(v) => v,
        Body::Bytes(_) => &Value::Null,
    };
    let bytes = match body {
        Body::Bytes(data) => data,
        _ => &[],
    };
    let result = match (name, args) {
        ("info", []) => h_info(c, p),
        ("capacity", []) => h_capacity(c, p),
        ("admission", []) => h_admission(c, p),
        ("post_admission", []) => h_post_admission(c, p, b),
        ("health", []) => h_health(c, p),
        ("node_metrics", []) => h_node_metrics(c, p),
        ("losses", []) => h_losses(c, p),
        ("list_fleets", []) => h_list_fleets(c, p),
        ("create_fleet", []) => h_create_fleet(c, p, b),
        ("validate", []) => h_validate(c, p, b),
        ("get_fleet", [id]) => h_get_fleet(c, p, id),
        ("post_operation", [id]) => h_post_operation(c, p, b, id),
        ("funding", [id]) => h_funding(c, p, b, id),
        ("forget", [id]) => h_forget(c, p, b, id),
        ("withdraw", [id]) => h_withdraw(c, p, b, id),
        ("placement", [id]) => h_placement(c, p, b, id),
        ("get_operation", [id, rid]) => h_get_operation(c, p, id, rid),
        ("events", [id]) => h_events(c, p, id),
        ("build_log", [id]) => h_build_log(c, p, id),
        ("metrics", [id]) => h_metrics(c, p, id),
        ("agents", [id]) => h_agents(c, p, id),
        ("messages", [id]) => h_messages(c, p, id),
        ("outbox", [id]) => h_outbox(c, p, id),
        ("outbox_request", [id, rid]) => h_outbox_request(c, p, id, rid),
        ("transcript", [id, agent]) => h_transcript(c, p, id, agent),
        ("agent_media", [id, agent, task]) => h_agent_media(c, p, id, agent, task),
        ("vms", [id]) => h_vms(c, p, id),
        ("files", [id]) => h_files(c, p, id, steps),
        ("file_content", [id]) => return h_file_content(c, p, id, steps),
        ("view", [id]) => h_view(c, p, id),
        ("view_api", [id, source, api]) => return h_view_api(c, p, b, id, source, api),
        ("post_build", []) => h_post_build(c, p, b),
        ("post_build_resolve", []) => h_post_build_resolve(c, p, b),
        ("get_build", [tag]) => h_get_build(c, p, tag),
        ("put_asset", [digest]) => h_put_asset(c, p, bytes, digest),
        ("put_secret", [id, n]) => h_put_secret(c, p, bytes, id, n),
        ("pull_asset", [digest]) => h_pull_asset(c, p, b, digest),
        ("pull_dataset", [digest]) => h_pull_dataset(c, p, b, digest),
        ("post_export", [id]) => h_post_export(c, p, b, id),
        ("get_export", [id, e]) => h_get_export(c, p, id, e),
        ("export_upload", [id, e]) => h_export_upload(c, p, b, id, e),
        ("delete_export", [id, e]) => h_delete_export(c, p, id, e),
        ("archives", [id]) => h_archives(c, p, id),
        ("get_archive", [id, s]) => h_get_archive(c, p, id, s),
        ("archive_upload", [id, s]) => h_archive_upload(c, p, b, id, s),
        ("archive_stored", [id, s]) => h_archive_stored(c, p, b, id, s),
        ("storage", [id]) => h_storage(c, p, id),
        _ => return Err(not_found("unknown endpoint")),
    }?;
    Ok((result.0, Payload::Json(result.1)))
}

#[cfg(test)]
#[path = "../../tests/unit/metrics_cache.rs"]
mod metrics_cache_tests;

#[cfg(test)]
#[path = "../../tests/unit/batch.rs"]
mod batch_tests;

/// `DELETE /fleets/{id}` with ``dry_run=1`` (the inventory) or
/// ``ack=1`` (the control plane holds the receipt), and the dataset versions to evict.
pub fn h_forget(c: &Node, p: &Params, b: &Value, id: &str) -> JsonReply {
    params(p, &["dry_run", "ack"])?;
    if p.values().any(|v| v != "1") || p.len() > 1 {
        return Err(bad("use dry_run=1 or ack=1"));
    }
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ForgetRequest {
        #[serde(default)]
        versions: Vec<String>,
    }
    let request = if b.is_null() {
        ForgetRequest::default()
    } else {
        ForgetRequest::deserialize(b).map_err(|_| bad("versions must be a list of dataset digests"))?
    };
    if !request.versions.iter().all(|s| digest_ok(s)) {
        return Err(bad("versions must be a list of dataset digests"));
    }
    let fid = uuid_field(Some(id), "fleet_id")?;
    Ok((200, c.forget(&fid, p.contains_key("dry_run"), p.contains_key("ack"), &request.versions)?))
}

/// Gzip members back to back; older archives pad them with zeros.
pub(super) fn gzip_decompress(mut input: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut output = Vec::new();
    while !input.is_empty() {
        flate2::bufread::GzDecoder::new(&mut input)
            .read_to_end(&mut output)
            .map_err(|e| Error::External("gzip", e.to_string()))?;
        input = &input[input.iter().position(|&b| b != 0).unwrap_or(input.len())..];
    }
    Ok(output)
}

#[cfg(test)]
mod slow_requests {
    use super::*;

    #[test]
    fn a_slow_request_is_said_with_its_route_and_where_the_time_went() {
        assert_eq!(slow_line("GET /fleets/{id}/files", 100.0, 4.21, &[]), "node api: slow: GET /fleets/{id}/files took 4.21 s");
        assert_eq!(
            slow_line("GET /fleets/{id}/files/content", 100.0, 4.25, &[("fleet", 100.01), ("run record", 100.02), ("volume readable", 104.17), ("guest files", 104.18), ("open", 104.2), ("read", 104.25)]),
            "node api: slow: GET /fleets/{id}/files/content took 4.25 s (fleet 0.01, run record 0.01, volume readable 4.15, guest files 0.01, open 0.02, read 0.05)"
        );
    }

    #[test]
    fn the_steps_of_one_request_are_not_the_next_ones() {
        let mut first = StepTimer::default();
        first.mark("left over");
        let mut second = StepTimer::default();
        second.mark("fleet");
        assert_eq!(second.0.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["fleet"]);
    }

    #[test]
    fn internal_errors_mask_public_text_while_preserving_operator_detail() {
        let err = Error::External("HostFault", "sqlite locked at /var/lib/multiplet/secret.db".into());
        assert_eq!(err.public_message().as_str(), "internal node failure; inspect operator incidents");
        let op = err.operator_detail();
        assert!(op.as_operator_str().contains("secret.db"));
        let cap = kernel::OperatorRouteCap::privileged_operator_route();
        let op_json = serde_json::to_string(&op.for_operator_api(cap)).unwrap();
        assert!(op_json.contains("secret.db"));

        let (status, _, body) = error_reply(err, "GET /fleets").unwrap();
        assert_eq!(status, 500);
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("internal node failure"));
        assert!(!text.contains("secret.db"));
    }
}

pub(super) fn is_tool_activity(activity: &str) -> bool {
    matches!(activity, "tool")
}

#[cfg(test)]
#[path = "../../tests/unit/fleet_documents.rs"]
mod fleet_document_tests;
