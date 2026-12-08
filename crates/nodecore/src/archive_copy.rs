//! Copy a fleet's sealed run version to object storage (node/api/SPEC.md "Archive
//! copies"); the node holds no object-store credentials.
//!
//! A version folder is sealed when its blobs were re-read and matched their sha256
//! (multiplet_archive.seal): the pack job seals what it writes (``<n>.seal.json`` beside
//! ``<n>``); one without (a pack killed between its rename and its seal) is sealed here on
//! first request, every blob re-read, in the background, into the node's own state
//! (``<state>/archive-copies/<fleet>-<n>.seal.json``). Its files are ``blobs/<sha256>``
//! and ``manifest.json`` (the version's canonical manifest, last), and the status names
//! the version's ``digest`` and, sealed, its ``manifest``: what the control plane registers
//! as ``fleet-<id>.run-<n>``, pinning every blob before any is sent.
//!
//! The control plane then sends presigned URLs, file by file: a single PUT for a small
//! file, part URLs of a multipart upload (``upload_id``) for a large one. Every file and
//! part is PUT ``UPLOAD_WORKERS`` at a time, and each one's ETag is recorded as it lands
//! (``<fleet>-<n>.json``, written durably), so after a restart or expired URLs the control
//! plane offers only what is missing. The archive itself is only read, never changed.

use crate::{presigned, transfers};
use kernel::clock::{monotonic, wall_time};
use kernel::{Error, Kind, Result};
use md5::Md5;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

/// A high-bandwidth link needs many concurrent streams in flight so small-file
/// PUT latency does not bottleneck uploads.
pub const UPLOAD_WORKERS: usize = 128;
pub const MAX_UNITS: usize = 20000;
pub const SEAL: &str = ".seal.json";

/// A copy request the archive cannot serve (HTTP 409).
fn error(s: impl Into<String>) -> Error {
    Error::conflict(s)
}

/// One file of a sealed version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SealedFile {
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// A sealed version (``<n>.seal.json``): its files, total bytes and digest (the sha256
/// of its manifest).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Seal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    pub files: Vec<SealedFile>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_at: Option<f64>,
}

/// What landed of one file: its single PUT's ETag and MD5, or its multipart upload's
/// parts' (by part number).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileUpload {
    pub upload_id: Option<String>,
    pub parts: BTreeMap<u32, String>,
    pub md5s: BTreeMap<u32, String>,
    pub etag: Option<String>,
    pub md5: Option<String>,
}
impl FileUpload {
    fn new(upload_id: Option<&str>) -> Self {
        FileUpload { upload_id: upload_id.map(str::to_owned), ..Default::default() }
    }
}

/// The upload record (``<state>/archive-copies/<fleet>-<n>.json``).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadRecord {
    pub files: BTreeMap<String, FileUpload>,
    pub error: Option<String>,
    pub started_at: Option<f64>,
    pub finished_at: Option<f64>,
    pub seconds: Option<f64>,
    pub bytes: u64,
    pub rate_bps: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SealState {
    Sealing,
    Sealed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UploadStatus {
    pub active: bool,
    pub files: BTreeMap<String, FileUpload>,
    pub error: Option<String>,
    pub started_at: Option<f64>,
    pub finished_at: Option<f64>,
    pub bytes: u64,
    pub seconds: Option<f64>,
}

/// ``GET /node/v1/fleets/{id}/archives/{n}``.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CopyStatus {
    pub source: String,
    pub state: SealState,
    pub files: Option<Vec<SealedFile>>,
    pub bytes: Option<u64>,
    pub error: Option<String>,
    pub digest: Option<String>,
    /// The version's top manifest (sealed and matching only; null if unreadable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Value>,
    pub upload: UploadStatus,
}

/// One file of an upload request: ``{path, url}`` or ``{path, upload_id, part_size, parts}``.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadFile {
    pub path: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub upload_id: Option<String>,
    #[serde(default)]
    pub part_size: Option<u64>,
    #[serde(default)]
    pub parts: Option<Vec<PartUrl>>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartUrl {
    pub part_number: u32,
    pub url: String,
}

pub type Pace = dyn Fn(usize) -> Result<()> + Send + Sync;

/// A pacer for ``rate`` bytes a second, sleeping as needed.
pub fn pacer(rate: u64, monotonic: fn() -> f64) -> Result<Arc<Pace>> {
    let p = presigned::Pacer::new(rate as f64)?;
    Ok(Arc::new(move |n| {
        let wait = p.pace(n, monotonic());
        if wait > 0. {
            std::thread::sleep(std::time::Duration::from_secs_f64(wait));
        }
        Ok(())
    }))
}

/// Seal the version folder at ``version`` (multiplet_archive::seal).
fn seal(version: &Path) -> Result<Seal> {
    let sealed = multiplet_archive::seal::seal(version, None, multiplet_archive::seal::HASH_THREADS, None)
        .map_err(|e| Error::from(hostbase::Error::from(e)))?;
    Ok(serde_json::from_str(&multiplet_spec::json::write(&sealed, false, false, true))?)
}

type Key = (PathBuf, String, u64);
#[derive(Default)]
struct State {
    active: HashMap<Key, &'static str>,
    errors: HashMap<Key, (String, Option<f64>)>,
}
static WORK: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

/// RAII guard ensuring `WORK.active` always releases `key` on error, early return, or panic.
struct ActiveGuard(Key);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        WORK.lock().unwrap_or_else(|p| p.into_inner()).active.remove(&self.0);
    }
}

/// In-memory upload record state for batched atomic disk flushes during `run_upload`.
const FLUSH_UNITS: usize = 64;
const FLUSH_INTERVAL_S: f64 = 2.0;

struct UploadState {
    record: UploadRecord,
    dirty: usize,
    last_flush: f64,
}

fn base(root: &Path) -> Result<PathBuf> {
    let p = kernel::fs::normalize(root.join("archive-copies"));
    kernel::fs::mkdirs(&p)?;
    Ok(p)
}
fn record_path(root: &Path, fleet: &str, source: u64) -> Result<PathBuf> {
    Ok(base(root)?.join(format!("{fleet}-{source}.json")))
}
fn seal_path(root: &Path, fleet: &str, source: u64) -> Result<PathBuf> {
    Ok(base(root)?.join(format!("{fleet}-{source}{SEAL}")))
}
/// A record, or None when it is missing or unreadable.
fn read<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    kernel::fs::read(p).ok().flatten()
}
fn thread_name(prefix: &str, fleet: &str) -> String {
    format!("{prefix}{}", fleet.chars().take(8).collect::<String>())
}

/// A copy of one of ``fleet``'s archives is sealing or uploading.
pub fn copying(root: &Path, fleet: &str) -> bool {
    WORK.lock().unwrap().active.keys().any(|(r, f, _)| r == root && f == fleet)
}

/// The version's seal (the pack's, else the node's own); None while it is being sealed
/// here, which this starts in the background when needed.
pub fn seal_of(root: &Path, fleet: &str, source: u64, archive: &Path) -> Result<Option<Seal>> {
    if let Some(found) = read(&kernel::fs::sibling(archive, SEAL)).or_else(|| read(&seal_path(root, fleet, source).ok()?)) {
        return Ok(Some(found));
    }
    let key: Key = (root.into(), fleet.into(), source);
    {
        let mut work = WORK.lock().unwrap();
        if work.active.contains_key(&key)
            || work.errors.get(&key).is_some_and(|(_, deadline)| deadline.is_none_or(|d| wall_time() < d))
        {
            return Ok(None);
        }
        work.errors.remove(&key);
        work.active.insert(key.clone(), "sealing");
    }
    let guard = ActiveGuard(key.clone());
    let (archive, root, fleet_name, k) = (archive.to_path_buf(), root.to_path_buf(), fleet.to_owned(), key);
    let spawned = transfers::spawn(
        thread_name("archive-seal-", fleet),
        Box::new(move || {
            let _guard = guard;
            let result = (|| {
                let p = seal_path(&root, &fleet_name, source)?;
                let sealed = Seal { sealed_at: Some(wall_time()), ..seal(&archive)? };
                kernel::fs::atomic_json(&p, &serde_json::to_value(sealed)?)
            })();
            if let Err(e) = result {
                let mut work = WORK.lock().unwrap_or_else(|p| p.into_inner());
                // An I/O error is tried again later; a mismatch is final.
                let retry = (e.kind == Kind::Io).then(|| wall_time() + multiplet_config::get().storage.seal_retry_s);
                work.errors.insert(k.clone(), (e.to_string(), retry));
            }
            Ok(())
        }),
    );
    if let Err(e) = spawned {
        return Err(e.into());
    }
    Ok(None)
}

pub fn status(root: &Path, fleet: &str, source: u64, archive: &Path) -> Result<CopyStatus> {
    let seal = seal_of(root, fleet, source, archive)?;
    let key: Key = (root.into(), fleet.into(), source);
    let (error, active) = {
        let state = WORK.lock().unwrap();
        (state.errors.get(&key).map(|(s, _)| s.clone()), state.active.get(&key).copied())
    };
    let seal = seal.filter(|_| active != Some("sealing"));
    let rec: UploadRecord = read(&record_path(root, fleet, source)?).unwrap_or_default();
    let mut out = CopyStatus {
        source: source.to_string(),
        state: if seal.is_some() {
            SealState::Sealed
        } else if error.is_some() {
            SealState::Failed
        } else {
            SealState::Sealing
        },
        files: seal.as_ref().map(|s| s.files.clone()),
        bytes: seal.as_ref().map(|s| s.bytes),
        error: if seal.is_some() { None } else { error },
        digest: seal.as_ref().and_then(|s| s.digest.clone()),
        manifest: None,
        upload: UploadStatus {
            active: active == Some("uploading"),
            files: rec.files,
            error: rec.error,
            started_at: rec.started_at,
            finished_at: rec.finished_at,
            bytes: rec.bytes,
            seconds: rec.seconds,
        },
    };
    if seal.is_some() {
        let bytes = std::fs::read(archive.join("manifest.json")).ok();
        if bytes.as_ref().is_some_and(|b| Some(format!("{:x}", Sha256::digest(b))) != out.digest) {
            out.state = SealState::Failed;
            out.error = Some("the version's manifest is not the one sealed".into());
        } else {
            out.manifest = Some(bytes.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null));
        }
    }
    Ok(out)
}

/// One PUT: a whole file (``n`` None) or one part of a multipart upload.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub path: String,
    pub upload_id: Option<String>,
    pub n: Option<u32>,
    pub offset: u64,
    pub length: u64,
    pub url: String,
}

/// The PUTs a request asks for, each checked against the sealed version.
pub fn units(sealed: &Seal, files: &[UploadFile], min_part: u64) -> Result<Vec<Unit>> {
    let sizes: HashMap<&str, u64> = sealed.files.iter().map(|f| (f.path.as_str(), f.size)).collect();
    let mut units = vec![];
    for item in files {
        let size = *sizes.get(item.path.as_str()).ok_or_else(|| error("files must name files of this archive"))?;
        if let Some(url) = &item.url {
            if item.upload_id.is_some() || item.part_size.is_some() || item.parts.is_some() {
                return Err(error("a single upload is {path, url}"));
            }
            units.push(Unit { path: item.path.clone(), upload_id: None, n: None, offset: 0, length: size, url: url.clone() });
            continue;
        }
        let (Some(id), Some(part_size), Some(parts)) = (item.upload_id.as_ref().filter(|i| !i.is_empty()), item.part_size, &item.parts) else {
            return Err(error("a multipart upload is {path, upload_id, part_size, parts}"));
        };
        if part_size < min_part {
            return Err(error(format!("part_size must be at least {min_part}")));
        }
        let count = size.div_ceil(part_size).max(1);
        for part in parts {
            let n = u64::from(part.part_number);
            if n < 1 || n > count {
                return Err(error(format!("{}: parts must be [{{part_number 1..{count}, url}}]", item.path)));
            }
            let offset = (n - 1) * part_size;
            units.push(Unit {
                path: item.path.clone(),
                upload_id: Some(id.clone()),
                n: Some(part.part_number),
                offset,
                length: (size - offset).min(part_size),
                url: part.url.clone(),
            })
        }
    }
    if units.len() > MAX_UNITS {
        return Err(error(format!("at most {MAX_UNITS} files and parts at a time")));
    }
    Ok(units)
}

/// Start PUTting the listed files and parts in the background (a repeat while an upload
/// runs is ignored).
pub fn upload(root: &Path, fleet: &str, source: u64, archive: &Path, files: &[UploadFile], rate: Option<u64>)
    -> Result<()> {
    if rate.is_some_and(|r| r < 1 << 20) {
        return Err(error("rate_bps must be an integer of at least 1 MiB/s"));
    }
    let sealed = seal_of(root, fleet, source, archive)?.ok_or_else(|| error("the archive is not sealed yet"))?;
    let units = units(&sealed, files, presigned::MIN_PART as u64)?;
    let key: Key = (root.into(), fleet.into(), source);
    {
        let mut state = WORK.lock().unwrap();
        if state.active.contains_key(&key) {
            return Ok(());
        }
        state.active.insert(key.clone(), "uploading");
    }
    let guard = ActiveGuard(key);
    let p = record_path(root, fleet, source)?;
    let mut record: UploadRecord = read(&p).unwrap_or_default();
    for unit in &units {
        let entry = record.files.get(&unit.path);
        if entry.is_none_or(|e| e.upload_id != unit.upload_id) || unit.n.is_none() {
            record.files.insert(unit.path.clone(), FileUpload::new(unit.upload_id.as_deref()));
        }
    }
    record = UploadRecord { error: None, started_at: Some(wall_time()), finished_at: None, seconds: None, bytes: 0, rate_bps: rate, ..record };
    kernel::fs::atomic_json(&p, &serde_json::to_value(&record)?)?;
    let pace = rate.map(|r| pacer(r, monotonic)).transpose()?;
    let archive = archive.to_owned();
    transfers::spawn(
        thread_name("archive-copy-", fleet),
        Box::new(move || {
            let _guard = guard;
            Ok(run_upload(&p, &archive, &units, record, pace.as_deref())?)
        }),
    )?;
    Ok(())
}

fn put_one(save: &Mutex<UploadState>, path: &Path, archive: &Path, u: &Unit, pace: Option<&Pace>) -> Result<()> {
    let mut hash = Md5::new();
    let mut feed = |b: &[u8]| -> Result<()> {
        hash.update(b);
        Ok(())
    };
    let mut paced = |n: usize| pace.map_or(Ok(()), |p| p(n));
    let etag = presigned::put_part(&u.url, &archive.join(&u.path), u.offset as i64, u.length as i64, 300.0, Some(&mut feed), Some(&mut paced))?;
    let md5 = format!("{:x}", hash.finalize());
    let mut st = save.lock().unwrap();
    let e = st.record.files.entry(u.path.clone()).or_insert_with(|| FileUpload::new(u.upload_id.as_deref()));
    match u.n {
        None => {
            e.etag = Some(etag);
            e.md5 = Some(md5);
        }
        Some(n) => {
            e.parts.insert(n, etag);
            e.md5s.insert(n, md5);
        }
    }
    st.record.bytes += u.length;
    st.dirty += 1;
    let now = monotonic();
    if st.dirty >= FLUSH_UNITS || now - st.last_flush >= FLUSH_INTERVAL_S {
        kernel::fs::atomic_json(path, &serde_json::to_value(&st.record)?)?;
        st.dirty = 0;
        st.last_flush = now;
    }
    Ok(())
}

fn run_upload(path: &Path, archive: &Path, units: &[Unit], record: UploadRecord, pace: Option<&Pace>) -> Result<()> {
    let begun = monotonic();
    let save = Mutex::new(UploadState { record, dirty: 0, last_flush: begun });
    let mut errors = vec![];
    let run = crate::pool::ordered(units, UPLOAD_WORKERS, |u| put_one(&save, path, archive, u, pace), |r| {
        if let Err(e) = r {
            errors.push(e.to_string())
        }
    });
    {
        let mut st = save.lock().unwrap();
        st.record.error = errors.first().map(|msg| format!("{} failed: {msg}", errors.len()));
        st.record.finished_at = Some(wall_time());
        st.record.seconds = Some(((monotonic() - begun) * 1000.0).round() / 1000.0);
        kernel::fs::atomic_json(path, &serde_json::to_value(&st.record)?)?;
    }
    run
}
