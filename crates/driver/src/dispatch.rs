//! The host service parses each request as a hostops::Request. It answers queries immediately
//! and starts a worker for a lifecycle operation, waiting briefly for its result.

use crate::driver::{typed, untyped, node_work, read_identity, resource_error, CAPABILITIES, CONTROL_VERSION, PROTOCOL};
use crate::errors::{Error, Result};
use crate::host::Host;
use crate::runtime::harness_error;
use crate::hostops::{
    self, AwaitAnswer, DatasetsAction, DatasetsAnswer, ExportsAction, ExportsAnswer, Failure, FailureCode, ImagesAction,
    ImagesAnswer, Lifecycle, Operation, Pending, Receipt, Request, StorageAction,
};
use crate::seam::Deps;
use crate::system;
use harness::doc::NodeConfig;
use kernel::Kind;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the host signs for an operation's effect.
fn receipt(deps: &Deps, op: &Operation, digest: String, effect: Map<String, Value>) -> Receipt {
    Receipt {
        version: CONTROL_VERSION as u64,
        operation_id: op.operation_id.clone(),
        action: op.operation.kind().into(),
        uid: op.fleet_uid.clone(),
        input_digest: digest,
        permission: op.permission.clone(),
        effect,
        at: deps.os.time(),
    }
}

/// A stored receipt is the receipt of this operation, input, and permission.
fn validate_receipt(op: &Operation, digest: &str, stored: &Value) -> Result<()> {
    let matches = Receipt::deserialize(stored).is_ok_and(|r| {
        r.version == CONTROL_VERSION as u64
            && r.operation_id == op.operation_id
            && r.action == op.operation.kind()
            && r.uid == op.fleet_uid
            && r.input_digest == digest
            && r.permission == op.permission
    });
    if !matches {
        return Err(Error::control("effect receipt does not match frozen operation"));
    }
    Ok(())
}

/// How the controller treats a failed job (delegated to `hostbase::hostops::failure_code`).
pub use hostbase::hostops::failure_code;

/// The worker of one job: run the operation of its `request.json`, write `result.json`,
/// then log that the job ended.
pub fn work(host: &Host, job: &Path, request: &Value) -> Result<()> {
    let deps = &host.deps;
    let op: Operation = Operation::deserialize(request).map_err(|e| Error::contract(format!("job request: {e}")))?;
    let attempt = (|| -> Result<Map<String, Value>> {
        // The service can disappear between dispatch and worker startup: check before
        // any lifecycle effect, never by touching an NFS file.
        if !matches!(op.operation, Lifecycle::Message(_) | Lifecycle::Messages(_)) {
            storage_ready(deps)?;
        }
        let Value::Object(mut fields) = untyped(&host.execute(&op)?)? else {
            return Err(Error::value("job answer must be an object"));
        };
        fields.insert("operation_id".into(), Value::from(op.operation_id.as_str()));
        Ok(fields)
    })();
    let result = match attempt {
        Ok(result) => result,
        Err(exc) if exc.is_recoverable() => {
            deps.os.print_exc(&exc);
            (|| {
                if exc.kind() == Kind::Capacity && matches!(op.operation, Lifecycle::Start(_) | Lifecycle::Recover(_) | Lifecycle::Reconcile(_)) {
                    match host.disk_withdraw(&op) {
                        Ok(()) => {}
                        Err(withdraw) if withdraw.is_os() || withdraw.is_value() || withdraw.is_control() => {
                            deps.os.stderr(&format!("disk quota withdraw failed: {}", withdraw.repr()));
                        }
                        Err(withdraw) => return Err(withdraw),
                    }
                }
                let cause = (exc.kind() == Kind::Refused).then(|| exc.attrs.get("cause").and_then(Value::as_str).unwrap_or("refused").to_owned());
                let failure = Failure { error: exc.to_string(), operation_id: Some(op.operation_id.clone()), code: Some(failure_code(&exc)), cause };
                match untyped(&failure)? {
                    Value::Object(fields) => Ok(fields),
                    _ => Err(Error::value("job failure must be an object")),
                }
            })().map_err(|e: Error| e.during(&exc))?
        }
        Err(exc) => return Err(exc),
    };
    let receipt = receipt(deps, &op, nodecore::control::plan_digest(request)?, result);
    let signed = untyped(&receipt)?;
    let mut stamped = receipt.effect;
    stamped.insert("execution_receipt".into(), signed);
    system::atomic_json(&job.join("result.json"), &Value::Object(stamped))?;
    // Then the controller's collector hears that it ended (``await``).
    // Guard append against `await_ended`'s truncation with a shared flock so a completion
    // arriving right before truncation can never be dropped.
    let line = format!("{}\n", op.operation_id);
    let log_path = job.with_file_name("ended.log");
    let lock_path = job.with_file_name("ended.lock");
    let logged = (|| -> std::io::Result<()> {
        let lock = std::fs::OpenOptions::new().create(true).append(true).open(&lock_path)?;
        kernel::fs::flock(&lock, libc::LOCK_EX).map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
        std::io::Write::write_all(&mut f, line.as_bytes())
    })();
    if let Err(e) = logged {
        deps.os.stderr(&format!("ended job not logged: {e}"));
    }
    Ok(())
}

/// Answer one request (as received on the host socket) with the platform file at
/// `config_path`; `launcher` starts a job's worker.
pub fn dispatch(request: &Value, config_path: &Path, launcher: &Path, deps: &Deps) -> Result<Value> {
    let config = system::read_platform(config_path)?.unwrap_or(Value::Null);
    let host = Host::new(config, deps.clone())?;
    dispatch_with(&host, request, config_path, launcher)
}

/// `dispatch` on a host already made (its tunables are the constants a test replaces).
pub fn dispatch_with(host: &Host, request: &Value, config_path: &Path, launcher: &Path) -> Result<Value> {
    if request.get("protocol").and_then(Value::as_str) != Some(PROTOCOL) {
        return Err(Error::control("invalid driver protocol"));
    }
    // A malformed request fails here, naming its field, before anything is asked or made.
    let parsed: Request = Request::deserialize(request).map_err(|e| Error::contract(format!("driver request: {e}")))?;
    let platform: NodeConfig = typed(&host.config)?;
    match parsed {
        Request::Capabilities => untyped(&capabilities(host, &platform)?),
        Request::Await(wait) => untyped(&await_ended(host, &wait)),
        Request::Observe(observe) => untyped(&observe_fleet(host, &platform, &observe)?),
        Request::Storage(storage) => run_storage(host, &platform, &storage),
        Request::Exports(exports) => untyped(&mount_exports(host, &platform, &exports)?),
        Request::Unmounts => unmounts(host, &platform),
        Request::Datasets(datasets) => untyped(&dataset_image(host, &platform, &datasets)?),
        Request::Images(images) => image_store(&platform, &images),
        Request::VmSleep(_) | Request::VmWake(_) | Request::VmInhibit(_) => {
            Err(Error::control("sleep operations must be dispatched by the host service"))
        }
        Request::Operation(op) => lifecycle(host, request, &op, config_path, launcher),
    }
}

/// A request's path, resolved.
fn resolved(path: &Path) -> Result<PathBuf> {
    system::resolve(&system::lexical(path))
}

/// `controlRoot` of the platform file.
fn control_root(platform: &NodeConfig) -> Result<PathBuf> {
    let root = platform.control_root.as_deref().ok_or_else(|| Error::key_str("controlRoot"))?;
    system::resolve(&system::lexical(Path::new(root)))
}

/// The fleets' workspaces are under `<controlRoot>/projects`.
fn projects(platform: &NodeConfig) -> Result<PathBuf> {
    Ok(control_root(platform)?.join("projects"))
}

/// What a platform `models` entry offers besides its name: the aliases of its adapters.
#[derive(Deserialize)]
struct ModelAdapters {
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    adapters: BTreeMap<String, serde::de::IgnoredAny>,
}

/// What this host offers. The capability list keeps its order byte-identical on the
/// wire: each capability added since is appended.
fn capabilities(host: &Host, platform: &NodeConfig) -> Result<hostops::Capabilities> {
    let (deps, config) = (&host.deps, &host.config);
    let models: BTreeMap<&String, (&Value, ModelAdapters)> =
        platform.models.iter().map(|(name, model)| Ok((name, (model, typed::<ModelAdapters>(model)?)))).collect::<Result<_>>()?;
    let any_adapters = models.values().any(|(_, m)| !m.adapters.is_empty());
    let adapters_supported = any_adapters && harness::runtime_inputs::supports_provider_options(platform).map_err(harness_error)?;
    let mut capabilities: Vec<&str> = CAPABILITIES.to_vec();
    capabilities.push("custom_apps");
    if adapters_supported {
        capabilities.push("agent_adapters");
    }
    // memory_burst only where the node reclaimer is enabled, so a node without it
    // rejects memoryLimitMiB rather than letting bursts eat guarantees.
    if resources::placement::reclaim_enabled(config).map_err(resource_error)? {
        capabilities.push("memory_burst");
    }
    // Hybrid fleets: each agent on its own named model.
    capabilities.push("agent_models");
    // Network groups: peer_policy needs nftables (the fleet's VM-to-VM table); the
    // others need only tc and the egress proxy.
    if deps.os.which("nft").is_some() {
        capabilities.push("peer_policy");
    }
    capabilities.extend(["egress_allowlist", "upload_limit", "capture_per_vm"]);
    // spec.volumes: one NFS export each, mounted by agent-boot.
    capabilities.push("volumes");
    // ``await`` lists the jobs that ended (a node that sees no job_ended never asks).
    capabilities.push("job_ended");
    let mut listed = Vec::new();
    for (name, (model, offered)) in models {
        let adapters = (adapters_supported && !offered.adapters.is_empty()).then(|| offered.adapters.into_keys().map(Value::String).collect());
        let profile = harness::modelbackend::parse_profile(model).map_err(harness_error)?;
        let model = harness::modelbackend::display_name(&profile).map_err(harness_error)?;
        let mut entry = json!({"name": name, "model": model, "backend": harness::modelbackend::mode_of(&profile)});
        if let Some(adapters) = adapters { entry["adapters"] = Value::Array(adapters); }
        listed.push(entry);
    }
    let runtime_control = harness::runtime_inputs::supports_execution_authority(platform).map_err(harness_error)?;
    let mode = if host.resources.profile.enabled { "managed" } else { "unconfigured" };
    Ok(hostops::Capabilities {
        capabilities: capabilities.into_iter().map(String::from).collect(),
        models: Some(listed),
        // The Affordance apps agents may name (no view paths).
        apps: Some(Value::Array(harness::apps::registry(platform).map_err(harness_error)?.into_iter()
            .map(|(name, app)| json!({"name": name, "machine": app.machine, "description": app.description})).collect())),
        storage: Some(deps.storage.health_status()?),
        execution_authority: Some(json!({"version": CONTROL_VERSION, "qualified": false, "runtime_control": runtime_control})),
        resource_contract: Some(json!({"version": 1, "mode": mode, "qualified": false, "cpu_quantum": 0.01})),
        rest: Map::new(),
    })
}

/// The controller's one wait on every job: the ids of the jobs that ended after byte
/// `after` of jobs/ended.log (its end, for a negative `after`), once one has or after
/// `wait_s`. One stat of that file per poll, however many jobs run.
fn await_ended(host: &Host, wait: &hostops::Await) -> AwaitAnswer {
    let os = &host.deps.os;
    let log = host.root.join("jobs").join("ended.log");
    let size = || std::fs::metadata(&log).map_or(0, |m| m.len());
    if wait.after < 0 {
        return AwaitAnswer { ended: Vec::new(), next: size() as i64 };
    }
    let mut after = wait.after as u64;
    if after > size() {
        after = 0; // rotated
    }
    let deadline = os.monotonic() + wait.wait_s.clamp(0.0, 60.0);
    while size() <= after && os.monotonic() < deadline {
        os.sleep(host.tunables.quick_result_poll_s);
    }
    let lock_path = host.root.join("jobs").join("ended.lock");
    let _lock = log.exists().then(|| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lock_path)
            .ok()
            .filter(|f| kernel::fs::flock(f, libc::LOCK_EX).is_ok())
    }).flatten();
    let text = std::fs::read(&log).unwrap_or_default();
    if after > text.len() as u64 {
        after = 0; // rotated between poll check and lock acquisition
    }
    let fresh = text.get(after as usize..).unwrap_or_default();
    let whole = fresh.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let ended = String::from_utf8_lossy(&fresh[..whole]).lines().map(String::from).collect();
    let mut next = after as usize + whole;
    if next == text.len() && next > 1 << 20 && std::fs::OpenOptions::new().write(true).open(&log).and_then(|f| f.set_len(0)).is_ok() {
        next = 0;
    }
    AwaitAnswer { ended, next: next as i64 }
}

/// A failure of upkeep that must not fail the request it rides on: told, not raised.
fn upkeep(host: &Host, what: &str, outcome: Result<()>) -> Result<()> {
    match outcome {
        Err(exc) if exc.is_os() || exc.is_value() || exc.is_control() => {
            host.deps.os.stderr(&format!("{what} failed: {}", exc.repr()));
            Ok(())
        }
        other => other,
    }
}

/// One observation of a running fleet, with the host's upkeep that rides on it.
fn observe_fleet(host: &Host, platform: &NodeConfig, observe: &hostops::Observe) -> Result<hostops::Observation> {
    let deps = &host.deps;
    let work = resolved(&observe.workspace)?;
    if !system::is_relative_to(&work, &projects(platform)?) {
        return Err(Error::control("observation outside project root"));
    }
    let resource_state = host.resources.status(Some(&observe.fleet_uid)).map_err(resource_error)?;
    let mut observation = crate::observe::observe(deps, &host.tunables.cg, observe, Some(&resource_state))?;
    // A harness start that died mid-burst left its group on the worker CPUs.
    upkeep(host, "harness CPU burst settle", deps.harness.settle_burst(&observe.fleet_uid, &work, &host.config))?;
    // Republishes the fleets' disk usage (status and usage reporting) at most every
    // USAGE_REFRESH_S.
    upkeep(host, "disk quota refresh", deps.quotas.refresh(&observe.fleet_uid).map(drop).map_err(crate::host::export_error))?;
    // WireGuard egress: dead tunnels are replaced and reported with the observation. A
    // failure of this check is the report's `error`, never the observation's.
    host.wireguard_check(&observe.fleet_uid, &work, &observe.spec, &mut observation);
    Ok(observation)
}

/// A fleet's run data: the controller tells the record of a stop, a start, a deletion
/// and a verified copy, or reads it. The host service is the record's one writer; its
/// runner does the archive, release and restore jobs. The answer is the storage
/// record's own, passed on as it is.
fn run_storage(host: &Host, platform: &NodeConfig, storage: &hostops::Storage) -> Result<Value> {
    let work = resolved(&storage.workspace)?;
    if !system::is_relative_to(&work, &projects(platform)?) {
        return Err(Error::control("storage outside project root"));
    }
    let action = match storage.action {
        StorageAction::Stopped => "stopped",
        StorageAction::Start => "start",
        StorageAction::Delete => "delete",
        StorageAction::Verified => "verified",
        StorageAction::Status => "status",
        // The service answers a forget itself, before dispatch.
        StorageAction::Forget | StorageAction::VerifyForget => {
            return Err(Error::control("storage action must be stopped, start, resume, delete, verified or status"));
        }
    };
    let fleet = &storage.fleet;
    let valid = fleet.len() == 36 && fleet.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    if !valid {
        return Err(Error::control("storage needs the fleet id"));
    }
    if node_work(&work) {
        return Ok(json!({"record": null}));
    }
    host.deps.storage.storage(action, &work, fleet, storage.archive)
}

/// A reader or job of a stopped fleet mounts its images (`mount`: root's answer names
/// what still cannot be read) and lets go when done (`let-go`): the last holder unmounts
/// them.
fn mount_exports(host: &Host, platform: &NodeConfig, exports: &hostops::Exports) -> Result<ExportsAnswer> {
    let exportfs = &host.deps.exportfs;
    let projects = projects(platform)?;
    let work = resolved(&exports.workspace)?;
    if system::parts(work.parent().unwrap_or(&work)) != system::parts(&projects) {
        return Err(Error::control("exports names a workspace of this node"));
    }
    if exports.action == ExportsAction::LetGo {
        return Ok(ExportsAnswer { unmounted: Some(Value::from(exportfs.let_go(&work)?)), ..Default::default() });
    }
    let mounted = Value::from(exportfs.mount_workspace(&work)?);
    // Root's answer: it alone can tell an image (its marker) from a file of that name.
    let mut unavailable = BTreeMap::new();
    for path in exportfs.exports(&work)? {
        if let Some(problem) = exportfs.unavailable(Path::new(&path))?.filter(|p| !p.is_empty()) {
            unavailable.insert(path, Value::from(problem));
        }
    }
    Ok(ExportsAnswer { mounted: Some(mounted), unavailable: Some(unavailable), unmounted: None })
}

/// For an operator: the unmounts stuck in the kernel and a writeback drain, which only
/// root can see (their kernel stacks), and how many storage images are mounted (in this
/// service's mount namespace). Reads /proc only.
fn unmounts(host: &Host, platform: &NodeConfig) -> Result<Value> {
    let Value::Object(mut answer) = host.deps.unmounts.look(None).map_err(crate::host::export_error)?.to_json() else {
        return Err(Error::type_error("the unmounts look is not a mapping"));
    };
    let root = platform.control_root.as_deref().ok_or_else(|| Error::key_str("controlRoot"))?;
    answer.insert("image_mounts".into(), Value::from(host.deps.exportfs.mounted_images(Path::new(root))?));
    Ok(Value::Object(answer))
}

/// The dataset cache's versions are export images: the controller fills and evicts
/// them, root mounts and unmounts them. Only a version's own directory, named by its
/// digest.
fn dataset_image(host: &Host, platform: &NodeConfig, datasets: &hostops::Datasets) -> Result<DatasetsAnswer> {
    let digest = &datasets.digest;
    if !(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {
        return Err(Error::control("datasets needs the version's digest"));
    }
    let path = control_root(platform)?.join("datasets").join(digest);
    let exportfs = &host.deps.exportfs;
    let changed = match datasets.action {
        // an empty directory becomes an empty image, the directory's owner's
        DatasetsAction::Image => exportfs.ensure(&path, None, Some(false))?,
        // complete: read-only from here
        DatasetsAction::Seal => exportfs.ensure(&path, Some(true), Some(false))?,
        // before it is removed
        DatasetsAction::Release => exportfs.release(&path)?,
    };
    Ok(DatasetsAnswer { changed: Value::from(changed) })
}

/// The image store's eviction: the controller decides and marks a tag, root deletes its
/// bytes (the driver wrote them). Only a tag with a marker, only its own directory and
/// build copy, never the golden image. An eviction answers the store's own record.
fn image_store(platform: &NodeConfig, images: &hostops::Images) -> Result<Value> {
    let root = system::lexical(Path::new(platform.control_root.as_deref().ok_or_else(|| Error::key_str("controlRoot"))?));
    match images.action {
        ImagesAction::Status => {
            let evicting = nodecore::imagestore::ImageStore::new(&root)?.evicting()?.into_iter().collect();
            untyped(&ImagesAnswer { evicting: Some(evicting), freed_bytes: None })
        }
        ImagesAction::Evict => {
            let golden = platform.rest.get("goldenImage").and_then(Value::as_str).filter(|g| !g.is_empty()).map(|g| system::lexical(Path::new(g)));
            untyped(&nodecore::imagestore::remove_bytes(&root, images.tag.as_deref().unwrap_or_default(), golden.as_deref())?)
        }
    }
}

/// The storage health dispatch reads before a job that needs it.
#[derive(Deserialize)]
struct Health {
    ready: bool,
    #[serde(default)]
    detail: Option<String>,
}

/// A lifecycle operation: answer its job's result if it has one; else start its worker
/// (once: a live worker is waited for) and answer its result if it ends within
/// quick_result_s, or that it is pending (the controller waits with ``await``).
fn lifecycle(host: &Host, request: &Value, op: &Operation, config_path: &Path, launcher: &Path) -> Result<Value> {
    let (deps, os) = (&host.deps, &host.deps.os);
    let id = op.operation_id.as_str();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(Error::control("invalid operation identity"));
    }
    let job = host.root.join("jobs").join(id);
    system::mkdir_p(&job)?;

    let finished = |result: Value| -> Result<Value> {
        let (receipt, error) = match &result {
            Value::Object(fields) => (fields.get("execution_receipt"), fields.get("error")),
            Value::Array(fields) if fields.len() <= 2 => (fields.first(), fields.get(1)),
            _ => return Err(Error::value("invalid saved job result")),
        };
        match receipt {
            Some(receipt) => validate_receipt(op, &nodecore::control::plan_digest(request)?, receipt)?,
            None if op.permission.is_some() => {
                return Err(Error::control("effect receipt is missing"));
            }
            None => {}
        }
        if crate::truthy(error) {
            let (from, to) = (job.join("result.json"), job.join(format!("failure-{}.json", os.time_ns())));
            std::fs::rename(&from, &to).map_err(|e| {
                let mut error = Error::io(e, Some(&from));
                error.filename2 = Some(Value::from(system::path_str(&to)));
                error
            })?;
        }
        Ok(result)
    };

    system::locked(&job.join("launch.lock"))?.with(|| {
        if let Some(saved) = system::read(&job.join("request.json"))?.filter(|r| !r.is_null()) {
            if nodecore::control::plan_digest(&saved)? != nodecore::control::plan_digest(request)? {
                return Err(Error::control("operation identity reused with different input"));
            }
        }
        if let Some(result) = system::read(&job.join("result.json"))?.filter(|r| !r.is_null()) {
            return finished(result);
        }
        let identity = read_identity(&job.join("process.json"))?;
        if !os.alive(identity.as_ref()) {
            if !matches!(op.operation, Lifecycle::Message(_) | Lifecycle::Messages(_)) {
                let health: Health = typed(&deps.storage.health_status()?)?;
                if !health.ready {
                    let error = health.detail.ok_or_else(|| Error::key_str("detail"))?;
                    let failure = Failure { error, operation_id: Some(id.into()), code: Some(FailureCode::Unavailable), cause: None };
                    return untyped(&failure);
                }
            }
            system::atomic_json(&job.join("request.json"), request)?;
            let log_path = job.join("worker.log");
            let log = system::open_append(&log_path)?;
            let argv = os.worker_command(launcher, config_path, &job);
            let spawned = os.popen(&argv, Some(&log), &log);
            let mut process = crate::errors::finally(spawned, system::close_fd(std::os::fd::IntoRawFd::into_raw_fd(log)))?;
            kernel::fs::atomic_json(&job.join("process.json"), &os.process_identity(i64::from(process.pid())))?;
            // A short job (an image reuse, a message, a start refused for capacity) is
            // answered in this call. A long one is answered pending; the controller then
            // waits on it (``await``) and collects it when it ends.
            let deadline = os.monotonic() + host.tunables.quick_result_s;
            while os.monotonic() < deadline && process.poll().is_none() {
                os.sleep(host.tunables.quick_result_poll_s);
            }
            if let Some(result) = system::read(&job.join("result.json"))?.filter(|r| !r.is_null()) {
                return finished(result);
            }
        }
        untyped(&Pending { status: "pending".into(), operation_id: id.into(), detail: format!("{} in progress", op.operation.kind()) })
    })
}
/// The node's shared storage is ready, else Unavailable with why.
fn storage_ready(deps: &Deps) -> Result<()> {
    let health: Health = typed(&deps.storage.health_status()?)?;
    if !health.ready {
        return Err(Error::unavailable(health.detail.unwrap_or_default()));
    }
    Ok(())
}
