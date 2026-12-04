//! Shared host-daemon infrastructure used by both the Firecracker host (`multiplet-host`)
//! and remote/container host daemons: Unix socket server, maintenance threads, common
//! `hostops` validation & handlers, job worker receipt framing, and safe host-job erasure.

use hostbase::errors::{Error, Result};
use hostbase::hostops::{
    self, AwaitAnswer, Failure, ImagesAction, ImagesAnswer, Operation, Pending, Receipt,
    CONTROL_VERSION,
};
use hostbase::system;
use multiplet_kernel as kernel;
use multiplet_meter::effects::heartbeat;
use nodecore::{guest_files, host_socket};
use serde::Deserialize;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Configuration for [`serve_socket`].
pub struct SocketConfig {
    pub socket: PathBuf,
    pub control_root: PathBuf,
    pub uid: u32,
    pub gid: u32,
    pub label: &'static str,
    pub thread_name: &'static str,
}

/// Bind `cfg.socket` (recording `<control_root>/host-socket`), enforce peer UID matching
/// (`uid` or root) and the `driver.request_workers` concurrency cap, and serve requests.
pub fn serve_socket<G, D>(
    listener: std::os::unix::net::UnixListener,
    cfg: SocketConfig,
    guest: G,
    dispatch: D,
) -> Result<()>
where
    G: Fn(&guest_files::Request) -> Result<guest_files::Reply> + Send + Sync + 'static,
    D: Fn(&[u8]) -> Result<Vec<u8>> + Send + Sync + 'static,
{
    let guest = Arc::new(guest);
    let dispatch = Arc::new(dispatch);
    let control_root = Arc::new(cfg.control_root);
    let busy = Arc::new((Mutex::new(0u64), Condvar::new()));

    for connection in listener.incoming() {
        let connection = match connection {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            other => other.map_err(|err| Error::io(err, Some(&cfg.socket)))?,
        };
        match host_socket::peer_uid(&connection) {
            Ok(actual) if actual == cfg.uid || actual == 0 => (),
            Ok(_) => continue,
            Err(err) => {
                eprintln!("{}: could not verify socket peer: {err}", cfg.label);
                continue;
            }
        }
        let limit = multiplet_config::get().driver.request_workers.max(1);
        drop(
            busy.1
                .wait_while(busy.0.lock().unwrap(), |n| *n >= limit)
                .map(|mut n| *n += 1),
        );
        let slot = Slot(busy.clone());
        let (root, guest, dispatch) = (control_root.clone(), guest.clone(), dispatch.clone());
        let label = cfg.label;
        if let Err(err) = thread::Builder::new()
            .name(cfg.thread_name.into())
            .spawn(move || {
                let _slot = slot;
                if let Err(err) = host_socket::serve_connection(
                    connection,
                    &root,
                    |req| guest(req),
                    |req| {
                        let raw = serde_json::to_vec(req).map_err(|e| Error::value(e.to_string()))?;
                        let out = dispatch(&raw)?;
                        serde_json::from_slice(&out).map_err(|e| Error::value(e.to_string()))
                    },
                ) {
                    eprintln!("{label}: socket request failed: {err}");
                }
            })
        {
            eprintln!("{label}: could not serve socket request: {err}");
        }
    }
    Ok(())
}

struct Slot(Arc<(Mutex<u64>, Condvar)>);

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0 .0.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
        self.0 .1.notify_one();
    }
}

/// Handle returned by [`start_maintenance`]; dropping it stops all background threads cleanly.
pub struct Maintenance {
    stopped: crate::job_retention::Stopped,
    retention: crate::job_retention::Stopped,
}

impl Drop for Maintenance {
    fn drop(&mut self) {
        self.stopped.set();
        self.retention.set();
    }
}

/// Start the four standard host maintenance loops: job retention, child reaping, idle-sleep
/// watcher, and the L2 execution-meter heartbeat recorder.
pub fn start_maintenance(
    retention: crate::job_retention::Stopped,
    control_root: &Path,
    platform_path: &Path,
    label: &'static str,
    on_idle_tick: impl Fn(&Path, &Path) + Send + 'static,
) -> Result<Maintenance> {
    let maintenance = Maintenance {
        stopped: crate::job_retention::Stopped::default(),
        retention,
    };

    let stopped = maintenance.stopped.clone();
    thread::Builder::new()
        .name(format!("{label}-reaper"))
        .spawn(move || {
            while !stopped.wait(0.5) {
                system::cleanup_children();
            }
        })
        .map_err(|err| Error::io(err, None))?;

    let stopped = maintenance.stopped.clone();
    let watch_root = control_root.to_path_buf();
    let watch_platform = platform_path.to_path_buf();
    thread::Builder::new()
        .name(format!("{label}-idle-sleep"))
        .spawn(move || {
            while !stopped.wait(multiplet_config::get().sleep.idle_tick_s) {
                on_idle_tick(&watch_root, &watch_platform);
            }
        })
        .map_err(|err| Error::io(err, None))?;

    let mut recorder = heartbeat::Recorder::new(control_root, true);
    match recorder.boot() {
        Err(err) => eprintln!("effects: {label} recorder unavailable: {err}"),
        Ok(_) => {
            let stopped = maintenance.stopped.clone();
            thread::Builder::new()
                .name(format!("{label}-heartbeat"))
                .spawn(move || {
                    while !stopped.wait(multiplet_config::get().usage.heartbeat_s) {
                        if let Err(err) = recorder.beat() {
                            eprintln!("effects: heartbeat failed: {err}");
                        }
                    }
                })
                .map_err(|err| Error::io(err, None))?;
        }
    }

    Ok(maintenance)
}

/// Verify an operation id is 32 lowercase hex digits.
pub fn validate_operation_id(id: &str) -> Result<()> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::control("invalid operation identity"));
    }
    Ok(())
}

/// Verify a dataset digest is 64 lowercase hex digits.
pub fn validate_dataset_digest(digest: &str) -> Result<()> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::control("datasets needs the version's digest"));
    }
    Ok(())
}

/// Verify `workspace` is a direct child of `<control_root>/projects`.
pub fn validate_exports_workspace(workspace: &Path, control_root: &Path) -> Result<PathBuf> {
    let projects = system::resolve(&system::lexical(&control_root.join("projects")))?;
    let work = system::resolve(&system::lexical(workspace))?;
    if system::parts(work.parent().unwrap_or(&work)) != system::parts(&projects) {
        return Err(Error::control("exports names a workspace of this node"));
    }
    Ok(work)
}

/// Poll `<host_root>/jobs/ended.log` for newly ended job IDs, truncating once it exceeds 1 MiB.
pub fn await_ended(host_root: &Path, wait: &hostops::Await) -> AwaitAnswer {
    let log = host_root.join("jobs").join("ended.log");
    let size = || fs::metadata(&log).map_or(0, |m| m.len());
    if wait.after < 0 {
        return AwaitAnswer {
            ended: Vec::new(),
            next: size() as i64,
        };
    }
    let mut after = wait.after as u64;
    if after > size() {
        after = 0;
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait.wait_s.clamp(0.0, 60.0));
    while size() <= after && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let text = fs::read(&log).unwrap_or_default();
    let fresh = text.get(after as usize..).unwrap_or_default();
    let whole = fresh.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let ended = String::from_utf8_lossy(&fresh[..whole])
        .lines()
        .map(String::from)
        .collect();
    let mut next = after as usize + whole;
    if next == text.len()
        && next > 1 << 20
        && fs::OpenOptions::new()
            .write(true)
            .open(&log)
            .and_then(|f| f.set_len(0))
            .is_ok()
    {
        next = 0;
    }
    AwaitAnswer {
        ended,
        next: next as i64,
    }
}

/// Answer `hostops::Images` (`status` / `evict`) against `<control_root>`.
pub fn handle_images(
    images: &hostops::Images,
    control_root: &Path,
    golden_image: Option<&Path>,
) -> Result<ImagesAnswer> {
    match images.action {
        ImagesAction::Status => {
            let evicting = nodecore::imagestore::ImageStore::new(control_root)?
                .evicting()?
                .into_iter()
                .collect();
            Ok(ImagesAnswer {
                evicting: Some(evicting),
                freed_bytes: None,
            })
        }
        ImagesAction::Evict => {
            let removed = nodecore::imagestore::remove_bytes(
                control_root,
                images.tag.as_deref().unwrap_or_default(),
                golden_image,
            )?;
            Ok(ImagesAnswer {
                evicting: None,
                freed_bytes: Some(i64::try_from(removed.freed_bytes).unwrap_or(i64::MAX)),
            })
        }
    }
}

#[derive(Deserialize)]
struct SavedJobEnvelope {
    #[serde(default)]
    execution_receipt: Option<Receipt>,
    #[serde(default)]
    error: Option<String>,
}

/// Validate a stored job `result.json`'s `execution_receipt` against the frozen `op` & `digest`.
pub fn validate_receipt(op: &Operation, digest: &str, receipt: &Receipt) -> Result<()> {
    let ok = receipt.version == CONTROL_VERSION
        && receipt.operation_id == op.operation_id
        && receipt.action == op.operation.kind()
        && receipt.uid == op.fleet_uid
        && receipt.input_digest == digest
        && receipt.permission == op.permission;
    if !ok {
        return Err(Error::control("effect receipt does not match frozen operation"));
    }
    Ok(())
}

/// Stamp a worker outcome with `execution_receipt`, write `<job>/result.json` atomically,
/// and append `<operation_id>\n` to `<host_root>/jobs/ended.log`.
pub fn write_job_result(
    job: &Path,
    op: &Operation,
    request_digest: &str,
    outcome: Result<hostops::Rest>,
    now: f64,
    label: &str,
) -> Result<()> {
    let result: hostops::Rest = match outcome {
        Ok(fields) => fields,
        Err(exc) => {
            eprintln!("{label}: job {} failed: {exc}", op.operation_id);
            let cause = (exc.kind() == kernel::Kind::Refused).then(|| {
                exc.attrs
                    .get("cause")
                    .and_then(|v| v.as_str())
                    .unwrap_or("refused")
                    .to_owned()
            });
            let failure = Failure {
                error: exc.to_string(),
                operation_id: Some(op.operation_id.clone()),
                code: Some(hostops::failure_code(&exc)),
                cause,
            };
            let bytes = serde_json::to_vec(&failure).map_err(|e| Error::value(e.to_string()))?;
            serde_json::from_slice(&bytes).map_err(|e| Error::value(e.to_string()))?
        }
    };

    let receipt = Receipt {
        version: CONTROL_VERSION,
        operation_id: op.operation_id.clone(),
        action: op.operation.kind().into(),
        uid: op.fleet_uid.clone(),
        input_digest: request_digest.to_owned(),
        permission: op.permission.clone(),
        effect: result,
        at: now,
    };
    let signed = serde_json::to_value(&receipt).map_err(|e| Error::value(e.to_string()))?;
    let mut stamped = receipt.effect;
    stamped.insert("execution_receipt".into(), signed);
    kernel::fs::atomic_json(&job.join("result.json"), &stamped)?;

    let line = format!("{}\n", op.operation_id);
    let ended = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(job.with_file_name("ended.log"));
    if let Err(e) = ended.and_then(|mut f| f.write_all(line.as_bytes())) {
        eprintln!("{label}: ended job not logged: {e}");
    }
    Ok(())
}

/// Launch or poll an async lifecycle worker under `<host_root>/jobs/<operation_id>/launch.lock`,
/// validating input digest and execution receipt on cached `result.json` before returning.
pub fn dispatch_job(
    host_root: &Path,
    request_json: &[u8],
    request_digest: &str,
    op: &Operation,
    exe: &Path,
    platform_path: &Path,
) -> Result<Vec<u8>> {
    validate_operation_id(&op.operation_id)?;
    let job = host_root.join("jobs").join(&op.operation_id);
    system::mkdir_p(&job)?;

    let finished = |raw: Vec<u8>| -> Result<Vec<u8>> {
        let env: SavedJobEnvelope = serde_json::from_slice(&raw)
            .map_err(|_| Error::control("effect receipt does not match frozen operation"))?;
        let receipt = env
            .execution_receipt
            .as_ref()
            .ok_or_else(|| Error::control("effect receipt is missing"))?;
        validate_receipt(op, request_digest, receipt)?;
        if env.error.as_deref().is_some_and(|e| !e.is_empty()) {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let _ = fs::rename(
                job.join("result.json"),
                job.join(format!("failure-{}.json", ts)),
            );
        }
        Ok(raw)
    };

    system::locked(&job.join("launch.lock"))?.with(|| {
        if let Some(saved) = system::read(&job.join("request.json"))?.filter(|r| !r.is_null()) {
            if nodecore::control::plan_digest(&saved)? != request_digest {
                return Err(Error::control("operation identity reused with different input"));
            }
        }
        if let Ok(raw) = fs::read(job.join("result.json")) {
            if !raw.is_empty() && raw.trim_ascii() != b"null" {
                return finished(raw);
            }
        }

        let live_worker = kernel::fs::read::<kernel::process::Identity>(&job.join("process.json"))?
            .is_some_and(|id| id.alive());
        if !live_worker {
            kernel::fs::atomic_write(&job.join("request.json"), request_json)?;
            let log = system::open_append(&job.join("worker.log"))?;
            let log_err = log.try_clone().map_err(|e| Error::io(e, None))?;
            let mut child = Command::new(exe)
                .arg(platform_path)
                .arg("--work")
                .arg(&job)
                .stdin(Stdio::null())
                .stdout(log)
                .stderr(log_err)
                .spawn()
                .map_err(|e| Error::control(format!("spawn host job worker: {e}")))?;
            let pid_id = system::process_identity(i64::from(child.id()));
            let _ = kernel::fs::atomic_json(&job.join("process.json"), &pid_id);

            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            if let Ok(raw) = fs::read(job.join("result.json")) {
                if !raw.is_empty() && raw.trim_ascii() != b"null" {
                    return finished(raw);
                }
            }
        }

        let pending = Pending {
            status: "pending".into(),
            operation_id: op.operation_id.clone(),
            detail: format!("{} in progress", op.operation.kind()),
        };
        serde_json::to_vec(&pending).map_err(|e| Error::value(e.to_string()))
    })
}

/// Count `(files, bytes)` under `path` without following symlinks.
pub fn dir_totals(path: &Path) -> (i128, i128) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if !meta.is_dir() {
        return (1, i128::from(meta.len()));
    }
    let mut files = 0i128;
    let mut bytes = 0i128;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.is_dir() {
                stack.push(p);
            } else {
                files += 1;
                bytes += i128::from(m.len());
            }
        }
    }
    (files, bytes)
}

#[derive(Deserialize)]
struct JobOwner {
    workspace: Option<PathBuf>,
    fleet_uid: Option<String>,
}

fn sync_dir(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|err| Error::io(err, Some(path)))
}

/// Erase all host jobs belonging to `(work, uid)` under `<host_root>/jobs`: refuses symlinks
/// and still-alive workers, atomically stages into `<host_root>/forgotten-jobs/<fleet>`,
/// deletes, and returns `(former_rel_paths, files, bytes)`.
pub fn forget_host_jobs(
    host_root: &Path,
    work: &Path,
    uid: &str,
    dry: bool,
) -> Result<(Vec<String>, i128, i128)> {
    let fleet_name = work
        .file_name()
        .ok_or_else(|| Error::control("workspace has no directory name"))?;
    let staged = host_root.join("forgotten-jobs").join(fleet_name);
    let mut former = Vec::new();
    let (mut files, mut bytes) = dir_totals(&staged);

    let jobs_dir = host_root.join("jobs");
    if let Ok(entries) = fs::read_dir(&jobs_dir) {
        let mut job_dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        job_dirs.sort();
        for job in job_dirs {
            let request = job.join("request.json");
            if !request.is_file() {
                continue;
            }
            if job.is_symlink() {
                return Err(Error::control("fleet driver job is a symbolic link"));
            }
            let Some(owner) = kernel::fs::read::<JobOwner>(&request)? else {
                continue;
            };
            let matches = owner.workspace.is_some_and(|w| w.starts_with(work))
                || (!uid.is_empty() && owner.fleet_uid.as_deref() == Some(uid));
            if !matches {
                continue;
            }
            if kernel::fs::read::<kernel::process::Identity>(&job.join("process.json"))?
                .is_some_and(|id| id.alive())
            {
                return Err(Error::control("fleet driver job is busy"));
            }
            if let Ok(rel) = job.strip_prefix(host_root) {
                former.push(rel.to_string_lossy().into_owned());
            }
            let (f, b) = dir_totals(&job);
            files += f;
            bytes += b;
            if !dry {
                system::mkdir_p(&staged)?;
                let dest = staged.join(job.file_name().expect("job name"));
                fs::rename(&job, &dest).map_err(|err| Error::io(err, Some(&job)))?;
                sync_dir(&staged)?;
                sync_dir(&jobs_dir)?;
            }
        }
    }
    if !dry && staged.exists() {
        fs::remove_dir_all(&staged).map_err(|err| Error::io(err, Some(&staged)))?;
        if let Some(parent) = staged.parent() {
            sync_dir(parent)?;
        }
    }
    Ok((former, files, bytes))
}
