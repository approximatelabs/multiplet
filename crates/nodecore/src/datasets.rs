//! The node's dataset cache (node/api/SPEC.md "Datasets"; the format:
//! multiplet_spec.datasets, spec/DATASETS.md).
//!
//! Layout under ``<state>/datasets/``:
//!
//! - ``<digest>/``: one dataset version, materialized once and then read-only (files 0444
//!   or 0555, directories 0555). Shared by every fleet on the node that seeds from it. On a
//!   node with the host driver it is an export image (a read-only volume exports the
//!   version itself, and what a file server exports is
//!   always a filesystem of its own): the host service makes the empty image before the
//!   version is written, mounts it read-only once it is complete and unmounts it before
//!   it is removed (``images``, a callable ``(action, digest)`` the controller passes:
//!   ``image``, ``seal``, ``release``). A version whose image is not mounted is not ready.
//! - ``<digest>.json``: ``{files, bytes, materialized_at}``, written once the tree is in
//!   place; ``<digest>.manifest`` its manifest; ``<digest>.used`` is touched on every use
//!   (its mtime orders eviction).
//! - ``.pulls/<digest>.json``: the latest pull request (presigned GETs from the control
//!   plane) and its state, ``pulling`` or ``failed`` with ``error``.
//! - ``.blobs/<digest>/``: the manifest and blobs being fetched for one version
//!   (``transfers.pull``, resumable); removed once the version is materialized. One
//!   directory per version: two pulls of versions that share a blob each stage their own
//!   copy, so neither moves or removes a blob the other still needs (a blob a version
//!   already in the cache holds is copied from there, not fetched).
//! - ``.reserved/<digest>``: touched each time the control plane asks for the version
//!   (its mtime is the reservation's start); see Eviction.
//! - ``.lock``: shared while a fleet's volume is copied out of a version, exclusive while
//!   versions are evicted.
//!
//! **Pull.** ``request_pull`` (``POST /node/v1/datasets/{digest}/pull``) answers at once:
//! ``ready`` when the version is here, else it records the request and fetches in a
//! background thread: the manifest (an asset at the version's own digest), then each
//! missing blob, each verified by its sha256 (a blob that is a file of a version already
//! cached, such as an unchanged large file, is copied from there instead of fetched);
//! then every file is written into the version's directory and its sha256
//! checked, the tree is made read-only, and ``<digest>.json`` is written: the version is
//! ready from then (a directory without it is an unfinished pull, made again). Transient failures are
//! retried. A pull that failed is started again only by a new request, with fresh URLs:
//! presigned GETs expire (24 h), so the recorded ones are never reused for a retry. A fleet
//! that waits for a version says so (``wanted``: never asked for here, or failed at least
//! ``RETRY_S`` ago) in its summary, and the control plane, which asks each node about its
//! fleets every 15 s, sends a new request with fresh URLs. A pull still ``pulling`` when
//! this process restarted is resumed with its URLs (a failure is then ``wanted`` again).
//!
//! **Seed.** ``seed`` gives a fleet's writable volume its own copy of a version: a
//! reflink copy (``cp --reflink=always``; XFS shares the blocks, so only what agents
//! change costs space) where the version and the copy are on one filesystem. Where they
//! are not it is a full copy: always on a node with the host driver, whose versions are
//! images of their own.
//! A version no longer cached is ``NotCached`` (the fleet waits and it is pulled again); a
//! copy that fails (``ENOSPC``, a short disk) is a ``DatasetError`` with the cause.
//!
//! **Eviction.** Least recently used first, by bytes, under the cache quota
//! (config ``datasets.cache_bytes``; default 20% of the state filesystem). A
//! version that a fleet on this node references and that is not stopped (its recorded
//! spec names the digest) is never evicted. Nor
//! is a version the control plane asked for in the last ``RESERVE_S`` (``reserve``): the
//! answer ``ready`` comes before the fleet that will pin it exists on this node (placement
//! asks for the version, then creates the fleet), and an eviction in between left that
//! fleet waiting for a version it was told was here (``ReadyKept``). A pull that cannot
//! make room fails with the reason.

pub const RETRY_S: f64 = 300.0;

// How long the control plane's request for a version holds it against eviction: far
// longer than placement takes from the pull request to the fleet's create (one call
// each, 60 s timeouts), after which the fleet's own reference pins it.
pub const RESERVE_S: f64 = 3600.0;

pub const ATTEMPTS: i64 = 6;
use crate::{Error, Result};
use multiplet_spec::datasets::{self as fmt, Blob, Extent, MAX_MANIFEST};
use multiplet_spec::seeds::is_digest;
use serde_json::Value;
use hostbase::system;
use multiplet_archive::restore;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
/// Whether the export module holds `path` unreadable (an image not mounted, a volume being
/// moved into one).
fn unavailable(path: &Path) -> Result<bool> {
    multiplet_disk::disk_quota::exportfs().unavailable(path).map(|p| p.is_some()).map_err(|e| Error::new(e.class(), e.to_string()))
}
fn dataset(msg: &str) -> Error {
    Error::new("DatasetError", msg)
}
// map: DatasetError -> hostbase::Error (DatasetError)
pub fn _dir(root: &Path) -> PathBuf {
    hostbase::system::lexical(&root.join("datasets"))
}
fn validate_digest(digest: &str) -> Result<()> {
    if !crate::digest_hex(digest) {
        return Err(dataset("a dataset version is named by its 64-hex digest"));
    }
    Ok(())
}

fn record_path(root: &Path, digest: &str) -> PathBuf {
    _dir(root).join(".pulls").join(format!("{digest}.json"))
}

fn pull_record(root: &Path, digest: &str) -> Result<Option<PullRecord>> {
    match kernel::fs::read(&record_path(root, digest)) {
        Err(err) if matches!(err.kind, kernel::Kind::Io | kernel::Kind::Invalid) => Ok(None),
        result => Ok(result?),
    }
}
fn ready(root: &Path, digest: &str) -> Result<bool> {
    let base = _dir(root);
    let path = base.join(digest);
    Ok(base.join(format!("{digest}.json")).is_file()
        && path.is_dir()
        && !unavailable(&path)?)
}

/// A complete version whose image is not mounted (the storage pass unmounts idle ones) is
/// mounted again, read-only, before anything reads it: unmounted it reads as not cached,
/// and the fleet would wait for a pull of what is already here.
pub fn remount(root: &Path, digest: &str, images: Option<&ImageFn>) -> Result<()> {
    let Some(images) = images else { return Ok(()) };
    let base = _dir(root);
    let path = base.join(digest);
    if base.join(format!("{digest}.json")).is_file() && path.is_dir() && unavailable(&path)? {
        images(ImageAction::Seal, digest)?;
    }
    Ok(())
}

/// Unmount the images of cached versions no fleet that is not stopped references (`pins`)
/// and nobody used for `idle_s`; `remount` mounts one again before it is read. Under the
/// cache's lock, taken without waiting (a seed copy reading holds it: the next pass
/// tries again). The number unmounted. Without idle unmounting, every cached version
/// stays mounted until cache-space pressure triggers eviction.
/// Cap the number of versions unmounted per pass to avoid load spikes.
pub const RELEASE_PER_PASS: usize = 100;
pub fn release_idle(root: &Path, pins: &BTreeSet<String>, images: &ImageFn, idle_s: f64, now: f64) -> Result<usize> {
    let _lock = match _cache_lock(root, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(lock) => lock,
        Err(e) if matches!(e.errno, Some(libc::EWOULDBLOCK)) => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut released = 0;
    for entry in cached(root) {
        if released >= RELEASE_PER_PASS {
            break; // the rest next pass: tearing down hundreds of loop devices at once loads the node
        }
        let used = entry.used_at.0 as f64 + entry.used_at.1 as f64 * 1e-9;
        if pins.contains(&entry.digest) || now - used < idle_s {
            continue;
        }
        if unavailable(&_dir(root).join(&entry.digest))? {
            continue; // not mounted
        }
        images(ImageAction::Unmount, &entry.digest)?;
        released += 1;
    }
    Ok(released)
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Materialized {
    #[serde(default)]
    pub files: u64,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    materialized_at: Option<f64>,
}

fn read_metadata(root: &Path, digest: &str) -> Result<Materialized> {
    let path = _dir(root).join(format!("{digest}.json"));
    kernel::fs::read(&path)?.ok_or_else(|| Error::from(kernel::Error::not_found("dataset metadata is missing")))
}

fn count(value: &Value) -> Result<u64> {
    match value {
        Value::Number(n) if !n.is_f64() => n.as_u64().ok_or_else(|| dataset("dataset count is out of range")),
        _ => Err(dataset("expected an unsigned dataset count")),
    }
}
pub fn reserve(root: &Path, digest: &str) -> Result<()> {
    let path = _dir(root).join(".reserved").join(digest);
    system::mkdir_p(path.parent().unwrap())?;
    crate::fileio::touch(&path)?;
    crate::fileio::utime(&path)
}
fn reserved(root: &Path, now: f64) -> Result<BTreeSet<String>> {
    let base = _dir(root).join(".reserved");
    let mut out = BTreeSet::new();
    if base.is_dir() {
        for entry in fs::read_dir(&base).map_err(|e| Error::io(e, Some(&base)))? {
            let entry = entry.map_err(|e| Error::io(e, Some(&base)))?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| crate::digest_hex(name)) else {
                continue;
            };
            if let Ok(stat) = entry.path().metadata() {
                if now - (stat.mtime() as f64 + stat.mtime_nsec() as f64 / 1e9) < RESERVE_S {
                    out.insert(name.to_owned());
                } else {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    Ok(out)
}
pub fn _cache_lock(root: &Path, mode: i32) -> Result<kernel::fs::Locked> {
    let base = _dir(root);
    system::mkdir_p(&base)?;
    let path = base.join(".lock");
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| Error::io(e, Some(&path)))?;
    Ok(kernel::fs::flocked(f, mode)?)
}
pub fn exclusive(root: &Path) -> Result<Option<kernel::fs::Locked>> {
    if _dir(root).join(".lock").is_file() {
        _cache_lock(root, libc::LOCK_EX).map(Some)
    } else {
        Ok(None)
    }
}
fn quota(root: &Path) -> Result<u64> {
    Ok(crate::imagestore::share_of(root, multiplet_config::get().datasets.cache_bytes, 0.2)?)
}

#[derive(Clone, Deserialize, Serialize)]
struct ManifestSource {
    url: String,
    size: i64,
}

#[derive(Clone, Deserialize, Serialize)]
struct BlobSource {
    sha256: String,
    url: String,
    size: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequest {
    manifest: ManifestSource,
    blobs: Vec<BlobSource>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum PullState {
    #[default]
    Pulling,
    Failed,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PullProgress {
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct PullRecord {
    manifest: ManifestSource,
    blobs: Vec<BlobSource>,
    #[serde(default)]
    state: PullState,
    #[serde(flatten)]
    pub progress: PullProgress,
    requested_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_for: Option<String>,
}

impl PullRecord {
    pub fn new(request: PullRequest, requested_at: f64) -> Self {
        Self {
            manifest: request.manifest,
            blobs: request.blobs,
            state: PullState::Pulling,
            progress: PullProgress::default(),
            requested_at: Some(requested_at),
            failed_at: None,
            waiting_for: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DatasetStatus {
    Ready(Materialized),
    Pulling(PullProgress),
    Failed(PullProgress),
}

pub fn status(root: &Path, digest: &str) -> Result<Option<DatasetStatus>> {
    if ready(root, digest)? {
        return Ok(Some(DatasetStatus::Ready(read_metadata(root, digest)?)));
    }
    Ok(pull_record(root, digest)?.map(|record| match record.state {
        PullState::Pulling => DatasetStatus::Pulling(record.progress),
        PullState::Failed => DatasetStatus::Failed(record.progress),
    }))
}

pub fn check_request(request: &PullRequest) -> Result<()> {
    let http = |url: &str| url.starts_with("https://") || url.starts_with("http://");
    let manifest = &request.manifest;
    if !http(&manifest.url) || !(1..=MAX_MANIFEST).contains(&manifest.size) {
        return Err(dataset("manifest must contain a URL and a supported size"));
    }
    if request.blobs.iter().any(|blob| !crate::digest_hex(&blob.sha256) || !http(&blob.url)) {
        return Err(dataset("blobs need a SHA-256 digest and an HTTP URL"));
    }
    Ok(())
}
/// The versions of `digests` this node needs sent (again): not cached, and not pulling
/// unless the pull failed `RETRY_S` ago.
pub fn wanted(root: &Path, digests: &[String], now: f64) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for digest in digests {
        if !is_digest(digest) || ready(root, digest)? {
            continue;
        }
        let pull = pull_record(root, digest)?;
        if pull.is_none_or(|pull| pull.state == PullState::Failed
            && now - pull.failed_at.unwrap_or_default() >= RETRY_S)
        {
            out.push(digest.clone())
        }
    }
    Ok(out)
}
/// A version's files are read-only; executable (0o555) when the owner could execute.
pub fn read_only(mode: &Value) -> Result<i32> {
    let bits = match mode {
        Value::Null => 0,
        Value::Bool(b) => i64::from(*b),
        mode => mode.as_i64().ok_or_else(|| Error::type_error(format!("a file's mode is a number, not {mode}")))?,
    };
    Ok(if bits & 0o100 != 0 { 0o555 } else { 0o444 })
}
/// What `digests_of` reads of a fleet document; null is empty at every level.
#[derive(Deserialize)]
struct FleetDoc {
    #[serde(default)]
    spec: Option<FleetBody>,
}
#[derive(Deserialize)]
struct FleetBody {
    #[serde(default)]
    volumes: Option<serde_json::Map<String, Value>>,
}
/// A volume seeded from a dataset version; a volume of any other shape seeds none.
#[derive(Deserialize)]
struct Seeded {
    seed: Seed,
}
#[derive(Deserialize)]
struct Seed {
    digest: String,
}
/// The dataset versions a fleet document's volumes are seeded from.
pub fn digests_of(doc: &Value) -> Result<BTreeSet<String>> {
    let doc = Option::<FleetDoc>::deserialize(doc).map_err(|e| Error::value(format!("a fleet document's volumes: {e}")))?;
    let volumes = doc.and_then(|d| d.spec).and_then(|s| s.volumes).unwrap_or_default();
    Ok(volumes
        .into_values()
        .filter_map(|v| Seeded::deserialize(v).ok())
        .map(|v| v.seed.digest)
        .filter(|d| is_digest(d))
        .collect())
}

use crate::transfers;
use std::sync::{Arc, LazyLock, Mutex};
#[derive(Clone, Copy)]
pub enum ImageAction {
    Create,
    Seal,
    Unmount,
}

impl ImageAction {
    /// The host's `datasets` action.
    pub fn operation(self) -> hostbase::hostops::DatasetsAction {
        use hostbase::hostops::DatasetsAction;
        match self {
            Self::Create => DatasetsAction::Image,
            Self::Seal => DatasetsAction::Seal,
            Self::Unmount => DatasetsAction::Release,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Seal => "seal",
            Self::Unmount => "unmount",
        }
    }
}

pub type ImageFn = dyn Fn(ImageAction, &str) -> Result<()> + Send + Sync;
pub type ImageCall<'a> = dyn Fn(ImageAction, &str) -> Result<()> + 'a;
pub type Pins = dyn Fn() -> Result<BTreeSet<String>> + Send + Sync;
/// Run `cp` with `argv`: its exit status and what it wrote to stderr.
fn copy(argv: &[std::ffi::OsString]) -> Result<(i32, Vec<u8>)> {
    use std::os::unix::process::ExitStatusExt;
    let done = crate::subprocess::capture(argv)?.wait_with_output().map_err(|e| Error::io(e, None))?;
    Ok((done.status.code().unwrap_or_else(|| -done.status.signal().unwrap_or(0)), done.stderr))
}
fn save(p: &Path, record: &PullRecord) -> Result<()> {
    Ok(kernel::fs::atomic_json(p, record)?)
}
/// A pull stages each blob as ``<staging>/<sha256>`` (not a version folder's
/// ``blobs/<sha256>``, fmt.local_blobs). A missing blob is a NotFound.
struct StagedBlobs(PathBuf);
impl fmt::OpenBlob for StagedBlobs {
    fn open_blob(&self, sha: &str) -> multiplet_spec::Result<Box<dyn fmt::SeekRead>> {
        let path = self.0.join(sha);
        let file = File::open(&path).map_err(|e| {
            let class = if e.kind() == std::io::ErrorKind::NotFound { "NotFound" } else { "IoError" };
            multiplet_spec::Error::new(class, format!("{e}: {}", path.display()))
        })?;
        Ok(Box::new(file))
    }
}
/// ``with datasets._LOCK:`` and ``(root, digest) in _ACTIVE`` under it: the pulls under way.
pub fn active_lock() -> std::sync::MutexGuard<'static, std::collections::HashSet<(PathBuf, String)>> {
    ACTIVE.lock().unwrap()
}
static ACTIVE: LazyLock<Mutex<std::collections::HashSet<(PathBuf, String)>>> =
    LazyLock::new(Default::default);
// map: _LOCK -> datasets::ACTIVE
// map: _ACTIVE -> datasets::ACTIVE
// map: NotCached -> hostbase::Error class NotCached
fn touch(root: &Path, digest: &str) {
    let _ = crate::fileio::touch(&_dir(root).join(format!("{digest}.used")));
}
fn replace(src: &Path, dst: &Path) -> Result<()> {
    fs::rename(src, dst).map_err(|e| {
        let mut e = Error::io(e, Some(src));
        e.filename2 = Some(dst.to_string_lossy().as_ref().into());
        e
    })
}
fn chmod(p: &Path, mode: u32) -> Result<()> {
    crate::fileio::chmod(p, mode)
}
/// Walk a directory tree, skipping unreadable directories and listing symlinked directories without descending into them.
fn walk(
    root: &Path,
    bottom_up: bool,
    mut each: impl FnMut(&Path, &[PathBuf], &[PathBuf]) -> Result<()>,
) -> Result<()> {
    type Listing = (Vec<PathBuf>, Vec<PathBuf>);
    let mut stack: Vec<(PathBuf, Option<Listing>)> = vec![(root.into(), None)];
    while let Some((path, saved)) = stack.pop() {
        if let Some((dirs, files)) = saved {
            each(&path, &dirs, &files)?;
            continue;
        }
        let Ok(scan) = fs::read_dir(&path) else {
            continue;
        };
        let mut dirs = vec![];
        let mut files = vec![];
        let mut scan_failed = false;
        for entry in scan {
            let Ok(entry) = entry else {
                scan_failed = true;
                break;
            };
            let p = entry.path();
            if p.is_dir() {
                dirs.push(p)
            } else {
                files.push(p)
            }
        }
        if scan_failed {
            continue;
        }
        if !bottom_up {
            each(&path, &dirs, &files)?
        }
        let next = dirs
            .iter()
            .rev()
            .filter(|d| !d.is_symlink())
            .map(|d| (d.clone(), None))
            .collect::<Vec<_>>();
        if bottom_up {
            stack.push((path, Some((dirs, files))))
        }
        stack.extend(next);
    }
    Ok(())
}
pub fn _remove(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    walk(path, false, |_, dirs, _| {
        for p in dirs {
            if p.is_symlink() {
                // Changing permissions on a symlink without following it is unsupported
                // on Linux, so fail explicitly rather than mutating the link target.
                return Err(Error::new(
                    "NotImplemented",
                    "chmod: follow_symlinks unavailable on this platform",
                ));
            }
            let _ = chmod(p, 0o755);
        }
        Ok(())
    })?;
    let _ = chmod(path, 0o755);
    if path.is_dir() && !path.is_symlink() {
        let _ = fs::remove_dir_all(path);
    }
    Ok(())
}
fn drop_image(path: &Path, digest: &str, images: Option<&ImageCall>) -> Result<()> {
    if let Some(image) = images {
        if fs::symlink_metadata(path).is_ok() {
            image(ImageAction::Unmount, digest)?
        }
    }
    _remove(path)
}
struct CacheEntry {
    digest: String,
    bytes: u64,
    used_at: (i64, i64),
}

fn cached(root: &Path) -> Vec<CacheEntry> {
    let base = _dir(root);
    let mut versions = Vec::new();
    for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(digest) = name.to_str().and_then(|name| name.strip_suffix(".json"))
            .filter(|name| crate::digest_hex(name)) else {
            continue;
        };
        let path = entry.path();
        let used = base.join(format!("{digest}.used"));
        let accessed = if used.exists() { &used } else { &path };
        let (Ok(Some(metadata)), Ok(accessed)) = (kernel::fs::read::<Materialized>(&path), fs::metadata(accessed)) else {
            continue;
        };
        versions.push(CacheEntry {
            digest: digest.to_owned(),
            bytes: metadata.bytes,
            used_at: (accessed.mtime(), accessed.mtime_nsec()),
        });
    }
    versions
}

pub fn evict(root: &Path, digest: &str, images: Option<&ImageCall>) -> Result<()> {
    let base = _dir(root);
    for suffix in [".json", ".used", ".manifest"] {
        system::unlink_missing_ok(&base.join(format!("{digest}{suffix}")))?;
    }
    drop_image(&base.join(digest), digest, images)
}

pub fn make_room(
    root: &Path,
    need: u64,
    pins: &Pins,
    keep: Option<&str>,
    images: Option<&ImageCall>,
) -> Result<()> {
    let limit = quota(root)?;
    if need > limit {
        return Err(dataset(&format!("the version needs {need} bytes; this node's dataset cache holds {limit}")));
    }
    let total = |versions: &[CacheEntry]| versions.iter().map(|entry| u128::from(entry.bytes)).sum::<u128>();
    let fits = |used: u128| used + u128::from(need) <= u128::from(limit);
    // Taking the exclusive lock is only necessary when something needs eviction.
    if fits(total(&cached(root))) {
        return Ok(());
    }
    let begun = std::time::Instant::now();
    let _lock = _cache_lock(root, libc::LOCK_EX)?;
    let waited = begun.elapsed().as_secs_f64();
    if waited > 1.0 {
        eprintln!("dataset cache: waited {waited:.1} s for the exclusive lock to make room for {need} bytes");
    }
    let mut held = pins()?;
    held.extend(reserved(root, kernel::clock::wall_time())?);
    let mut versions = cached(root);
    versions.sort_by_key(|entry| entry.used_at);
    let mut used = total(&versions);
    for entry in versions {
        if fits(used) {
            break;
        }
        if keep != Some(&entry.digest) && !held.contains(&entry.digest) {
            evict(root, &entry.digest, images)?;
            used -= u128::from(entry.bytes);
        }
    }
    if !fits(used) {
        return Err(dataset(&format!("the dataset cache is full: {used} of {limit} bytes are versions that fleets on this node reference (or were just asked for), and this one needs {need}")));
    }
    Ok(())
}

#[derive(Serialize)]
pub struct SeedCopy {
    files: u64,
    bytes: u64,
    reflink: bool,
}

pub fn seed(
    root: &Path,
    digest: &str,
    destination: &Path,
) -> Result<SeedCopy> {
    let base = _dir(root);
    let mut name = destination
        .file_name()
        .ok_or_else(|| Error::value(format!("{destination:?} has an empty name")))?
        .to_os_string();
    name.push(".staging");
    let staging = destination.with_file_name(name);
    _remove(&staging)?;
    let (meta, reflink) = {
        let _lock = _cache_lock(root, libc::LOCK_SH)?;
        if !ready(root, digest)? {
            return Err(Error::new(
                "NotCached",
                format!(
                    "dataset version {} is not in this node's cache",
                    digest
                ),
            ));
        }
        let meta = read_metadata(root, digest)?;
        let source = base.join(digest);
        let run = |flag: &str| {
            copy(&[
                "cp".into(),
                "-R".into(),
                flag.into(),
                "--".into(),
                source.as_os_str().into(),
                staging.as_os_str().into(),
            ])
        };
        let reflink = run("--reflink=always")?.0 == 0;
        if !reflink {
            _remove(&staging)?;
            let (rc, err) = run("--reflink=auto")?;
            if rc != 0 {
                _remove(&staging)?;
                let text = String::from_utf8_lossy(&err);
                let cause = text.trim().lines().last().unwrap_or("cp failed");
                let cause = cause.rsplit_once(": ").map_or(cause, |(_, b)| b);
                return Err(dataset(&format!(
                    "cannot copy dataset version {}: {cause}",
                    digest.chars().take(12).collect::<String>()
                )));
            }
        }
        (meta, reflink)
    };
    touch(root, digest);
    walk(&staging, false, |top, _, files| {
        chmod(top, 0o755)?;
        for p in files {
            let mode = fs::symlink_metadata(p)
                .map_err(|e| Error::io(e, Some(p)))?
                .mode();
            chmod(p, if mode & 0o100 != 0 { 0o755 } else { 0o644 })?
        }
        Ok(())
    })?;
    if destination.exists() {
        _remove(&staging)?;
        return Err(dataset("the volume's directory already exists"));
    }
    replace(&staging, destination)?;
    Ok(SeedCopy { files: meta.files, bytes: meta.bytes, reflink })
}
#[derive(Deserialize)]
struct CachedManifest {
    files: Vec<CachedPath>,
}

#[derive(Deserialize)]
struct CachedPath {
    path: PathBuf,
    size: Option<u64>,
    sha256: Option<String>,
}

struct CachedFile {
    digest: String,
    path: PathBuf,
}

fn cached_files(root: &Path) -> BTreeMap<String, CachedFile> {
    let mut files = BTreeMap::new();
    for version in cached(root) {
        let manifest = _dir(root).join(format!("{}.manifest", version.digest));
        let Ok(Some(manifest)) = kernel::fs::read::<CachedManifest>(&manifest) else {
            continue;
        };
        for entry in manifest.files {
            if let Some(sha) = entry.sha256.filter(|_| entry.size.unwrap_or_default() > 0) {
                files.entry(sha).or_insert_with(|| CachedFile {
                    digest: version.digest.clone(),
                    path: entry.path,
                });
            }
        }
    }
    files
}

fn copy_cached(
    root: &Path,
    found: Option<&CachedFile>,
    target: &Path,
    size: u64,
) -> Result<bool> {
    if target.exists() {
        return Ok(true);
    }
    let Some(found) = found else {
        return Ok(false);
    };
    let tmp = target.with_file_name(format!(".{}.copy", target.file_name().unwrap_or_default().to_string_lossy()));
    let done = {
        let _lock = _cache_lock(root, libc::LOCK_SH)?;
        let source = _dir(root).join(&found.digest).join(&found.path);
        if !ready(root, &found.digest)? || !source.is_file()
            || fs::metadata(&source).map_err(|e| Error::io(e, Some(&source)))?.len() != size
        {
            return Ok(false);
        }
        copy(&[
            "cp".into(),
            "--reflink=auto".into(),
            "--".into(),
            source.as_os_str().into(),
            tmp.as_os_str().into(),
        ])?
    };
    if done.0 != 0 {
        system::unlink_missing_ok(&tmp)?;
        return Ok(false);
    }
    chmod(&tmp, 0o644)?;
    replace(&tmp, target)?;
    Ok(true)
}

fn blob_move(src: &Path, dest: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    let into = if dest.is_dir() {
        let p = dest.join(src.file_name().unwrap_or_default());
        if p.exists() {
            return Err(Error::new(
                "Error",
                format!("Destination path '{}' already exists", p.display()),
            ));
        }
        p
    } else {
        dest.into()
    };
    if fs::rename(src, &into).is_ok() {
        return Ok(());
    }
    if src.is_symlink() {
        let link = fs::read_link(src).map_err(|e| Error::io(e, Some(src)))?;
        symlink(link, &into).map_err(|e| Error::io(e, Some(&into)))?;
    } else {
        let mut input = crate::fileio::open(src)?;
        let mut output = File::create(&into).map_err(|e| Error::io(e, Some(&into)))?;
        std::io::copy(&mut input, &mut output).map_err(|e| Error::io(e, None))?;
        let m = input.metadata().map_err(|e| Error::io(e, Some(src)))?;
        use std::os::fd::AsRawFd;
        let times = [
            libc::timespec {
                tv_sec: m.atime(),
                tv_nsec: m.atime_nsec(),
            },
            libc::timespec {
                tv_sec: m.mtime(),
                tv_nsec: m.mtime_nsec(),
            },
        ];
        if unsafe { libc::futimens(output.as_raw_fd(), times.as_ptr()) } < 0 {
            return Err(Error::last_os(Some(&into)));
        }
        copy_xattrs(&input, &output)?;
        chmod(&into, m.mode() & 0o7777)?;
    }
    fs::remove_file(src).map_err(|e| Error::io(e, Some(src)))
}
fn copy_xattrs(source: &File, target: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    let src = source.as_raw_fd();
    let dst = target.as_raw_fd();
    let supported = |n| matches!(n, Some(libc::ENOTSUP | libc::ENODATA | libc::EINVAL));
    let n = unsafe { libc::flistxattr(src, std::ptr::null_mut(), 0) };
    if n < 0 {
        let err = Error::last_os(None);
        if supported(err.errno) {
            return Ok(());
        }
        return Err(err);
    }
    let mut names = vec![0u8; n as usize];
    let n = unsafe { libc::flistxattr(src, names.as_mut_ptr().cast(), names.len()) };
    if n < 0 {
        return Err(Error::last_os(None));
    }
    for name in names[..n as usize].split_inclusive(|b| *b == 0) {
        let name = name.as_ptr().cast();
        let one = (|| {
            let n = unsafe { libc::fgetxattr(src, name, std::ptr::null_mut(), 0) };
            if n < 0 {
                return Err(Error::last_os(None));
            }
            let mut data = vec![0u8; n as usize];
            let n = unsafe { libc::fgetxattr(src, name, data.as_mut_ptr().cast(), data.len()) };
            if n < 0 {
                return Err(Error::last_os(None));
            }
            if unsafe { libc::fsetxattr(dst, name, data.as_ptr().cast(), n as usize, 0) } < 0 {
                return Err(Error::last_os(None));
            }
            Ok(())
        })();
        if let Err(e) = one {
            if !supported(e.errno) && e.errno != Some(libc::EPERM) {
                return Err(e);
            }
        }
    }
    Ok(())
}
/// What `materialize` reads of a version's entry: a file held whole by a blob no other
/// entry uses is moved into place, not copied.
#[derive(Deserialize)]
struct Stored {
    path: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    mode: Value,
    #[serde(default)]
    data: Option<Vec<Value>>,
}
fn spec_error(e: multiplet_spec::Error) -> Error {
    dataset(&e.to_string())
}
pub fn materialize(
    root: &Path,
    digest: &str,
    manifest: &Value,
    staging: &Path,
    images: Option<&ImageCall>,
) -> Result<()> {
    let base = _dir(root);
    let temp = base.join(digest);
    if ready(root, digest)? {
        return Ok(());
    }
    drop_image(&temp, digest, images)?;
    fs::create_dir(&temp).map_err(|e| Error::io(e, Some(&temp)))?;
    if let Some(image) = images {
        image(ImageAction::Create, digest)?
    }
    let reader = fmt::Reader::new(manifest.clone(), StagedBlobs(staging.to_path_buf()), true).map_err(hostbase::Error::from)?;
    let blobs = Blob::table(&manifest["blobs"]).map_err(spec_error)?;
    let entries = reader.entries("").map(|e| e.map_err(hostbase::Error::from)).collect::<Result<Vec<_>>>()?;
    let mut stored = Vec::with_capacity(entries.len());
    for entry in &entries {
        let s = Stored::deserialize(entry).map_err(|e| dataset(&format!("a version's entry: {e}")))?;
        let extents = s.data.iter().flatten().map(|x| Extent::parse(x, blobs.len()).map_err(spec_error)).collect::<Result<Vec<_>>>()?;
        stored.push((s, extents));
    }
    let mut uses = vec![0usize; blobs.len()];
    for extent in stored.iter().flat_map(|(_, x)| x) {
        uses[extent.blob] += 1;
    }
    let (mut moved, mut rest) = (vec![], vec![]);
    for (entry, (s, extents)) in entries.into_iter().zip(stored) {
        let whole = match extents.as_slice() {
            [one] => {
                let blob = &blobs[one.blob];
                s.kind.as_deref().unwrap_or("file") == "file"
                    && !one.zstd
                    && one.offset == 0
                    && blob.byte_len() == Some(one.length)
                    && s.sha256.as_deref() == Some(blob.sha256.as_str())
                    && uses[one.blob] == 1
            }
            _ => false,
        };
        if whole {
            moved.push(s)
        } else {
            rest.push(entry)
        }
    }
    for s in moved {
        let mut target = temp.clone();
        for part in s.path.split('/') {
            target.push(part)
        }
        system::mkdir_p(target.parent().unwrap())?;
        blob_move(&staging.join(s.sha256.as_deref().unwrap_or_default()), &target)?;
        chmod(&target, read_only(&s.mode)? as u32)?;
    }
    let mode = |m: &Value| -> multiplet_spec::Result<i64> {
        read_only(m).map(i64::from).map_err(|e| multiplet_spec::Error::new(restore::class(&e.class), e.to_string()))
    };
    let options = restore::Options { times: false, mode: &mode, ..Default::default() };
    restore::materialize(&restore::Direct, &reader, &temp, &rest, &options)
        .map_err(hostbase::Error::from)
        .map_err(|e| {
            if e.class == "DataError" {
                dataset(&e.to_string())
            } else {
                e
            }
        })?;
    walk(&temp, true, |top, _, _| chmod(top, 0o555))?;
    let (files, size) = fmt::totals(manifest);
    if let Some(image) = images {
        image(ImageAction::Seal, digest)?
    }
    {
        let _lock = _cache_lock(root, libc::LOCK_EX)?;
        replace(
            &staging.join(digest),
            &base.join(format!("{digest}.manifest")),
        )?;
        let metadata = Materialized { files: count(&files)?, bytes: count(&size)?, materialized_at: Some(kernel::clock::wall_time()) };
        kernel::fs::atomic_json(&base.join(format!("{digest}.json")), &metadata)?
    }
    touch(root, digest);
    Ok(())
}
pub fn _fetch(staging: &Path, sha: &str, url: &str, size: i64) -> kernel::Result<u64> {
    for attempt in 0..ATTEMPTS {
        match transfers::pull(staging, sha, url, size) {
            Err(err) if attempt + 1 < ATTEMPTS && crate::presigned::is_store_error(&err)
                && !crate::presigned::url_refused(&err) =>
            {
                std::thread::sleep(std::time::Duration::from_secs((1u64 << attempt).min(60)))
            }
            result => return result,
        }
    }
    unreachable!()
}

pub fn _pull(
    root: &Path,
    digest: &str,
    record: &PullRecord,
    pins: &Pins,
    images: Option<&ImageCall>,
) -> Result<()> {
    let staging = _dir(root).join(".blobs").join(digest);
    kernel::fs::mkdirs(&staging)?;
    _fetch(&staging, digest, &record.manifest.url, record.manifest.size)?;
    let manifest_path = staging.join(digest);
    let manifest = fs::read(&manifest_path)
        .map_err(|err| Error::io(err, Some(&manifest_path)))
        .and_then(|raw| serde_json::from_slice(&raw).map_err(|e| Error::value(e.to_string())))
        .and_then(|manifest| fmt::check(&manifest, false, None, None).map_err(hostbase::Error::from))
        .map_err(|err| {
            if err.is_value() || err.class == "SpecError" {
                dataset(&format!("the manifest of version {digest} is not valid: {err}"))
            } else {
                err
            }
        })?;
    if fmt::digest(&manifest) != digest {
        return Err(dataset(&format!("the manifest's digest is not {digest}")));
    }
    let wanted = Blob::table(&manifest["blobs"]).map_err(spec_error)?.into_iter().map(|blob| {
        let size = blob.byte_len().ok_or_else(|| dataset("dataset count is out of range"))?;
        Ok((blob.sha256, size))
    }).collect::<Result<Vec<_>>>()?;
    let urls: BTreeMap<_, _> = record.blobs.iter().map(|blob| (blob.sha256.as_str(), blob.url.as_str())).collect();
    let missing = wanted.iter().filter(|(sha, _)| !urls.contains_key(sha.as_str())).count();
    if missing != 0 {
        return Err(dataset(&format!("the pull request has no URL for {missing} of the version's blobs")));
    }
    let (_, size) = fmt::totals(&manifest);
    let blob_bytes = wanted.iter().fold(0u64, |total, (_, size)| total.saturating_add(*size));
    make_room(root, count(&size)?.saturating_add(blob_bytes), pins, Some(digest), images)?;
    let mut record = record.clone();
    record.progress.bytes = Some(blob_bytes);
    let mut fetched = 0u64;
    let cached = cached_files(root);
    let path = record_path(root, digest);
    const SAVE_BLOBS: usize = 32;
    const SAVE_INTERVAL_S: f64 = 2.0;
    let mut dirty = 0usize;
    let mut last_save = kernel::clock::monotonic();
    for (sha, size) in wanted {
        if !copy_cached(root, cached.get(&sha), &staging.join(&sha), size)? {
            let size = i64::try_from(size).map_err(|_| dataset("blob size exceeds the supported range"))?;
            _fetch(&staging, &sha, urls[sha.as_str()], size)?;
        }
        fetched = fetched.saturating_add(size);
        record.progress.fetched = Some(fetched);
        dirty += 1;
        let now = kernel::clock::monotonic();
        if dirty >= SAVE_BLOBS || now - last_save >= SAVE_INTERVAL_S {
            save(&path, &record)?;
            dirty = 0;
            last_save = now;
        }
    }
    if dirty > 0 {
        save(&path, &record)?;
    }
    materialize(root, digest, &manifest, &staging, images)?;
    _remove(&staging)?;
    let _ = fs::remove_file(&path);
    Ok(())
}

fn try_pull_lock(root: &Path, digest: &str) -> Result<Option<kernel::fs::Locked>> {
    let path = record_path(root, digest);
    if let Some(parent) = path.parent() {
        kernel::fs::mkdirs(parent)?;
    }
    let lock = path.with_extension("lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock)
        .map_err(|e| Error::io(e, Some(&lock)))?;
    match kernel::fs::flocked(file, libc::LOCK_EX | libc::LOCK_NB) {
        Err(err) if err.is_blocking() => Ok(None),
        result => result.map(Some).map_err(Error::from),
    }
}

fn run_pull(
    root: &Path,
    digest: &str,
    pins: &Pins,
    images: Option<&ImageFn>,
) -> Result<()> {
    let path = record_path(root, digest);
    let Some(_lock) = try_pull_lock(root, digest)? else {
        return Ok(());
    };
    let Some(mut record) = pull_record(root, digest)? else {
        return Ok(());
    };
    if ready(root, digest)? {
        return Ok(());
    }
    if record.state != PullState::Pulling {
        record.state = PullState::Pulling;
        record.progress.error = None;
        save(&path, &record)?;
    }
    let wrapped = images.map(|images| {
        let path = &path;
        move |action: ImageAction, digest: &str| -> Result<()> {
            let mut record: PullRecord = kernel::fs::read(path)?
                .ok_or_else(|| dataset("the dataset pull record is missing"))?;
            let verb = action.verb();
            let short: String = digest.chars().take(12).collect();
            record.waiting_for = Some(format!("host to {verb} dataset image {short}"));
            save(path, &record)?;
            images(action, digest)?;
            record.waiting_for = None;
            save(path, &record)
        }
    });
    if let Err(err) = _pull(root, digest, &record, pins, wrapped.as_ref().map(|action| action as &ImageCall)) {
        let mut latest = pull_record(root, digest)?.unwrap_or(record);
        latest.waiting_for = None;
        latest.state = PullState::Failed;
        latest.progress.error = Some(err.to_string());
        latest.failed_at = Some(kernel::clock::wall_time());
        save(&path, &latest)?;
    }
    Ok(())
}

struct PullClaim((PathBuf, String));

impl Drop for PullClaim {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.0);
    }
}

fn start_pull(
    root: &Path,
    digest: &str,
    pins: Arc<Pins>,
    images: Option<Arc<ImageFn>>,
) -> Result<()> {
    let key = (root.to_owned(), digest.to_owned());
    if !ACTIVE.lock().unwrap().insert(key.clone()) {
        return Ok(());
    }
    let claim = PullClaim(key);
    let worker = format!("dataset-pull-{}", &digest[..8]);
    transfers::spawn(worker, Box::new(move || {
        let PullClaim((root, digest)) = &claim;
        run_pull(root, digest, &*pins, images.as_deref())
    }))
}

pub fn request_pull(
    root: &Path,
    digest: &str,
    request: PullRequest,
    pins: Arc<Pins>,
    images: Option<Arc<ImageFn>>,
) -> Result<Option<DatasetStatus>> {
    validate_digest(digest)?;
    check_request(&request)?;
    reserve(root, digest)?;
    if ready(root, digest)? {
        touch(root, digest);
        return status(root, digest);
    }
    if let Some(lock) = try_pull_lock(root, digest)? {
        if ready(root, digest)? {
            touch(root, digest);
            return status(root, digest);
        }
        let record = PullRecord::new(request, kernel::clock::wall_time());
        save(&record_path(root, digest), &record)?;
        drop(lock);
        start_pull(root, digest, pins, images)?;
    }
    // If the lock was held, another pull or request_pull owns `.pulls/<digest>.json`:
    // return its current status (or Pulling if a concurrent request_pull hasn't finished its atomic rename yet).
    Ok(status(root, digest)?.or_else(|| Some(DatasetStatus::Pulling(PullProgress::default()))))
}

pub fn ensure(
    root: &Path,
    digest: &str,
    pins: Arc<Pins>,
    images: Option<Arc<ImageFn>>,
) -> Result<Option<DatasetStatus>> {
    validate_digest(digest)?;
    remount(root, digest, images.as_deref())?;
    if !ready(root, digest)? && pull_record(root, digest)?.is_some_and(|record| record.state == PullState::Pulling) {
        start_pull(root, digest, pins, images)?;
    }
    status(root, digest)
}

#[cfg(test)]
mod idle_image_tests {
    use super::*;
    use std::sync::Mutex;

    /// A version on an export image of its own: mounted, the image file and the version's
    /// file; unmounted, the image file alone (what the export module reads).
    fn version(root: &Path, digest: &str) {
        let base = _dir(root);
        fs::create_dir_all(base.join(digest)).unwrap();
        fs::write(base.join(digest).join(multiplet_disk::exports::exportfs::IMAGE), "").unwrap();
        fs::write(base.join(digest).join("file"), "data").unwrap();
        fs::write(base.join(format!("{digest}.json")), r#"{"files": 1, "bytes": 10}"#).unwrap();
    }

    /// The host's image calls on ``root``, recorded and carried out on the version's folder.
    fn host(root: &Path, calls: &std::sync::Arc<Mutex<Vec<(hostbase::hostops::DatasetsAction, String)>>>) -> impl Fn(ImageAction, &str) -> Result<()> + Send + Sync + 'static {
        let (base, calls) = (_dir(root), calls.clone());
        move |action, digest| {
            calls.lock().unwrap().push((action.operation(), digest.to_owned()));
            let file = base.join(digest).join("file");
            match action {
                ImageAction::Seal | ImageAction::Create => fs::write(file, "data").unwrap(),
                ImageAction::Unmount => fs::remove_file(file).unwrap(),
            }
            Ok(())
        }
    }

    #[test]
    fn idle_unpinned_versions_are_unmounted_and_mounted_again_before_a_read() {
        let dir = tempfile::tempdir().unwrap();
        let (pinned, idle) = ("a".repeat(64), "b".repeat(64));
        version(dir.path(), &pinned);
        version(dir.path(), &idle);
        let calls = std::sync::Arc::default();
        let images = host(dir.path(), &calls);
        let pins: BTreeSet<String> = [pinned.clone()].into();
        let now = 1e12; // long after both were used
        assert!(ready(dir.path(), &idle).unwrap());
        assert_eq!(release_idle(dir.path(), &pins, &images, 6.0 * 3600.0, now).unwrap(), 1);
        assert_eq!(*calls.lock().unwrap(), vec![(hostbase::hostops::DatasetsAction::Release, idle.clone())]);
        assert!(!ready(dir.path(), &idle).unwrap(), "unmounted reads as not ready");
        assert!(ready(dir.path(), &pinned).unwrap());
        // Used recently: kept.
        assert_eq!(release_idle(dir.path(), &BTreeSet::new(), &images, 1e13, now).unwrap(), 0);
        // The read path mounts it again first.
        remount(dir.path(), &idle, Some(&images)).unwrap();
        assert!(ready(dir.path(), &idle).unwrap());
        assert_eq!(calls.lock().unwrap().last().unwrap(), &(hostbase::hostops::DatasetsAction::Seal, idle.clone()));
        // A version that is not cached is left alone.
        remount(dir.path(), &"c".repeat(64), Some(&images)).unwrap();
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn run_pull_marks_failed_on_non_allowlisted_errors_and_request_pull_respects_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let digest = "d".repeat(64);
        let req = PullRequest {
            manifest: ManifestSource { url: "http://127.0.0.1:9/manifest".into(), size: 64 },
            blobs: vec![],
        };
        let mut rec = PullRecord::new(req, 1.0);
        rec.progress.fetched = Some(42);
        save(&record_path(root, &digest), &rec).unwrap();

        // While `.pulls/<digest>.lock` is held, `request_pull` must NOT clobber `.pulls/<digest>.json`.
        let held = try_pull_lock(root, &digest).unwrap().expect("lock free");
        let fresh = PullRequest {
            manifest: ManifestSource { url: "http://127.0.0.1:9/other".into(), size: 128 },
            blobs: vec![],
        };
        let pins: Arc<Pins> = Arc::new(|| Ok(BTreeSet::new()));
        let st = request_pull(root, &digest, fresh, pins.clone(), None).unwrap();
        assert!(matches!(st, Some(DatasetStatus::Pulling(ref p)) if p.fetched == Some(42)), "{st:?}");
        drop(held);

        // Any error from `_pull` (e.g., HostTimeout/Unavailable/Capacity from host) must transition to Failed.
        let no_pins = || Ok(BTreeSet::new());
        let bad_manifest = serde_json::json!({"format": "multiplet-dataset/v1", "files": [], "blobs": []});
        let raw = kernel::json::canonical_text(&bad_manifest).unwrap().into_bytes();
        let actual_digest = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&raw));
        let staging = _dir(root).join(".blobs").join(&actual_digest);
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join(&actual_digest), &raw).unwrap();
        let req2 = PullRequest {
            manifest: ManifestSource { url: "http://127.0.0.1:9/m".into(), size: raw.len() as i64 },
            blobs: vec![],
        };
        save(&record_path(root, &actual_digest), &PullRecord::new(req2, 2.0)).unwrap();
        let timeout_images = |_action: ImageAction, _d: &str| -> Result<()> {
            Err(Error::new("HostTimeout", "host rpc timed out"))
        };
        run_pull(root, &actual_digest, &no_pins, Some(&timeout_images)).unwrap();
        let after = status(root, &actual_digest).unwrap();
        assert!(
            matches!(after, Some(DatasetStatus::Failed(ref p)) if p.error.as_deref().is_some_and(|e| e.contains("timed out"))),
            "HostTimeout must mark pull Failed instead of wedging in Pulling: {after:?}"
        );
    }
}
