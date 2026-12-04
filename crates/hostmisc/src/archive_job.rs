//! The archive job (run_storage `Kind::Archive`): pack a fleet's stop into the next
//! version under the archive root, from a snapshot of the stopped run folder, by a packer
//! process capped in the bulk group; the packer verifies the archive before publishing its
//! seal. The record decides when, retries and cancels (run_storage); a start takes the
//! snapshot itself when it comes first (`before_start`).
//!
//! **Restarts.** The packer outlives its service (`KillMode=process`). The service names it
//! in the fleet's record (`Job::packer`, its process identity) before it begins, and a
//! service that begins the job again while it lives adopts it: no snapshot, no new attempt,
//! the version and the log left as they are. The packer works only while the record names
//! it: an older service, which drops the field when it rewrites the record, or a job called
//! off or replaced while no service ran, ends it within a heartbeat (`disowned`). The
//! service enforces the limits (`storage.pack_limit_s`, `storage.pack_stall_s`, called off)
//! while it runs; an adopting one counts the limit from the packer's own start. A packer
//! that finds no service just finishes and leaves its seal and result: the next service
//! settles the attempt from them.

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use multiplet_kernel::clock::{monotonic, wall_time};
use multiplet_kernel::process::Identity;
use multiplet_kernel::{fs as kfs, Error, Kind, Result};
use nodecore::run_storage::{self, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::node::{export_error, Node};

/// The packer's heartbeat.
pub const PROGRESS: &str = "runtime/archive.progress";
pub const LOG: &str = "runtime/archive-pack.log";
pub const SEAL: &str = ".seal.json";
/// The packer's own account of why it failed.
pub const FAILURE: &str = ".failure.json";
/// Held while a pack reads the fleet's disks.
pub const CLAIM: &str = "runtime/archive.claim";
/// Workers the cap holds: the packer and search shards' base share,
/// then one worker per PACK_WORKER_MIB.
pub const PACK_BASE_MIB: i64 = 2048;
pub const PACK_WORKER_MIB: i64 = 768;
/// The archive budget in seconds (latency doctrine): slower is logged as a warning.
pub const PACK_BUDGET: f64 = 60.0;
/// `<n>.snapshot/<fleet>`: the stopped run folder the pack reads.
pub const SNAPSHOT: &str = ".snapshot";
/// Seconds; latency doctrine: a stall past a second is logged.
pub const SNAPSHOT_BUDGET: f64 = 1.0;
/// `<n>.mounts`: the pack's VM-disk mount points.
pub const MOUNTS: &str = ".mounts";
/// The VMs' private exports (exportfs `VMS`): each is copied with its parent.
pub const EXPORT_VMS: &str = "vms";

/// How a pack reads the stopped run folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Snapshot {
    /// A clone sharing blocks with the run folder; without reflinks the live folder is packed.
    Reflink,
    /// A clone, by reflink where the filesystem can, else a copy.
    Copy,
    /// No snapshot: the live folder, and a start waits for the pack.
    Off,
}

/// The node's archive settings (`archive` of the platform config).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Settings {
    pub enabled: bool,
    pub root: Option<PathBuf>,
    pub disks: bool,
    pub limit: i64,
    pub memory_mib: i64,
    pub snapshot: Snapshot,
}

/// Archiving is on by default; without an archive root or a control root there is
/// nowhere to put archives, and it is off.
pub fn settings(config: &Value) -> Result<Settings> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct Stated {
        root: Option<PathBuf>,
        enabled: Option<bool>,
        disks: Option<bool>,
    }
    let invalid = |e: serde_json::Error| Error::invalid(format!("archive settings: {e}"));
    let archive = &config["archive"];
    let stated: Stated = Option::deserialize(archive).map_err(invalid)?.unwrap_or_default();
    let control_root = config.get("controlRoot").and_then(Value::as_str).filter(|root| !root.is_empty());
    let root = stated.root.filter(|root| !root.as_os_str().is_empty())
        .or_else(|| control_root.map(|root| Path::new(root).join("run-archives")));
    Ok(Settings {
        enabled: root.is_some() && stated.enabled.unwrap_or(true),
        root,
        // Raw VM disks are not packed by default: saved runs keep writable volumes,
        // transcripts, traces, and metadata (an explicit archive.disks=true still opts in).
        disks: stated.disks.unwrap_or(false),
        limit: multiplet_config::get().storage.pack_limit_s as i64,
        memory_mib: multiplet_config::get().storage.pack_memory_mib as i64,
        snapshot: archive.get("snapshot").and_then(|mode| Snapshot::deserialize(mode).ok()).unwrap_or(Snapshot::Reflink),
    })
}

/// Directories of every tokenizer the node's models use, so a fleet's pinned
/// tokenizers can be found by hash and shipped with its archive.
pub fn tokenizer_dirs(config: &Value) -> Vec<PathBuf> {
    let models = config.get("models").and_then(Value::as_object).into_iter().flat_map(|models| models.values());
    let mut found: Vec<PathBuf> = std::iter::once(config).chain(models)
        .filter_map(|profile| profile.get("tokenizer")?.as_str().filter(|path| !path.is_empty()))
        .filter_map(|path| Path::new(path).parent().map(Path::to_path_buf))
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Workers of a pack capped at `memory_mib` on `cpus` CPUs: between 1 and 64.
pub fn pack_workers(memory_mib: i64, cpus: usize) -> u32 {
    let held = memory_mib.saturating_sub(PACK_BASE_MIB) / PACK_WORKER_MIB;
    (cpus as i64).min(held).clamp(1, 64) as u32
}

/// Count CPUs named in a Linux cpuset list (e.g. `"34-65"` -> 32, `"0,2-3,8"` -> 4).
fn parse_cpu_list(text: &str) -> Option<usize> {
    let mut total = 0usize;
    for part in text.trim().split(',').filter(|s| !s.is_empty()) {
        if let Some((a, b)) = part.split_once('-') {
            let start: usize = a.trim().parse().ok()?;
            let end: usize = b.trim().parse().ok()?;
            if end < start {
                return None;
            }
            total = total.checked_add(end - start + 1)?;
        } else {
            let _: usize = part.trim().parse().ok()?;
            total = total.checked_add(1)?;
        }
    }
    (total > 0).then_some(total)
}

/// CPUs available to the packer: its bulk cgroup's cpuset when configured (multiplet-host
/// itself may be pinned to a smaller control cpuset), else the process's own parallelism.
fn bulk_cpus(group: Option<&Path>) -> usize {
    if let Some(dir) = group {
        for file in ["cpuset.cpus.effective", "cpuset.cpus"] {
            if let Ok(text) = fs::read_to_string(dir.join(file)) {
                if let Some(n) = parse_cpu_list(&text) {
                    return n;
                }
            }
        }
    }
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// The archive's relative-path filter (multiplet_archive.runfolder.hidden).
pub fn hidden(path: &str) -> bool {
    fn member(path: &str, record: &str) -> bool {
        let Some(rest) = path.strip_prefix(record) else { return false };
        rest.is_empty() || rest.starts_with('/') || rest.strip_prefix('.').is_some_and(|digits|
            digits.starts_with(|c: char| matches!(c, '1'..='9')) && digits.bytes().all(|c| c.is_ascii_digit()))
    }
    let path = path.trim_matches('/');
    let (top, inside) = path.split_once('/').unwrap_or((path, ""));
    match top {
        "runtime" if !inside.is_empty() => !["runtime/models.json", "runtime/address-guard.json"].iter().any(|record| member(path, record)),
        "network" if !inside.is_empty() => !["network/connections.log", "network/egress"].iter().any(|record| member(path, record)),
        "vms" => inside.split_once('/').is_some_and(|(_, rest)| !rest.is_empty() && !member(rest, "console.log")),
        "keys" | "images" | "ingress-last-seen" => true,
        _ => false,
    }
}

fn version_number(name: &std::ffi::OsStr) -> Option<u64> {
    let name = name.to_str()?;
    name.bytes().all(|byte| byte.is_ascii_digit()).then(|| name.parse().ok()).flatten()
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn os(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::os(&e, Some(path))
}

/// Remove a directory tree; a symlink in its place is left.
fn remove_tree(path: &Path) {
    if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        let _ = fs::remove_dir_all(path);
    }
}

// ------------------------------------------------------------------- the packer ---

/// What the supervisor asks of the packer (its one argument, as JSON).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub work: PathBuf,
    pub out: PathBuf,
    /// The folder packed: the snapshot, or the live run folder (`work`).
    pub project: Option<PathBuf>,
    pub disks: bool,
    pub tokenizers: Vec<PathBuf>,
    pub node_root: Option<PathBuf>,
    pub workers: u32,
    /// The storage job (run_storage `Job::id`) the pack is for. The packer begins once its
    /// input closes (the service has named it in the fleet's record by then) and works only
    /// while the record names this job and this packer (`Job::packer`): otherwise it ends
    /// itself within a heartbeat, removing its partial version. None: nobody records it.
    #[serde(default)]
    pub storage_job: Option<u64>,
}

/// The packer's progress (`PROGRESS`): `{"at", "jobs"}`, written at most every `every`
/// seconds as work completes. Called from the packer's threads, so locked.
pub struct Heartbeat {
    pub path: PathBuf,
    pub every: f64,
    state: Mutex<(u64, Option<f64>)>,
}

impl Heartbeat {
    pub fn new(path: PathBuf, every: f64) -> Self {
        Heartbeat { path, every, state: Mutex::new((0, None)) }
    }
    pub fn beat(&self, jobs: u64, force: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.0 = state.0.saturating_add(jobs);
        let now = monotonic();
        if !force && state.1.is_some_and(|last| now - last < self.every) {
            return Ok(());
        }
        state.1 = Some(now);
        kfs::atomic_json(&self.path, &json!({"at": wall_time(), "jobs": state.0}))
    }
    fn progress(&self, jobs: u64) {
        if let Err(error) = self.beat(jobs, false) {
            eprintln!("archive pack progress: {error}");
        }
    }
}

/// The packer outlives a restart of the service that started it (`KillMode=process`); the
/// next service adopts it (`pack_stop`), or it ends itself once the record no longer names it.
/// The fleet's record names storage job `id` and this packer (`me`). A record that cannot
/// be read now says nothing: the next heartbeat asks again.
fn named(work: &Path, id: u64, me: &Identity) -> bool {
    run_storage::read(work).map_or(true, |record| record.job.is_some_and(|job| job.id == id && job.packer.as_ref() == Some(me)))
}

/// The record no longer names this packer: end, with every worker it forked and the
/// version it was writing (`.run-pack-<pid>-*` beside `out`, and `out` once it wrote it).
fn disowned(out: &Path, wrote_out: bool) -> ! {
    eprintln!("archive_job: the fleet's record no longer names this pack: it ends");
    let pid = std::process::id();
    let _ = kill_session(pid as i32);
    let own = format!(".run-pack-{pid}-");
    if let Some(entries) = out.parent().and_then(|parent| fs::read_dir(parent).ok()) {
        for entry in entries.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&own)) {
            remove_tree(&entry.path());
        }
    }
    if wrote_out {
        remove_tree(out);
    }
    unsafe { libc::_exit(3) }
}

/// The fleet's newest saved earlier stop (a version folder, sealed) beside `out`,
/// or None: its unchanged files are reused by this stop.
pub fn previous(out: &Path) -> Option<PathBuf> {
    let own = version_number(out.file_name()?)?;
    let folder = out.parent()?;
    fs::read_dir(folder).ok()?.flatten()
        .filter_map(|entry| Some((version_number(&entry.file_name())?, entry.path())))
        .filter(|(number, version)| *number < own && version.join("manifest.json").is_file() && kfs::sibling(version, SEAL).is_file())
        .max_by_key(|(number, _)| *number)
        .map(|(_, version)| version)
}

/// Pack `job.project` into `job.out`, seal it, and write the seal and the result records
/// around the archive engine's two phases. The error is the packer's account of the failure
/// (`<Class>: <message>`; a `DataError` is permanent).
pub fn pack_and_seal(job: &Job) -> std::result::Result<(), String> {
    pack(job).map_err(|failure| failure.error)
}

#[derive(Serialize, Deserialize)]
struct Failure {
    error: String,
    permanent: Option<bool>,
}

fn pack(job: &Job) -> std::result::Result<(), Failure> {
    use multiplet_archive::{runpack, seal};
    let failed = |error, permanent| Failure { error, permanent: Some(permanent) };
    let kernel = |e: Error| failed(format!("{}: {}", e.class(), e.message), false);
    let engine = |e: multiplet_spec::Error| failed(format!("{}: {e}", e.kind), e.kind == "DataError");
    let beat = Heartbeat::new(job.work.join(PROGRESS), 1.0);
    let owner = match job.storage_job {
        Some(id) => {
            // The service names this packer in the record, then closes its input.
            std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).map_err(|e| failed(format!("IoError: the packer's input: {e}"), false))?;
            let me = Identity::of(i64::from(std::process::id())).ok_or_else(|| failed("IoError: the packer has no identity".into(), false))?;
            if !named(&job.work, id, &me) {
                disowned(&job.out, false);
            }
            let (work, out, every) = (job.work.clone(), job.out.clone(), beat.every);
            let watched = me.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs_f64(every));
                if !named(&work, id, &watched) {
                    disowned(&out, false);
                }
            });
            Some((id, me))
        }
        None => None,
    };
    beat.beat(0, false).map_err(kernel)?;
    let started = monotonic();
    let previous = previous(&job.out);
    let options = runpack::Options {
        source: Some(&job.work),
        node_root: job.node_root.as_deref(),
        disks: job.disks,
        workers: job.workers,
        previous: previous.as_deref(),
        ..Default::default()
    };
    let project = job.project.as_deref().unwrap_or(&job.work);
    let mut written = runpack::pack(project, &job.out, &options, &|| beat.progress(1), |writer, root, agents, run, totals| {
        multiplet_viewer::archive_analysis::analyze(writer, root, agents, run, totals, &job.tokenizers)
    }).map_err(engine)?;
    let pack = round3(monotonic() - started);
    let started = monotonic();
    let hashes = written.as_object_mut().and_then(|record| record.remove("new_blobs")).unwrap_or_default();
    let blobs: Vec<String> = serde_json::from_value(hashes).map_err(|e| failed(format!("DataError: the pack's new blobs: {e}"), true))?;
    let mut sealed = seal::seal(&job.out, Some(&blobs), seal::HASH_THREADS, Some(&|finished| beat.progress(u64::from(finished)))).map_err(engine)?;
    beat.beat(0, true).map_err(kernel)?;
    // Its version is in place: a packer no longer named removes it, and seals nothing.
    if owner.is_some_and(|(id, me)| !named(&job.work, id, &me)) {
        disowned(&job.out, true);
    }
    let record = sealed.as_object_mut().ok_or_else(|| failed("DataError: the seal is not an object".into(), true))?;
    record.insert("sealed_at".into(), json!(wall_time()));
    let mut text = multiplet_spec::json::write(&sealed, false, false, true).into_bytes();
    text.push(b'\n');
    kfs::atomic_write(&kfs::sibling(&job.out, SEAL), &text).map_err(kernel)?;
    let verify = round3(monotonic() - started);
    let result = pack_result(&written, blobs.len(), pack, verify);
    kfs::atomic_json(&kfs::sibling(&job.out, ".result.json"), &result).map_err(kernel)
}

fn pack_result(written: &Value, new_blobs: usize, pack: f64, verify: f64) -> Value {
    let totals = &written["totals"];
    let shown: serde_json::Map<String, Value> = ["calls", "entries", "logical_bytes", "stored_bytes", "reused_files", "cost_microdollars", "output_tokens", "unreadable"]
        .into_iter().map(|key| (key.to_owned(), totals.get(key).cloned().unwrap_or(Value::Null))).collect();
    // Of the run folder: a VM disk's file listing that could not be read is not (the disk is saved).
    let unreadable: Vec<&str> = written["unreadable"].as_array().into_iter().flatten()
        .filter_map(|u| u["path"].as_str()).filter(|path| !multiplet_archive::layout::reserved(path)).collect();
    json!({"stages": {"pack": pack, "verify": verify}, "digest": written["digest"], "new_blobs": new_blobs, "totals": shown, "unreadable": unreadable})
}

/// The packer program (`pack <job>`): it writes the archive, its seal and its result, or
/// its own account of the failure (`FAILURE`); the exit status says which.
pub fn main_os(argv: &[std::ffi::OsString]) -> i32 {
    let job = match argv {
        [mode, job] if mode == "pack" => serde_json::from_slice::<Job>(job.as_encoded_bytes()),
        _ => {
            eprintln!("usage: archive_job pack <job>");
            return 2;
        }
    };
    let job = match job {
        Ok(job) => job,
        Err(e) => {
            eprintln!("archive_job: invalid job: {e}");
            return 2;
        }
    };
    let Err(failed) = pack(&job) else { return 0 };
    eprintln!("{}", failed.error);
    if let Err(e) = kfs::atomic_json(&kfs::sibling(&job.out, FAILURE), &failed) {
        eprintln!("archive_job: the failure is not recorded: {e}");
    }
    1
}

// ------------------------------------------------------------------ the snapshot ---

/// The run folder's copy for the pack with `token`, recorded beside its archive
/// (`<out>.snapshot.json`).
#[derive(Serialize, Deserialize)]
struct Taken {
    token: String,
    path: PathBuf,
    seconds: f64,
    by: String,
    at: f64,
}

fn marker(out: &Path) -> PathBuf {
    kfs::sibling(out, ".snapshot.json")
}

/// Clone the stopped run folder `work` to `<out>.snapshot/<fleet>` (without the
/// folders a pack never reads) and return that path; None when `mode` is reflink and
/// the archive root cannot share blocks with the run folder. Each top-level folder's
/// children are cloned by `storage.snapshot_copy_workers` concurrent `cp -a` (modes, times,
/// links and the VMs' sparse disks are kept as they are). The registry and each
/// writable volume are export images, filesystems of their own (exportfs): each is cloned
/// whole, its image file by reflink while it is frozen, and mounted read-only in the
/// snapshot (exportfs.snapshot), so it costs no copy and is as consistent as the rest;
/// `drop_snapshot` unmounts it.
pub fn snapshot(node: &Node, work: &Path, out: &Path, mode: Snapshot) -> Result<Option<PathBuf>> {
    let root = kfs::sibling(out, SNAPSHOT);
    let dest = root.join(work.file_name().unwrap_or_default());
    if !drop_snapshot(node, out)? {
        // an earlier, unfinished attempt at this number
        return Err(Error::control(format!("an earlier snapshot for {} is still mounted", name(out))));
    }
    node.exportfs.thaw(work).map_err(export_error)?; // and filesystems its death may have left frozen
    kfs::mkdirs(&root)?;
    fs::create_dir(&dest).map_err(os(&dest))?;
    let images: Vec<PathBuf> = multiplet_disk::exports::exportfs::exports(work).map_err(export_error)?.into_iter()
        .filter(|p| p.parent().and_then(Path::file_name) != Some(EXPORT_VMS.as_ref())).collect();
    let reflink = if mode == Snapshot::Reflink { "--reflink=always" } else { "--reflink=auto" };
    let mut dirs = vec![(work.to_path_buf(), dest.clone())];
    let mut batches: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    fn add(batches: &mut Vec<(PathBuf, Vec<PathBuf>)>, target: &Path, sources: &[PathBuf]) {
        batches.extend(sources.chunks(multiplet_config::get().storage.snapshot_batch_paths as usize).map(|chunk| (target.to_owned(), chunk.to_vec())));
    }
    fn children(path: &Path) -> Result<Vec<PathBuf>> {
        let mut found: Vec<PathBuf> = fs::read_dir(path).and_then(|entries| entries.map(|e| e.map(|e| e.path())).collect()).map_err(os(path))?;
        found.sort();
        Ok(found)
    }
    // Whole export images are cloned after the reflink probe.
    let mut whole = Vec::new();
    let mut top = Vec::new();
    let mut probe = None;
    for path in children(work)? {
        let entry = path.file_name().unwrap_or_default();
        if entry.to_str().is_some_and(hidden) {
            continue;
        }
        let place = dest.join(entry);
        let kind = match path.symlink_metadata() {
            Ok(meta) => Some(meta.file_type()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::os(&e, Some(&path))),
        };
        if kind.is_some_and(|k| k.is_dir()) {
            if images.contains(&path) {
                whole.push((path, place));
                continue;
            }
            fs::create_dir(&place).map_err(os(&place))?;
            let mut plain = Vec::new();
            for child in children(&path)? {
                if images.contains(&child) {
                    whole.push((child.clone(), place.join(child.file_name().unwrap())));
                } else {
                    plain.push(child);
                }
            }
            add(&mut batches, &place, &plain);
            dirs.push((path, place));
        } else {
            if probe.is_none() && kind.is_some_and(|k| k.is_file()) {
                probe = Some(path.clone());
            }
            top.push(path);
        }
    }
    add(&mut batches, &dest, &top);
    if let (Snapshot::Reflink, Some(probe)) = (mode, probe) {
        let target = root.join(".probe");
        if !cp(Command::new("cp").arg(reflink).arg("--").arg(probe).arg(&target))?.status.success() {
            remove_tree(&root);
            return Ok(None);
        }
        fs::remove_file(&target).map_err(os(&target))?;
    }
    for (path, target) in &whole {
        if !node.exportfs.snapshot(path, target).map_err(export_error)? {
            fs::create_dir(target).map_err(os(target))?;
            dirs.push((path.clone(), target.clone()));
            add(&mut batches, target, &children(path)?);
        }
    }
    copy_batches(&batches, |(target, sources)| {
        let done = cp(Command::new("cp").args(["-a", reflink, "-t"]).arg(target).arg("--").args(sources))?;
        if !done.status.success() {
            let stderr = String::from_utf8_lossy(&done.stderr);
            let stderr = stderr.trim();
            let tail = &stderr[stderr.floor_char_boundary(stderr.len().saturating_sub(500))..];
            return Err(Error::new(Kind::Io, format!("snapshot: cp into {} failed: {tail}", target.display())));
        }
        Ok(())
    })?;
    for (source, target) in &dirs {
        // after their contents: cloning into them moved their times
        let info = fs::metadata(source).map_err(os(source))?;
        fs::set_permissions(target, fs::Permissions::from_mode(info.mode() & 0o7777)).map_err(os(target))?;
        let at = |seconds: i64, nanos: i64| std::time::UNIX_EPOCH + Duration::new(seconds as u64, nanos as u32);
        let times = fs::FileTimes::new().set_accessed(at(info.atime(), info.atime_nsec())).set_modified(at(info.mtime(), info.mtime_nsec()));
        File::open(target).and_then(|dir| dir.set_times(times)).map_err(os(target))?;
    }
    Ok(Some(dest))
}

fn cp(command: &mut Command) -> Result<std::process::Output> {
    command.stdin(Stdio::null()).output().map_err(|e| Error::os(&e, Some(Path::new("cp"))))
}

/// Run copies concurrently, `storage.snapshot_copy_workers` at a time; none starts after one failed.
/// The first error in submission order is returned.
fn copy_batches<T: Sync>(batches: &[T], copy: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results: Vec<Mutex<Option<Result<()>>>> = batches.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..batches.len().min(multiplet_config::get().storage.snapshot_copy_workers as usize) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                if at >= batches.len() || failed.load(Ordering::Relaxed) {
                    break;
                }
                let done = copy(&batches[at]);
                failed.fetch_or(done.is_err(), Ordering::Relaxed);
                *results[at].lock().unwrap() = Some(done);
            });
        }
    });
    results.into_iter().filter_map(|done| done.into_inner().unwrap()).collect()
}

/// The snapshot taken for the pack with `token`, if it is there.
fn taken(out: &Path, token: &str) -> Result<Option<Taken>> {
    Ok(kfs::read::<Taken>(&marker(out))?.filter(|found| found.token == token && found.path.is_dir()))
}

/// Take the snapshot for archive job `id` and record whose it is (`job-<id>`); every other
/// snapshot of the fleet goes (`drop_snapshots`). Called
/// holding the fleet's claim. Returns the record, or None (the live folder is packed).
fn take(node: &Node, work: &Path, out: &Path, id: u64, mode: Snapshot, by: &str) -> Result<Option<Taken>> {
    let begun = monotonic();
    let Some(path) = snapshot(node, work, out, mode)? else { return Ok(None) };
    let seconds = round3(monotonic() - begun);
    let taken = Taken { token: job_name(id), path, seconds, by: by.into(), at: wall_time() };
    kfs::atomic_json(&marker(out), &taken)?;
    drop_snapshots(node, out.parent().unwrap_or(Path::new("")), Some(id));
    if seconds > SNAPSHOT_BUDGET {
        eprintln!("archive_job: slow snapshot of {} by the {by}: {seconds:.2} s (budget {SNAPSHOT_BUDGET:.0} s)", name(work));
    }
    Ok(Some(taken))
}

/// Remove the pack's snapshot, the export images cloned into it unmounted first.
/// False (logged) when one cannot be unmounted now (busy, or refused): the snapshot
/// stays, for the next attempt.
pub fn drop_snapshot(node: &Node, out: &Path) -> Result<bool> {
    let root = kfs::sibling(out, SNAPSHOT);
    match node.exportfs.release(&root).map_err(export_error) {
        Ok(_) => {}
        Err(error) if matches!(error.kind, Kind::Control | Kind::Capacity | Kind::Unavailable | Kind::Io) => {
            eprintln!("archive_job: snapshot {} stays: {error}", root.display());
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    remove_tree(&root);
    kfs::remove_file(&marker(out))?;
    Ok(true)
}

/// Remove every snapshot of the fleet whose archive folder is `folder` (`<root>/<fleet>`)
/// but the one of archive job `keep`: the one place a pack's snapshot is let go of.
///
/// A snapshot (`<folder>/job-<id>.snapshot/<fleet>`, its marker `job-<id>.snapshot.json`)
/// belongs to exactly one archive job of the fleet's record, `job-<id>`. Both its creator and
/// its remover are the root host service: it is created by `take` (the archive runner's pack,
/// or a start through the host socket, `before_start`), and removed here, which keeps only
/// `keep`:
/// - `take`: a job took its own snapshot; every other one of the fleet goes (an older job's,
///   one a release before this one left: `<n>.snapshot` or `job-<n>.snapshot`).
/// - `archive`, however the attempt ended: saved, parked by its failure, called off (the
///   record names another job or none), or failed and to be retried (only this keeps it, for
///   the retry to read). A packer a service before this one started is never pulled from
///   under: its snapshot stays while the packer named for it lives.
/// - `deleted`: the fleet is deleted; all go but one a live packer still reads.
///
/// A snapshot whose export images cannot be unmounted now stays, logged (`drop_snapshot`).
/// The fleet's erasure removes the whole folder.
fn drop_snapshots(node: &Node, folder: &Path, keep: Option<u64>) {
    let kept = keep.map(job_name);
    let Ok(entries) = fs::read_dir(folder) else { return };
    let outs: std::collections::BTreeSet<String> = entries.flatten()
        .filter_map(|entry| entry.file_name().to_str().and_then(|name| name.strip_suffix(".json").unwrap_or(name).strip_suffix(SNAPSHOT)).map(str::to_owned))
        .filter(|out| Some(out) != kept.as_ref())
        .collect();
    for out in outs {
        if let Err(error) = drop_snapshot(node, &folder.join(&out)) {
            eprintln!("archive_job: snapshot {}{SNAPSHOT} stays: {error}", folder.join(&out).display());
        }
    }
}

/// `job-<id>`: the name of archive job `id`'s snapshot (`job-<id>.snapshot`) and its token.
fn job_name(id: u64) -> String {
    format!("job-{id}")
}

// ------------------------------------------------------------------- the job ---

/// Unmount what the pack writing `out` left mounted (`<out>.mounts`): its supervisor
/// calls this once the packer and its workers are gone, however they ended. As root only;
/// logged; never fails the pack.
fn release_mounts(node: &Node, out: &Path) {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    match crate::mounts::sweep(&node.unmounts, Some(&kfs::sibling(out, MOUNTS)), &[]) {
        Ok(released) => {
            for found in released {
                let disk = found.backing.map(|(disk, deleted)| format!("{disk}{}", if deleted { " (deleted)" } else { "" })).unwrap_or_else(|| "unknown".into());
                let failed = found.error.map(|e| format!("; umount failed: {e}")).unwrap_or_default();
                eprintln!("archive_job: unmounted {} (disk {disk}): {}{failed}", found.point.display(), found.reason);
            }
        }
        Err(error) => eprintln!("archive_job: mount sweep failed: {error}"),
    }
}

/// The bulk I/O cgroup the packer runs in (capped at `memory_mib`), made now; None without
/// a resource contract, or when the cgroup cannot be made (logged).
fn bulk_group(config: &Value, memory_mib: i64) -> Result<Option<PathBuf>> {
    let profile = resources::model::Profile::from_config(config).map_err(|e| Error::invalid(e.to_string()))?;
    if !profile.enabled {
        return Ok(None);
    }
    let platform = resources::vms::Platform::parse(config)?;
    let (high, max) = resources::vms::cgroups::bulk_limits_mib(&platform, Some(memory_mib).filter(|n| *n != 0))?;
    let group = Path::new("/sys/fs/cgroup/multiplet.slice/multiplet-host.service/bulk");
    let setup = (|| {
        kfs::make_dir(group, 0o777)?;
        for (file, value) in [
            ("cpuset.cpus", resources::system::cpulist(&profile.harness_cpus)),
            ("cpu.weight", resources::vms::cgroups::BULK_CPU_WEIGHT.to_string()),
            ("memory.min", "0".into()),
            ("memory.low", "0".into()),
            ("memory.high", (high << 20).to_string()),
            ("memory.max", (max << 20).to_string()),
            ("memory.swap.max", "0".into()),
        ] {
            kfs::write(&group.join(file), &value)?;
        }
        Ok::<_, Error>(())
    })();
    match setup {
        Ok(()) => Ok(Some(group.to_path_buf())),
        Err(e) if e.kind == Kind::Io => {
            eprintln!("bulk I/O cgroup unavailable: {e}");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The exit status of the unreaped child `child` once it has exited, else None. It is left
/// unreaped, so its pid and session id stay reserved.
fn exited(child: &Child) -> Result<Option<i32>> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, child.id(), &mut info, flags) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Error::os(&error, None));
        }
        let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
        return Ok((pid != 0).then_some(if info.si_code == libc::CLD_EXITED { status } else { -status }));
    }
}

/// SIGKILL every other process in the session `sid` (an unreaped child's own session),
/// each by its identity; repeated until none is left (at most 50 rounds).
fn kill_session(sid: i32) -> Result<()> {
    // After the name: state, ppid, pgrp, session (field 6 of `stat`).
    let session_of = |stat: &str| stat.get(stat.rfind(')')? + 1..)?.split_whitespace().nth(3)?.parse::<i32>().ok();
    for _ in 0..50 {
        let members: Vec<Identity> = fs::read_dir("/proc").map_err(os(Path::new("/proc")))?.flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i64>().ok())
            .filter(|&pid| pid != i64::from(std::process::id()))
            .filter(|pid| fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|stat| session_of(&stat)) == Some(sid))
            .filter_map(Identity::of)
            .collect();
        if members.is_empty() {
            break;
        }
        for member in members {
            member.signal(libc::SIGKILL)?;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Start the packer for `job` in a session of its own, its output to `log`.
fn start_packer(node: &Node, job: &Job, group: Option<&Path>, log: &Path) -> Result<Child> {
    let mut command = match group {
        Some(group) => {
            let mut command = Command::new(&node.launcher);
            command.arg(group).arg(&node.packer);
            command
        }
        None => Command::new(&node.packer),
    };
    command.arg("pack").arg(serde_json::to_string(job)?);
    let sink = File::create(log).map_err(os(log))?;
    command.stdin(Stdio::piped()).stdout(sink.try_clone().map_err(os(log))?).stderr(sink);
    unsafe {
        command.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    command.spawn().map_err(|e| Error::os(&e, Some(&node.packer)))
}

/// `<root>/<fleet>/job-<id>`: where the snapshot for archive job `id` goes (`<out>.snapshot`).
fn snapshot_out(root: &Path, work: &Path, job: u64) -> PathBuf {
    root.join(work.file_name().unwrap_or_default()).join(job_name(job))
}

/// Why the images of `work` cannot be mounted for a job yet, or None: the previous mount
/// of one (the file server's namespace after a stop, an unmount shutting it down) has
/// not let go (`Exportfs::let_go_pending`). The storage runner begins no job on the
/// fleet until it has (`run_storage::run_due_when`). A failure to look is logged and
/// does not hold the job up: its mount then says what is wrong.
pub fn let_go_pending(node: &Node, work: &Path) -> Option<String> {
    node.exportfs.let_go_pending(work).unwrap_or_else(|error| {
        eprintln!("archive_job: {}: cannot tell whether its images were let go: {error}", name(work));
        None
    })
}

/// The archive job (run_storage `Kind::Archive`): pack and seal the fleet's stop into
/// the next version under the archive root, read from a snapshot of the stopped run
/// folder (taken here, or already by a start: `before_start`) or, without one, from the
/// live folder under the fleet's claim. The packer runs as its own process in the bulk
/// group, capped in memory and time; it is killed if the job is called off.
pub fn archive(node: &Node, fleet: &run_storage::Fleet, attempt: &run_storage::Attempt, config: &Value) -> Outcome {
    // A packer a service before this one started for this job, as the record names it now.
    let named = fleet.read().ok().and_then(|r| r.job).filter(|job| job.id == attempt.id).and_then(|job| job.packer);
    let failed = |e: Error| Outcome::Failed { permanent: false, reason: format!("{}: {}", e.class(), e.message) };
    let settings = match settings(config) {
        Ok(settings) => settings,
        Err(e) => return failed(e),
    };
    let outcome = pack_stop(node, fleet, attempt, config, &settings, None).unwrap_or_else(failed);
    // Its snapshot is kept for a retry of this job, or while that packer still reads it.
    let retried = match &outcome {
        Outcome::Failed { permanent, .. } => fleet.read().ok().and_then(|r| r.job)
            .is_some_and(|job| job.id == attempt.id && job.attempt == attempt.attempt && !job.parked && !job.parks(*permanent)),
        _ => false,
    };
    let lives = named.is_some_and(|packer| packer.alive());
    if let Some(root) = settings.root {
        drop_snapshots(node, &root.join(fleet.work.file_name().unwrap_or_default()), (retried || lives).then_some(attempt.id));
    }
    outcome
}

/// What a service that stops right after starting the pack leaves behind: the pack started
/// and named in the record, not watched. Its input stays open (held by the returned child)
/// until the caller drops it, so a test decides when the packer begins.
pub fn started_unwatched(node: &Node, fleet: &run_storage::Fleet, attempt: &run_storage::Attempt, config: &Value) -> Result<Child> {
    let mut held = None;
    let outcome = pack_stop(node, fleet, attempt, config, &settings(config)?, Some(&mut held))?;
    held.ok_or_else(|| Error::invalid(format!("no pack started: {outcome:?}")))
}

fn pack_stop(node: &Node, fleet: &run_storage::Fleet, attempt: &run_storage::Attempt, config: &Value, s: &Settings, held: Option<&mut Option<Child>>) -> Result<Outcome> {
    let Some(root) = s.root.as_deref().filter(|_| s.enabled) else {
        return Ok(Outcome::Failed { reason: "this node keeps no run archives".into(), permanent: true });
    };
    let work = fleet.work.as_path();
    let _hold = run_storage::hold(work, "archive")?;
    let mount_failed = match node.exportfs.mount_workspace(work).map_err(export_error) {
        Ok(_) => None,
        Err(error) if matches!(error.kind, Kind::Control | Kind::Capacity | Kind::Unavailable | Kind::Io) => {
            eprintln!("archive_job: {}: {error}", name(work));
            Some(error.message)
        }
        Err(error) => return Err(error),
    };
    let mut unmounted = Vec::new();
    for export in multiplet_disk::exports::exportfs::exports(work).map_err(export_error)? {
        unmounted.extend(node.exportfs.unavailable(&export).map_err(export_error)?.filter(|p| !p.is_empty()));
    }
    if !unmounted.is_empty() {
        // The directory under an export image is not the fleet's data: nothing is packed.
        // The mount's own error says why (another mount of the filesystem, the kernel's).
        unmounted.extend(mount_failed);
        return Ok(Outcome::Failed { reason: format!("not packed: {}", unmounted.join("; ")), permanent: false });
    }
    let fleet_root = root.join(work.file_name().unwrap_or_default());
    kfs::mkdirs(&fleet_root)?;
    let number = match attempt.checkpoint {
        Some(number) => number,
        None => fs::read_dir(&fleet_root).map_err(os(&fleet_root))?.flatten()
            .filter_map(|entry| version_number(&entry.file_name())).max().unwrap_or(0) + 1,
    };
    if !fleet.update(|r| r.checkpoint(attempt, number))? {
        return Ok(Outcome::Failed { reason: "called off".into(), permanent: false });
    }
    let out = fleet_root.join(number.to_string());
    let snap = snapshot_out(root, work, attempt.id);
    let token = job_name(attempt.id);
    let claim = work.join(CLAIM);
    // A packer that a service before this one started (`Job::packer`), at work still or
    // finished since with its seal: adopted, never started again.
    let recorded = fleet.read()?.job.filter(|job| job.id == attempt.id).and_then(|job| job.packer);
    let adopt = recorded.filter(|packer| packer.alive() || kfs::sibling(&out, SEAL).is_file());
    // The snapshot, under the fleet's claim (a start takes it the same way).
    let source = if s.snapshot == Snapshot::Off {
        None
    } else if adopt.is_some() {
        taken(&snap, &token)?.map(|found| found.path)
    } else {
        kfs::locked(&claim)?.run(|| -> Result<_> { match taken(&snap, &token)? {
            Some(found) => Ok(Some(found.path)),
            None => match take(node, work, &snap, attempt.id, s.snapshot, "pack") {
                Ok(found) => Ok(found.map(|f| f.path)),
                Err(error) => {
                    eprintln!("archive_job: snapshot of {} failed, packing the live folder: {error}", name(work));
                    drop_snapshot(node, &snap)?;
                    Ok(None)
                }
            },
        } })?
    };
    let pack = || run_packer(node, fleet, attempt, config, s, &out, source.as_deref(), adopt, held);
    match source {
        Some(_) => pack(),
        // Without a snapshot the pack reads the live folder: a start waits for it.
        None => kfs::locked(&claim)?.run(pack),
    }
}

/// How long ago `packer` started, by its start time since boot.
fn age(packer: &Identity) -> f64 {
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let started = packer.start_ticks.parse::<f64>().unwrap_or(0.0) / hz;
    let uptime = fs::read_to_string("/proc/uptime").ok().and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok());
    uptime.map_or(0.0, |uptime| (uptime - started).max(0.0))
}

/// The packer being watched: started by this service (its child), or adopted.
enum Packer {
    Child(Child),
    Adopted(Identity),
}

impl Packer {
    fn pid(&self) -> i32 {
        match self {
            Packer::Child(child) => child.id() as i32,
            Packer::Adopted(packer) => packer.pid as i32,
        }
    }
    /// Once it ended: its exit status, unknown (None) for an adopted packer.
    fn ended(&self) -> Result<Option<Option<i32>>> {
        match self {
            Packer::Child(child) => Ok(exited(child)?.map(Some)),
            Packer::Adopted(packer) => Ok((!packer.alive()).then_some(None)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_packer(node: &Node, fleet: &run_storage::Fleet, attempt: &run_storage::Attempt, config: &Value, s: &Settings, out: &Path, source: Option<&Path>,
              adopt: Option<Identity>, held: Option<&mut Option<Child>>) -> Result<Outcome> {
    let work = fleet.work.as_path();
    let log = work.join(LOG);
    let (packer, begun) = match adopt {
        // Its limits count from its own start.
        Some(packer) => {
            eprintln!("archive_job: {}: adopting the pack a service before this one started ({packer})", name(work));
            let begun = monotonic() - age(&packer);
            (Packer::Adopted(packer), begun)
        }
        None => {
            let (child, begun) = start_named(node, fleet, attempt, config, s, out, source, &log)?;
            if let Some(held) = held {
                *held = Some(child);
                return Ok(Outcome::Failed { reason: "started, not watched".into(), permanent: false });
            }
            (Packer::Child(child), begun)
        }
    };
    watch_packer(node, fleet, attempt, s, out, &log, packer, begun)
}

/// Start the packer for a fresh attempt and name it in the record (`Job::packer`); its
/// input stays open in the returned child (closing it lets the packer begin).
#[allow(clippy::too_many_arguments)]
fn start_named(node: &Node, fleet: &run_storage::Fleet, attempt: &run_storage::Attempt, config: &Value, s: &Settings, out: &Path, source: Option<&Path>, log: &Path) -> Result<(Child, f64)> {
    let work = fleet.work.as_path();
    let begun = monotonic();
    for stale in [".result.json", SEAL, FAILURE] {
        kfs::remove_file(&kfs::sibling(out, stale))?;
    }
    // An earlier attempt's archive, renamed but never sealed.
    remove_tree(out);
    kfs::remove_file(&work.join(PROGRESS))?;
    let group = bulk_group(config, s.memory_mib)?;
    let cpus = bulk_cpus(group.as_deref());
    let job = Job {
        work: work.to_path_buf(),
        out: out.to_path_buf(),
        project: Some(source.unwrap_or(work).to_path_buf()),
        disks: s.disks,
        tokenizers: tokenizer_dirs(config),
        // The node as the storage runner names it (resolved), the path its restore puts back.
        node_root: config.get("controlRoot").and_then(Value::as_str).filter(|r| !r.is_empty())
            .and_then(|r| multiplet_kernel::paths::NodePaths::of_control(Path::new(r)).map(|node| node.state().to_owned())),
        workers: pack_workers(s.memory_mib, cpus),
        storage_job: Some(attempt.id),
    };
    let child = start_packer(node, &job, group.as_deref(), log)?;
    // Named before it begins: a packer that does not find itself in the record ends.
    if let Some(packer) = Identity::of(i64::from(child.id())) {
        fleet.update(|r| r.packer_started(attempt, packer))?;
    }
    Ok((child, begun))
}

/// Watch `packer` to its end, its limit and stalls counted from `begun`, and settle the
/// attempt from what it left: its seal, or its account of the failure.
#[allow(clippy::too_many_arguments)]
fn watch_packer(node: &Node, fleet: &run_storage::Fleet, attempt: &run_storage::Attempt, s: &Settings, out: &Path, log: &Path, mut packer: Packer, begun: f64) -> Result<Outcome> {
    let work = fleet.work.as_path();
    if let Packer::Child(child) = &mut packer {
        drop(child.stdin.take());
    }
    let mut limit = s.limit as f64;
    let mut called_off = false;
    // Progress is the packer's heartbeat (`PROGRESS`: when it last finished work, and how
    // much); a pack that shows none for storage.pack_stall_s is stopped, and a long one is logged
    // every storage.pack_progress_log_s so nothing runs unrecorded.
    let (mut seen, mut moved, mut logged) = (None::<String>, monotonic(), monotonic());
    let mut stalled = None;
    let watched = (|| -> Result<Option<Option<i32>>> { loop {
        if let Some(code) = packer.ended()? {
            return Ok(Some(code));
        }
        let now = monotonic();
        // Re-read storage.pack_limit_s live so raising it takes effect on in-flight packs too.
        limit = multiplet_config::get().storage.pack_limit_s as f64;
        if now - begun > limit {
            return Ok(None);
        }
        let beat = fs::read_to_string(work.join(PROGRESS)).ok();
        if beat.is_some() && beat != seen {
            (seen, moved) = (beat, now);
        }
        let stall_s = multiplet_config::get().storage.pack_stall_s;
        if now - moved > stall_s {
            stalled = Some((stall_s, seen.clone().unwrap_or_else(|| "no progress at all".into())));
            return Ok(None);
        }
        if now - logged > multiplet_config::get().storage.pack_progress_log_s {
            logged = now;
            eprintln!("archive_job: pack of {} running {:.0} s; last progress {:.0} s ago: {}",
                name(work), now - begun, now - moved, seen.as_deref().unwrap_or("none yet").trim());
        }
        if !fleet.read()?.job.is_some_and(|j| j.id == attempt.id && j.attempt == attempt.attempt) {
            called_off = true;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_secs_f64(multiplet_config::get().storage.pack_poll_s));
    } })();
    // However it ended, nothing of this pack outlives it: the packer, every worker it
    // forked, and every VM disk a killed worker left mounted.
    let killed = kill_session(packer.pid());
    let reaped = match &mut packer {
        Packer::Child(child) => child.wait().map(drop),
        Packer::Adopted(_) => Ok(()),
    };
    release_mounts(node, out);
    let code = watched?;
    killed?;
    reaped.map_err(|e| Error::os(&e, None))?;
    if called_off {
        return Ok(Outcome::Failed { reason: "called off".into(), permanent: false });
    }
    if let Some((stall_s, last)) = stalled {
        return Ok(Outcome::Failed { reason: format!("no progress for {stall_s:.0} s: the pack was stopped (last progress: {})", last.trim()), permanent: false });
    }
    let Some(code) = code else {
        return Ok(Outcome::Failed { reason: format!("the pack ran past its {limit:.0} s limit"), permanent: false });
    };
    let seconds = monotonic() - begun;
    if seconds > PACK_BUDGET {
        eprintln!("archive_job: slow pack of {}: {seconds:.1} s (budget {PACK_BUDGET:.0} s)", name(work));
    }
    let sealed = kfs::sibling(out, SEAL).is_file();
    // What the pack could not read, by path (the version's run record has each error).
    #[derive(Deserialize)]
    struct Packed {
        #[serde(default)]
        unreadable: Vec<String>,
    }
    let unsaved = kfs::read::<Packed>(&kfs::sibling(out, ".result.json")).ok().flatten().map(|p| p.unreadable).unwrap_or_default();
    kfs::remove_file(&kfs::sibling(out, ".result.json"))?;
    // An adopted packer's exit status is unknown: what it left says how it ended.
    if code.unwrap_or(0) == 0 && sealed && out.join("manifest.json").is_file() {
        let stopped = multiplet_meter::authority::stopped_since(work)?.unwrap_or_else(wall_time);
        let number = version_number(out.file_name().unwrap_or_default()).ok_or_else(|| Error::invalid("archive version is not a number"))?;
        // A standalone node (no control plane link) keeps its saved runs in its own archive
        // root: the version is verified there once sealed. A linked one waits for the copy.
        let verified = !nodecore::coldstore::linked(&fleet.work);
        return Ok(Outcome::Saved { archive: number, verified, release_at: run_storage::release_at(stopped), unsaved });
    }
    let failure = kfs::sibling(out, FAILURE);
    let stated = kfs::read::<Failure>(&failure).ok().flatten();
    let permanent = stated.as_ref().is_some_and(|f| f.permanent.unwrap_or_else(|| f.error.starts_with("DataError")));
    kfs::remove_file(&failure)?;
    let reason = stated.map(|f| f.error).or_else(|| {
        let tail = fs::read(log).ok()?;
        String::from_utf8_lossy(&tail).lines().rfind(|l| !l.trim().is_empty()).filter(|_| code.unwrap_or(1) > 0).map(str::to_owned)
    })
        .unwrap_or_else(|| match code {
            None => "the adopted packer ended without a seal".into(),
            Some(code) if code >= 0 => format!("the packer ended (exit status {code})"),
            Some(code) => format!("the packer was killed by signal {}", -code),
        });
    Ok(Outcome::Failed { permanent, reason })
}

/// End the packer of a deleted fleet, `packer` as its record names it, and its process group
/// (it leads one: it starts in a session of its own, and its workers inherit the group),
/// each by its identity, then wait for it to exit: once this returns, nothing of it writes.
fn end_packer(packer: &Identity) -> Result<()> {
    use std::os::fd::AsRawFd;
    let Some(descriptor) = multiplet_kernel::process::pidfd_open(packer.pid)? else { return Ok(()) };
    let ended = (|| {
        if !packer.alive() {
            return Ok(());
        }
        // Its group (field 5 of `stat`, after the name): its workers first, each by its identity.
        let group_of = |stat: &str| stat.get(stat.rfind(')')? + 1..)?.split_whitespace().nth(2)?.parse::<i64>().ok();
        let members: Vec<Identity> = fs::read_dir("/proc").map_err(os(Path::new("/proc")))?.flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i64>().ok())
            .filter(|&pid| pid != packer.pid && pid != i64::from(std::process::id()))
            .filter(|pid| fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|stat| group_of(&stat)) == Some(packer.pid))
            .filter_map(Identity::of)
            .collect();
        for member in members {
            member.signal(libc::SIGKILL)?;
        }
        packer.signal(libc::SIGKILL)?;
        // A pid descriptor reads as ready once its process has exited.
        let mut ready = libc::pollfd { fd: descriptor.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        while unsafe { libc::poll(&mut ready, 1, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(Error::os(&error, None));
            }
        }
        Ok(())
    })();
    kfs::close_file(descriptor).and(ended)
}

/// The fleet is deleted (its writers fenced, its erasure next): the packer its record
/// names is ended first, with every worker it forked (a pack that outlived the erasure of
/// the fleet's archive folder would make it again with its next write); then its storage
/// job is cancelled and every snapshot of its packs goes (`drop_snapshots`). Run again (an
/// interrupted deletion), it finds no packer and ends nothing. A supervisor watching that
/// packer reaps it and finds the job called off.
pub fn deleted(node: &Node, fleet: &run_storage::Fleet, config: &Value) -> Result<()> {
    if let Some(packer) = fleet.read()?.job.and_then(|job| job.packer) {
        end_packer(&packer)?;
    }
    fleet.update(run_storage::Record::deleted)?;
    if let Some(root) = settings(config)?.root {
        drop_snapshots(node, &root.join(fleet.work.file_name().unwrap_or_default()), None);
    }
    Ok(())
}

/// A start of the fleet is about to change its run folder: None when it may, else why
/// it waits. A released folder is restored first (`waiting_restore`); a stop still to be
/// archived is snapshotted now for its pack (bounded), or, without snapshots, the start
/// waits for the pack (`waiting_archive`).
pub fn before_start(node: &Node, work: &Path, config: &Value) -> Result<Option<String>> {
    let record = run_storage::read(work)?;
    if record.local.released() {
        return Ok(Some(format!("waiting_restore: the run data is {}", run_storage::tier(&record))));
    }
    let Some(job) = record.job.filter(|j| j.kind == run_storage::Kind::Archive && !j.parked) else { return Ok(None) };
    let s = settings(config)?;
    let waiting = Some("waiting_archive: the last stop is being packed".to_string());
    let Some(root) = s.root.filter(|_| s.enabled) else { return Ok(None) };
    if s.snapshot == Snapshot::Off {
        return Ok(waiting);
    }
    let snap = snapshot_out(&root, work, job.id);
    let token = job_name(job.id);
    // The claim is held while a snapshot is taken (wait for it) or a pack reads the live folder.
    let claim_path = work.join(CLAIM);
    kfs::mkdirs(claim_path.parent().unwrap())?;
    let claim = kfs::open_append(&claim_path)?;
    match kfs::flock_within(&claim, &claim_path, libc::LOCK_EX, Duration::from_secs_f64(multiplet_config::get().storage.snapshot_wait_s)) {
        Ok(()) => {}
        Err(error) if error.kind == Kind::Timeout => return Ok(waiting),
        Err(error) => return Err(error),
    }
    let decided = (|| {
        if taken(&snap, &token)?.is_some() {
            return Ok(None);
        }
        kfs::mkdirs(snap.parent().unwrap())?;
        Ok(match take(node, work, &snap, job.id, s.snapshot, "start") {
            Ok(Some(_)) => None,
            Ok(None) => waiting.clone(),
            Err(error) => {
                eprintln!("archive_job: snapshot of {} for its start failed: {error}", name(work));
                drop_snapshot(node, &snap)?;
                waiting.clone()
            }
        })
    })();
    kfs::release(claim).and(decided)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packer in its own session with a worker it forked, both waiting for ever: ending
    /// the session ends both before it returns (the packer left unreaped, as its supervisor
    /// leaves it until `wait`).
    #[test]
    fn pack_summary_preserves_signed_totals_digest_and_readable_paths() {
        let written = json!({"digest": 7, "totals": {"output_tokens": -1}, "unreadable": [
            {"path": "files/lost"}, {"path": 4}, false
        ]});
        let result = pack_result(&written, 3, 1.0, 2.0);
        assert_eq!(result["digest"], 7);
        assert_eq!(result["totals"]["output_tokens"], -1);
        assert_eq!(result["totals"]["calls"], Value::Null);
        assert_eq!(result["unreadable"], json!(["files/lost"]));
    }

    #[test]
    fn ending_a_session_ends_the_packer_and_its_workers() {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 100000 & echo $!; wait"]).stdin(Stdio::null()).stdout(Stdio::piped());
        unsafe {
            command.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let mut packer = command.spawn().unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(packer.stdout.take().unwrap()), &mut line).unwrap();
        let worker = Identity::of(line.trim().parse().unwrap()).expect("the worker runs");
        kill_session(packer.id() as i32).unwrap();
        assert!(!worker.alive(), "the worker outlived its session's end");
        assert!(exited(&packer).unwrap().is_some(), "the packer outlived its session's end");
        packer.wait().unwrap();
    }

    #[test]
    fn copies_stop_at_the_first_failure_and_report_it_in_order() {
        let ran = AtomicUsize::new(0);
        let batches: Vec<usize> = (0..1000).collect();
        let error = copy_batches(&batches, |&n| {
            ran.fetch_add(1, Ordering::Relaxed);
            if n == 3 || n == 7 { Err(Error::invalid(format!("batch {n}"))) } else { Ok(()) }
        }).unwrap_err();
        assert_eq!(error.message, "batch 3");
        assert!(ran.load(Ordering::Relaxed) < 1000);
        assert!(copy_batches(&batches[..0], |_| Ok(())).is_ok());
    }

    #[test]
    fn settings_default_to_archiving_beside_the_control_root() {
        let s = settings(&json!({"controlRoot": "/data/state/control"})).unwrap();
        assert_eq!(s, Settings { enabled: true, root: Some("/data/state/control/run-archives".into()), disks: false,
            limit: 21600, memory_mib: 16384, snapshot: Snapshot::Reflink });
        // The limit and the memory cap are the store's keys, imported from archive.limitSeconds and
        // archive.memoryMiB; what the platform file still says there is not read.
        let platform = json!({"archive": {"root": "/a", "enabled": false, "snapshot": "sideways", "memoryMiB": 4096, "limitSeconds": 600}});
        let (imported, problems) = multiplet_config::from_platform(&platform);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((imported.storage.pack_memory_mib, imported.storage.pack_limit_s), (4096, 600));
        let s = multiplet_config::with(imported, || settings(&platform)).unwrap();
        assert_eq!((s.enabled, s.root.as_deref(), s.snapshot, s.memory_mib, s.limit), (false, Some(Path::new("/a")), Snapshot::Reflink, 4096, 600));
        assert!(!settings(&json!({})).unwrap().enabled);
        assert!(!multiplet_config::from_platform(&json!({"archive": {"memoryMiB": "lots"}})).1.is_empty());
        assert!(settings(&json!({"archive": {"enabled": "lots"}})).is_err());
    }

    #[test]
    fn workers_fit_the_memory_cap_and_the_cpus() {
        assert_eq!(pack_workers(16384, 128), ((16384 - PACK_BASE_MIB) / PACK_WORKER_MIB) as u32);
        assert_eq!(pack_workers(16384, 4), 4);
        assert_eq!(pack_workers(0, 4), 1);
        assert_eq!(pack_workers(1 << 30, 1024), 64);
    }

    #[test]
    fn bulk_cpus_reads_cgroup_cpuset_list() {
        assert_eq!(parse_cpu_list("34-65\n"), Some(32));
        assert_eq!(parse_cpu_list("0,2-3,8"), Some(4));
        assert_eq!(parse_cpu_list("7"), Some(1));
        assert_eq!(parse_cpu_list(""), None);
        assert_eq!(parse_cpu_list("5-2"), None);
        let dir = std::env::temp_dir().join(format!("mp-bulk-cpus-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cpuset.cpus.effective"), "34-65\n").unwrap();
        assert_eq!(bulk_cpus(Some(&dir)), 32);
        fs::remove_file(dir.join("cpuset.cpus.effective")).unwrap();
        fs::write(dir.join("cpuset.cpus"), "0-7,16-23\n").unwrap();
        assert_eq!(bulk_cpus(Some(&dir)), 16);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokenizer_directories_are_unique_and_sorted() {
        let config = json!({"tokenizer": "/t/b/tok.json", "models": {"x": {"tokenizer": "/t/a/tok.json"}, "y": {"tokenizer": "/t/b/other.json"}, "z": {}}});
        assert_eq!(tokenizer_dirs(&config), [PathBuf::from("/t/a"), PathBuf::from("/t/b")]);
        assert!(tokenizer_dirs(&json!({})).is_empty());
    }

    #[test]
    fn the_run_folder_filter_hides_what_a_pack_never_reads() {
        for (path, expected) in [("runtime/x", true), ("runtime/models.json", false), ("network/connections.log.2", false),
            ("network/egress/a", false), ("network/other", true), ("vms/w/disk.img", true), ("vms/w/console.log", false),
            ("keys", true), ("agents/a", false), ("runtime", false)] {
            assert_eq!(hidden(path), expected, "{path}");
        }
    }
}
