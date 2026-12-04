//! Inventory and erase one stopped workspace's privileged host data.
use crate::forget::{files, remove};
use crate::host_mounts::{disk_error, export_error, HostMounts};
use crate::host_network::HostNetwork;
use driver::driver::resource_error;
use crate::host_vms;
use driver::errors::{Error, Result};
use driver::host::{glob, Host};
use driver::hostops::{Request, Storage, StorageAction};
use driver::system;
use multiplet_meter::effects::fleets;
use nodecore::{deletion_fence, erasure_check};
use resources::{admission, enforce};
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;


/// The fleet a host storage request names, checked against its workspace path.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target {
    pub fleet: String,
    pub uid: String,
}

impl Target {
    pub fn from_request(control: &Path, request: &Storage) -> Result<(Self, PathBuf)> {
        let invalid = || Error::control("invalid fleet storage identity");
        let (fleet, uid) = (request.fleet.clone(), request.uid.clone().ok_or_else(invalid)?);
        erasure_check::validate_identity(&fleet, &uid)?;
        let expected = control.join("projects").join(&fleet);
        let work = system::lexical(&request.workspace);
        if work != expected || system::resolve(&work)? != expected {
            return Err(invalid());
        }
        Ok((Self { fleet, uid }, work))
    }
}

/// The roots a node's platform config names.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Roots {
    control_root: PathBuf,
    host_root: PathBuf,
}

impl Roots {
    fn of(config: &Value) -> Result<Self> {
        let roots = Roots::deserialize(config).map_err(|err| Error::value(format!("platform config: {err}")))?;
        Ok(Roots { control_root: system::resolve(&system::lexical(&roots.control_root))?, host_root: system::resolve(&system::lexical(&roots.host_root))? })
    }
}

/// `multiplet node verify-deleted`: the operator's check of a deleted fleet, with an
/// optional marker to search every file for.
pub fn audit(config: &Value, fleet: &str, uid: &str, marker: Option<&str>) -> Result<Value> {
    let roots = Roots::of(config)?;
    let archive = hostmisc::archive_job::settings(config).map_err(Error::from)?.root.unwrap_or_default();
    let report = erasure_check::audit(&roots.control_root, &roots.host_root, &archive, fleet, uid, marker)?;
    Ok(serde_json::to_value(&report).map_err(kernel::Error::from)?)
}

pub struct Eraser {
    pub mounts: Arc<HostMounts>,
    pub network: Arc<HostNetwork>,
    pub quotas: Arc<multiplet_disk::disk_quota::Quotas>,
}

#[derive(Default)]
struct Inventory {
    files: i128,
    bytes: i128,
    former: BTreeSet<PathBuf>,
}

impl Inventory {
    fn path(&mut self, path: &Path) -> Result<()> {
        let (files, bytes) = files(path)?;
        self.files += files;
        self.bytes += bytes;
        Ok(())
    }

    fn remember(&mut self, root: &Path, path: &Path) {
        self.former.insert(
            path.strip_prefix(root)
                .expect("known staging directory")
                .to_owned(),
        );
    }

    fn former(&self) -> Vec<String> {
        self.former.iter().map(|path| path.to_string_lossy().into_owned()).collect()
    }
}

/// Whose a driver job is, as its request records it.
#[derive(Deserialize)]
struct JobOwner {
    workspace: Option<PathBuf>,
    fleet_uid: Option<String>,
}

fn matches_owner(request: &Path, work: &Path, uid: &str) -> Result<bool> {
    let Some(job) = kernel::fs::read::<JobOwner>(request)? else { return Ok(false) };
    Ok(job.workspace.is_some_and(|workspace| workspace.starts_with(work))
        || (!uid.is_empty() && job.fleet_uid.as_deref() == Some(uid)))
}

/// A process record still running.
fn alive(path: &Path) -> Result<bool> {
    Ok(system::alive(&system::RealKernel, &kernel::fs::read::<Value>(path)?.unwrap_or_default()))
}

/// What an erasure reads of a fleet's allocation.
#[derive(Deserialize)]
struct Held {
    work: Option<PathBuf>,
    #[serde(default)]
    ports: Option<Vec<IgnoredAny>>,
}

fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|err| Error::io(err, Some(path)))
}

fn jobs(inv: &mut Inventory, root: &Path, work: &Path, uid: &str, dry: bool) -> Result<()> {
    let staged = root
        .join("forgotten-jobs")
        .join(work.file_name().expect("fleet name"));
    inv.path(&staged)?;
    for request in glob(&root.join("jobs"), "*/request.json") {
        let job = request.parent().expect("job directory");
        if job.is_symlink() {
            return Err(Error::control("fleet driver job is a symbolic link"));
        }
        if !matches_owner(&request, work, uid)? {
            continue;
        }
        if alive(&job.join("process.json"))? {
            return Err(Error::control("fleet driver job is busy"));
        }
        inv.remember(root, job);
        inv.path(job)?;
        if !dry {
            system::mkdir_p(&staged)?;
            let dest = staged.join(job.file_name().expect("job name"));
            fs::rename(job, &dest).map_err(|err| Error::io(err, Some(job)))?;
            sync_directory(&staged)?;
            sync_directory(job.parent().expect("jobs root"))?;
        }
    }
    if !dry && staged.exists() {
        remove(&staged)?;
        sync_directory(staged.parent().expect("forgotten jobs root"))?;
    }
    Ok(())
}

fn reclaim(
    inv: &mut Inventory,
    root: &Path,
    uid: &str,
    dry: bool,
) -> Result<()> {
    let base = root.join("resource-reclaim");
    if uid.is_empty() || !base.exists() {
        return Ok(());
    }
    let owned = base.join(uid);
    inv.remember(root, &owned);
    inv.path(&owned)?;
    let processes = [owned.join("process.json")]
        .into_iter()
        .chain(glob(&owned, "*/process.json"));
    for process in processes {
        if alive(&process)? {
            return Err(Error::control("fleet reclaim worker is busy"));
        }
    }
    if !dry {
        remove(&owned)?;
    }
    Ok(())
}

impl Eraser {
    /// The answer to `request` when it asks to erase a fleet (`forget`) or to check its
    /// erasure (`verify-forget`); None for every other request, which the driver answers
    /// (a malformed one too, naming its field).
    pub fn serve(&self, request: &Value, host: impl FnOnce() -> Result<Host>) -> Option<Result<Value>> {
        let Ok(Request::Storage(storage)) = Request::deserialize(request) else { return None };
        match storage.action {
            StorageAction::Forget => Some(host().and_then(|host| self.erase(&host, &storage))),
            StorageAction::VerifyForget => Some(host().and_then(|host| self.verify(&host, &storage))),
            _ => None,
        }
    }

    fn owner(&self, target: &Target, work: &Path, allocated: &BTreeMap<String, Held>) -> Result<String> {
        let mut owners: BTreeSet<String> =
            allocated.iter().filter(|(_, held)| held.work.as_deref() == Some(work)).map(|(uid, _)| uid.clone()).collect();
        let quotas = self.quotas.registry().map_err(disk_error)?;
        owners.extend(quotas.fleets.into_iter().filter(|(_, record)| record.work == work).map(|(uid, _)| uid));
        if !target.uid.is_empty() {
            owners.insert(target.uid.clone());
        }
        if owners.len() > 1
            || owners
                .iter()
                .any(|uid| erasure_check::validate_identity(&target.fleet, uid).is_err())
        {
            return Err(Error::control("conflicting fleet storage ownership"));
        }
        let uid = owners.into_iter().next().unwrap_or_default();
        if allocated.get(&uid).is_some_and(|active| !uid.is_empty() && active.work.as_deref() != Some(work)) {
            return Err(Error::control("another workspace holds this allocation"));
        }
        Ok(uid)
    }

    fn erase(&self, host: &Host, request: &Storage) -> Result<Value> {
        let control = Roots::of(&host.config)?.control_root;
        let (target, work) = Target::from_request(&control, request)?;
        let dry = request.dry_run.ok_or_else(|| Error::control("invalid fleet storage preview"))?;
        if !dry && !matches!(deletion_fence::status(&work)?.as_slice(), b"F" | b"V") {
            return Err(Error::control("fleet deletion has not fenced its writers"));
        }
        // Its writers are fenced and it is going away: its storage job is cancelled
        // (run_storage), and the runner lets go of the fleet once it sees that.
        if !dry {
            host.deps.storage.storage("delete", &work, &target.fleet, None)?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !nodecore::run_storage::unheld(&work, None)? && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        let busy = multiplet_disk::disk_quota::busy(&work).map_err(disk_error)?
            || (!dry && !nodecore::run_storage::unheld(&work, None)?);
        if busy {
            return Err(Error::control("fleet storage is busy"));
        }
        // Duplicate or retried host requests serialize without storing the fleet
        // name or UID in a lock file. The controller's deletion fence survives.
        let _lock = system::locked(&host.root.join("forget.lock"))?;
        let root = &host.root;
        let allocated = host.resources.allocations().map_err(resource_error)?.into_iter()
            .map(|(uid, row)| Ok((uid, Held::deserialize(row).map_err(|err| Error::value(format!("allocation: {err}")))?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let uid = self.owner(&target, &work, &allocated)?;
        let config = hostmisc::archive_job::settings(&host.config).map_err(Error::from)?;
        let archive = config.root.unwrap_or_default().join(&target.fleet);
        if work.is_symlink() || archive.is_symlink() {
            return Err(Error::control("fleet storage root is a symbolic link"));
        }
        let (frames, frame_bytes) =
            admission::forget(root, &work, &uid, dry).map_err(resource_error)?;
        let ledger = &host.resources.ledger;
        let mut inv = Inventory::default();
        reclaim(&mut inv, root, &uid, dry)?;
        jobs(&mut inv, root, &work, &uid, dry)?;
        if dry {
            inv.path(&work)?;
            inv.path(&archive)?;
            let (effects, effect_bytes) = fleets::erase(&control, &target.fleet, true)
                .map_err(|err| Error::from_rendered(err.class(), err.to_string()))?;
            let mut records = indexmap::IndexMap::from([("effects", effects as i64), ("model_admission", frames as i64)]);
            let mut record_bytes = frame_bytes as i128 + i128::from(effect_bytes);
            if !uid.is_empty() {
                for (name, count, bytes) in ledger.forget_preview(&uid).map_err(resource_error)? {
                    records.insert(name, count);
                    record_bytes += i128::from(bytes);
                }
            }
            return Ok(json!({
                "uid": uid, "records": records, "record_bytes": record_bytes,
                "former": inv.former(), "files": inv.files, "bytes": inv.bytes,
            }));
        }
        if !uid.is_empty() {
            nodecore::vm_exec::cleanup_fleet_control_sockets(&work);
            let _ = fs::remove_dir_all(work.join("ingress-last-seen"));
            host.deps.nfs.stop(&uid, &work)?;
            if let Some(held) = allocated.get(&uid) {
                self.release_lease(host, &work, &uid, held)?;
            }
            if !enforce::release_harness(&host.tunables.harness_cg, &uid)
                .map_err(resource_error)?
            {
                return Err(Error::control("fleet harness cgroup is busy"));
            }
            host.release(&uid, false)?;
            if !resources::vms::cgroups::remove_fleet_cgroup(&uid).map_err(host_vms::error)? {
                return Err(Error::control("fleet cgroup is busy"));
            }
            let nfs = resources::vms::cgroups::nfs_cg().join(&uid);
            match fs::remove_dir(&nfs) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                result => result.map_err(|err| Error::io(err, Some(&nfs)))?,
            }
            ledger.forget_history(&uid).map_err(resource_error)?;
        }
        // The workspace's export images, and the archive's: a pack's snapshot mounts the
        // images cloned into it read-only under the archive (run-archives/FLEET/N.snapshot),
        // and a deletion that left those mounted was refused on every retry.
        for path in [&work, &archive] {
            if path.exists() {
                host.deps.exportfs.release(path)?;
            }
        }
        for path in [&work, &archive] {
            if !self
                .mounts
                .images
                .mounts_at_or_below(path)
                .map_err(export_error)?
                .is_empty()
            {
                return Err(Error::control("a fleet storage mount is still busy"));
            }
            remove(path)?;
        }
        if !uid.is_empty() {
            self.quotas.forget(&uid, &work).map_err(disk_error)?;
        }
        fleets::erase(&control, &target.fleet, false)
            .map_err(|err| Error::from_rendered(err.class(), err.to_string()))?;
        Ok(json!({ "forgotten": true, "former": inv.former() }))
    }

    /// The host's part of the check after a deletion: the fleet's saved runs and the staging
    /// entries the deletion recorded (`former`) are absent, and its ledger rows are gone,
    /// with the ledger's WAL truncated. `{"clean", "remaining": [{path, reason}]}`, or
    /// `{"pending"}` while the WAL cannot be truncated yet.
    fn verify(&self, host: &Host, request: &Storage) -> Result<Value> {
        let control = Roots::of(&host.config)?.control_root;
        let (target, work) = Target::from_request(&control, request)?;
        if !matches!(deletion_fence::status(&work)?.as_slice(), b"F" | b"V") {
            return Err(Error::control("fleet deletion has not fenced its writers"));
        }
        if !erasure_check::truncate_wal(&host.root.join("resources.sqlite"))? {
            return Ok(json!({ "pending": true, "reason": "host waiting for the ledger's WAL checkpoint" }));
        }
        let config = hostmisc::archive_job::settings(&host.config).map_err(Error::from)?;
        let archive = config.root.ok_or_else(|| Error::control("this node keeps no run archives"))?.join(&target.fleet);
        let former = request.former.as_deref().unwrap_or_default();
        let mut remains = erasure_check::absent(std::iter::once(archive).chain(erasure_check::host_staging(&host.root, former)?));
        remains.extend(erasure_check::host_rows(&host.root, &target.uid)?);
        Ok(json!({ "clean": remains.is_empty(), "remaining": remains }))
    }

    /// A network its stop did not tear down: exactly what its section names (nothing, once
    /// released), and its published ports.
    fn release_lease(&self, host: &Host, work: &Path, uid: &str, held: &Held) -> Result<()> {
        if held.ports.as_ref().is_some_and(|ports| !ports.is_empty()) {
            self.network.forget_ports(uid)?;
        }
        host.deps.network.teardown(uid, work, None)
    }
}
