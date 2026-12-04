//! Forget one managed fleet (docs/deletion.md). The node keeps its work list until the
//! control plane acknowledges the receipt. Removing the controller rows and committing
//! the work list is one write; a retry after unlinking any subset of the files uses the
//! original inventory, and the check after it (paths absent, no row left) uses it too.
//! Also here: forget_files.files/remove (the host driver's).
use driver::errors::{Error, Result};
use driver::hostops::StorageAction;
use indexmap::IndexMap;
use nodecore::erasure_check;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The work list kept in the settings table (`forget:<sha256 of the fleet id>`) until the
/// control plane acknowledges the receipt. Each stage writes the fields it keeps.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    #[serde(skip_serializing_if = "Option::is_none")] uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] builds: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")] assets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")] host_paths: Option<Vec<Stored>>,
    #[serde(skip_serializing_if = "Option::is_none")] versions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")] paths: Option<Vec<Stored>>,
    receipt: Option<Receipt>,
    #[serde(skip_serializing_if = "std::ops::Not::not")] verifying: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")] shared_settings_clean: bool,
    /// The check found something of the fleet that the host erases and asked the host to
    /// erase once more (`erase_job`): once only, then the check's failure stands.
    #[serde(skip_serializing_if = "std::ops::Not::not")] host_again: bool,
    /// The fleet, for the lane (`erase_pending`); work lists of older releases lack it.
    #[serde(skip_serializing_if = "Option::is_none")] fleet: Option<String>,
    /// Why the lane's last attempt stopped, for the next request to say.
    #[serde(skip_serializing_if = "Option::is_none")] error: Option<String>,
}

/// A stored path with the fleet id split out of it (older work lists: the plain path).
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Stored { Parts(Vec<String>), Plain(String) }
impl Stored {
    fn split(path: &str, fid: &str) -> Self {
        Self::Parts(path.split(fid).map(String::from).collect())
    }
    fn join(&self, fid: &str) -> String {
        match self { Self::Parts(parts) => parts.join(fid), Self::Plain(path) => path.clone() }
    }
}

/// What a forget would remove, and removed.
#[derive(Default, Serialize, Deserialize)]
struct Receipt { files: i128, bytes: i128, records: IndexMap<String, i128>, record_bytes: i128 }

/// The host's answer to a forget's storage request: a dry run's counts, a forget's
/// confirmation, a check's findings.
#[derive(Default, Deserialize)]
#[serde(default)]
struct HostAnswer {
    uid: Option<String>, files: Option<i128>, bytes: i128, records: IndexMap<String, i128>, record_bytes: i128,
    former: Vec<String>, forgotten: bool, pending: bool, reason: Option<String>, clean: bool, remaining: Vec<Remains>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Remains { path: String, reason: String }

fn spec_assets(documents: &[String], out: &mut std::collections::BTreeSet<String>) -> Result<()> {
    for document in documents {
        let doc = serde_json::from_str(document).map_err(|err| Error::value(err.to_string()))?;
        out.extend(crate::public::fleets::asset_digests(&doc).map_err(|err| Error::value(err.message))?);
    }
    Ok(())
}

/// Cached asset digests per immutable `(control_root, fleet, generation, spec_len)` revision,
/// avoiding re-reading and JSON-parsing hundreds of MB of historical specs on every `forget`.
type RevisionAssetsKey = (PathBuf, String, i64, i64);
static REVISION_ASSETS_CACHE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<RevisionAssetsKey, std::sync::Arc<Vec<String>>>>> =
    std::sync::LazyLock::new(Default::default);

fn forget_revision_assets_cache(root: &Path, fid: &str) {
    REVISION_ASSETS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(r, f, _, _), _| !(r == root && f == fid));
}

/// Asset digests currently referenced by remaining fleets or active/retryable builds.
fn referenced_assets(root: &Path, db: &nodecore::storage::Database, exclude_fleet: Option<&str>) -> Result<std::collections::BTreeSet<String>> {
    const MAX_CACHED_REVISIONS: usize = 32_768;
    let mut out = std::collections::BTreeSet::new();
    let metas = ::store::revisions::every_but_meta(db, exclude_fleet)?;
    let mut misses = Vec::new();
    {
        let cache = REVISION_ASSETS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        for (fleet, generation, len) in metas {
            let key = (root.to_path_buf(), fleet, generation, len);
            if let Some(digests) = cache.get(&key) {
                out.extend(digests.iter().cloned());
            } else {
                misses.push(key);
            }
        }
    }
    if !misses.is_empty() {
        let mut parsed = Vec::with_capacity(misses.len());
        for key in misses {
            if let Some(document) = ::store::revisions::document(db, &key.1, key.2)? {
                let doc = serde_json::from_str(&document).map_err(|err| Error::value(err.to_string()))?;
                let digests: Vec<String> = crate::public::fleets::asset_digests(&doc)
                    .map_err(|err| Error::value(err.message))?
                    .into_iter()
                    .collect();
                out.extend(digests.iter().cloned());
                parsed.push((key, std::sync::Arc::new(digests)));
            }
        }
        let mut cache = REVISION_ASSETS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() + parsed.len() > MAX_CACHED_REVISIONS {
            cache.clear();
        }
        cache.extend(parsed);
    }
    let unrevised = ::store::revisions::unrevised_fleet_docs(db, exclude_fleet)?;
    if !unrevised.is_empty() {
        spec_assets(&unrevised, &mut out)?;
    }
    use ::store::builds::BuildPhase::{Building, Failed, Queued};
    for build in ::store::builds::in_phases(db, &[Queued, Building, Failed])? {
        let Some(sha) = build.setup.filter(|setup| !setup.is_empty()) else { continue };
        let owner = build.submitted_by.unwrap_or_default();
        if build.phase == Failed && (owner.is_empty() || exclude_fleet.is_some_and(|ex| owner == ex)) {
            continue;
        }
        if nodecore::digest_hex(&sha) {
            out.insert(sha);
        }
    }
    Ok(out)
}

fn job_key(fid: &str) -> String {
    format!("forget:{:x}", Sha256::digest(fid.as_bytes()))
}

/// The answer while the lane erases (the control plane asks again later).
fn pending(last: Option<&str>) -> Error {
    match last {
        Some(error) => Error::new("VerificationPending", format!("erasure in progress; last attempt: {error}")),
        None => Error::new("VerificationPending", "erasure in progress"),
    }
}

fn conflict(text: &str) -> Error {
    Error::new("Conflict", text.to_string())
}
fn value(record: &impl Serialize) -> Result<serde_json::Value> {
    serde_json::to_value(record).map_err(|err| Error::value(err.to_string()))
}

// ---- forget_files ----

/// Return whether `path` is a mount point (a directory whose parent is on another device, or is itself).
fn is_mount(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(me) = std::fs::symlink_metadata(path) else { return false };
    if me.file_type().is_symlink() {
        return false;
    }
    let Ok(parent) = std::fs::symlink_metadata(path.join("..")) else { return false };
    me.dev() != parent.dev() || me.ino() == parent.ino()
}

fn image_mount(path: &Path) -> Result<Option<String>> {
    multiplet_disk::disk_quota::exportfs().image_mount(path).map_err(|e| Error::new(e.class(), e.to_string()))
}

/// Count data entries and their logical bytes under `path`, never following links or
/// descending through mounts (an image mount counts as its backing image).
pub fn files(path: &Path) -> Result<(i128, i128)> {
    let info = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(Error::io(e, Some(path))),
    };
    if !info.is_dir() {
        return Ok((1, info.len() as i128));
    }
    if is_mount(path) && image_mount(path)?.is_some() {
        let found = multiplet_disk::disk_quota::exportfs().mount_of(path).map_err(|e| Error::new(e.class(), e.to_string()))?;
        let device = found.map(|(_, source)| source).unwrap_or_default();
        let name = Path::new(&device).file_name().unwrap_or_default().to_os_string();
        let sectors = std::fs::read_to_string(Path::new("/sys/class/block").join(name).join("size"))
            .map_err(|e| Error::io(e, None))?;
        let sectors: i128 = sectors.trim().parse().map_err(|_| Error::value("invalid sector count"))?;
        return Ok((1, sectors * 512));
    }
    let (mut count, mut size) = (0, 0);
    for entry in std::fs::read_dir(path).map_err(|e| Error::io(e, Some(path)))? {
        let entry = entry.map_err(|e| Error::io(e, Some(path)))?.path();
        let link = std::fs::symlink_metadata(&entry).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        if !link && is_mount(&entry) {
            if image_mount(&entry)?.is_some() {
                let (n, b) = files(&entry)?;
                count += n;
                size += b;
            }
            continue;
        }
        let (n, b) = files(&entry)?;
        count += n;
        size += b;
    }
    Ok((count, size))
}

/// Unlink a file or symlink (ignoring missing paths), or recursively remove a
/// directory without following symlinks.
pub fn remove(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path);
    let dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
    if !dir {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(e, Some(path))),
        };
    }
    std::fs::remove_dir_all(path).map_err(|e| Error::io(e, Some(path)))
}

// ---- erase_rows ----

/// Every file belonging to a cached dataset version.
pub fn cached_paths(root: &Path, digest: &str) -> Vec<PathBuf> {
    let base = root.join("datasets");
    let mut out: Vec<PathBuf> = ["", ".json", ".used", ".manifest"].iter().map(|s| base.join(format!("{digest}{s}"))).collect();
    out.push(base.join(".reserved").join(digest));
    out.push(base.join(".blobs").join(digest));
    out.push(base.join(".pulls").join(format!("{digest}.json")));
    out.push(base.join(".pulls").join(format!("{digest}.lock")));
    out
}


/// The controller pieces forget uses.
pub struct Forget<'a> {
    pub c: &'a controller::Controller<crate::env::NodeEnv>,
}

impl Forget<'_> {
    fn store(&self) -> &nodecore::storage::Store {
        &self.c.effects.store
    }
    fn root(&self) -> PathBuf {
        self.store().root.clone()
    }
    fn storage(&self, action: StorageAction, fid: &str, uid: &str, dry_run: Option<bool>, former: Option<Vec<String>>) -> Result<HostAnswer> {
        let request = driver::hostops::Request::Storage(driver::hostops::Storage { action, workspace: self.root().join("projects").join(fid),
            fleet: fid.into(), uid: Some(uid.into()), archive: None, dry_run, former });
        let answer = self.c.effects.with_command(|b| b.ask(&request).map_err(controller::Error::from)).map_err(crate::env::to_driver)?;
        crate::env::values::typed(&answer).map_err(crate::env::to_driver)
    }

    /// The fleet's files and folders outside its workspace, plus its copies under
    /// the keys their writers name them by (`erasure_check::copies`).
    fn paths(&self, fid: &str, uid: &str) -> Result<Vec<PathBuf>> {
        let root = self.root();
        let mut paths = vec![nodecore::authority::home(&root.join("projects").join(fid))?, root.join("secrets").join(fid)];
        paths.extend(erasure_check::copies(&root, fid, uid));
        if let Ok(entries) = std::fs::read_dir(root.join("exports")) {
            for e in entries.flatten() {
                let record = e.path().join("export.json");
                let Ok(data) = std::fs::read(&record) else { continue };
                #[derive(Deserialize)]
                struct Owner { fleet: Option<String> }
                let owner: Owner = serde_json::from_slice(&data).map_err(|err| Error::value(err.to_string()))?;
                if owner.fleet.as_deref() == Some(fid) {
                    let id = e.file_name().to_string_lossy().into_owned();
                    use nodecore::transfers::{self, ExportState};
                    let status = transfers::status(&root, &id, fid)?;
                    if matches!(status.map(|export| export.state), Some(ExportState::Packing | ExportState::Uploading)) {
                        return Err(conflict("a fleet export is still busy"));
                    }
                    paths.push(e.path());
                }
            }
        }
        Ok(paths)
    }

    /// Asset digests named by this fleet's spec or builds it submitted.
    fn fleet_assets(&self, fid: &str) -> Result<Vec<String>> {
        let mut out = std::collections::BTreeSet::new();
        spec_assets(&self.store().connect(|db| Ok(::store::revisions::every_of(db, fid)?))?, &mut out)?;
        for build in self.store().connect(|db| Ok(::store::builds::submitted_by(db, fid)?))? {
            if let Some(sha) = build.setup.filter(|setup| nodecore::digest_hex(setup)) {
                out.insert(sha);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Tags of the fleet's image builds (refusing if any build is still busy).
    fn builds(&self, fid: &str) -> Result<Vec<String>> {
        use ::store::builds::BuildPhase::{Building, Queued};
        let builds = self.store().connect(|db| Ok(::store::builds::submitted_by(db, fid)?))?;
        if builds.iter().any(|build| matches!(build.phase, Queued | Building)) {
            return Err(conflict("an image build for this fleet is still busy"));
        }
        Ok(builds.into_iter().map(|build| build.tag).collect())
    }

    /// Clear the fleet as owner of the listed image builds.
    fn forget_build_owner(&self, fid: &str, tags: &[String]) -> Result<()> {
        let root = self.root();
        nodecore::imagestore::ImageStore::new(&root)?.forget_builder(fid, tags)?;
        for tag in tags {
            let work = nodecore::imagestore::build_workspace(&root, tag);
            let _gate = nodecore::authority::gate(&work, true)?;
            nodecore::authority::disown(&work, fid)?;
        }
        Ok(())
    }

    /// Build the erasure receipt (files, bytes, and database records).
    fn inventory(&self, fid: &str, uid: &str, paths: &[PathBuf], host: &HostAnswer) -> Result<Receipt> {
        let mut receipt = Receipt { files: host.files.unwrap_or(0), bytes: host.bytes, records: host.records.clone(), record_bytes: host.record_bytes };
        for path in paths {
            let (count, length) = files(path)?;
            receipt.files += count;
            receipt.bytes += length;
        }
        self.store().connect(|db| {
            for owned in ::store::erasure::owned(fid, uid) {
                let (count, length) = ::store::erasure::count(db, &owned)?;
                *receipt.records.entry(owned.table().to_string()).or_default() += i128::from(count);
                receipt.record_bytes += i128::from(length);
            }
            Ok(())
        })?;
        Ok(receipt)
    }

    /// Handle a forget request. Checks the fleet, commits the work list (removing the
    /// fleet's record) and seals the fence, then answers `VerificationPending` while
    /// the lifecycle lane erases (`erase`). Repeated requests answer
    /// `VerificationPending` at once until the lane has verified the erasure, then return the receipt.
    pub fn forget(&self, fid: &str, dry: bool, ack: bool, versions: &[String]) -> Result<serde_json::Value> {
        let root = self.root();
        let key = job_key(fid);
        let work = root.join("projects").join(fid);
        // A reader that finished a moment ago still holds the fleet's mounts for a while: the
        // erasure does not wait for that.
        if !dry {
            nodecore::run_storage::drop_kept(&work);
        }
        // The lane holds the fleet's lock while it erases: a request does not wait for it.
        let lock = match controller::orchestration::projections::try_fleet_lock(&root, fid)? {
            Some(lock) => lock,
            None if !self.store().setting(&key, serde_json::Value::Null)?.is_null() => return Err(pending(None)),
            None => controller::orchestration::projections::fleet_lock(&root, fid)?,
        };
        let job: Option<Job> = crate::env::values::typed(&self.store().setting(&key, serde_json::Value::Null)?).map_err(crate::env::to_driver)?;
        let fence = nodecore::deletion_fence::status(&work)?;
        if fence == b"V" {
            if ack {
                self.store().connect(|db| Ok(::store::settings::delete(db, &key)?))?;
                return Ok(serde_json::json!({"acknowledged": true, "verified": true, "scoped_verified": true}));
            }
            if !dry {
                self.mark_deleted(fid)?;
            }
            return value(&job.and_then(|j| j.receipt).unwrap_or_default());
        }
        if ack {
            return Err(conflict("node scoped verification missing; previous forget has no verified inventory"));
        }
        if job.as_ref().is_some_and(|j| j.uid.is_none() && !j.verifying)
            || (job.is_none() && fence == b"1" && self.store().connect(|db| Ok(::store::fleets::identity(db, fid)?))?.is_none()) {
            let mut error = conflict("node cannot verify prior deletion: former UID and path inventory unavailable");
            error.attrs.set("reason", "prior_deletion_unverifiable".into());
            return Err(error);
        }
        let mut job = match job {
            Some(job) => job,
            None => {
                let listed = |db: &nodecore::storage::Database| Ok(::store::fleets::list(db, ::store::fleets::Which::Named(fid))?.into_iter().next());
                let found = self.store().connect(listed)?;
                let tags = self.builds(fid)?;
                let assets = self.fleet_assets(fid)?;
                let mut fleet_uid;
                if let Some(fleet) = &found {
                    if fleet.phase.as_deref() != Some("stopped") {
                        return Err(conflict("stop it first"));
                    }
                    let in_flight = ::store::operations::Filter { fleet: Some(fid), statuses: &::store::operations::IN_FLIGHT, ..Default::default() };
                    if self.store().connect(|db| Ok(::store::operations::any(db, &in_flight)?))? {
                        return Err(conflict("a fleet operation is still busy"));
                    }
                    fleet_uid = fleet.uid.clone();
                } else {
                    fleet_uid = nodecore::authority::read(&root.join("projects").join(fid))?.map(|s| s.uid).unwrap_or_default();
                }
                // A storage job does not hold a deletion: the host cancels it once the fleet's
                // writers are fenced (host_forget). A copy still does.
                // Both named by the key their routes name the fleet's copies by.
                let copy_key = nodecore::coldstore::fleet_key(fid, &fleet_uid).unwrap_or_else(|_| fid.to_owned());
                if nodecore::archive_copy::copying(&root, &copy_key) {
                    return Err(conflict("a fleet archive is still busy"));
                }
                let host = self.storage(StorageAction::Forget, fid, &fleet_uid, Some(true), None)?;
                if host.files.is_none() {
                    return Err(conflict("host cannot confirm fleet storage"));
                }
                if let Some(uid) = host.uid.clone().filter(|u| !u.is_empty()) {
                    fleet_uid = uid;
                }
                let paths = self.paths(fid, &fleet_uid)?;
                let cached: Vec<PathBuf> = versions.iter().flat_map(|d| cached_paths(&root, d)).collect();
                let unreferenced_assets: Vec<PathBuf> = if assets.is_empty() {
                    vec![]
                } else {
                    let kept = self.store().connect(|db| referenced_assets(&root, db, Some(fid)))?;
                    assets.iter().filter(|a| !kept.contains(*a)).map(|a| root.join("assets").join(a)).collect()
                };
                let all: Vec<PathBuf> = paths.iter().chain(cached.iter()).chain(unreferenced_assets.iter()).cloned().collect();
                let receipt = self.inventory(fid, &fleet_uid, &all, &host)?;
                if dry {
                    return value(&receipt);
                }
                let job = Job { uid: Some(fleet_uid), builds: Some(tags), assets: Some(assets),
                    host_paths: Some(host.former.iter().map(|p| Stored::split(p, fid)).collect()), versions: Some(versions.to_vec()),
                    paths: Some(paths.iter().map(|p| Stored::split(&p.strip_prefix(&root).unwrap_or(p).display().to_string(), fid)).collect()),
                    receipt: Some(receipt), fleet: Some(fid.into()), ..Job::default() };
                let encoded = driver::doc::encode(&value(&job)?)?;
                self.c.write_lock(|| {
                    // Hold the exclusive fence without sealing it yet: if the SQLite commit
                    // fails or crashes, the lock drops and leaves the live fleet unfenced.
                    let fence = nodecore::deletion_fence::lock_exclusive(&work).map_err(controller::Error::from)?;
                    self.store().connect(|db| {
                        // Recheck under the writer lock after the potentially long inventory.
                        let current = listed(db)?;
                        let stopped = current.as_ref().is_none_or(|fleet| fleet.phase.as_deref() == Some("stopped"));
                        if current.as_ref().map(|fleet| fleet.generation) != found.as_ref().map(|fleet| fleet.generation) {
                            return Err(conflict("fleet changed during deletion preflight"));
                        }
                        let in_flight = ::store::operations::Filter { fleet: Some(fid), statuses: &::store::operations::IN_FLIGHT, ..Default::default() };
                        if !stopped || ::store::operations::any(db, &in_flight)? {
                            return Err(conflict("fleet operation pending"));
                        }
                        db.begin_immediate()?;
                        ::store::fleets::delete(db, fid)?;
                        ::store::outbox::disown(db, fid)?;
                        ::store::builds::disown(db, fid)?;
                        ::store::settings::set_text(db, &key, &encoded)?;
                        Ok(())
                    }).map_err(controller::Error::from)?;
                    fence.seal().map_err(controller::Error::from)
                }).map_err(crate::env::to_driver)?;
                job
            }
        };
        if dry {
            return value(&job.receipt);
        }
        // A work list an older release stored does not name its fleet; the lane needs it.
        if job.fleet.is_none() {
            job.fleet = Some(fid.into());
            self.store().set(&key, &value(&job)?)?;
        }
        drop(lock);
        nodecore::wake::all(&root);
        Err(pending(job.error.as_deref()))
    }

    /// The lane's erasure of the fleet's committed work list (`erase_pending`), under the
    /// fleet's lock (VerificationPending while a request holds it). Each step is gated by
    /// the stored job's fields and may be repeated; a failed attempt's error is stored in the
    /// job for the next request to say.
    pub fn erase(&self, fid: &str) -> Result<()> {
        let key = job_key(fid);
        let Some(_lock) = controller::orchestration::projections::try_fleet_lock(&self.root(), fid)? else { return Err(pending(None)) };
        let Some(job) = self.job(&key)? else { return Ok(()) };
        nodecore::run_storage::drop_kept(&self.root().join("projects").join(fid));
        let result = self.erase_job(fid, &key, job);
        if let Err(e) = &result {
            // The stored job, not the one in hand: a step may have changed it and not committed.
            if let Some(mut stored) = self.job(&key)?.filter(|j| j.error.as_deref() != Some(&e.to_string())) {
                stored.error = Some(e.to_string());
                self.store().set(&key, &value(&stored)?)?;
            }
        }
        result
    }
    fn mark_deleted(&self, fid: &str) -> Result<()> {
        let root = self.root();
        if root.join("public").is_dir() {
            crate::public::fleets::mark_deleted(&root, fid).map_err(Error::control)?;
        }
        Ok(())
    }
    fn job(&self, key: &str) -> Result<Option<Job>> {
        crate::env::values::typed(&self.store().setting(key, serde_json::Value::Null)?).map_err(crate::env::to_driver)
    }
    fn erase_job(&self, fid: &str, key: &str, mut job: Job) -> Result<()> {
        let root = self.root();
        let work = root.join("projects").join(fid);
        let joined = |paths: &Option<Vec<Stored>>| -> Vec<String> { paths.iter().flatten().map(|p| p.join(fid)).collect() };
        if job.uid.is_some() && !job.verifying {
            if nodecore::deletion_fence::status(&work)? != b"F" {
                // The process may have exited after the job committed and before sealing.
                nodecore::deletion_fence::close(&work)?;
            }
            let uid = job.uid.clone().unwrap_or_default();
            for owned in ::store::erasure::owned(fid, &uid) {
                ::store::erasure::erase(self.store(), &owned)?;
            }
            crate::handlers::forget_metrics(&uid).map_err(|_| conflict("fleet metrics are still being read"))?;
            multiplet_meter::execution_meter::forget_fleet(&root, fid);
            forget_revision_assets_cache(&root, fid);
            nodecore::viewing::forget(&nodecore::viewing::STATE, &work);
            self.forget_build_owner(fid, job.builds.as_deref().unwrap_or_default())?;
            let host = self.storage(StorageAction::Forget, fid, &uid, Some(false), None)?;
            if !host.forgotten {
                return Err(conflict("host has not confirmed fleet cleanup"));
            }
            let versions = job.versions.clone().unwrap_or_default();
            for digest in &versions {
                let cached = cached_paths(&root, digest);
                if !cached.iter().any(|p| p.exists()) {
                    continue;
                }
                let active = nodecore::datasets::active_lock();
                let _exclusive = nodecore::datasets::exclusive(&root)?;
                let pins = self.c.dataset_pins().map_err(crate::env::to_driver)?;
                if active.contains(&(root.clone(), digest.clone())) || pins.contains(digest) {
                    return Err(conflict("a cached version is busy"));
                }
                let images = Some(crate::datasets::images(&root));
                nodecore::datasets::evict(&root, &digest, images.as_deref().map(|f| f as &nodecore::datasets::ImageCall))?;
                if cached[0].exists() {
                    return Err(conflict("cached dataset removal is pending"));
                }
                for p in &cached[1..] {
                    remove(p)?;
                }
            }
            // Older inventories stored plain relative path strings.
            let mut paths = joined(&job.paths);
            for rel in &paths {
                remove(&root.join(rel))?;
            }
            // Refcount assets/<sha256> against remaining fleets and active builds under the writer lock.
            let candidate_assets: Vec<String> = job.assets.clone().unwrap_or_default().into_iter().filter(|a| nodecore::digest_hex(a)).collect();
            {
                // The public API stages its assets before submitting the fleet.
                let _publication = crate::public::store::try_lock_assets(&root)?
                    .ok_or_else(|| Error::new("VerificationPending", "asset publication is in progress"))?;
                if !candidate_assets.is_empty() {
                    self.c.write_lock(|| {
                        let kept = self.store().connect(|db| referenced_assets(&root, db, None)).map_err(controller::Error::from)?;
                        for sha in &candidate_assets {
                            if !kept.contains(sha) {
                                remove(&root.join("assets").join(sha)).map_err(controller::Error::from)?;
                                paths.push(format!("assets/{sha}"));
                            }
                        }
                        Ok(())
                    }).map_err(crate::env::to_driver)?;
                }
                let has_public = root.join("public").is_dir()
                    || self.store().connect(|db| Ok(::store::public::has_fleet_records(db, fid)?))?;
                if has_public {
                    crate::public::fleets::erase_public_fleet(&root, fid).map_err(Error::control)?;
                }
            }
            nodecore::workspace_index::forget(&work)?;
            controller::orchestration::projections::forget_published(&root, fid);
            // What the check after this looks for: every path removed, by name (the fleet id
            // stays split out of the stored record), and the host's staging entries.
            for d in &versions {
                for p in cached_paths(&root, d) {
                    paths.push(p.strip_prefix(&root).unwrap_or(&p).display().to_string());
                }
            }
            let mut host_paths = job.host_paths.take().unwrap_or_default();
            host_paths.extend(host.former.iter().map(|p| Stored::split(p, fid)));
            job = Job { receipt: job.receipt.take(), verifying: true, uid: Some(uid), fleet: job.fleet.take(),
                paths: Some(paths.iter().map(|p| Stored::split(p, fid)).collect()), host_paths: Some(host_paths), ..Job::default() };
            self.store().set(key, &value(&job)?)?;
        }
        if job.verifying {
            let uid = job.uid.clone().unwrap_or_default();
            if !job.shared_settings_clean {
                job.shared_settings_clean = true;
                let encoded = driver::doc::encode(&value(&job)?)?;
                self.store().connect(|db| {
                    db.begin_immediate()?;
                    ::store::erasure::clear_shared(db, fid, &uid)?;
                    ::store::settings::replace_text(db, key, &encoded)?;
                    Ok(())
                })?;
            }
            // The fleet's usage records erased again, under its sealed fence (a no-op when
            // gone): a folder a writer of an earlier release made again after the host's
            // erasure would otherwise fail every check after this one.
            multiplet_meter::effects::fleets::erase(&self.root(), fid, false)
                .map_err(|err| Error::from_rendered(err.class(), err.to_string()))?;
            // Its copies by their key, removed again: a work list an earlier release stored
            // named a legacy fleet's copies by its name, and so left them.
            for path in erasure_check::copies(&self.root(), fid, &uid) {
                remove(&path)?;
            }
            if let Err((failed, host_owned)) = self.verify(fid, &uid, &joined(&job.host_paths), &joined(&job.paths))? {
                // Something the host erases is there again (a writer that outlived its erasure):
                // the host stage once more, counted in the job before it runs, then the check.
                if !host_owned || job.host_again {
                    return Err(failed);
                }
                job.host_again = true;
                self.store().set(key, &value(&job)?)?;
                if !self.storage(StorageAction::Forget, fid, &uid, Some(false), None)?.forgotten {
                    return Err(conflict("host has not confirmed fleet cleanup"));
                }
                if let Err((failed, _)) = self.verify(fid, &uid, &joined(&job.host_paths), &joined(&job.paths))? {
                    return Err(failed);
                }
            }
            nodecore::deletion_fence::mark_verified(&work)?;
            self.mark_deleted(fid)?;
            // Verified: only the receipt is kept, until the control plane acknowledges it.
            job = Job { receipt: job.receipt.take(), ..Job::default() };
            self.store().set(key, &value(&job)?)?;
        }
        Ok(())
    }

    /// The check after a deletion (docs/deletion.md): the fleet's directories and every
    /// path the job removed are absent, here and on the host, and no row of it is left in
    /// the node's or the host's databases. VerificationPending while a WAL cannot be
    /// truncated yet; else `Err` with the Conflict naming what remains, and whether any of it
    /// is what the host erases (the run folder, the due entry, what the host still finds).
    fn verify(&self, fid: &str, uid: &str, host_paths: &[String], paths: &[String]) -> Result<std::result::Result<(), (Error, bool)>> {
        let root = self.root();
        // No older copy of a page the secure delete zeroed may stay in a WAL.
        if !erasure_check::truncate_wal(&root.join("control.sqlite"))? {
            return Err(Error::new("VerificationPending", "node waiting for the WAL checkpoint"));
        }
        let host = self.storage(StorageAction::VerifyForget, fid, uid, None, Some(host_paths.to_vec()))?;
        if host.pending {
            return Err(Error::new("VerificationPending", host.reason.unwrap_or_else(|| "host verification in progress".into())));
        }
        let paths = erasure_check::fleet_paths(&root, fid).into_iter().chain(erasure_check::copies(&root, fid, uid))
            .chain(erasure_check::storage_due(&root, fid))
            .chain(paths.iter().map(|rel| root.join(rel)));
        let mut remains: Vec<(PathBuf, String)> = erasure_check::absent(paths).into_iter().map(|r| (r.path, r.reason)).collect();
        let host_erases: Vec<PathBuf> = std::iter::once(root.join("projects").join(fid)).chain(erasure_check::storage_due(&root, fid)).collect();
        let host_owned = !host.remaining.is_empty() || remains.iter().any(|(path, _)| host_erases.contains(path));
        remains.extend(erasure_check::node_rows(&root, fid, uid)?.into_iter().map(|r| (r.path, r.reason)));
        remains.extend(host.remaining.into_iter().map(|r| (PathBuf::from(r.path), r.reason)));
        if !host.clean && remains.is_empty() {
            remains.push((PathBuf::new(), "host storage not confirmed".into()));
        }
        if remains.is_empty() {
            return Ok(Ok(()));
        }
        // The caller sees each storage category and reason, not the paths.
        #[derive(Deserialize)]
        struct Platform { #[serde(rename = "hostRoot")] host_root: Option<String> }
        let platform: Platform = crate::env::values::typed(self.c.platform().map_err(crate::env::to_driver)?).map_err(crate::env::to_driver)?;
        let host_root = platform.host_root.filter(|h| !h.is_empty()).map_or_else(|| root.clone(), PathBuf::from);
        let causes: std::collections::BTreeSet<String> = remains.iter().map(|(path, reason)| {
            // The state root last: the control root and the host root are under it.
            let state = kernel::paths::NodePaths::of_control(&root).map(|node| node.state().to_owned()).unwrap_or_default();
            let place = [&host_root, &root, &state].into_iter()
                .find_map(|base| path.strip_prefix(base).ok().filter(|rest| !rest.as_os_str().is_empty()))
                .and_then(|rest| rest.components().next())
                .map_or("archive staging".to_string(), |first| first.as_os_str().to_string_lossy().into_owned());
            format!("{place} ({reason})")
        }).collect();
        Ok(Err((conflict(&format!("node scoped verification failed: {}", causes.into_iter().collect::<Vec<_>>().join(", "))), host_owned)))
    }
}

/// Maximum pending erasures processed in one lifecycle pass before yielding back to
/// fleet starts, stops, and builds (so bulk deletions cannot starve live fleets).
pub const ERASE_BATCH_MAX: usize = 4;
/// Soft time budget (seconds) for one `erase_pending` batch; at least one fleet runs.
pub const ERASE_BUDGET_S: f64 = 1.0;

/// The lifecycle lane's part (its pass hook, `NodeEnv::build_tick`): erase a bounded
/// batch of fleets whose work list is committed and not verified yet, then wake the
/// lane again if more remain so live fleet builds/starts are never starved behind bulk
/// deletions. A failure is stored in the job and the next turn tries again; a job a
/// request is holding is left for the turn its wake brings.
pub fn erase_pending(store: &nodecore::storage::Store) -> Result<()> {
    erase_pending_bounded(store, ERASE_BATCH_MAX, ERASE_BUDGET_S).map(|_| ())
}

pub fn erase_pending_bounded(store: &nodecore::storage::Store, max_fleets: usize, budget_s: f64) -> Result<usize> {
    let jobs = store.connect(|db| Ok(::store::settings::with_prefix(db, "forget:")?))?;
    let mut fleets: Vec<(bool, String)> = jobs.iter()
        .filter_map(|(_, value)| serde_json::from_str::<Job>(value).ok())
        .filter(|job| job.uid.is_some() || job.verifying)
        .filter_map(|job| Some((job.error.is_some(), job.fleet?)))
        .collect();
    if fleets.is_empty() {
        return Ok(0);
    }
    // Fresh erasures first so a retrying failure cannot head-of-line block others.
    fleets.sort_by_key(|(errored, _)| *errored);
    let c = crate::env::controller(crate::env::NodeEnv::open(&store.root).map_err(crate::env::to_driver)?);
    let started = std::time::Instant::now();
    let limit = max_fleets.max(1);
    let mut processed = 0usize;
    for (_, fid) in &fleets {
        let _ = Forget { c: &c }.erase(fid);
        processed += 1;
        if processed >= limit || started.elapsed().as_secs_f64() >= budget_s {
            break;
        }
    }
    if processed < fleets.len() {
        nodecore::wake::all(&store.root);
    }
    Ok(processed)
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn erase_pending_bounds_each_tick_and_wakes_for_remaining() {
        let tmp = tempfile::tempdir().unwrap();
        let store = nodecore::storage::Store::new(tmp.path(), controller::orchestration::intents::SCHEMA).unwrap();
        for i in 0..6 {
            let fid = format!("01900000-0000-7000-8000-00000000000{i}");
            let key = job_key(&fid);
            let job = Job {
                uid: Some(format!("u-{i}")),
                fleet: Some(fid),
                error: if i < 2 { Some("transient".into()) } else { None },
                ..Job::default()
            };
            store.set(&key, &serde_json::to_value(&job).unwrap()).unwrap();
        }
        // Clear any prior wake state on this fresh tempdir.
        let _ = nodecore::wake::wait(tmp.path(), Duration::from_millis(1));
        let processed = erase_pending_bounded(&store, 2, 60.0).unwrap();
        assert_eq!(processed, 2, "batch must yield after max_fleets");
        let woken = nodecore::wake::wait(tmp.path(), Duration::from_millis(50));
        assert!(woken.is_some_and(|w| w.all), "remaining pending erasures must schedule another lane turn");
    }
}
