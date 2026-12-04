//! The release job of a stopped fleet's run data (run_storage: `Kind::Release`;
//! node/api/SPEC.md "Cold storage"). The record says when; this module does the work, as
//! root on a real node (the host service's runner).
//!
//! **Release** removes the folders in `RELEASED`, the network capture records (`RECORDS`)
//! the saved version covers, and every VM disk, once a verified save covers the run
//! folder as it is now: every file under `RELEASED` is an entry of the version with the
//! same size and time, and every VM disk is in it with the same size. Otherwise nothing is
//! removed and the record learns the folder changed (`Outcome::Changed`: it is saved
//! again). Before removing anything the covered capture records are written
//! (`COMMITTED`) and the job commits (its checkpoint); a release that committed finishes
//! on replay, whatever asks. The rest of the run folder (`runtime/`, `history/`,
//! `vms/<vm>/` records, `keys/`, `images/`) stays.
//!
//! A released fleet does not start again: its saved run is a dataset a new fleet mounts.
//!
//! **Disk watermarks** (`storage.cold`): above `reclaim` (80%) due-later releases run
//! first; at `admission` (85%) no fleet starts; at `stop` (97%) the running fleet whose
//! disk grew most since the last check is stopped (`disk_full`).

/// What a release commits to removing (`Committed`). The file keeps the name an earlier
/// release gave it, so a release that committed before an upgrade still finishes after it.
pub const COMMITTED: &str = "runtime/storage-owners.json";
pub const LOCK: &str = "runtime/lifecycle.lock";

// The run folder's bulk: the agents' journals and model captures, the volumes, telemetry
// and command records. Everything else is small and stays.
pub const RELEASED: &[&str] = &["agents", "requests", "telemetry", "executions", "volumes"];

pub const DISK_FILES: &[&str] = &["upper.ext4", "root.ext4"];

// the archive budget (latency doctrine): slower is logged
pub const SLOW_S: f64 = 60.0;

use crate::run_storage::{Attempt, Fleet, Outcome};
use crate::{Error, Result};
use hostbase::system;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
/// Whether the node of the run folder `work` (`<control>/projects/<fleet>`) is linked to a
/// control plane: its link file is there, where the node service keeps it (in its own
/// state folder, the control root: `multiplet-node --state <controlRoot>`). A linked
/// node's save is verified when the control plane says so, and a release keeps no local
/// version the control plane holds.
pub fn linked(work: &Path) -> bool {
    kernel::paths::NodePaths::of_work(work).is_some_and(|node| node.link().exists())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub enabled: bool,
    pub release_hours: f64,
    pub keep_local_archive: bool,
    pub check_seconds: f64,
    pub watermarks: Watermarks,
}

#[derive(Serialize)]
pub struct Watermarks {
    pub admission: f64,
    pub reclaim: f64,
    pub stop: f64,
}

pub fn settings() -> Policy {
    let cfg = multiplet_config::get();
    let storage = &cfg.storage;
    Policy {
        enabled: storage.release_enabled,
        release_hours: storage.hot_disk_retention_s as f64 / 3600.0,
        keep_local_archive: storage.keep_local_archive,
        check_seconds: storage.check_interval_s,
        watermarks: Watermarks {
            admission: storage.admission_watermark_pct,
            reclaim: storage.reclaim_watermark_pct,
            stop: storage.stop_watermark_pct,
        },
    }
}
pub fn usage_percent(path: &Path) -> Result<f64> {
    let st = crate::statvfs(path)?;
    if st.f_blocks == 0 {
        return Ok(0.);
    }
    let used = i128::from(st.f_blocks) - i128::from(st.f_bfree);
    let total = used + i128::from(st.f_bavail);
    Ok(if total != 0 {
        100. * used as f64 / total as f64
    } else {
        0.
    })
}

fn cold(msg: impl Into<String>) -> Error {
    Error::new("ColdError", msg)
}

pub fn fleet_key(name: &str, uid: &str) -> kernel::Result<String> {
    let canonical = name.len() == 36 && name.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) { byte == b'-' } else { matches!(byte, b'a'..=b'f' | b'0'..=b'9') }
    });
    if canonical {
        return Ok(name.to_owned());
    }
    let hex = uid.strip_prefix("urn:uuid:").unwrap_or(uid).trim_matches(['{', '}']).replace('-', "");
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(kernel::Error::invalid("invalid fleet UID"));
    }
    let hex = hex.to_ascii_lowercase();
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}


use multiplet_archive::{reader::Archive, restore as unpack, runfolder};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::{collections::BTreeMap, fs};

pub const RECORDS: &[&str] = &["network/connections.log", "network/egress"];

pub fn archive_path(archive_root: &Path, work: &Path, source: u64) -> PathBuf {
    system::lexical(archive_root).join(work.file_name().unwrap_or_default()).join(source.to_string())
}

pub fn generation(source: &str) -> kernel::Result<u64> {
    source.parse().map_err(|_| kernel::Error::invalid("invalid archive generation"))
}

/// What a release and a restore ask of the host service, which holds the file server's
/// mounts of the fleet's images: mount the workspace, say whether an exported folder is
/// unavailable, let an image go before its folder is removed.
pub trait VolumeImages {
    fn mount_workspace(&self, work: &Path) -> Result<()>;
    fn unavailable(&self, path: &Path) -> Result<Option<String>>;
    fn release_image(&self, path: &Path) -> Result<()>;
}

fn exported(e: multiplet_disk::exports::Error) -> Error {
    let mut out = Error::from_rendered(e.class(), e.to_string());
    if let multiplet_disk::exports::Error::Os { errno, .. } = e {
        out.errno = Some(errno);
    }
    out
}

/// `p`, reached through its parent's descriptor when it is longer than a path may be.
fn short(p: &Path) -> Result<runfolder::Short> {
    runfolder::short(p).map_err(|e| Error::io(e, Some(p)))
}

type Visit<'a> = dyn FnMut(&Path, &[OsString], &[OsString]) -> Result<()> + 'a;

/// Every folder under `top`, top down, links not followed (`runfolder::walk`); a folder
/// that cannot be listed fails the walk when `strict`, else is passed over.
fn walk(top: &Path, strict: bool, visit: &mut Visit<'_>) -> Result<()> {
    let mut failed: Option<Error> = None;
    let mut on_error = |folder: &Path, e: std::io::Error| {
        if strict && failed.is_none() {
            failed = Some(Error::io(e, Some(folder)));
        }
    };
    let mut inner: Option<Error> = None;
    let mut visit_one = |folder: &Path, dirs: &mut Vec<OsString>, names: &[OsString]| {
        if inner.is_none() {
            if let Err(e) = visit(folder, dirs, names) {
                inner = Some(e);
            }
        }
        Ok(())
    };
    runfolder::walk(top, &mut on_error, &mut visit_one).map_err(|e| Error::io(e, Some(top)))?;
    inner.or(failed).map_or(Ok(()), Err)
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    vms: Vec<ArchiveVm>,
}

#[derive(Deserialize)]
struct ArchiveVm {
    id: String,
    disk: Option<ArchiveDisk>,
}

#[derive(Deserialize)]
struct ArchiveDisk {
    #[serde(default = "upper")]
    source: String,
    logical_bytes: u64,
    /// The disk's modification time (ns) when it was packed; absent in a version that did not record it.
    #[serde(default)]
    source_mtime: Option<i64>,
}

fn upper() -> String {
    "upper.ext4".into()
}

fn open(archive: &Path) -> Result<Archive<multiplet_spec::datasets::LocalBlobs>> {
    Archive::open_local(archive).map_err(hostbase::Error::from)
}

/// An archive record (a spec value) as the type that reads it.
fn typed<T: serde::de::DeserializeOwned>(value: &serde_json::Value) -> Result<T> {
    serde_json::from_str(&multiplet_spec::json::write(value, false, false, true)).map_err(|e| Error::from(kernel::Error::from(e)))
}

fn manifest(archive: &Path) -> Result<Manifest> {
    typed(&open(archive)?.manifest().map_err(hostbase::Error::from)?)
}

/// What under `rels` of the run folder `work` the version `archive` does not hold as it
/// is now, and the empty folders it holds.
fn covered(archive: &Path, work: &Path, rels: &[PathBuf], node: Option<&Path>) -> Result<(Vec<String>, Vec<PathBuf>)> {
    let (issues, empty, _) = unpack::covered(&open(archive)?.reader, work, rels, node).map_err(hostbase::Error::from)?;
    Ok((issues, empty))
}

fn lstat(p: &Path) -> Result<fs::Metadata> {
    fs::symlink_metadata(p).map_err(|e| Error::io(e, Some(p)))
}
fn _lstat(p: &Path) -> Result<fs::Metadata> {
    lstat(&short(p)?.path)
}

/// What a release committed to removing besides the fixed paths (`RELEASED`, the VM disks):
/// the capture records its save covers. Written before the commit and read by a release
/// that finishes after a crash (`COMMITTED`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Committed {
    records: Vec<PathBuf>,
}

fn allocated(p: &Path) -> Result<u64> {
    if !p.is_dir() || p.is_symlink() {
        return Ok(fs::symlink_metadata(p)
            .map(|m| m.blocks().saturating_mul(512))
            .unwrap_or_default());
    }
    let mut blocks = 0u64;
    walk(p, false, &mut |folder, _, names| {
        for name in names {
            match _lstat(&folder.join(name)) {
                Ok(st) => blocks = blocks.saturating_add(st.blocks()),
                Err(e) if e.is_os() => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })?;
    Ok(blocks.saturating_mul(512))
}
fn name(path: &Path) -> &str {
    path.file_name().and_then(|name| name.to_str()).unwrap_or_default()
}

fn rmtree(p: &Path) -> Result<()> {
    if p.is_symlink() {
        return Err(Error::new(
            "IoError",
            "Cannot call rmtree on a symbolic link",
        ));
    }
    fs::remove_dir_all(p).map_err(|e| Error::io(e, Some(p)))
}
fn unlink(p: &Path) -> Result<()> {
    fs::remove_file(p).map_err(|e| Error::io(e, Some(p)))
}
pub fn _remove(images: &dyn VolumeImages, p: &Path) -> Result<()> {
    if p.is_dir() && !p.is_symlink() {
        images.release_image(p)?;
        rmtree(p)
    } else {
        unlink(p)
    }
}
fn released_paths() -> Vec<PathBuf> {
    RELEASED.iter().map(PathBuf::from).collect()
}


fn dirs(p: &Path) -> Result<Vec<PathBuf>> {
    if !p.is_dir() {
        return Ok(vec![]);
    }
    let mut out = fs::read_dir(p)
        .map_err(|e| Error::io(e, Some(p)))?
        .map(|r| r.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| Error::io(e, Some(p)))?;
    out.sort();
    Ok(out)
}

/// The capture records the saved version `archive` holds as they are now: they go with a
/// release (one that changed since stays, and never holds it up).
fn covered_records(work: &Path, node: &Path, archive: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for record in runfolder::capture_records(work, RECORDS).map_err(|e| Error::io(e, Some(work)))? {
        let rel = PathBuf::from(&record);
        if fs::symlink_metadata(work.join(&rel)).is_ok()
            && covered(archive, work, std::slice::from_ref(&rel), Some(node))?.0.is_empty()
        {
            found.push(rel);
        }
    }
    Ok(found)
}

/// What of the run folder the saved version `archive` does not hold as it is now (at
/// most five reasons), and the empty folders it holds. `node` is the node's state root, the
/// path the pack stored as a token in the records it rewrote.
fn changes(work: &Path, node: &Path, archive: &Path) -> Result<(Vec<String>, Vec<PathBuf>)> {
    if !archive.join("manifest.json").is_file() {
        return Err(cold("not released: the archive is not on the node"));
    }
    let manifest = match manifest(archive) {
        Err(e) if e.class == "DataError" => return Err(cold(format!("not released: {e}"))),
        result => result?,
    };
    let disks: BTreeMap<_, _> = manifest.vms.into_iter().filter_map(|vm| vm.disk.map(|disk| (vm.id, disk))).collect();
    let mut reasons = Vec::new();
    // Only verify raw VM disks when the archive was packed with disks; by default saved
    // runs pack writable volumes and run metadata only, and local VM disks are released.
    if !disks.is_empty() {
        for vm in dirs(&work.join("vms"))? {
            for disk in DISK_FILES {
                let path = vm.join(disk);
                if !path.exists() {
                    continue;
                }
                let stat = fs::metadata(&path).map_err(|e| Error::io(e, Some(&path)))?;
                match disks.get(name(&vm)).filter(|saved| saved.source == *disk) {
                    None => reasons.push(format!("vms/{}/{disk}: not in the archive", name(&vm))),
                    Some(saved) if saved.logical_bytes != stat.len() => reasons.push(format!("vms/{}/{disk}: its size changed since the archive", name(&vm))),
                    // Written since without changing its size: its time tells, as it does the pack (archive::previous).
                    Some(saved) if saved.source_mtime.filter(|at| *at != 0).is_some_and(|at| i128::from(at) != i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec())) =>
                        reasons.push(format!("vms/{}/{disk}: written since the archive", name(&vm))),
                    _ => (),
                }
            }
        }
    }
    let (changed, empty) = covered(archive, work, &released_paths(), Some(node))?;
    reasons.extend(changed);
    reasons.truncate(5);
    Ok((reasons, empty))
}

fn outcome(result: Result<Outcome>) -> Outcome {
    result.unwrap_or_else(|e| Outcome::Failed { permanent: e.class == "DataError", reason: e.to_string() })
}

/// The release job: remove the run folder's bulk once the verified save covers it.
pub fn release(images: &dyn VolumeImages, fleet: &Fleet, attempt: &Attempt, archive_root: &Path, keep_local: bool) -> Outcome {
    outcome(release_run(images, fleet, attempt, archive_root, keep_local))
}

fn release_run(images: &dyn VolumeImages, fleet: &Fleet, attempt: &Attempt, archive_root: &Path, keep_local: bool) -> Result<Outcome> {
    let (work, root) = (&fleet.work, &fleet.state);
    let begun = kernel::clock::monotonic();
    let saved = attempt.saved.filter(|s| s.verified_remote).ok_or_else(|| cold("not released: no verified save"))?;
    let archive = archive_path(archive_root, work, saved.archive);
    let _lock = kernel::fs::locked(&work.join(LOCK))?;
    let _hold = crate::run_storage::hold(work, "release")?;
    let records: Vec<PathBuf> = if attempt.checkpoint.is_some() {
        // Committed before a crash: finish removing what it recorded.
        kernel::fs::read::<Committed>(&work.join(COMMITTED))?.ok_or_else(|| cold("not released: the interrupted release recorded nothing"))?.records
    } else {
        if meter::authority::stopped_since(work).map_err(|e| Error::new(e.class(), e.message))?.is_none() {
            return Err(cold("not released: the fleet is not stopped"));
        }
        match images.mount_workspace(work) {
            Err(e) if e.is_control() || e.is_os() => eprintln!("coldstore: {}: {e}", name(work)),
            result => result?,
        }
        let mut issues = Vec::new();
        for path in multiplet_disk::exports::exportfs::exports(work).map_err(exported)? {
            issues.extend(images.unavailable(&path)?.filter(|s| !s.is_empty()));
        }
        if !issues.is_empty() {
            return Err(cold(format!("not released: {}", issues.join("; "))));
        }
        let (reasons, _) = changes(work, root, &archive)?;
        if !reasons.is_empty() {
            // What cannot be read no save holds: saving again would not cover it.
            if reasons.iter().all(|reason| multiplet_archive::restore::unreadable(reason)) {
                return Ok(Outcome::Unreadable(reasons.join("; ")));
            }
            return Ok(Outcome::Changed(reasons.join("; ")));
        }
        let records = covered_records(work, root, &archive)?;
        kernel::fs::atomic_json(&work.join(COMMITTED), &Committed { records: records.clone() })?;
        if !fleet.update(|r| r.checkpoint(attempt, saved.archive))? {
            return Ok(Outcome::Failed { reason: "called off".into(), permanent: false });
        }
        records
    };
    let checked = kernel::clock::monotonic() - begun;
    let mut freed = 0u64;
    for top in released_paths().iter().chain(&records) {
        let path = work.join(top);
        if fs::symlink_metadata(&path).is_ok() {
            freed = freed.saturating_add(allocated(&path)?);
            _remove(images, &path)?;
        }
    }
    for path in multiplet_disk::exports::exportfs::roots(work).map_err(exported)? {
        images.release_image(&path)?;
    }
    for vm in dirs(&work.join("vms"))? {
        for disk in DISK_FILES {
            let path = vm.join(disk);
            if path.exists() {
                let stat = fs::metadata(&path).map_err(|e| Error::io(e, Some(&path)))?;
                freed = freed.saturating_add(stat.blocks().saturating_mul(512));
                unlink(&path)?;
            }
        }
    }
    if !keep_local {
        // The verified copy elsewhere holds this version and every earlier one.
        for (number, path) in versions(archive_root, work)? {
            if number <= saved.archive && path.is_dir() {
                freed = freed.saturating_add(allocated(&path)?);
                rmtree(&path)?;
            }
        }
    }
    println!("coldstore: released {} ({freed} bytes, checked in {checked:.1} s, {:.1} s in all)", name(work), kernel::clock::monotonic() - begun);
    Ok(Outcome::Done)
}

/// The fleet's archive versions on this node, by number.
fn versions(archive_root: &Path, work: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut found: Vec<_> = dirs(&archive_root.join(work.file_name().unwrap_or_default()))?
        .into_iter().filter_map(|path| Some((generation(path.file_name()?.to_str()?).ok()?, path))).collect();
    found.sort();
    Ok(found)
}
