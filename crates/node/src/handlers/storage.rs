use super::*;

// Have this node's dataset cache fetch version ``digest``: presigned GETs for its manifest
// and blobs. Answers at once: ``ready``, or ``pulling`` in the background (a fleet seeded
// from it waits in its build step), or ``failed``.
pub fn h_pull_dataset(c: &Node, p: &Params, b: &Value, digest: &str) -> JsonReply {
    params(p, &[])?;
    let request = nodecore::datasets::PullRequest::deserialize(b).map_err(|e| bad(e.to_string()))?;
    let r = nodecore::datasets::request_pull(c.root(), digest, request, c.c.pins(), Some(crate::datasets::images(c.root())))
        .map_err(crate::api::api_error).map_err(|e| match e {
        Error::External("DatasetError", m) => bad(m),
        e => e,
    })?;
    Ok((200, serde_json::to_value(r).map_err(json_error)?))
}
pub const EXPORT_ENTRY_BYTES: i64 = 2048;
// The most bytes an export of one of the fleet's volumes may stage: what its
// disk limit lets its files hold (and a tar entry for each file its inode limit allows).
// A bundle past it is holes written out as zeros. None where the fleet has no disk limit.
pub(super) fn export_limit(c: &Node, fleet: &FleetView) -> Result<Option<u64>> {
    let disk = c.fleet_disk_status(c.platform()?, &fleet.uid)?;
    let d = or_empty(&disk);
    let mb = get(d, "limit_mib")?;
    if !nonzero_number(mb) {
        return Ok(None);
    }
    let ino = get(d, "limit_inodes")?;
    let bytes = numeric(mb)?
        .mul(Num::I(1024))
        .mul(Num::I(1024))
        .add(
            if nonzero_number(ino) {
                numeric(ino)?
            } else {
                Num::I(0)
            }
            .mul(Num::I(EXPORT_ENTRY_BYTES)),
        );
    match bytes {
        Num::I(n) if n >= 0 => Ok(Some(n as u64)),
        _ => Err(crate::api::typed_api_error(kernel::Error::invalid("invalid export disk limit"))),
    }
}
pub struct ExportSource {
    pub files: crate::api::NodeGuest,
    pub parts: Vec<String>,
    pub name: Option<String>,
    pub label: String,
    /// Holds the fleet's images mounted until the async export pack worker finishes.
    pub reading: nodecore::run_storage::Reading,
}
// ``(files, directory parts, file name or None, label)`` for an export's source: a
// writable volume's name (default the fleet's default volume; ``path`` inside it). A
// run version is not exported: it is pulled as the dataset version it is
// (``fleet-<id>.run-<n>``).
pub fn export_source(c: &Node, fleet: &FleetView, b: &Value) -> Result<ExportSource> {
    static VOLUME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,62}\z").unwrap());
    let source = get(b, "source")?;
    if !source.is_null() && !source.as_str().is_some_and(|v| VOLUME.is_match(v)) {
        return Err(bad("source is a writable volume's name (a run version is pulled as the dataset version fleet-<id>.run-<n>)"));
    }
    let mut steps = StepTimer::default();
    let (files, mut base, missing, reading) = volume(c, fleet, source.as_str(), &mut steps).map_err(|e| match e {
        Error::Api(ApiError { code: Code::Dataset, details: ErrorDetails::Dataset { digest }, .. }) => bad(format!(
            "volume {} is read-only: it is dataset version {}",
            display_value(source),
            display_value(&digest)
        )),
        e => e,
    })?;
    let parts = components(b.get("path").map_or(Some(""), Value::as_str))?;
    let label = format!("volume {}:/{}", base.last().unwrap(), parts.join("/"));
    base.extend_from_slice(&parts);
    let mode = files.stat(&base).map_err(|e| {
        if matches!(&e,Error::Dependency(x) if x.is(Kind::Io)||x.is(Kind::Unavailable)) {
            unreachable_path(e, &parts, &missing)
        } else {
            e
        }
    })?;
    let name = if parts.is_empty() || mode & libc::S_IFMT == libc::S_IFDIR {
        None
    } else if mode & libc::S_IFMT == libc::S_IFREG {
        base.pop()
    } else {
        return Err(bad(format!(
            "path is a {}; only files and directories can be exported",
            file_kind(Some(mode))
        )));
    };
    Ok(ExportSource {
        files,
        parts: base,
        name,
        label,
        reading,
    })
}
pub(super) fn transfer_error(e: Error) -> Error {
    match e {
        Error::External("TransferError", m) => api_error(Code::Conflict, m, ErrorDetails::Empty {}),
        e => e,
    }
}
pub fn h_post_export(c: &Node, p: &Params, b: &Value, id: &str) -> JsonReply {
    params(p, &[])?;
    fields(
        b,
        &["export_id", "source", "path", "snapshot"],
        &["export_id"],
        "body",
    )?;
    let f = resolve(c, id)?;
    let export = uuid_field(b["export_id"].as_str(), "export_id")?;
    let snap = b
        .get("snapshot")
        .unwrap_or(&Value::Bool(false))
        .as_bool()
        .ok_or_else(|| bad("snapshot must be true or false"))?;
    let fleet = fleet_id(&f.name, Some(&f.uid))?;
    c.sweep_exports()?;
    let existing = c.export_status(&export, &fleet)?;
    if existing.is_none_or(|v| matches!(v.state, nodecore::transfers::ExportState::Interrupted)) {
        let src = export_source(c, &f, b)?;
        c.start_export(&export, &fleet, src.files, &src.parts, src.name.as_deref(), &src.label, snap, export_limit(c, &f)?, src.reading)
            .map_err(transfer_error)?;
    }
    Ok((202, json!(c.export_status(&export, &fleet)?)))
}
/// The fleet's id and export ``e``'s status (404 for one the fleet does not have).
pub(super) fn export(c: &Node, id: &str, e: &str) -> Result<(String, nodecore::transfers::ExportView)> {
    let view = resolve(c, id)?;
    let fleet = fleet_id(&view.name, Some(&view.uid))?;
    if multiplet_spec::fleet::canonical_uuid(e).is_none() {
        return Err(not_found("unknown export"));
    }
    let v = c.export_status(e, &fleet)?.ok_or_else(|| not_found("unknown export"))?;
    Ok((fleet, v))
}
pub fn h_get_export(c: &Node, p: &Params, id: &str, e: &str) -> JsonReply {
    params(p, &[])?;
    Ok((200, json!(export(c, id, e)?.1)))
}
pub fn h_export_upload(c: &Node, p: &Params, b: &Value, id: &str, e: &str) -> JsonReply {
    params(p, &[])?;
    fields(b, &["part_size", "parts"], &["part_size", "parts"], "body")?;
    let (fleet, _) = export(c, id, e)?;
    if !b["parts"].as_array().is_some_and(|a| a.len() <= 10000) {
        return Err(bad(
            "parts must be a list of at most 10000 {part_number, url}",
        ));
    }
    let invalid = |message| api_error(Code::Conflict, message, ErrorDetails::Empty {});
    let size = b["part_size"].as_u64().ok_or_else(|| invalid("part_size must be a positive integer"))?;
    let parts = Vec::deserialize(&b["parts"]).map_err(|_| invalid("parts need an integer part_number and a URL"))?;
    nodecore::transfers::upload(c.root(), e, &fleet, size, parts).map_err(crate::api::api_error).map_err(transfer_error)?;
    Ok((202, json!(c.export_status(e, &fleet)?)))
}
pub fn h_delete_export(c: &Node, p: &Params, id: &str, e: &str) -> JsonReply {
    params(p, &[])?;
    let (fleet, _) = export(c, id, e)?;
    c.remove_export(e, &fleet).map_err(transfer_error)?;
    Ok((200, json!({"export_id":e,"removed":true})))
}

pub const NEVER_RAN: &str = "the fleet never ran: no run to archive";
// ``NEVER_RAN`` when a stopped fleet has no run to archive, else None.
//
// A fleet that never started has nothing in its run folder to pack, and its pack is
// never due (only a lasting stop of a fleet that ran is archived): a fleet
// whose image build failed before it started and was stopped would leave its
// control-plane copy waiting, with no reason, for a pack that can never come (up to
// 7 days, archives.WAIT_TTL_S). Its run folder holds only the launch inputs: no
// ``runtime/`` at all, no operation of any kind.
//
// All of these, so a fleet that ran is never called empty: it is stopped (and not
// asked to run: a building, queued or resumed fleet may still start); no start was ever made of it (no start or recover operation
// but one superseded because nothing fitted, controller.Capacity: it placed nothing);
// and nothing was ever packed (no pack status, no archive folder). A later start makes
// it false again. A stop does not count: a release's drain stops a fleet that is still
// building, and such fleets whose builds then failed would wait hours for a pack.
pub fn never_ran(c: &Node, fleet: &FleetView) -> Result<Option<&'static str>> {
    if fleet.phase != Phase::Stopped || controller::fleet::Fleet::desired_in(fleet).map_err(|e| crate::api::from_controller(e.into()))? == Requested::Running {
        return Ok(None);
    }
    #[derive(Deserialize)]
    struct CapacityMarker {
        capacity: Option<serde::de::IgnoredAny>,
    }
    if c.operation_rows(&::store::operations::Filter { fleet: Some(&fleet.name), kinds: &["start", "recover"], ..Default::default() }, ::store::operations::Order::Queued, None)?
        .iter()
        .any(|row| row.result.as_deref().and_then(|result| serde_json::from_str::<CapacityMarker>(result).ok()).is_none_or(|result| result.capacity.is_none()))
    {
        return Ok(None);
    }
    let work = c.c.workspace(&fleet.workspace);
    let base = c.archive_root(&fleet.workspace)?;
    if nodecore::run_storage::read(&work).map_err(crate::api::typed_api_error)?.pack().is_some() {
        return Ok(None);
    }
    if let Some(base) = base {
        if base.exists() {
            return Ok(None);
        }
    }
    Ok(Some(NEVER_RAN))
}
// The run archive of the fleet's last stop (drivers/host/archive_job): packing,
// retrying, saved, cancelled or failed (with ``error``, the fixed sentence
// viewing.PACK_FAILED, ``attempts``, ``retry_at``; one that gave up, ``gave_up_runs`` in
// a row and ``retry_at``: when the node packs it again).
pub fn archive(c: &Node, fleet: &FleetView) -> Result<Value> {
    use nodecore::run_storage::{self, Pack, PackState};
    let work = c.c.workspace(&fleet.workspace);
    let record = run_storage::read(&work).map_err(crate::api::typed_api_error)?;
    let Some(pack) = record.pack() else { return Ok(Value::Null) };
    let state = pack.state();
    let mut view = json!({"state":state, "started_at":null});
    if let Some(n) = pack.number() {
        view["source"] = n.to_string().into();
    }
    if let Pack::Job(job) = pack {
        view["attempts"] = job.attempt.into();
        view["gave_up"] = job.parked.into();
        if matches!(state, PackState::Retrying | PackState::Failed) && job.attempt > 0
            && job.reason.as_deref().is_some_and(|r| !r.is_empty() && r != "stopped") {
            view["error"] = "the archive of this stop could not be packed; the node packs it again later".into();
        }
    }
    Ok(nodecore::failures::FAILURES.public(&view))
}
// ``GET /fleets/{id}/archives``: whether this node keeps archives, the last stop's
// pack and the saved archives, newest last; and why there is or will be none yet
// (a copy must not wait for a fleet that never ran with no reason shown):
// ``pack_due``, why the node's storage step packs this fleet next
// (run_storage: the archive job's reason, ``stopped`` or why it was asked again),
// else None; ``nothing_to_pack``, why there is no run to archive at all
// (`never_ran`), else None.
pub fn h_archives(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &[])?;
    let f = resolve(c, id)?;
    let config = c.platform()?;
    let enabled = hostmisc::archive_job::settings(config).map_err(crate::api::typed_api_error)?.enabled;
    let mut saved = Vec::new();
    for (n, path) in c.generations(&f.workspace)? {
        if path.join("manifest.json").is_file() {
            saved.push(n.to_string())
        }
    }
    Ok((
        200,
        json!({"fleet_id":fleet_id(&f.name, Some(&f.uid))?,"enabled":enabled,"pack":archive(c,&f)?,"saved":saved,"latest":saved.last(),"pack_due":c.needs_pack(&c.c.workspace(&f.workspace))?,"nothing_to_pack":never_ran(c,&f)?}),
    ))
}
pub(super) fn source_number(s: &str) -> Result<u64> {
    if !(1..=9).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(not_found("no such archive"));
    }
    s.parse().map_err(|_| not_found("no such archive"))
}

pub(super) fn saved_archive(c: &Node, id: &str, source: &str) -> Result<(String, u64, PathBuf)> {
    let f = resolve(c, id)?;
    let generation = source_number(source)?;
    if let Some(base) = c.archive_root(&f.workspace)? {
        let path = base.join(generation.to_string());
        if path.join("manifest.json").is_file() {
            return Ok((fleet_id(&f.name, Some(&f.uid))?, generation, path));
        }
    }
    Err(not_found(format!("no saved archive {source} for this fleet")))
}

pub(super) fn copy_status(c: &Node, fleet: &str, generation: u64, path: &Path) -> Result<Value> {
    let status = nodecore::archive_copy::status(c.root(), fleet, generation, path)
        .map_err(|e| crate::api::api_error(e.into()))?;
    Ok(nodecore::failures::FAILURES.public(&serde_json::to_value(status).map_err(json_error)?))
}

pub fn h_get_archive(c: &Node, p: &Params, id: &str, source: &str) -> JsonReply {
    params(p, &[])?;
    let (fleet, generation, path) = saved_archive(c, id, source)?;
    Ok((
        200,
        copy_status(c, &fleet, generation, &path)?,
    ))
}
pub fn h_archive_upload(
    c: &Node,
    p: &Params,
    b: &Value,
    id: &str,
    source: &str,
) -> JsonReply {
    params(p, &[])?;
    fields(b, &["files", "rate_bps"], &["files"], "body")?;
    let (fleet, generation, path) = saved_archive(c, id, source)?;
    if !b["files"].is_array() {
        return Err(bad("files must be a list"));
    }
    let conflict = |message| api_error(Code::Conflict, message, ErrorDetails::Empty {});
    let rate = match b.get("rate_bps").filter(|v| !v.is_null()) {
        Some(value) => Some(value.as_u64().filter(|rate| *rate >= 1 << 20)
            .ok_or_else(|| conflict("rate_bps must be an integer of at least 1 MiB/s".into()))?),
        None => None,
    };
    let files = Vec::deserialize(&b["files"]).map_err(|e|
        conflict(format!("files must be [{{path, url}} | {{path, upload_id, part_size, parts}}]: {e}")))?;
    nodecore::archive_copy::upload(c.root(), &fleet, generation, &path, &files, rate)
        .map_err(|e| if e.kind == kernel::Kind::Conflict { conflict(e.message) } else { crate::api::api_error(e.into()) })?;
    Ok((
        202,
        copy_status(c, &fleet, generation, &path)?,
    ))
}
pub fn storage_view(c: &Node, f: &FleetView) -> Result<Value> {
    Ok(nodecore::failures::FAILURES.public(&c.cold_view(&c.c.workspace(&f.workspace))?))
}
pub fn h_storage(c: &Node, p: &Params, id: &str) -> JsonReply {
    params(p, &[])?;
    let f = resolve(c, id)?;
    let mut out = json!({"fleet_id":fleet_id(&f.name, Some(&f.uid))?});
    update_dict(&mut out, storage_view(c, &f)?)?;
    Ok((200, out))
}
// The control plane's word that copy ``source`` of this fleet's archive is in
// object storage and verified there: the node may then release the fleet's run data
// (coldstore policy).
pub fn h_archive_stored(
    c: &Node,
    p: &Params,
    b: &Value,
    id: &str,
    source: &str,
) -> JsonReply {
    params(p, &[])?;
    fields(b, &["bytes", "saved_at", "files", "release_after_s"], &[], "body")?;
    let f = resolve(c, id)?;
    let generation = source_number(source)?;
    if !c.archive_root(&f.workspace)?.is_some_and(|base| base.join(generation.to_string()).exists()) {
        return Err(not_found(format!("no archive {source} for this fleet")));
    }
    let mut info = project(b, &["bytes", "saved_at", "files", "release_after_s"], false)?;
    if info.as_object().unwrap().values().any(|v| !v.is_number()) {
        return Err(bad("bytes, saved_at, files and release_after_s must be numbers"));
    }
    let work = c.c.workspace(&f.workspace);
    c.c.storage_on(controller::effects::StorageAction::Verified(generation), &f.name, &work, &fleet_id(&f.name, Some(&f.uid))?)
        .map_err(crate::api::typed_api_error)?;
    info["source"] = generation.to_string().into();
    info["confirmed_at"] = c.time().into();
    Ok((200, info))
}

#[derive(Deserialize)]
struct ReceiptPermission {
    uid: Option<String>,
    workspace: Option<String>,
    epoch: Option<i64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybePermission {
    Typed(ReceiptPermission),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct ReceiptDoc {
    #[serde(default)]
    permission: Option<MaybePermission>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeReceipt {
    Typed(ReceiptDoc),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct StopResultDoc {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    retirement_verified: Option<bool>,
    #[serde(default)]
    execution_receipt: Option<MaybeReceipt>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StopResultWire {
    Doc(StopResultDoc),
    Other(serde::de::IgnoredAny),
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub(super) enum ReceiptId {
    Str(String),
    Num(i64),
}

fn covers_current_incarnations_doc(c: &Node, f: &FleetView, receipt: Option<&ReceiptDoc>) -> Result<bool> {
    let Some(MaybePermission::Typed(grant)) = receipt.and_then(|r| r.permission.as_ref()) else { return Ok(false) };
    let Some(grant_epoch) = grant.epoch else { return Ok(false) };
    if grant.uid.as_deref() != Some(f.uid.as_str())
        || grant.workspace.as_deref() != Some(c.c.workspace(&f.workspace).to_string_lossy().as_ref())
    {
        return Ok(false);
    }
    for row in c.operation_rows(&::store::operations::Filter { fleet: Some(&f.name), kinds: &["start", "recover", "reconcile"], ..Default::default() }, ::store::operations::Order::Queued, None)?
    {
        let context = serde_json::from_str(row.context.as_deref().filter(|s| !s.is_empty()).unwrap_or("{}")).map_err(json_error)?;
        let perm = or_empty(get(&context, "permission")?);
        if get_num(perm, "epoch", Num::I(0))? > Num::I(grant_epoch) {
            return Ok(false);
        }
    }
    Ok(true)
}
// A later failed/partial start can own hardware too. An old successful
// stop must not prove retirement merely because the phase is stopped.
//
// Admitted, but every start ended before anything launched (a capacity or
// gate refusal put it back in the queue): nothing was ever counted, and
// every incarnation is counted before it launches.
#[derive(Serialize)]
pub(super) struct ExecutionEvidence<'a> {
    pub(super) version: u8,
    pub(super) mode: Option<&'a str>,
    pub(super) control_epoch: Option<i64>,
    pub(super) recorded_sequence: Option<i64>,
    pub(super) enforced_sequence: i64,
    pub(super) retired: bool,
    pub(super) retirement_receipt: Option<ReceiptId>,
    pub(super) requested_state: Option<Requested>,
    pub(super) restart_requires_request: bool,
    pub(super) effective_state: Option<Requested>,
}

pub(super) fn execution_evidence<'a>(c: &Node, f: &'a FleetView) -> Result<ExecutionEvidence<'a>> {
    let control = f.control.as_ref().ok_or_else(|| resources::Error::invalid("missing field \"control\""))?;
    let mut retired = false;
    let mut receipt_id: Option<ReceiptId> = None;
    if f.phase == Phase::Stopped && control.effective == Some(Requested::Stopped) {
        let runs = ::store::operations::Filter { fleet: Some(&f.name), kinds: &["start", "recover", "reconcile"], ..Default::default() };
        let stops = ::store::operations::Filter { fleet: Some(&f.name), kinds: &["stop"], statuses: &["done"], ..Default::default() };
        if let Some(stop) = c.operation_rows(&stops, ::store::operations::Order::Changed, Some(1))?.pop() {
            let wire: StopResultWire = serde_json::from_str(stop.result.as_deref().filter(|s| !s.is_empty()).unwrap_or("{}")).map_err(json_error)?;
            if let StopResultWire::Doc(result) = wire {
                let exec_receipt = match result.execution_receipt.as_ref() {
                    Some(MaybeReceipt::Typed(doc)) => Some(doc),
                    _ => None,
                };
                retired = result.status.as_deref() == Some("stopped")
                    && result.retirement_verified == Some(true)
                    && covers_current_incarnations_doc(c, f, exec_receipt)?;
                if retired { receipt_id = Some(ReceiptId::Str(stop.id)); }
            }
        } else if c.operation_rows(&runs, ::store::operations::Order::Queued, Some(1))?.is_empty() {
            retired = true;
        } else {
            let unfinished = ::store::operations::Filter { not_statuses: &["done", "failed", "superseded"], ..runs };
            retired = c.operation_rows(&unfinished, ::store::operations::Order::Queued, Some(1))?.is_empty()
                && c.c.meter.never_metered(&c.c.workspace(&f.workspace));
        }
        if !retired {
            let fact = c.setting(&format!(
                "host-retirement:{}",
                &f.uid
            ))?;
            if nonempty_object(&fact) {
                let receipt = item(&fact, "receipt")?;
                // A receipt with no time has no run after it (as the comparison with a null always was).
                let since = item(receipt,"at")?.as_f64().unwrap_or(f64::INFINITY);
                let newer = c.operation_rows(&::store::operations::Filter { statuses: &["done"], ..runs }, ::store::operations::Order::Queued, None)?.iter().any(|row| row.updated.is_finite() && row.updated > since);
                let parsed_receipt = serde_json::from_value::<ReceiptDoc>(receipt.clone()).ok();
                retired = !newer
                    && get(item(receipt, "effect")?, "retirement_verified")?.as_bool()
                        == Some(true)
                    && covers_current_incarnations_doc(c, f, parsed_receipt.as_ref())?;
                if retired {
                    let op_id = item(receipt, "operation_id")?;
                    receipt_id = op_id
                        .as_str()
                        .map(|s| ReceiptId::Str(s.to_owned()))
                        .or_else(|| op_id.as_i64().map(ReceiptId::Num));
                }
            }
        }
    }
    let mut requires = control.requested == Some(Requested::Stopped);
    if !requires {
        for con in array(&control.constraints)?.iter() {
            if (item(con, "latched")?).as_bool() == Some(true) && item(con, "scope")? == "fleet" {
                requires = true;
                break;
            }
        }
    }
    Ok(ExecutionEvidence {
        version: 1, mode: control.mode.as_deref(), control_epoch: control.epoch, recorded_sequence: control.sequence,
        enforced_sequence: control.enforced_sequence, retired, retirement_receipt: receipt_id,
        requested_state: control.requested, restart_requires_request: requires, effective_state: control.effective,
    })
}
// state, phase, resumable; stop, not_resumable, waiting_for when they apply
// (Controller.lifecycle, multiplet_spec.phases).
//
// Time Multiplet spent running the fleet's machines with no agent at work
// (boot, restore, failed starts, stops): never billed, never counted.
//
// The secret names its keyed endpoints use (names only), from its stored spec: what
// a resume after a release must give the node again.
//
// The dataset versions the fleet waits for and the control plane must send (again,
// with fresh URLs): absent when there are none (datasets.wanted).
pub fn summary(c: &Node, f: &FleetView) -> Result<Value> {
    let spec = item(&f.spec, "spec")?;
    // Identity, lifecycle and error first, then the run archive, then the generation, counts
    // and reservation (the key order of the answer).
    let mut v = json!({"fleet_id":fleet_id(&f.name, Some(&f.uid))?});
    let lifecycle = c.c.lifecycle(f, None).map_err(|e| crate::api::from_controller(e.into()))?;
    update_dict(&mut v, serde_json::to_value(lifecycle).map_err(json_error)?)?;
    v["created_at"] = iso(Some(f.created))?.into();
    v["active_seconds"] = f.active_seconds.into();
    let life = item(spec, "lifetime")?;
    v["lifetime_s"] = get(life, "seconds")?.clone();
    v["lifetime_mode"] = life.get("mode").cloned().unwrap_or("finite".into());
    v["error"] = json!(f.error.as_ref().map(|error| nodecore::failures::FAILURES.reason_for(error, Some(spec), None)));
    if multiplet_spec::fleet::canonical_uuid(&f.name).is_none() {
        v["name"] = f.name.clone().into()
    }
    let a = archive(c, f)?;
    if !a.is_null() {
        v["archive"] = a
    }
    v["generation"] = f.generation.into();
    v["observed_generation"] = f.stored.as_ref().ok_or_else(|| resources::Error::invalid("missing field \"observed_generation\""))?.observed_generation.into();
    v["multiplet_seconds"] = match &f.usage {
        Some(Usage::Measured(measurement)) => measurement.multiplet_seconds.into(),
        _ => 0.into(),
    };
    v["remaining_seconds"] = json!(f.remaining_seconds);
    v["agents"] = array(item(spec, "agents")?)?.len().into();
    let vms_arr = array(item(spec, "vms")?)?;
    v["vms"] = vms_arr.len().into();
    let sleep_configured = spec.get("sleep").is_some_and(|s| !s.is_null())
        || vms_arr.iter().any(|vm| vm.get("sleep").is_some_and(|s| !s.is_null()));
    if sleep_configured && f.phase == Phase::Running {
        let work = c.c.workspace(&f.workspace);
        let sleeping = vms_arr
            .iter()
            .filter_map(|vm| vm.get("id").and_then(|v| v.as_str()))
            .filter(|id| resources::vms::record::read(&work, id).is_ok_and(|r| r.is_sleeping()))
            .count();
        v["sleeping_vms"] = sleeping.into();
    }
    v["reservation"] = multiplet_spec::limits::reservation(spec);
    v["models"] = multiplet_spec::fleet::profiles_of(spec).into();
    v["secrets"] = json!(multiplet_spec::endpoints::secrets_of(spec));
    if let Some(recovery) = &f.recovery {
        if item(&v, "phase")? == "degraded" {
            v["lifecycle_phase"] = "running".into()
        }
        v["recovery"] = nodecore::failures::FAILURES.public(&json!(recovery))
    }
    if let Some(funding) = &f.funding {
        v["funding"] = json!(funding)
    }
    if let Some(control) = &f.control {
        v["control"] = json!(control);
        v["execution"] = json!(execution_evidence(c, f)?)
    }
    let usage = c.usage_view(f)?;
    if !usage.is_null() {
        v["usage"] = usage
    }
    v["storage"] = storage_view(c, f)?;
    let wanted = c.c.datasets_wanted(f).map_err(crate::api::from_controller)?;
    if !wanted.is_empty() {
        v["datasets_wanted"] = json!(wanted)
    }
    let disk = c.fleet_disk_status(c.platform()?, &f.uid)?;
    if nonempty_object(&disk) {
        v["disk"] = project(
            &disk,
            &[
                "state",
                "accounting",
                "limit_mib",
                "limit_inodes",
                "used_bytes",
                "used_inodes",
                "full",
                "overhead",
                "final",
            ],
            false,
        )?;
        v["disk"]["measured_at"] = json!(wire_timestamp(item(&disk, "at")?)?);
    }
    if let Some(ingress) = inner_spec(f)?.get("ingress").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
        v["ingress"] = ingress.clone();
    }
    Ok(v)
}
/// The console index's compact summary of a fleet. The index omits model bindings: they are read only for a refusal
/// that needs attribution (a stored provider refusal in the error, the last start error
/// or a control constraint).
pub fn console_summary(c: &Node, mut f: FleetView, counts: Counts) -> Result<Value> {
    let index = f.index.as_ref();
    let refusal = |text: &str| driver::refusals::stored_fact(text).is_some();
    if f.error.as_deref().is_some_and(refusal) || index.and_then(|i| i.start_error.as_deref()).is_some_and(refusal)
        || f.control.as_ref().and_then(|ctl| ctl.constraints.as_array()).is_some_and(|rows| {
            rows.iter().any(|r| r["reason"].as_str().is_some_and(refusal))
        }) {
        f.spec = c.get(&f.name)?.spec;
    }
    let maintenance = index.ok_or_else(|| resources::Error::invalid("missing field \"maintenance\""))?.maintenance.unwrap_or(false);
    let spec = inner_spec(&f)?;
    let mut v = json!({"fleet_id":fleet_id(&f.name, Some(&f.uid))?});
    let lifecycle = c.c.lifecycle(&f, Some(maintenance)).map_err(|e| crate::api::from_controller(e.into()))?;
    update_dict(&mut v, serde_json::to_value(lifecycle).map_err(json_error)?)?;
    v["created_at"] = iso(Some(f.created))?.into();
    v["active_seconds"] = f.active_seconds.into();
    let life = item(&spec, "lifetime")?;
    v["lifetime_s"] = get(life, "seconds")?.clone();
    v["lifetime_mode"] = life.get("mode").cloned().unwrap_or("finite".into());
    v["error"] = json!(f.error.as_ref().map(|error| nodecore::failures::FAILURES.reason_for(error, Some(spec), None)));
    if multiplet_spec::fleet::canonical_uuid(&f.name).is_none() {
        v["name"] = f.name.clone().into()
    }
    let a = archive(c, &f)?;
    if !a.is_null() {
        v["archive"] = a.clone()
    }
    // The console only consults usage.at as a last resort for stopped_at.
    let usage_at = match &f.usage { Some(Usage::Billable { at, .. }) => Some(*at), Some(Usage::Measured(usage)) => usage.at, None => None };
    let stopped_at = v.get("stop").and_then(|s| s.get("at")).is_some_and(nonempty_text);
    let started_at = a.get("started_at").is_some_and(nonempty_text);
    if let (Some(at), false, false) = (usage_at, stopped_at, started_at) {
        v["usage"] = json!({"at": at});
    }
    update_dict(&mut v, json!(counts))?;
    Ok(v)
}

/// A page of fleets: each kept fleet's deletion fence is entered and held
/// until the page is built (a row fetched before ``forget`` closed the fence may still be
/// in the snapshot); a fleet whose fence is closed (Conflict) is left out of the page.
pub(super) fn fenced_page<T>(
    c: &Node,
    rows: &mut impl Iterator<Item=T>,
    name: &dyn Fn(&T) -> Result<Option<String>>,
    item: &dyn Fn(T, &str) -> Result<Option<Value>>,
    out: &mut Vec<Value>,
) -> Result<()> {
    let Some(first) = rows.next() else { return Ok(()) };
    let Some(fleet) = name(&first)? else { return fenced_page(c, rows, name, item, out) };
    let work = c.root().join("projects").join(&fleet);
    let mut entered = false;
    let held = c.deletion_writer(Some(&work), || {
        entered = true;
        if let Some(v) = item(first, &fleet)? {
            out.push(v);
        }
        fenced_page(c, rows, name, item, out)
    });
    match held {
        Err(Error::Conflict(_)) if !entered => fenced_page(c, rows, name, item, out),
        other => other,
    }
}
