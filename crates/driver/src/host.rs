//! Host driver lifecycle implementation (`Host`).

use crate::driver::*;
use resources::system::sha256_hex;
use nodecore::intents::Requested;
use crate::errors::{Error, Result};
use crate::pool::{as_completed, Executor, Future};
use serde_json::Value;
use crate::seam::{Deps, Event, ProgressFn, StageFn};
#[cfg(any(test, feature = "testing"))]
use crate::seam::{Arg, Call, ToArg};
use crate::system;
use kernel::Kind;
use kernel::permission::Permission;
use kernel::process::Identity;
use crate::hostops::{Lifecycle, Operation};
use multiplet_disk::disk_quota;
use nodecore::buildqueue::{Build, Trimmed};
use resources::manager::{AllocatedVm, Allocation};

fn launch_spec(vm: &AllocatedVm) -> Result<resources::vms::VmSpec> {
    let id = Value::String(vm.id.clone());
    let fields = std::iter::once(("id", &id)).chain(vm.rest.iter().map(|(key, value)| (key.as_str(), value)));
    typed::<resources::vms::VmSpec>(serde::de::value::MapDeserializer::new(fields))
}
use resources::placement::Placement;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use network::network::{Address, AddressMap};

type Networked = Box<dyn FnOnce(&AddressMap, &Event) -> Result<()> + Send>;

/// The VM `id`'s row of the fleet's network section.
fn vm_address<'a>(addresses: &'a AddressMap, id: &str) -> Result<&'a Address> {
    addresses.get(id).ok_or_else(|| Error::key_str(id))
}

/// What the fleet's file server exports: `volumes`, and the private ones of the VMs `vms`
/// (their ids) at their addresses.
fn export_request(ids: Vec<String>, addresses: &AddressMap, volumes: Vec<multiplet_disk::exports::nfs::Volume>) -> Result<multiplet_disk::exports::nfs::ExportRequest> {
    let clients = addresses.iter().map(|(id, row)| {
        let share = row.share.as_ref().map(|share| share.to_string_lossy().into_owned());
        (id.clone(), multiplet_disk::exports::nfs::Address { index: row.index.map(u64::from), ip: row.ip.map(|ip| ip.to_string()), share })
    });
    multiplet_disk::exports::nfs::ExportRequest::new(ids, clients.collect(), volumes).map_err(export_error)
}

/// The reservation uid of the setup VM a build of the fleet `uid` runs for its image `name`.
fn setup_uid(uid: &str, name: &str) -> String {
    sha256_hex(&format!("{uid}:prepare:{name}"))[..32].to_string()
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AnswerStatus {
    Running,
    Stopped,
    #[serde(untagged)]
    Other(String),
}

impl Default for AnswerStatus {
    fn default() -> Self { Self::Other(String::new()) }
}

impl<'de> serde::Deserialize<'de> for AnswerStatus {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Ok(match text.as_str() { "running" => Self::Running, "stopped" => Self::Stopped, _ => Self::Other(text) })
    }
}

/// A lifecycle operation's answer, its fields in their wire order (the job worker adds the
/// operation's id and receipt, dispatch.rs). A stop answers its timing record as written.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Answer {
    pub status: AnswerStatus,
    #[serde(skip_serializing_if = "Option::is_none")] pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub delivery: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub messages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")] pub disposition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub retirement_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub timing: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")] pub sync_failures: Option<Vec<String>>,
}

/// ``prepared.json``: an image whose build finished, read by the image store and by the
/// fleets of a previous release (written with its keys sorted, as every record here).
#[derive(serde::Serialize)]
struct Prepared<'a> {
    base: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    setup: Option<&'a Value>,
    setup_executed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    started: Option<f64>,
    finished: f64,
}

/// An error of the export and disk crates as the driver reports it: its class and text,
/// the errno of an OS error, a timed-out tool's output.
pub fn export_error(err: multiplet_disk::exports::Error) -> Error {
    let mut out = Error::from_rendered(err.class(), err.to_string());
    match err {
        multiplet_disk::exports::Error::Os { errno, .. } => out.errno = Some(errno),
        multiplet_disk::exports::Error::Timeout { stdout, stderr, .. } => {
            let text = |bytes: Option<Vec<u8>>| bytes.map(|b| String::from_utf8_lossy(&b).into_owned());
            out.attrs.set("output", text(stdout).into());
            out.attrs.set("stderr", text(stderr).into());
        }
        _ => (),
    }
    out
}

/// Overridable runtime constants and paths for `Host` (used by tests to inject
/// temporary cgroup roots, polling intervals, and batch sizes).
#[derive(Clone, Debug)]
pub struct Tunables {
    pub cg: PathBuf,
    pub harness_cg: PathBuf,
    pub create_batch_size: usize,
    pub finish_on_submit: bool,
    pub rebind_drain_s: f64,
    pub setup_poll_s: f64,
    pub reclaim_wait_s: f64,
    pub reclaim_stall_s: f64,
    pub reclaim_poll_s: f64,
    pub walk_depth_max: usize,
    pub quick_result_s: f64,
    pub quick_result_poll_s: f64,
    /// The NUMA nodes and the CPUs this service may use, as the kernel shows them.
    pub node_root: PathBuf,
    pub effective_cpus: PathBuf,
}

impl Default for Tunables {
    fn default() -> Self {
        let d = multiplet_config::get().driver.clone();
        Tunables {
            cg: PathBuf::from(CG),
            harness_cg: PathBuf::from(HARNESS_CG),
            create_batch_size: CREATE_BATCH_SIZE,
            finish_on_submit: false,
            rebind_drain_s: d.rebind_drain_s,
            setup_poll_s: d.setup_poll_s,
            reclaim_wait_s: d.reclaim_wait_s,
            reclaim_stall_s: d.reclaim_stall_s,
            reclaim_poll_s: d.reclaim_poll_s,
            walk_depth_max: system::WALK_DEPTH_MAX,
            quick_result_s: d.quick_result_s,
            quick_result_poll_s: d.quick_result_poll_s,
            node_root: PathBuf::from(resources::placement::NODE_ROOT),
            effective_cpus: PathBuf::from(resources::placement::EFFECTIVE_CPUS),
        }
    }
}

pub struct Host {
    pub config: Value,
    pub root: PathBuf,
    pub deps: Deps,
    /// The node's resource ledger and profile.
    pub resources: resources::manager::Manager,
    /// The execution meter (usage of the fleets' VMs and harnesses).
    pub meter: meter::execution_meter::Meter,
    /// Active execution permission set by `execute`.
    permission: Mutex<Option<Permission>>,
    pub tunables: Tunables,
}

/// Match `pattern` beneath `base`: `*` matches within one path component; a wildcard
/// that is not the last component matches directories only; a literal last component
/// matches any existing entry (including dangling symlinks), in directory order.
pub fn glob<'a>(base: &Path, pattern: &'a str) -> Box<dyn Iterator<Item = PathBuf> + 'a> {
    let mut found: Box<dyn Iterator<Item = PathBuf>> = Box::new(std::iter::once(base.to_owned()));
    let mut parts = pattern.split('/').peekable();
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        if let Some((prefix, suffix)) = part.split_once('*') {
            found = Box::new(found.flat_map(move |parent| {
                let mut matches = Vec::new();
                if let Ok(entries) = parent.read_dir() {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let bytes = name.as_encoded_bytes();
                        if bytes.len() >= prefix.len() + suffix.len()
                            && bytes.starts_with(prefix.as_bytes()) && bytes.ends_with(suffix.as_bytes())
                            {
                            matches.push(entry.path());
                        }
                    }
                }
                matches.into_iter().filter(move |path| last || path.is_dir())
            }));
        } else {
            found = Box::new(found.filter_map(move |parent| {
                let path = parent.join(part);
                (if last { path.symlink_metadata().is_ok() } else { path.is_dir() }).then_some(path)
            }));
        }
    }
    found
}

pub(crate) fn checked_glob<'a>(base: &Path, pattern: &'a str) -> Result<Box<dyn Iterator<Item = PathBuf> + 'a>> {
    system::check_path(base, "scandir")?;
    Ok(glob(base, pattern))
}

/// The VMs of a fleet document (an observe request's `spec`): its own `spec.vms`.
pub fn fleet_vms(doc: &crate::hostops::FleetDocument) -> Result<Vec<network::policy::Vm>> {
    #[derive(serde::Deserialize)]
    struct Vms {
        vms: Option<Vec<network::policy::Vm>>,
    }
    let Vms { vms } = typed(&doc.spec)?;
    vms.ok_or_else(|| Error::control("the fleet document lists no VMs (spec.vms)"))
}

/// The fleet spec as the harness reads it. The request's document stays the record that is
/// written (`runtime/applied-spec.json`): this decoding does not keep every number.
fn check_json_numbers(value: &Value) -> Result<()> {
    match value {
        Value::Number(n) if !(n.is_i64() || n.is_u64() || n.is_f64()) => {
            Err(Error::value("u128 is not supported"))
        }
        Value::Array(items) => items.iter().try_for_each(check_json_numbers),
        Value::Object(map) => map.values().try_for_each(check_json_numbers),
        _ => Ok(()),
    }
}

fn fleet_of(op: &Operation) -> Result<harness::doc::Fleet> {
    for value in op.spec.spec.values() {
        check_json_numbers(value)?;
    }
    typed(&op.spec.spec)
}


impl Host {
    fn configured_path(config: &Value, key: &str) -> Result<PathBuf> {
        let value = config.get(key).ok_or_else(|| Error::key_str(key))?;
        value.as_str().map(|path| system::lexical(Path::new(path)))
            .ok_or_else(|| Error::type_error(format!("{key} must be a path string")))
    }

    /// Construct a `Host` rooted at `config["hostRoot"]`.
    pub fn new(config: Value, deps: Deps) -> Result<Host> {
        let root = Self::configured_path(&config, "hostRoot")?;
        system::mkdir_p(&root)?;
        let mut held = config.as_object().cloned().unwrap_or_default();
        held.insert("hostRoot".into(), system::path_str(&system::lexical(&root)).into());
        let resources = resources::manager::Manager::new(Value::Object(held), resources::host::Host::default()).map_err(resource_error)?;
        Ok(Host { config, root, deps, resources, meter: meter::execution_meter::Meter::new(), permission: Mutex::new(None), tunables: Tunables::default() })
    }

    /// The permission of the operation being executed (set by `execute`).
    pub fn permission(&self) -> Option<Permission> { self.permission.lock().unwrap().clone() }
    pub fn set_permission(&self, value: Option<Permission>) { *self.permission.lock().unwrap() = value; }

    /// A method a test replaced on this host (test-only).
    #[cfg(any(test, feature = "testing"))]
    fn hook(&self, name: &str) -> Option<&crate::seam::Recorder> {
        self.deps.hooks.as_deref().filter(|recorder| recorder.has(name))
    }

    /// `body` under the workspace's authority gate for `action`, refused unless the
    /// published authority allows the operation's permission.
    fn effect<T>(&self, work: &Path, action: &str, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let gate = nodecore::authority::checked_gate(work, action, self.permission().as_ref(), &Default::default(), true)?;
        let outcome = body();
        crate::errors::finally(outcome, nodecore::authority::GateGuard::exit(Box::new(gate)))
    }

    /// One update of the execution meter for the workspace `work`.
    fn metered(&self, work: &Path, update: meter::execution_meter::Update) -> Result<()> {
        self.meter.update(work, update).map(drop).map_err(meter_error)
    }

    /// Admit the fleet against free disk and hold its workspace to its quota. A standalone
    /// image build (`projects/_build-*`) is held to its own bound instead so a setup script
    /// cannot fill the node's filesystem; other node work is inside a workspace already admitted.
    pub fn disk_admit(&self, op: &Operation) -> Result<()> {
        let work = system::lexical(&op.workspace);
        // An export's move into its image that a crash interrupted is put right first:
        // the admission labels and measures the directories it finds (exportfs).
        self.deps.exportfs.settle_all(&work)?;
        if build_work(&work) {
            let (disk_mib, allocated_mib) = self.build_disks(&fleet_of(op)?)?;
            let limits = disk_quota::build_limits(disk_mib, Some(&self.config), Some(allocated_mib)).map_err(export_error)?;
            self.deps.quotas.admit_build(op.fleet_uid.as_str(), &work, &limits).map_err(export_error)?;
            return Ok(());
        }
        if node_work(&work) {
            return Ok(());
        }
        let uid = op.fleet_uid.as_str();
        let allocated = self.resources.allocations().map_err(resource_error)?;
        let mut allocated: Vec<_> = allocated.keys().map(String::as_str).collect();
        allocated.sort_unstable();
        self.deps.quotas.admit(uid, &work, &op.spec.spec, &allocated).map_err(export_error)?;
        Ok(())
    }

    /// export images made or mounted side by side (a private fleet has two per VM)
    pub const EXPORT_WORKERS: usize = 32;

    /// Ensure every export directory in `paths` (registry and writable volumes) is the
    /// mount of its export image, and every dataset version in `versions` (read-only
    /// volumes and build seeds) is mounted read-only, before the fleet's file server starts
    /// or updates. A directory that still holds files outside an image (a seed or restored
    /// volume) is moved into one while nothing of the fleet runs (a running fleet without
    /// its images is refused untouched); for that copy the tenant limit is temporarily lifted
    /// and restored afterward across the new images too. With every image already mounted,
    /// this runs no external tool. Per-VM private directories (`volumes/<name>/vms/<id>` and
    /// `fleet/vms/<id>`) for VMs not running yet can be converted while other VMs run without
    /// lifting the tenant limit, lifting only the parent image's limit while up to
    /// `EXPORT_WORKERS` copies proceed in parallel. A legacy dataset version still exported
    /// by an older file server is left untouched (`Unavailable`).
    pub fn export_images(&self, uid: &str, work: &Path, paths: &[PathBuf], versions: &[PathBuf]) -> Result<()> {
        let os = &self.deps.os;
        self.deps.exportfs.thaw(work)?; // what a snapshot that died while they were frozen left frozen
        let alive = |id: &str| -> Result<bool> { Ok(os.alive(resources::vms::record::read(work, id)?.process.as_ref())) };
        let mut running = false;
        for id in resources::placement::placed_vms(work)? {
            if alive(&id)? {
                running = true;
                break;
            }
        }
        // "The export directory ``path`` belongs to one VM (a private one)."
        let own = |path: &Path| -> bool {
            let Some(parent) = path.parent().filter(|p| p.ends_with("vms")) else { return false };
            let Some(grand) = parent.parent() else { return false };
            system::parts(grand) == system::parts(&work.join(REGISTRY))
                || grand.parent().is_some_and(|p| system::parts(p) == system::parts(&work.join("volumes")))
        };
        let in_use = |path: &Path| -> Result<bool> {
            if own(path) {
                return alive(&path.file_name().unwrap_or_default().to_string_lossy());
            }
            Ok(running)
        };
        let mut pending: Vec<PathBuf> = Vec::new();
        for path in paths {
            if !self.deps.exportfs.mounted(path)? {
                pending.push(path.clone());
            }
        }
        // busy := [path for path in pending if in_use(path)]: every pending path is asked.
        let mut busy = Vec::new();
        for path in &pending {
            if in_use(path)? {
                busy.push(path.clone());
            }
        }
        if let Some(first) = busy.first() {
            // A fleet that runs with the file server of a version before export images:
            // its guests hold that server's handles, so nothing of it is changed.
            let text = format!("{} is not a storage image yet: this fleet still runs with the file server it was started with. It gets its images at its next start from stopped (stop and resume the fleet)", system::lexical(first).display()).into();
            return Err(Error::with_args("ControlError", vec![text]));
        }
        for path in versions {
            if !self.deps.exportfs.mounted(path)? && !self.deps.exportfs.ours(&path.join(EXPORTFS_IMAGE))? {
                if let Some(other) = self.served_unsealed(path)? {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let version = name.chars().take(12).collect::<String>();
                    let text = format!("waiting_dataset: dataset version {version} is still served as a directory by fleet {other}, which runs its earlier file server; it becomes an image once that fleet stops");
                    return Err(Error::with_args("Unavailable", vec![text.into()]));
                }
            }
        }
        let mut parents: Vec<PathBuf> = Vec::new();
        for path in &pending {
            if own(path) {
                let Some(parent) = path.ancestors().nth(2) else { continue };
                if !parents.iter().any(|p| system::parts(p) == system::parts(&parent)) {
                    parents.push(parent.to_path_buf());
                }
            }
        }
        parents.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        let body = || -> Result<()> {
            if !pending.is_empty() && !running {
                self.deps.quotas.lift(uid).map_err(export_error)?;
            }
            for parent in &parents {
                self.deps.exportfs.limit(parent, 0, 0)?;
            }
            if !pending.is_empty() {
                let exportfs = &self.deps.exportfs;
                std::thread::scope(|scope| -> Result<()> {
                    let mut pool = Executor::new(scope, Self::EXPORT_WORKERS.min(pending.len()))?;
                    pool.finish_on_submit = self.tunables.finish_on_submit;
                    pool.map_list(pending.clone(), move |path: PathBuf| exportfs.ensure(&path, None, None))?;
                    Ok(())
                })?;
            }
            for path in versions {
                if !self.deps.exportfs.mounted(path)? || !self.deps.exportfs.read_only(path)? {
                    // A version cached before images is moved into one: no seed copy reads it meanwhile.
                    let _cache = nodecore::datasets::exclusive(&Self::configured_path(&self.config, "controlRoot")?)?;
                    self.deps.exportfs.ensure(path, Some(true), None)?;
                }
            }
            Ok(())
        };
        let outcome = body();
        if !pending.is_empty() {
            return crate::errors::finally(outcome, self.deps.quotas.restore(uid).map_err(export_error)); // outside and inside every image, the parents too
        }
        outcome
    }

    /// Return the workspace name of a fleet whose legacy file server (configured in the
    /// state directory rather than the sealed server's tmpfs) is still running and exporting
    /// the dataset version `version` as a plain directory, or `None`.
    pub fn served_unsealed(&self, version: &Path) -> Result<Option<String>> {
        let projects = Self::configured_path(&self.config, "controlRoot")?.join("projects");
        let needle = format!("Path = \"{}\";", system::lexical(version).to_string_lossy());
        for config in checked_glob(&projects, "*/network/nfs/ganesha.conf")? {
            let outcome = (|| -> Result<bool> {
                let text = system::read_text(&config)?;
                if !text.contains(&needle) {
                    return Ok(false);
                }
                Ok(self.deps.os.alive(read_identity(&config.with_file_name(NFS_SUPERVISOR))?.as_ref()))
            })();
            match outcome {
                Ok(true) => {
                    let workspace = config.ancestors().nth(3).unwrap_or(&config);
                    return Ok(Some(workspace.file_name().unwrap_or_default().to_string_lossy().into_owned()));
                }
                Ok(false) => {}
                Err(e) if e.is_os() => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Return `(disk_mib, allocated_mib)` for building `spec`'s images. The first is the
    /// logical disk limit (each image's `sizeMiB` or the golden disk's size); the second is
    /// the pre-setup allocated blocks cost for admission (an image grown with `sizeMiB` grows sparse).
    pub fn build_disks(&self, spec: &harness::doc::Fleet) -> Result<(i64, i64)> {
        let golden = (|| -> Result<std::fs::Metadata> {
            let path = Self::configured_path(&self.config, "goldenImage")?;
            system::stat(&path)
        })();
        let golden = match golden {
            Ok(meta) => meta,
            Err(exc) if exc.class == "MissingKey" || exc.is_os() => {
                return Err(Error::control(format!("cannot size the image build's disk bound: the golden image is unreadable ({})", exc.repr())).from_cause(exc));
            }
            Err(exc) => return Err(exc),
        };
        use std::os::unix::fs::MetadataExt;
        let ceil = |bytes: i128| -(-bytes).div_euclid(DISK_MIB);
        let (size, allocated) = (ceil(golden.size() as i128) as i64, ceil(golden.blocks() as i128 * 512) as i64);
        let wanted = spec.images.values().map(|image| image.size_mib().filter(|&mib| mib != 0).unwrap_or(size));
        Ok((wanted.sum(), allocated * spec.images.len() as i64))
    }

    /// Return `Some(error)` when a standalone build failed with `exc` because it hit its
    /// disk bound, or `None` otherwise. A build at its bound fails wherever its next write
    /// lands (guest I/O error, dropped SSH session, or `ENOSPC` on the node log); this
    /// surfaces the bound with the raw error underneath and grants cleanup headroom.
    pub fn build_bound_failure(&self, op: &Operation, exc: &Error) -> Result<Option<Error>> {
        if !build_work(&system::lexical(&op.workspace)) {
            return Ok(None);
        }
        let full = match self.deps.quotas.build_full(&op.fleet_uid).map_err(export_error) {
            Ok(full) => full,
            Err(error) if error.is_recoverable() => {
                self.deps.os.stderr(&format!("disk quota: build bound check failed: {}", error.repr()));
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let Some(full) = full.filter(|reason| !reason.is_empty()) else {
            return Ok(None);
        };
        self.disk_stop(op, false)?;
        if !exc.is_recoverable()
            || matches!(exc.kind(), Kind::Capacity | Kind::Unavailable)
            || exc.is_preempted()
        {
            return Ok(None);
        }
        Ok(Some(Error::control(format!("{}\nIt failed with: {}", full, exc))))
    }

    /// Remove large transient disk files from a completed or permanently failed standalone
    /// build workspace while preserving logs and metadata (`setup.log`, `failures.log`,
    /// `runtime/`, `inputs/`, keys, and preparation records).
    ///
    /// Removes each image's base copy and `prepared.json` plus the setup VM's disk. Built
    /// images are trimmed only once every built tag exists in the image store; failed builds
    /// are trimmed only on terminal failures (not transient or capacity retries). Records
    /// `build.trimmed` so a replayed operation returns the same result without re-running
    /// setup. Never removes files while a setup VM is alive or allocated, and never fails the build.
    pub fn trim_build(&self, op: &Operation, built: bool, error: Option<&Error>) -> Result<bool> {
        let work = system::lexical(&op.workspace);
        if !build_work(&work) {
            return Ok(false);
        }
        if !built {
            match error {
                Some(e)
                    if e.is_recoverable()
                        && !e.is_transient_fault()
                        && !matches!(e.kind(), Kind::Capacity | Kind::Unavailable)
                        && !e.is_preempted() => {}
                _ => return Ok(false),
            }
        }
        let outcome = (|| -> Result<bool> {
            let tags = match &op.operation { Lifecycle::Build(payload) => payload.tags.clone(), _ => Default::default() };
            let store_root = system::resolve(&Self::configured_path(&self.config, "controlRoot")?)?.join("image-store");
            if built {
                for tag in tags.values() {
                    if !system::exists(&system::lexical(&store_root.join(tag)).join("root.ext4")) {
                        return Ok(false);
                    }
                }
            }
            let allocations = self.resources.allocations().map_err(resource_error)?;
            for prep in checked_glob(&work.join("preparations"), "*")? {
                let uid = setup_uid(op.fleet_uid.as_str(), &prep.file_name().unwrap().to_string_lossy());
                let held = allocations.contains_key(&uid);
                if held || self.deps.os.alive(resources::vms::record::read(&prep, "setup")?.process.as_ref()) {
                    return Ok(false);
                }
            }
            for root in checked_glob(&work.join("images"), "*")? {
                self.deps.images.unmount(&root.join("mount")).map_err(export_error)?;
                // The record first: without its disk it would make a later build skip setup.
                system::unlink_missing_ok(&root.join("prepared.json"))?;
                system::unlink_missing_ok(&root.join("prepared.ext4"))?;
            }
            for disk in checked_glob(&work.join("preparations"), "*/vms/*/*.ext4")? {
                system::unlink_missing_ok(&disk)?;
            }
            if !op.operation_id.is_empty() {
                let error = if built { None } else { error.map(Error::serialized_text).transpose()?.map(|raw| raw.get().to_owned()) };
                let trimmed = Trimmed { operation_id: op.operation_id.clone(), built, error };
                kernel::fleet_record::update::<Build, _>(&work, |build| Ok(build.trimmed = Some(trimmed)))?;
            }
            Ok(true)
        })();
        match outcome {
            Ok(done) => Ok(done),
            Err(exc) if exc.is_recoverable() => {
                self.deps.os.stderr(&format!("build workspace trim failed: {}", exc.repr()));
                Ok(false)
            }
            Err(exc) => Err(exc),
        }
    }

    /// Perform quota bookkeeping around a stop; never fails the stop itself.
    pub fn disk_stop(&self, op: &Operation, done: bool) -> Result<()> {
        let workspace = system::lexical(&op.workspace);
        let quotas = &self.deps.quotas;
        if build_work(&workspace) {
            let outcome = if done { quotas.build_stopped(&op.fleet_uid) } else { quotas.build_stopping(&op.fleet_uid) }.map_err(export_error);
            return match outcome {
                Ok(()) => Ok(()),
                Err(exc) if exc.is_recoverable() => {
                    self.deps.os.stderr(&format!("disk quota build {} failed: {}", if done { "release" } else { "headroom" }, exc.repr()));
                    Ok(())
                }
                Err(exc) => Err(exc),
            };
        }
        if node_work(&workspace) {
            return Ok(());
        }
        let outcome = if done { quotas.stopped(&op.fleet_uid) } else { quotas.stopping(&op.fleet_uid) }.map_err(export_error);
        match outcome {
            Ok(()) => Ok(()),
            Err(exc) if exc.is_recoverable() => {
                self.deps.os.stderr(&format!("disk quota {} failed: {}", if done { "release" } else { "headroom" }, exc.repr()));
                Ok(())
            }
            Err(exc) => Err(exc),
        }
    }

    /// Release a disk reservation when a start placed no allocation (e.g. `Capacity`).
    pub fn disk_withdraw(&self, op: &Operation) -> Result<()> {
        let uid = op.fleet_uid.as_str();
        let allocations = self.resources.allocations().map_err(resource_error)?;
        let held = allocations.contains_key(uid);
        if !held {
            self.deps.quotas.withdraw(uid).map_err(export_error)?;
        }
        Ok(())
    }

    /// Ensure guest ownership and writable directory modes on `shared`.
    pub fn own_volume(&self, shared: &Path) -> Result<i64> {
        // The privileged host service runs as root. An unprivileged driver
        // (local tests) cannot change ownership; it still relaxes
        // directory modes so guest writes are not blocked by seeded 0o755 dirs.
        let privileged = self.deps.os.geteuid() == 0;
        let owner = |key, default: u32| -> Result<i128> {
            self.config.get(key).map_or(Ok(i128::from(default)), |value| {
                value.as_number().and_then(serde_json::Number::as_i128)
                    .ok_or_else(|| Error::value(format!("{key} must be an integer within range")))
            })
        };
        let (uid, gid) = (owner("guestUid", GUEST_UID)?, owner("guestGid", GUEST_GID)?);
        let nothing = |_: &Path, _: i128, _: i128, _: bool| -> Result<()> { Ok(()) };
        own_volume(&*self.deps.os, shared, uid, gid, if privileged { None } else { Some(&nothing) }, None, self.tunables.walk_depth_max)
    }

    /// The node's platform document as the vms crate reads it.
    fn platform(&self) -> Result<resources::vms::Platform> {
        Ok(resources::vms::Platform::parse(&self.config)?)
    }

    /// Apply the current VM-domain and separate harness resource hierarchy below
    /// `multiplet-host`'s delegated cgroup; returns how many empty cgroups were removed first.
    pub fn cap_fleet_root(&self) -> Result<i64> {
        if crate::truthy(self.config.get("capacity").map(|v| v.as_object().ok_or_else(|| Error::value("capacity must be an object"))).transpose()?.and_then(|c| c.get("memoryMiB"))) {
            let profile = &self.resources.profile;
            let control: Vec<i64> = profile.control_cpus.iter().map(|cpu| i64::from(*cpu)).collect();
            self.deps.vms.prepare_root(profile.enabled.then_some(control.as_slice()), multiplet_config::get().resources.host_reserve_mib as i64)?;
            // Empty leftovers first, so an idle pool root can be recreated (root_budgets).
            let removed = self.sweep_cgroups()?;
            let nodes = resources::placement::topology(&self.tunables.node_root, &self.tunables.effective_cpus).map_err(resource_error)?;
            self.resources.apply_roots(&self.tunables.cg, &self.tunables.harness_cg, &nodes).map_err(resource_error)?;
            return Ok(removed);
        }
        Ok(0)
    }

    /// Remove empty cgroups left behind by other stops.
    ///
    /// A fleet whose lifecycle lock is held (a start, stop or build running, including the
    /// caller's own) is skipped whole; unregistered groups rely on the sweep's age guard.
    pub fn sweep_cgroups(&self) -> Result<i64> {
        let registry = self.resources.allocations().map_err(resource_error)?;
        let busy = |uid: &str| -> Result<bool> {
            let held = registry.get(uid).map(typed::<Option<Allocation>>).transpose()?.flatten();
            let Some(work) = held.and_then(|held| held.work).filter(|work| !work.is_empty()) else { return Ok(false) };
            let lock = system::lexical(Path::new(&work)).join("runtime/lifecycle.lock");
            let file = match system::open_append(&lock) {
                Ok(file) => file,
                Err(e) if e.is_os() => return Ok(true),
                Err(e) => return Err(e),
            };
            let taken = system::try_flock_file(&file);
            crate::errors::finally(taken.map(|locked| !locked), kernel::fs::release(file).map_err(Into::into))
        };
        let outcome = (|| -> Result<i64> {
            // The fleet groups under the pool root; a busy check that fails keeps every
            // remaining group and is the sweep's error.
            let failure = std::cell::RefCell::new(None);
            let skip = |uid: &str| {
                failure.borrow().is_some()
                    || busy(uid).unwrap_or_else(|error| {
                        *failure.borrow_mut() = Some(error);
                        true
                    })
            };
            let fleets = resources::vms::cgroups::sweep_cgroups(&skip, Some(&self.tunables.cg), multiplet_config::get().vm.cgroup_sweep_age_s, None);
            if let Some(error) = failure.into_inner() {
                return Err(error);
            }
            Ok(fleets? + self.deps.vms.sweep_harness(&busy)?)
        })();
        match outcome {
            Ok(removed) => Ok(removed),
            Err(exc) if exc.is_os() => {
                self.deps.os.stderr(&format!("cgroup sweep failed: {}", exc.repr()));
                Ok(0)
            }
            Err(exc) => Err(exc),
        }
    }

    /// The balloon a VM boots with: its limit above the backed memory grant the resource
    /// manager.
    pub fn boot_balloon(&self, vm: &resources::vms::VmSpec) -> Result<i64> {
        if !vm.contract_current() {
            return Err(Error::control("VM is missing its current resource allocation"));
        }
        let grant = vm.memory_grant_mib.ok_or_else(|| Error::key_str("memoryGrantMiB"))?;
        Ok((vm.memory_limit_mib.unwrap_or(vm.memory_mib) - grant).max(0))
    }

    /// Reserve capacity and a network slot for the fleet, returning its allocation
    /// (placement plan plus host metadata) and leased slot.
    pub fn reserve(&self, uid: &str, spec: &crate::hostops::FleetDocument, work: &Path) -> Result<(Allocation, u8)> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.reserve") {
            let answer = recorder.dispatch(Call { name: "Host.reserve", args: vec![("uid", Arg::Json(uid.into())), ("spec", Arg::Json(Value::Object(spec.spec.clone()))), ("work", Arg::Json(work.to_string_lossy().as_ref().into()))] });
            return typed(&answer?);
        }
        let (os, resources) = (&self.deps.os, &self.resources);
        system::locked(&self.root.join("allocation.lock"))?.with(|| {
            let mut records = resources.allocations().map_err(resource_error)?;
            resources.measure(&mut records, &self.tunables.cg, &self.tunables.harness_cg).map_err(resource_error)?;
            // The fleet's row, unless it holds nothing (an empty row).
            let live: BTreeSet<String> = records.keys().cloned().collect();
            let position = records.keys().position(|key| key == uid).unwrap_or(records.len());
            let mut held = records.shift_remove(uid).filter(|row| row.as_object().is_none_or(|row| !row.is_empty()));
            let previous: Option<Allocation> = held.as_ref().map(typed).transpose()?;
            if let (Some(row), Some(previous)) = (&mut held, &previous) {
                // Registry reservations survive failed harness reconciliation.
                // Fence exact placement replay with current process identities;
                // a stale/cold reservation must be admitted against free RAM.
                let mut live = Vec::new();
                for vm in previous.vms.iter().flatten() {
                    if os.alive(resources::vms::record::read(work, &vm.id)?.process.as_ref()) {
                        live.push(vm.id.clone());
                    }
                }
                row["liveVmIds"] = live.into();
            }
            let all_other: Vec<_> = records.values().cloned().collect();
            let spec_vms = spec.spec.get("vms").ok_or_else(|| Error::key_str("vms"))?;
            let rules = network::ports::policy(&self.config)?; // a malformed publish policy fails here
            let network_vms: Vec<network::policy::Vm> = typed(spec_vms)?;
            let port_claims = records.values().map(typed).collect::<Result<Vec<_>>>()?;
            self.deps.network.reserve_ports(&network_vms, &port_claims, held.as_ref().map(typed).transpose()?.as_ref(), &rules, uid, &live)?;
            let nodes = resources::placement::topology(&self.tunables.node_root, &self.tunables.effective_cpus).map_err(resource_error)?;
            if !resources.profile.enabled {
                return Err(Error::control("native execution requires resourceContract configuration"));
            }
            let pools = resources.profile.pools(&nodes).map_err(resource_error)?;
            let available = crate::memreclaim::meminfo_available_mib(&resources.host.meminfo).map_err(reclaim_error)?;
            let retiring = match &held {
                Some(row) => resources::observe::alive_retiring(row, &network_vms.iter().map(|vm| vm.id.clone()).collect::<Vec<_>>()).map_err(resource_error)?,
                None => Vec::new(),
            };
            let mut overlap = Value::Object(spec.spec.clone());
            let joined = overlap.get_mut("vms").and_then(Value::as_array_mut).ok_or_else(|| Error::type_error("vms must be a list"))?;
            joined.extend(retiring.iter().cloned());
            // placement.plan is the one physical check (host_room). Logical burst
            // credit is not a physical handoff: when the fleet fits only once other
            // fleets' burst above their guarantees is taken back, ask the reclaimer
            // for exactly that much more MemAvailable. A fleet that does not fit
            // even then asks nothing: reclaim cannot help it, and a standing demand
            // would fence every burst on the node while it waits.
            // The harness's measured memory is read as an argument of placement.plan: inside the try.
            let planned = (|| {
                let measured = harness::harness::measured_mib(work).map_err(crate::runtime::harness_error)?;
                // The recorded harness reservation, unless the measured memory is larger.
                let minimum = match previous.as_ref().and_then(|previous| previous.harness_memory_mib.as_ref()) {
                    Some(recorded) if recorded.as_f64() >= Some(measured as f64) => kernel::lenient::whole(recorded)
                        .ok_or_else(|| Error::type_error(format!("expected an integer, found {recorded}")))?,
                    _ => measured,
                };
                resources::placement::plan(&overlap, &self.config, &nodes, &pools, &all_other, held.as_ref(), Some(available), minimum).map_err(resource_error)
            })();
            let mut plan = match planned {
                Ok(plan) => plan,
                Err(exc) if exc.is_awaiting_reclaim() => {
                    let publish = (|| {
                        let mib = exc.attrs.get("mib").and_then(Value::as_f64).ok_or_else(|| Error::type_error("expected a finite number"))?;
                        resources.demand_reclaim(uid, available + mib).map_err(resource_error)
                    })();
                    return crate::errors::finally(Err(exc), publish);
                }
                Err(exc) if exc.kind() == Kind::Capacity => {
                    return crate::errors::finally(Err(exc), resources.ledger.clear_demand(uid).map_err(resource_error));
                }
                Err(exc) => return Err(exc),
            };
            resources.ledger.clear_demand(uid).map_err(resource_error)?;
            // Retained live VMs keep their enforcement handles/grants. Compilation
            // only assigns paths to newly created VMs on an opted-in host profile.
            resources.compile(uid, &mut plan, &records, &nodes).map_err(resource_error)?;
            // Validate the placement output as consumed at this boundary
            // (reserve reads resources/cpuByNode/memoryByNode/vms below, and
            // write_registry consumes plan["vms"]). This only pins the shape
            // the driver depends on, failing fast on a malformed plan.
            let mut record = typed::<Allocation>(&plan)?;
            validate_allocation(&record)?;
            let retired_ids = retiring.iter().map(|vm| vm.get("id").and_then(Value::as_str).ok_or_else(|| Error::value("missing retiring VM id"))).collect::<Result<BTreeSet<_>>>()?;
            let (retired, kept) = record.vms.take().unwrap_or_default().into_iter().partition(|vm| retired_ids.contains(vm.id.as_str()));
            (record.retiring_vms, record.vms) = (Some(retired), Some(kept));
            // The slot: the fleet's own when no other fleet's network section leases it, else a
            // free one, its addresses moved there (network::record::lease: the sections are the
            // only holders of a lease). Guest IPs come from boot arguments and /fleet is rewritten
            // on start, so a move is safe.
            let fleet = uid;
            let control_root = Self::configured_path(&self.config, "controlRoot")?;
            let (slot, existing) = network::record::lease(&control_root, work, fleet, LEASE_SLOTS.map(|n| n as i64))?;
            let mut map = network::network::address_map(fleet, slot, &network_vms, Some(&existing))?;
            let settings = spec::fleet::network_of(&overlap);
            network::network::apply_network(&mut map, crate::truthy(settings.get("peerNetwork")), !spec::fleet::private_volumes(&overlap).is_empty());
            let generation = previous.and_then(|previous| previous.resource_generation).unwrap_or(0);
            record.resource_contract = Some(1);
            record.harness_cpu.get_or_insert(0.into());
            record.resource_generation = Some(generation.checked_add(1).ok_or_else(|| Error::value("resourceGeneration is out of range"))?);
            record.enforcement_state = Some("reserved".into());
            record.work = Some(system::lexical(work).to_string_lossy().into_owned());
            record.at = Some(self.deps.os.time());
            let row = untyped(&record)?;
            let mut placed = typed::<resources::placement::Plan>(&plan)?;
            placed.vms.retain(|vm| !retired_ids.contains(vm.id.as_str()));
            placed.resource_contract = record.resource_contract;
            placed.harness_cpu.get_or_insert(0.0);
            records.shift_insert(position, uid.to_owned(), row);
            self.effect(work, "grow", || {
                kernel::fleet_record::update::<Placement, _>(work, |held| Ok(held.plan = Some(placed)))?;
                resources.replace(&records).map_err(resource_error)?;
                Ok(network::record::hold(work, fleet, slot, map)?)
            })?;
            Ok((record, slot))
        })
    }

    /// Drop a fleet reservation. When `keep_slot` is true, keeps an empty slot-only
    /// reservation (and published port claims) until network teardown finishes.
    pub fn release(&self, uid: &str, keep_slot: bool) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.release") {
            let answer = recorder.dispatch(Call { name: "Host.release", args: vec![("uid", Arg::Json(uid.into())), ("keep_slot", Arg::Json(keep_slot.into()))] });
            return answer.map(|_| ());
        }
        let resources = &self.resources;
        system::locked(&self.root.join("allocation.lock"))?.with(|| {
            resources.retire(uid, None).map_err(resource_error)?;
            let mut records = resources.allocations().map_err(resource_error)?;
            // The fleet's row, unless it held nothing (an empty row).
            let previous = records.shift_remove(uid).map(|row| typed::<Allocation>(&row)).transpose()?.filter(|held| *held != Allocation::default());
            if let Some(previous) = previous.as_ref().filter(|_| keep_slot) {
                // Published ports stay claimed while their DNAT rules exist; if dropped
                // with the VMs, another fleet could claim a port and its rule would sit
                // behind this fleet's, black-holed. A retried stop finds this entry
                // with no VMs and preserves the claim until the rules are removed.
                let vms = previous.vms.iter().flatten().map(|vm| {
                    let network = vm.rest.get("network").map(typed::<Option<_>>).transpose()?.flatten().unwrap_or_default();
                    Ok(network::policy::Vm { id: vm.id.clone(), network, fleet_api: Vec::new() })
                }).collect::<Result<Vec<_>>>()?;
                let ports = network::ports::bindings(&vms).map(|(_, port)| untyped(port)).collect::<Result<Vec<_>>>()?;
                let ports = if ports.is_empty() { previous.rest.get("ports").cloned().unwrap_or_else(|| Value::Array(Vec::new())) } else { Value::Array(ports) };
                let empty = serde_json::json!({});
                let rest = [("resources", serde_json::json!({"cpu": 0, "memoryMiB": 0, "vms": 0})), ("cpuByNode", empty.clone()), ("memoryByNode", empty), ("ports", ports), ("networkPending", Value::Bool(true))];
                let claim = Allocation { vms: Some(Vec::new()), work: previous.work.clone(), at: Some(self.deps.os.time()), rest: rest.into_iter().map(|(key, value)| (key.to_owned(), value)).collect(), ..Default::default() };
                records.insert(uid.to_owned(), untyped(&claim)?);
            }
            resources.replace(&records).map_err(resource_error)?;
            if let Some(work) = previous.and_then(|previous| previous.work) {
                kernel::fleet_record::update::<Placement, _>(Path::new(&work), |held| Ok(held.plan = None))?;
            }
            resources.ledger.drop_grants(uid, None).map_err(resource_error)
        })
    }

    /// At the host service's start, the one place a crash between the ledger and a record is
    /// healed: every record's placement becomes exactly its ledger row's (none without a row).
    pub fn convert_earlier_records(&self) -> Result<()> {
        let control = Self::configured_path(&self.config, "controlRoot")?;
        system::locked(&self.root.join("allocation.lock"))?.with(|| {
            let records = control.join(kernel::fleet_record::HOME);
            let mut plans = BTreeMap::new();
            for path in checked_glob(&records, "*/fleet.json")?.chain(checked_glob(&records, "*/preparations/*/fleet.json")?) {
                let Some(home) = path.parent() else { continue };
                plans.insert(home.to_path_buf(), (control.join("projects").join(home.strip_prefix(&records).unwrap_or(home)), None));
            }
            for row in self.resources.allocations().map_err(resource_error)?.values() {
                let Some(work) = row.get("work").and_then(Value::as_str).map(PathBuf::from) else { continue };
                // A build's slot-only reservation (networkPending) places nothing.
                let plan = if row.get("networkPending").is_some() { None } else { Some(typed(row)?) };
                plans.insert(kernel::fleet_record::home(&work)?, (work, plan));
            }
            for (work, plan) in plans.into_values() {
                kernel::fleet_record::update::<Placement, _>(&work, |held| Ok(held.plan = plan))?;
            }
            Ok(())
        })
    }

    /// Start the connection collector for the fleet's `/16` subnet if not already alive.
    pub fn logger(&self, uid: &str, work: &Path, slot: u8) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.logger") {
            let answer = recorder.dispatch(Call { name: "Host.logger", args: vec![("uid", Arg::Json(uid.into())), ("work", Arg::Json(work.to_string_lossy().as_ref().into())), ("slot", Arg::Json(slot.into()))] });
            return answer.map(|_| ());
        }
        let _ = uid;
        let os = &self.deps.os;
        let path = work.join("network");
        system::mkdir_exist_ok(&path)?;
        let identity = read_identity(&path.join("collector-process.json"))?;
        if os.alive(identity.as_ref()) {
            return Ok(());
        }
        if os.which("conntrack").is_none() {
            return Err(Error::control("conntrack must be installed for connection capture"));
        }
        let log = path.join("collector.log");
        let error = system::open_append(&log)?;
        // conntrack's timestamped text, one event per line, with the node's own addresses
        // replaced, written to connections.log in rotating segments (via connection_log,
        // which becomes the conntrack process recorded here).
        let spawned = (|| {
            let group = self.deps.vms.services_group(&self.platform()?)?;
            let mut argv: Vec<std::ffi::OsString> = Vec::new();
            if let Some(group) = group {
                argv.extend(os.launcher().into_iter().map(std::ffi::OsString::from));
                argv.push(system::lexical(&group).into_os_string());
            }
            argv.extend(os.connection_log().into_iter().map(std::ffi::OsString::from));
            argv.push(format!("10.{slot}.0.0/16").into());
            argv.push(path.join("connections.log").into_os_string());
            os.popen(&argv, None, &error)
        })();
        let process = crate::errors::finally(spawned, system::close_fd(std::os::fd::IntoRawFd::into_raw_fd(error)))?;
        let identity = os.process_identity(i64::from(process.pid()));
        Ok(kernel::fs::atomic_json(&path.join("collector-process.json"), &identity)?)
    }

    /// Build every image in the spec that is not yet prepared, running each image's setup
    /// script inside its own temporary VM.
    pub fn prepare(&self, op: &Operation) -> Result<Answer> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.prepare") {
            let answer = recorder.dispatch(Call { name: "Host.prepare", args: vec![("request", Arg::Json(untyped(op)?))] });
            return answer.and_then(|answer| typed(&answer));
        }
        let (os, vms) = (&self.deps.os, &self.deps.vms);
        let work = system::lexical(&op.workspace);
        let uid = op.fleet_uid.as_str();
        let fleet = fleet_of(op)?;
        // The build op carries the build-VM sizing (16+ vCPU, ~32 GB). It is
        // independent of the fleet's worker VMs and exists only to produce the image
        // fast, then is released.
        let Lifecycle::Build(payload) = &op.operation else { return Err(Error::control("not a build operation")) };
        let sizing = payload.sizing.as_ref().ok_or_else(|| Error::key_str("sizing"))?;
        let setup_vcpu = sizing.vcpu.unwrap_or_else(|| match sizing.rest.get("cpuLimit") {
            Some(limit) => limit.as_f64().map_or(1, |n| (n.ceil() as i64).max(1)),
            None => sizing.cpu_quota.map_or(1, |n| ((n as f64).ceil() as i64).max(1)),
        });
        self.deps.images.keys(&work).map_err(export_error)?;
        for (name, img) in &fleet.images {
            let image_dir = system::lexical(&work.join("images").join(name));
            let metadata = image_dir.join("prepared.json");
            if system::exists(&metadata) {
                // Its setup is published; finish a cleanup an earlier attempt left.
                let prep = system::lexical(&work.join("preparations").join(name));
                let owner = setup_uid(uid, name);
                if self.resources.allocations().map_err(resource_error)?.contains_key(&owner) {
                    let mut again = op.clone();
                    again.workspace = system::lexical(&prep);
                    again.fleet_uid = owner;
                    self.stop(&again)?;
                }
                continue;
            }
            let image = self.deps.images.base_copy(&work, name, &self.config, img.size_mib()).map_err(export_error)?;
            let img_setup = match img {
                spec::normalized::ImageSpec::Build { setup, .. } => setup.as_ref(),
                spec::normalized::ImageSpec::Prebuilt { .. } => None,
            };
            if img_setup.is_none() {
                let record = Prepared { base: "golden", setup: None, setup_executed: false, started: None, finished: self.deps.os.time() };
                system::atomic_json(&metadata, &untyped(&record)?)?;
                continue;
            }
            // base_copy does not bake a key, so the build image is
            // key-free. The setup VM is reached over ssh, so inject this fleet's
            // key into the build image before the setup VM clones+boots it. The
            // setup VM then strips its authorized_keys before poweroff (below),
            // so the published bytes stay fleet-independent; driver.build applies
            // this fleet's key to the per-fleet copy again after publishing.
            self.deps.images.authorize(&image, &work.join("keys/id_ed25519.pub")).map_err(export_error)?;
            let prep = system::lexical(&work.join("preparations").join(name));
            system::mkdir_p(&prep)?;
            // The build's seeds (the fleet's seeded volumes whose mount the setup
            // names), each its dataset version, read-only at
            // its mount, so setup.sh can install artifacts shipped in a seed.
            let seeds = volume_exports(&work, &Layout::of(&op.spec.spec)?, self.config.get("controlRoot").and_then(Value::as_str).map(Path::new))?;
            let mut versions = Vec::new();
            for v in &seeds {
                versions.push(PathBuf::from(&v.path));
            }
            self.export_images(uid, &work, &[], &versions)?;
            let keys = prep.join("keys");
            if !system::exists(&keys) {
                let target = work.join("keys");
                std::os::unix::fs::symlink(&target, &keys).map_err(|e| {
                    let mut error = Error::io(e, Some(&target));
                    error.filename2 = Some(system::path_str(&keys).into());
                    error
                })?;
            }
            let vm = serde_json::json!({
                "id": "setup", "image": name, "vcpu": setup_vcpu,
                "cpuQuota": sizing.cpu_quota.ok_or_else(|| Error::key_str("cpuQuota"))?,
                "memoryMiB": sizing.memory_mib.ok_or_else(|| Error::key_str("memoryMiB"))?,
                "network": {"internet": true, "capture": "connections"}
            });
            let prep_spec = crate::hostops::FleetDocument {
                spec: [("vms".into(), Value::Array(vec![vm.clone()])), ("agents".into(), Value::Array(Vec::new()))].into_iter().collect(),
                ..Default::default()
            };
            let prep_uid = setup_uid(uid, name);
            let (plan, slot) = self.reserve(&prep_uid, &prep_spec, &prep)?;
            let addresses = network::record::read(&prep)?.addresses;
            let key = prep.join("keys/id_ed25519");
            let known_hosts = prep.join("keys/known_hosts");
            let body = (|| -> Result<()> {
                let address = vm_address(&addresses, "setup")?;
                self.cap_fleet_root()?;
                self.effect(&work, "grow", || resources::vms::cgroups::cgroups(&prep_uid, &resources::vms::cgroups::Placement { resource_contract: plan.resource_contract, ..Default::default() }).map(drop).map_err(vms_error))?;
                self.deps.network.setup(&prep_uid, &prep, &[typed(&vm)?], None)?;
                self.deps.nfs.serve(&prep_uid, &prep, u32::from(slot), &export_request(vec!["setup".to_owned()], &addresses, seeds.clone())?, &self.config, None)?;
                self.logger(&prep_uid, &prep, slot)?;
                let disk = prep.join("vms/setup/root.ext4");
                // Restart failed setup from the golden derivative, never half-applied.
                if system::exists(&disk) && !os.alive(resources::vms::record::read(&prep, "setup")?.process.as_ref()) {
                    std::fs::remove_file(&disk).map_err(|e| Error::io(e, Some(&disk)))?;
                }
                // Its disk becomes the image (renamed into place below): never an overlay.
                let first = plan.vms.iter().flatten().next().ok_or_else(|| Error::index("placement plan contains no VMs"))?;
                let placed: resources::vms::VmSpec = launch_spec(first)?;
                vms.start(&prep_uid, &prep, &placed, address, &self.platform()?, &image, None, None, Some("clone"), self.permission().as_ref())?;
                vms.ready(&prep, &typed(&vm)?, address)?;
                vms.settle_cpu(&prep_uid, &placed)?;
                let script = system::read_text(&system::lexical(&work.join("inputs").join(name)).join("setup.sh"))?;
                let started = self.deps.os.time();
                // setup.sh runs detached in the guest (run_setup); its merged
                // stdout/stderr is persisted to setup.log whether or not it
                // succeeded, and a failure raises with that transcript's tail.
                let permission = self.permission();
                let ssh = |command: &str, timeout: i64| -> Result<String> {
                    vms.ssh(address, &key, &known_hosts, command, timeout as f64, None, permission.as_ref(), permission.as_ref().map(|_| "setup"))
                };
                let vm_alive = || -> Result<bool> { Ok(os.alive(resources::vms::record::read(&prep, "setup")?.process.as_ref())) };
                let deadline = match sizing.rest.get("setupTimeoutS") {
                    Some(value) => value.as_f64().filter(|t| t.is_finite()).ok_or_else(|| Error::value("setupTimeoutS must be a finite number"))?,
                    None => SETUP_DEADLINE_S as f64,
                };
                let (rc, output) = run_setup(&ssh, &script, &vm_alive, deadline, self.tunables.setup_poll_s, &|| os.setup_monotonic(), &|s| os.setup_sleep(s))?;
                let log = image_dir.join("setup.log");
                system::write_text(&log, &output)?;
                if rc != 0 {
                    let tail = setup_tail(&output);
                    return Err(Error::control(format!("setup.sh for image {name} failed (see {name}/setup.log); last output:\n{tail}")));
                }
                // sshd may re-exec and reload its host key for each connection.
                // Delete clone-specific keys and power off in this same SSH session.
                // Also remove the agent's authorized_keys so the image
                // we publish to the shared store is fleet-INDEPENDENT -- the key
                // injected above was only to reach this setup VM. Removing it mid
                // session is safe (sshd checked it at auth time); the consuming
                // fleet's key is re-applied to its own per-fleet copy later.
                let finished = vms.ssh(
                    address,
                    &key,
                    &known_hosts,
                    "sudo rm -f /etc/ssh/ssh_host_* /home/agent/.ssh/authorized_keys; sync; echo MULTIPLET_SYNCED; sudo -n systemctl poweroff",
                    20.0,
                    Some(false),
                    None,
                    None,
                )?;
                // The image's final sync+poweroff was just issued over the
                // same SSH session above, so this stop only needs to reap the
                // VMM -- no second flush.
                vms.stop(&prep, "setup", address, Some("kill"), None)?;
                if !finished.contains("MULTIPLET_SYNCED") {
                    return Err(Error::control("prepared image did not confirm final sync"));
                }
                // The setup VM is gone, so its disk is final. Publish it before
                // cleanup: a cleanup that must wait (a retiring cgroup) is
                // retried alone, never by running setup again. The jailed setup
                // VMM owned its disk; as an image it is root's again.
                resources::vms::jail::disown(&disk, &self.platform()?)?;
                std::fs::rename(&disk, &image).map_err(|e| {
                    let mut error = Error::io(e, Some(&disk));
                    error.filename2 = Some(system::path_str(&image).into());
                    error
                })?;
                let raw_setup = op.spec.spec.get("images").and_then(|i| i.get(name)).and_then(|img| img.get("setup"));
                let record = Prepared { base: "golden", setup: raw_setup, setup_executed: true, started: Some(started), finished: self.deps.os.time() };
                system::atomic_json(&metadata, &untyped(&record)?)
            })();
            // Cleanup failure retains ownership. A timeout or revoked
            // grant is not evidence that the VM's reservation is free.
            let mut torn_down = false;
            let mut retired = false;
            let cleanup = (|| -> Result<()> {
                vms.stop(&prep, "setup", vm_address(&addresses, "setup")?, None, None)?;
                // The file server (its unmounts) before the VM's groups go: an
                // unmount right after a memory cgroup's removal waits for the
                // kernel to move that group's inodes (unmount drain).
                self.deps.nfs.stop(&prep_uid, &prep)?;
                vms.remove_fleet_cgroup(&prep_uid)?;
                retired = true;
                self.deps.network.teardown(&prep_uid, &prep, None)?;
                torn_down = true;
                self.stop_logger(&prep)
            })();
            let result = crate::errors::finally(body, cleanup);
            if retired {
                crate::errors::finally(result, self.release(&prep_uid, !torn_down))?;
            } else {
                result?;
            }
        }
        Ok(Answer { status: AnswerStatus::Stopped, ..Default::default() })
    }

    /// Execute the `build` lifecycle on the host.
    ///
    /// The build payload carries `tags` (image name -> content tag), `build` (names absent
    /// from the store that must be rebuilt), and `sizing` (the build VM dimensions). Reused
    /// tags are reflinked out of the store into the workspace and marked prepared so
    /// `prepare` skips them; absent tags run setup on the build VM and publish their results
    /// back into the content-addressed store.
    pub fn build(&self, op: &Operation) -> Result<Answer> {
        let Lifecycle::Build(payload) = &op.operation else { return Err(Error::control("not a build operation")) };
        let tags = &payload.tags;
        let mut rebuild: Vec<&str> = Vec::new(); // set(payload.build), in its order
        payload.build.iter().for_each(|name| if !rebuild.contains(&name.as_str()) { rebuild.push(name) });
        let work = system::lexical(&op.workspace);
        let active = Some(op.operation_id.as_str()).filter(|id| !id.is_empty());
        if let Some(operation) = active {
            let prior = kernel::fleet_record::read::<Build>(&work)?.operation_id;
            if let Some(previous) = prior.filter(|id| id != operation) {
                self.cleanup_build(op, Some(&previous))?;
            }
            kernel::fleet_record::update::<Build, _>(&work, |build| Ok(build.operation_id = Some(operation.to_owned())))?;
        }
        let store_root = system::resolve(&Self::configured_path(&self.config, "controlRoot")?)?.join("image-store");
        let trimmed = if active.is_some() && build_work(&work) { kernel::fleet_record::read::<Build>(&work)?.trimmed } else { None };
        if let Some(trimmed) = trimmed.filter(|record| active == Some(record.operation_id.as_str())) {
            // This operation ended already and its workspace was trimmed (trim_build):
            // run again (the controller stopped before it recorded the result), it
            // answers as it did. Its seed is no longer staged, so it must not set up.
            if !trimmed.built {
                let error = trimmed.error.map(|raw| serde_json::from_str(&raw).map_err(kernel::Error::from)).transpose()?
                    .filter(|v| crate::truthy(Some(v))).unwrap_or_else(|| "this image build attempt failed".into());
                return Err(Error::with_args("ControlError", vec![error]));
            }
            let mut stored = true;
            for tag in tags.values() {
                if !system::exists(&system::lexical(&store_root.join(tag)).join("root.ext4")) {
                    stored = false;
                    break;
                }
            }
            if stored {
                return Ok(Answer { status: AnswerStatus::Stopped, retirement_verified: Some(true), ..Default::default() });
            }
            return Err(Error::control("this image build attempt's image is no longer in the image store; submit it again"));
        }
        let operation = op.operation_id.as_str();
        let timing_path = work.join("runtime/lifecycle").join(format!("{operation}-build.json"));
        let mut timing = OperationTiming::enter(&*self.deps.os, timing_path, operation, "build")?;
        let outcome = (|| -> Result<Answer> {
            timing.stage("reuse", |_| {
                for (name, tag) in tags {
                    if !rebuild.contains(&name.as_str()) {
                        // Reuse: no VM, just a CoW reflink of the already-built image.
                        self.deps.images.reuse_from_store(&work, name, &system::lexical(&store_root.join(tag))).map_err(export_error)?;
                    }
                }
                Ok(())
            })?;
            let result = timing.stage("setup", |_| self.prepare(op))?;
            timing.stage("publish", |_| {
                for name in &rebuild {
                    // Publish the fleet-INDEPENDENT bytes FIRST (prepare left the
                    // per-fleet copy key-free: base_copy bakes no key and the setup VM strips
                    // its authorized_keys), so the stored tag's bytes equal the hash. THEN
                    // apply the building fleet's own key to its per-fleet copy -- the same
                    // discipline reuse_from_store uses for the reuse path. The net invariant:
                    // image-store/<tag>/root.ext4 never holds a fleet key; every per-fleet
                    // prepared.ext4 does, and per-VM reflink clones inherit it from there.
                    self.deps.images.publish_to_store(&work, name, &system::lexical(&store_root.join(tags.get(*name).ok_or_else(|| Error::key_str(name))?))).map_err(export_error)?;
                    self.deps.images.authorize(&system::lexical(&work.join("images").join(name)).join("prepared.ext4"), &work.join("keys/id_ed25519.pub")).map_err(export_error)?;
                }
                Ok(())
            })?;
            Ok(result)
        })();
        let mut answer = timing.exit(outcome)?;
        if op.permission.is_some() {
            self.metered(&work, meter::execution_meter::Update { running: Some(false), permission: op.permission.clone(), ..Default::default() })?;
            self.build_retirement(op, None)?;
        }
        answer.retirement_verified = Some(true);
        Ok(answer)
    }

    /// Record the retired build operation id on the workspace build record.
    fn build_retirement(&self, op: &Operation, retired: Option<&str>) -> Result<()> {
        let work = system::lexical(&op.workspace);
        let retired = retired.unwrap_or(&op.operation_id).to_owned();
        Ok(kernel::fleet_record::update::<Build, _>(&work, |build| Ok(build.retired = Some(retired)))?)
    }

    /// Retire every owned setup incarnation, retaining any allocations whose teardown failed.
    pub fn cleanup_build(&self, op: &Operation, retired: Option<&str>) -> Result<()> {
        let work = system::lexical(&op.workspace);
        let mut preparations: Vec<_> = checked_glob(&work.join("preparations"), "*")?.collect();
        preparations.sort_by_cached_key(|path| system::path_str(path));
        for prep in preparations {
            let prep_uid = setup_uid(op.fleet_uid.as_str(), &prep.file_name().unwrap().to_string_lossy());
            if let Some(record) = self.resources.allocations().map_err(resource_error)?.get(&prep_uid).filter(|row| crate::truthy(Some(row))) {
                if record.get("work").and_then(Value::as_str) != Some(&system::path_str(&system::lexical(&prep))) {
                    return Err(Error::control("build cleanup allocation belongs to another workspace"));
                }
            }
            let mut again = op.clone();
            again.workspace = system::lexical(&prep);
            again.fleet_uid = prep_uid;
            self.stop(&again)?;
        }
        self.metered(&work, meter::execution_meter::Update { running: Some(false), ..Default::default() })?;
        self.build_retirement(op, retired)
    }

    /// Start the per-fleet intercepting egress proxy when policy requires it (any VM with
    /// internet and `capture: proxy`, or any WireGuard exit). No-op for offline or
    /// connection-audit-only fleets.
    pub fn proxy_start(&self, uid: &str, work: &Path, slot: u8, vms: &[network::policy::Vm]) -> Result<()> {
        let os = &self.deps.os;
        let proxied = vms.iter().any(|vm| vm.network.uses_proxy());
        // A WireGuard fleet (its VMs have exits) always runs its proxy: its internet VMs' only
        // way out is the proxy's relay and resolver (network::wireguard).
        let network = network::record::read(work)?;
        if !proxied && !network.addresses.values().any(|a| a.exit.is_some()) {
            return Ok(());
        }
        let path = work.join("network");
        system::mkdir_exist_ok(&path)?;
        // Each VM's allowlist and content capture, keyed by its address. Rewritten
        // on every start and resize; the running proxy rereads it.
        let policy_path = path.join(POLICY_FILE);
        let policy = network::egress::proxy_policy(vms, &network.addresses, &network.tunnels)?;
        network::egress::write_policy(&policy_path, &policy)?;
        let identity = read_identity(&path.join("proxy-process.json"))?;
        if os.alive(identity.as_ref()) && network::egress::needs_policy(vms) {
            let features = system::read(&path.join(FEATURES_FILE))?.filter(|row| crate::truthy(Some(row)));
            let pid = features.as_ref().and_then(|row| row.get("pid")).and_then(Value::as_i64);
            if pid != identity.as_ref().map(|i| i.pid) {
                return Err(Error::control(
                    "this fleet's egress proxy predates per-VM egress policies (allowlists, per-VM content capture); stop and resume the fleet to restart it before adding such VMs",
                ));
            }
        }
        let confdir = path.join("proxy-ca");
        if proxied {
            // Guests get its certificate from egress_ca; agent-boot installs it into the
            // trust store so the proxy can terminate TLS. Never mint a CA for fleets that
            // did not opt into HTTPS interception (e.g. WireGuard relay-only fleets, US-19).
            network::egress::generate_native_ca(&confdir)?;
        }
        if os.alive(identity.as_ref()) {
            return Ok(());
        }
        let capture_content = vms.iter().filter(|vm| vm.network.uses_proxy()).any(|vm| vm.network.capture_content);
        let port = network::egress::proxy_port(i64::from(slot))?;
        let source_ip = network::egress::egress_source_ip();
        let group = self.deps.vms.services_group(&self.platform()?)?;
        let start = crate::seam::ProxyStart {
            confdir: &confdir,
            port,
            record_dir: &path.join(EGRESS_DIR),
            fleet: uid,
            capture_content,
            log_path: &path.join("proxy.log"),
            source_ip: source_ip.as_deref(),
            policy: &policy_path,
            group: group.as_deref(),
            skip_ca: !proxied,
        };
        let pid = self.deps.egress.start_proxy(&start)?;
        let Some(identity) = os.process_identity(pid) else {
            let message = format!("egress proxy exited at launch; see {}", system::lexical(&path.join("proxy.log")).display()).into();
            return Err(Error::with_args("ControlError", vec![message]));
        };
        #[derive(serde::Serialize)]
        struct ProxyFeatures {
            pid: i64,
            #[serde(rename = "egressPolicy")]
            egress_policy: u8,
        }
        kernel::fs::atomic_json(&path.join(FEATURES_FILE), &ProxyFeatures { pid, egress_policy: 1 })?;
        Ok(kernel::fs::atomic_json(&path.join("proxy-process.json"), &identity)?)
    }

    /// The loop proxy_stop and stop_logger share: SIGTERM, then SIGKILL, each waited for.
    fn terminate(&self, identity: &Identity, waits: [(i32, f64); 2], still_alive: &str) -> Result<()> {
        let os = &self.deps.os;
        for (signum, timeout) in waits {
            if !os.alive(Some(identity)) {
                break;
            }
            if !os.signal_owned(identity, signum)? {
                break;
            }
            let deadline = os.monotonic() + timeout;
            while os.alive(Some(identity)) && os.monotonic() < deadline {
                os.sleep(0.1);
            }
        }
        if os.alive(Some(identity)) {
            return Err(Error::control(still_alive));
        }
        match os.waitpid_nohang(identity.pid) {
            Ok(()) => Ok(()),
            Err(e) if e.errno == Some(libc::ECHILD) || e.class == "NoChildProcess" => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Probe a running fleet's WireGuard tunnels on each observation and replace dead ones
    /// (including tunnels reported failing in `network/egress/wireguard-suspect`), recording
    /// updated exits and refreshing the egress proxy policy. Returns the report for the
    /// fleet's `network.wireguard` event, or `None` when nothing changed.
    pub fn wireguard_repair(&self, uid: &str, work: &Path, doc: &crate::hostops::FleetDocument) -> Result<Option<network::wireguard::Report>> {
        if !network::record::read(work)?.checked() {
            return Ok(None);
        }
        let vms = fleet_vms(doc)?;
        let reports = work.join("network").join(EGRESS_DIR);
        let suspects = network::wireguard::suspects(&reports);
        // Not under a lifecycle permission: the observation holds none; the section follows
        // the kernel at once (network::record::repair).
        let repaired = network::record::repair(work, uid, &vms, &suspects, kernel::clock::wall_time())?;
        let Some(assigned) = repaired else {
            network::wireguard::clear_suspects(&reports, &suspects);
            return Ok(None);
        };
        let policy_path = work.join("network").join(POLICY_FILE);
        if policy_path.exists() {
            // Rewritten even when unchanged: the proxy forgets its suspects when it rereads.
            network::egress::write_policy(&policy_path, &network::egress::proxy_policy(&vms, &assigned.addresses, &assigned.tunnels)?)?;
        }
        network::wireguard::clear_suspects(&reports, &suspects);
        Ok(assigned.report)
    }

    /// The observation's tunnel check (`wireguard_repair`), whose failure never fails the
    /// observation: a failure is reported once (`error`), again only when its text changes,
    /// and its end once (`recovered`); the last one is kept as the network section's
    /// `wireguard_error`. Adds a changed report to the observation.
    pub fn wireguard_check(&self, uid: &str, work: &Path, doc: &crate::hostops::FleetDocument, observation: &mut crate::hostops::Observation) {
        let previous = network::record::read(work).ok().and_then(|n| n.wireguard_error);
        let remember = |error: Option<&str>| {
            if let Err(exc) = network::record::update(work, |n| Ok(n.wireguard_error = error.map(str::to_owned))) {
                self.deps.os.stderr(&format!("wireguard egress: check state not recorded: {exc}"));
            }
        };
        let value = match self.wireguard_repair(uid, work, doc) {
            // Held (most tunnels failed at once): reported once, like an error.
            Ok(Some(report)) if report.held => {
                let error = report.error.as_deref().unwrap_or("held");
                if previous.as_deref() == Some(error) { return; }
                remember(Some(error));
                serde_json::json!(report)
            }
            Ok(report) => {
                if previous.is_some() { remember(None); }
                match report {
                    Some(report) => {
                        let mut value = serde_json::json!(report);
                        if let Some(recovered) = previous { value["recovered"] = recovered.into(); }
                        value
                    }
                    None => {
                        let Some(recovered) = previous else { return };
                        serde_json::json!({"running": true, "recovered": recovered})
                    }
                }
            }
            Err(exc) => {
                let error = format!("tunnel check failed: {exc}");
                if previous.as_deref() == Some(error.as_str()) {
                    return;
                }
                self.deps.os.stderr(&format!("wireguard egress repair failed: {}", exc.repr()));
                remember(Some(&error));
                serde_json::json!({"running": true, "error": error})
            }
        };
        observation.rest.insert("wireguard".into(), value);
    }

    /// Stop the fleet's egress proxy process if it is still running.
    pub fn proxy_stop(&self, work: &Path) -> Result<()> {
        let identity = read_identity(&work.join("network/proxy-process.json"))?;
        if !self.deps.os.alive(identity.as_ref()) {
            return Ok(());
        }
        identity.map_or(Ok(()), |identity| self.terminate(&identity, [(libc::SIGTERM, 5.0), (libc::SIGKILL, 3.0)], "egress proxy is still alive after SIGKILL; retain the allocation and inspect host cleanup"))
    }

    /// Stop the fleet's connection collector process if it is still running.
    pub fn stop_logger(&self, work: &Path) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.stop_logger") {
            let answer = recorder.dispatch(Call { name: "Host.stop_logger", args: vec![("work", Arg::Json(work.to_string_lossy().as_ref().into()))] });
            return answer.map(|_| ());
        }
        let identity = read_identity(&work.join("network/collector-process.json"))?;
        if !self.deps.os.alive(identity.as_ref()) {
            return Ok(());
        }
        identity.map_or(Ok(()), |identity| self.terminate(&identity, [(libc::SIGTERM, 3.0), (libc::SIGKILL, 3.0)], "connection collector is still alive after SIGKILL; retain the allocation and inspect host cleanup"))
    }

    /// Reserve, network, and boot every VM of `spec` (keeping already-running ones), or only
    /// the VMs named in `launch`. Does not start a harness directly: a start passes
    /// `on_networked`, which launches the harness alongside VM launches as soon as the
    /// network is ready (its journal replay needs no VM); any error from it fails the start.
    pub fn provision(
        &self,
        uid: &str,
        work: &Path,
        spec: &crate::hostops::FleetDocument,
        stage: StageFn<'_>,
        launch: Option<&BTreeSet<String>>,
        on_networked: Option<Networked>,
    ) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.provision") {
            let mut hook_args = vec![("uid", Arg::Json(uid.into())), ("work", Arg::Json(work.to_string_lossy().as_ref().into())), ("spec", Arg::Json(Value::Object(spec.spec.clone()))), ("stage", Arg::Stage(stage))];
            if let Some(launch) = launch.to_arg() {
                hook_args.push(("launch", launch));
            }
            if on_networked.is_some() {
                hook_args.push(("on_networked", Arg::Json("<callable>".into())));
            }
            let answer = recorder.dispatch(Call { name: "Host.provision", args: hook_args });
            return answer.map(drop);
        }
        let registry_dir = work.join(REGISTRY);
        let layout = Layout::of(&spec.spec)?;
        // Every disk the fleet boots has the node's agent-boot (vms.renew_guest_boot).
        self.deps.vms.renew_guest_boot(work, &layout.vms.iter().map(|vm| vm.id.clone()).collect::<Vec<_>>(), &self.platform()?)?;
        // Before anything is reserved: every export is its own image (a first start
        // moves a seeded volume into one, which takes as long as the copy).
        system::mkdir_exist_ok(&registry_dir)?;
        let volumes = volume_exports(work, &layout, self.config.get("controlRoot").and_then(Value::as_str).map(Path::new))?;
        let (mut writable, mut read_only) = (vec![registry_dir.clone()], Vec::new());
        for v in &volumes {
            if v.mount.read_only { &mut read_only } else { &mut writable }.push(PathBuf::from(&v.path));
        }
        self.export_images(uid, work, &writable, &read_only)?;
        let (plan, slot) = self.reserve_waiting(uid, spec, work, stage)?;
        stage("reservation")?;
        let enforced = (|| -> Result<()> {
            self.cap_fleet_root()?;
            self.effect(work, "grow", || resources::vms::cgroups::cgroups(uid, &resources::vms::cgroups::Placement { resource_contract: plan.resource_contract, ..Default::default() }).map(drop).map_err(vms_error))
        })();
        if let Err(exc) = enforced {
            if exc.kind() == Kind::Capacity {
                return Err(Error::unavailable("waiting_resource_enforcement: reserved allocation remains charged").from_cause(exc));
            }
            return Err(exc);
        }
        for volume in volumes.iter().filter(|v| !v.mount.read_only) {
            chmod(Path::new(&volume.path), 0o777)?;
        }
        make_private(&self.deps, work, &layout)?;
        let name = work.file_name().unwrap_or_default().to_string_lossy();
        write_registry(&self.deps, work, registry_view(spec, &plan, &network::record::read(work)?.addresses, Some(&name))?)?;
        // Each VM's private volumes and registry: an image of its own, so
        // no VM reaches another's through the fleet's one file server.
        let private = private_paths(work, &layout);
        if !private.is_empty() {
            self.export_images(uid, work, &private, &[])?;
        }
        for volume in volumes.iter().filter(|v| !v.mount.read_only) {
            self.own_volume(Path::new(&volume.path))?; // guests write it as their own user
        }
        let publish = network::ports::policy(&self.config)?; // a malformed publish policy fails here
        // The section records each VM's WireGuard exit and the start's tunnel report (the
        // proxy's policy, the connection log and the controller's `network.wireguard` event).
        self.deps.network.setup(uid, work, &layout.vms, Some(&publish))?;
        let addresses = network::record::read(work)?.addresses;
        self.deps.nfs.serve(uid, work, u32::from(slot), &export_request(layout.vms.iter().map(|vm| vm.id.clone()).collect(), &addresses, volumes)?, &self.config, Some(&registry_dir))?;
        self.logger(uid, work, slot)?;
        self.proxy_start(uid, work, slot, &layout.vms)?;
        egress_ca(work, &layout)?;
        stage("network_policy")?;
        match on_networked {
            None => self.launch_vms(uid, work, &plan, &addresses, stage, launch, None, None)?,
            Some(on_networked) => self.launch_with(
                work,
                &plan,
                launch,
                &|abort: &(dyn Fn() -> Result<()> + Sync)| self.launch_vms(uid, work, &plan, &addresses, stage, launch, None, Some(abort)),
                {
                    let addresses = addresses.clone();
                    move |abandon: &Event| on_networked(&addresses, abandon)
                },
            )?,
        }
        stage("vms_ssh_ready")?;
        self.resources.mark_applied(uid).map_err(resource_error)?;
        Ok(())
    }

    /// Call `reserve`, waiting in place while a requested memory reclaim is under way
    /// (`AwaitingReclaim`). Gives up and returns the error after `reclaim_wait_s`, after
    /// `reclaim_stall_s` without the shortfall shrinking, or when a stop is requested.
    /// Records the `"reclaim_wait"` stage if any wait occurred.
    pub fn reserve_waiting(&self, uid: &str, spec: &crate::hostops::FleetDocument, work: &Path, stage: StageFn<'_>) -> Result<(Allocation, u8)> {
        let os = &self.deps.os;
        let begun = os.monotonic();
        let (mut best, mut progressed, mut waited) = (None, begun, false);
        loop {
            let result = match self.reserve(uid, spec, work) {
                Ok(result) => result,
                Err(exc) if exc.is_awaiting_reclaim() => {
                    let now = os.monotonic();
                    let mib = exc.attrs.get("mib").and_then(Value::as_f64)
                        .ok_or_else(|| Error::type_error("expected a finite number").during(&exc))?;
                    if best.is_none_or(|previous| mib < previous) {
                        best = Some(mib);
                        progressed = now;
                    }
                    if now - begun >= self.tunables.reclaim_wait_s || now - progressed >= self.tunables.reclaim_stall_s || explicit_stop_requested(work).map_err(|e| e.during(&exc))? {
                        return Err(exc);
                    }
                    waited = true;
                    os.sleep(self.tunables.reclaim_poll_s);
                    continue;
                }
                Err(exc) => return Err(exc),
            };
            if waited {
                stage("reclaim_wait")?;
            }
            return Ok(result);
        }
    }

    /// Run `launch_vms` alongside `background` (the harness start) in a separate thread,
    /// returning once both finish and surfacing the first error. Marks each launching VM's
    /// record until launch completes so restored agent commands wait for their VM.
    pub fn launch_with(
        &self,
        work: &Path,
        plan: &Allocation,
        launch: Option<&BTreeSet<String>>,
        launch_vms: &(dyn Fn(&(dyn Fn() -> Result<()> + Sync)) -> Result<()> + Sync),
        background: impl FnOnce(&Event) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let blocked = blocked_vms(work)?;
        let launching: Vec<String> = plan.vms.as_deref().ok_or_else(|| Error::key_str("vms"))?.iter().map(|vm| vm.id.clone())
            .filter(|id| !blocked.contains(id) && launch.is_none_or(|only| only.contains(id))).collect();
        let owner = self.deps.os.process_identity(self.deps.os.getpid()).map(|o| resources::vms::PidIdentity { pid: o.pid, start_ticks: o.start_ticks, boot_id: o.boot_id });
        resources::vms::record::set_launching(work, &launching, owner.as_ref())?;
        let abandon = Arc::new(Event::new());
        let outcome = Arc::new(Mutex::new(None));
        let thread = self.deps.os.spawn_harness(Box::new({
            let (abandon, outcome) = (abandon.clone(), outcome.clone());
            move || {
                if let Err(exc) = background(&abandon) { *outcome.lock().unwrap() = Some(exc); }
            }
        }))?;
        let abort = || outcome.lock().unwrap().clone().map_or(Ok(()), Err);
        let launched = launch_vms(&abort);
        let mut thread = Some(thread);
        if launched.is_err() {
            abandon.set();
            thread.take().unwrap()();
        }
        crate::errors::finally(launched, resources::vms::record::set_launching(work, &launching, None).map_err(Error::from))?;
        thread.take().unwrap()();
        abort()
    }

    /// Validate the current runtime configuration before performing any physical effects.
    fn runtime_config(&self, op: &Operation) -> Result<Value> {
        let fleet = fleet_of(op)?;
        if fleet.agents.is_empty() {
            return Ok(self.config.clone());
        }
        let platform = harness::runtime_inputs::resolve(&typed(&self.config)?).map_err(crate::runtime::harness_error)?;
        // The fleet's own model endpoints, as profiles of this fleet only (nodecore::model_endpoints).
        let workspace = system::lexical(&op.workspace);
        let fleet_name = workspace.file_name().unwrap_or_default().to_string_lossy();
        let config = nodecore::model_endpoints::merged(&untyped(&platform)?, &op.spec.spec, Some(&fleet_name))?;
        if !harness::runtime_inputs::supports_execution_authority(&platform).map_err(crate::runtime::harness_error)? {
            return Err(Error::not_resumable("current command executor lacks host permission enforcement"));
        }
        self.deps.harness.configuration_preflight(&fleet, &config, &workspace)?;
        Ok(config)
    }

    /// Start the fleet (or resume it using an already-validated runtime config).
    pub fn start(&self, op: &Operation, selected_config: Option<Value>) -> Result<Answer> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.start") {
            let mut hook_args = vec![("request", Arg::Json(untyped(op)?))];
            if let Some(config) = &selected_config {
                hook_args.push(("selected_config", Arg::Json(config.clone())));
            }
            let answer = recorder.dispatch(Call { name: "Host.start", args: hook_args });
            return answer.and_then(|answer| typed(&answer));
        }
        let (os, storage, harness) = (&self.deps.os, &self.deps.storage, &self.deps.harness);
        let work = system::lexical(&op.workspace);
        // A released run folder is restored first; the last stop's pack must not see the
        // folder change: it reads a snapshot (taken now if it has not been), or the start
        // waits for it (run_storage).
        if let Some(why) = storage.before_start(&work, &self.config)? {
            return Err(Error::unavailable(why));
        }
        let gates = read_gates(&work)?;
        if gates.blocked_runtime || gates.blocked_egress {
            // Its runtime or egress proxy could not be recovered: a start would run
            // its VMs with no harness (or no internet) and be metered as running.
            // The controller parks such a fleet;
            // the owner's resume re-arms the gate. Refused before anything boots.
            return Err(Error::control("recovery_exhausted: the fleet's runtime or egress proxy could not be recovered; resume the fleet to start it again"));
        }
        let selected_config = match selected_config {
            Some(config) => config,
            None => self.runtime_config(op)?,
        };
        self.disk_admit(op)?;
        let operation_id = op.operation_id.as_str();
        let timing_path = work.join("runtime/lifecycle").join(format!("{operation_id}-start.json"));
        // Keep one timing record per operation so retries include earlier attempts.
        let earlier = StartTiming::previous(&timing_path)?;
        let attempt = earlier.as_ref().map_or(0, |record| record.attempt).checked_add(1)
            .ok_or_else(|| Error::value("start timing attempt count overflow"))?;
        let now = os.time();
        let started = earlier.and_then(|record| record.started_at).unwrap_or(now);
        let retried = attempt > 1;
        let mut default_order: Vec<&str> = Vec::new();
        if retried {
            default_order.push("earlier_attempts");
        }
        default_order.extend(["reclaim_wait", "reservation", "network_policy", "harness_launched", "taps", "launch_pipeline", "harness", "vms_ssh_ready", "complete"]);
        let timing = StartTiming {
            operation_id: operation_id.to_owned(),
            started_at: Some(started),
            attempt,
            stage_order: default_order.iter().map(|stage| (*stage).to_owned()).collect(),
            ..StartTiming::default()
        };
        // `recording`: from two threads, the harness start runs alongside the VM launches.
        let timing = Arc::new(Mutex::new(timing));
        let recorded = timing.clone();
        let stage = {
            let (timing, timing_path, os) = (timing.clone(), timing_path.clone(), os.clone());
            move |name: &str| -> Result<()> {
                let mut timing = timing.lock().unwrap();
                let elapsed = os.time() - started;
                let before = timing.seconds_cumulative.values().fold(0.0f64, |a, b| a.max(*b));
                kernel::clock::slow(&format!("start stage {name}"), elapsed - before);
                timing.seconds_cumulative.insert(name.into(), elapsed);
                timing.last_completed_stage = Some(name.into());
                // In the order they completed (each phase is then the critical path's
                // time since the one before it), then those still to come.
                let cumulative = &timing.seconds_cumulative;
                let mut order = default_order.clone();
                order.sort_by(|a, b| match (cumulative.get(*a), cumulative.get(*b)) {
                    (Some(a), Some(b)) => a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                });
                timing.stage_order = order.into_iter().map(str::to_owned).collect();
                if name == "complete" {
                    timing.finished_at = Some(os.time());
                    timing.total_seconds = Some(elapsed);
                }
                Ok(kernel::fs::atomic_json(&timing_path, &*timing)?)
            }
        };
        if retried {
            stage("earlier_attempts")?;
        }
        kernel::fs::atomic_json(&timing_path, &*timing.lock().unwrap())?;
        let uid = op.fleet_uid.as_str();
        let fleet = fleet_of(op)?;
        let spec = &Value::Object(op.spec.spec.clone());
        let permission = self.permission();
        let agents_up = {
            let (deps, config) = (self.deps.clone(), self.config.clone());
            let (work, uid, fleet, operation_id) = (work.clone(), uid.to_owned(), fleet.clone(), operation_id.to_owned());
            let (stage, selected_config) = (stage.clone(), selected_config.clone());
            move |addresses: &AddressMap, abandon: &Event| -> Result<()> {
                let begun = deps.os.monotonic();
                if explicit_stop_requested(&work)? {
                    return Err(Error::stop_preempted("a stop won before harness start"));
                }
                // Agents start when every VM is launched, not when the last answers SSH.
                // The applied spec was decoded as this fleet before it was written.
                let observed = system::read(&work.join("runtime/applied-spec.json"))?.map(|applied| typed::<Option<harness::doc::Fleet>>(&applied)).transpose()?.flatten();
                if let Some(observed) = observed {
                    let previous: BTreeMap<&str, &Option<String>> = observed.agents.iter().map(|a| (a.id.as_str(), &a.vm)).collect();
                    for agent in &fleet.agents {
                        let Some(before) = previous.get(agent.id.as_str()) else { continue };
                        if **before != agent.vm {
                            let op = sha256_hex(&format!("{operation_id}{}", agent.id));
                            let assigned = agent.vm.as_deref().filter(|vm| !vm.is_empty()).unwrap_or("unbound");
                            let payload = serde_json::json!({"assigned_vm": assigned, "text": rebind_notice(&serde_json::json!(agent.vm))});
                            deps.harness.message(&work, &op, std::slice::from_ref(&agent.id), &payload)?;
                        }
                    }
                }
                let extra = (!selected_config.is_null()).then_some(&selected_config);
                deps.harness.start(&uid, &work, &fleet, addresses, &config, Some(abandon), &stage, extra, permission.as_ref())?;
                timing.lock().unwrap().harness_seconds =
                    Some(kernel::json::round_decimals(deps.os.monotonic() - begun, 3));
                stage("harness")
            }
        };
        // The model cache budget (model_cache): before any VM is placed, the fleet's
        // expected KV must fit its endpoint beside the fleets already there; else
        // Capacity, and it waits in the queue. A restart or resize no larger than what
        // it holds passes. Its reservation becomes its harness's registration.
        let reserved = harness.cache_admit(uid, &work, &fleet, &selected_config)?;
        if let Err(exc) = self.provision(uid, &work, &op.spec, &stage, None, Some(Box::new(agents_up))) {
            return crate::errors::finally(Err(exc), harness::harness::cache_release(uid, &reserved).map_err(crate::runtime::harness_error));
        }
        system::atomic_json(&work.join("runtime/applied-spec.json"), spec)?;
        stage("complete")?;
        let mut shape: meter::execution_meter::FleetShape = typed(spec)?;
        exclude_sleeping(&work, &mut shape);
        self.metered(&work, meter::execution_meter::Update { spec: Some(shape), running: Some(true), permission: op.permission.clone(), ready: true, ..Default::default() })?;
        {
            // The start, its stages in the order they completed, as a Multiplet span.
            let timing = recorded.lock().unwrap();
            let (mut stages, mut before) = (Vec::new(), 0.0f64);
            for name in &timing.stage_order {
                let Some(&at) = timing.seconds_cumulative.get(name) else { continue };
                stages.push((name.clone(), ((at - before).max(0.0) * 1e9) as u64));
                before = before.max(at);
            }
            let root = meter::execution_meter::root_of(&work);
            meter::effects::ingest::record_lifecycle(&root, &work, "start", "start", Some(operation_id.to_owned()), (before * 1e9) as u64, stages)
                .map_err(|e| Error::new(e.class(), e.message))?;
        }
        Ok(Answer { status: AnswerStatus::Running, ..Default::default() })
    }

    /// Prepare disks, launch, and wait for every VM of a reserved plan (the start
    /// pipeline after network policy). `stage` receives `"taps"` and `"launch_pipeline"`
    /// as they complete.
    #[allow(clippy::too_many_arguments)]
    pub fn launch_vms(
        &self,
        uid: &str,
        work: &Path,
        plan: &Allocation,
        addresses: &AddressMap,
        stage: StageFn<'_>,
        only: Option<&BTreeSet<String>>,
        on_launched: Option<&(dyn Fn() -> Result<()> + Sync)>,
        abort: Option<&(dyn Fn() -> Result<()> + Sync)>,
    ) -> Result<()> {
        // A complete, fsynced root disk and verified TAP are prerequisites for
        // its own VM, not barriers across the fleet. Overlap the next TAP batch
        // and disk clones with guests already booting. Disk preparation retains
        // its host-wide 32-operation bound; launching retains the 128 bound.
        // Keep readiness narrower so probes cannot occupy every host slot while
        // remaining guests still need to start. Never wait on SSH between batches.
        // ``only``: launch and probe just these VMs (a live rebind's additions;
        // a kept VM that answers slowly must not fail the batch).
        let blocked = blocked_vms(work)?;
        let machines: Vec<&AllocatedVm> = plan.vms.as_deref().ok_or_else(|| Error::key_str("vms"))?.iter().filter(|vm| !blocked.contains(&vm.id) && only.is_none_or(|only| only.contains(&vm.id))).collect();
        let mut counted: Option<meter::execution_meter::Receipt> = None;
        let launched: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let permission = self.permission();
        if permission.is_some() {
            // One usage write counts every VM of this start; each launch below
            // then finds itself counted (a per-VM rewrite serialized 2048 VMs).
            // Never count currently-sleeping VMs (e.g. during sibling recovery).
            let vms: Vec<_> = machines.iter()
                .filter(|vm| !resources::vms::record::read(work, &vm.id).is_ok_and(|r| r.is_sleeping()))
                .map(|vm| {
                    let number = |key| vm.rest.get(key).map(typed::<Option<_>>).transpose().map(Option::flatten);
                    let memory_mib = vm.rest.get("memoryMiB").ok_or_else(|| Error::key_str("memoryMiB"))?;
                    Ok(meter::execution_meter::VmShape { id: vm.id.clone(), vcpu: number("vcpu")?,
                        cpu_quota: number("cpuQuota")?, memory_mib: typed::<u64>(memory_mib)? })
                }).collect::<Result<_>>()?;
            if !vms.is_empty() {
                let update = meter::execution_meter::Update { vms, permission: permission.clone(), ..Default::default() };
                let receipt = self.effect(work, "start", || self.meter.update_receipted(work, update).map_err(meter_error))?;
                counted = receipt.seq.is_some().then_some(receipt);
            }
        }
        let outcome = self.launch_counted(uid, work, &machines, addresses, stage, on_launched, &launched, abort.unwrap_or(&|| Ok(())));
        if let Err(exc) = outcome {
            // Cancelled before any VM was launched (or kept): nothing ran, so the
            // meter goes back to what it counted before, stopped and exact.
            if let Some(counted) = counted.filter(|_| launched.lock().unwrap().is_empty()) {
                let retract = permission.as_ref().map_or(Ok(()), |p| self.meter.retract(&system::lexical(&p.workspace), &counted).map(drop).map_err(meter_error));
                return crate::errors::finally(Err(exc), retract);
            }
            return Err(exc);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_counted(
        &self,
        uid: &str,
        work: &Path,
        machines: &[&AllocatedVm],
        addresses: &AddressMap,
        stage: StageFn<'_>,
        on_launched: Option<&(dyn Fn() -> Result<()> + Sync)>,
        launched: &Mutex<Vec<String>>,
        abort: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<()> {
        let (os, vms) = (&self.deps.os, &self.deps.vms);
        let permission = self.permission();
        let permission_args = permission.as_ref();
        // readiness "auto": a probe waits on the guest's console marker without
        // a host slot, so every launched VM gets its own worker instead of queuing
        // behind slow boots while agents' commands wait. SSH polling holds a slot throughout.
        let readiness = resources::vms::config::readiness_mode(&self.platform()?)?;
        let probe_workers = if readiness == "auto" { machines.len().max(1) } else { 32 };
        let stop_won = |text: &str| -> Result<()> {
            if explicit_stop_requested(work)? {
                return Err(Error::stop_preempted(text));
            }
            Ok(())
        };
        let ready = move |vm: &resources::vms::VmSpec, address: &Address| -> Result<()> {
            vms.ready(work, vm, address)?;
            vms.settle_cpu(uid, vm)?;
            vms.startup(work, vm, address, permission_args)?;
            // This start holds the lifecycle lock, so no tier-3 restart is
            // in flight: a marker here is an unfinished one, now recovered.
            Ok(resources::vms::record::update(work, &vm.id, |held| Ok(held.preempting_until = None))?)
        };
        let ready = &ready;
        let stop_won = &stop_won;
        std::thread::scope(|outer| -> Result<()> {
            let mut probes: Executor<'_, '_, ()> = Executor::new(outer, probe_workers)?;
            probes.finish_on_submit = self.tunables.finish_on_submit;
            let probes = &probes;
            let launch = move |vm: &AllocatedVm| -> Result<Option<Future<()>>> {
                stop_won("a stop won before VM launch")?;
                let placed: resources::vms::VmSpec = launch_spec(vm)?;
                let address = vm_address(addresses, &placed.id)?.clone();
                let image = placed.rest.get("image").ok_or_else(|| Error::key_str("image"))?.as_str().ok_or_else(|| Error::type_error("image must be a path"))?;
                let image = work.join("images").join(image).join("prepared.ext4");
                let held = resources::vms::record::read(work, &placed.id)?;
                // A VM intentionally sleeping on disk is healthy and must not be cold-booted
                // (clobbering its live RAM snapshot) when a sibling VM triggers recovery.
                if held.is_sleeping() {
                    return Ok(None);
                }
                if os.alive(held.process.as_ref()) {
                    launched.lock().unwrap().push(placed.id.clone());
                    // A running VM confirmed ready since it booted is serving its
                    // agents: keep it without re-probing so a slow SSH response on
                    // an already healthy VM cannot fail a start.
                    if held.confirmed_ready() {
                        vms.startup(work, &placed, &address, permission_args)?;
                        return Ok(None);
                    }
                    // Running but never confirmed (e.g. a volume did not mount):
                    // probe it; if that fails, restart it once from its disk.
                    let recheck = move || -> Result<()> {
                        match ready(&placed, &address) {
                            Ok(()) => Ok(()),
                            // the same shape fails the same way: never restarted in place
                            Err(exc) if exc.is_boot_memory() => Err(exc),
                            Err(exc) if exc.is_control() => (|| {
                                stop_won("a stop won before VM restart")?;
                                vms.stop(work, &placed.id, &address, None, None)?;
                                stop_won("a stop won before VM restart")?;
                                let balloon = self.boot_balloon(&placed)?;
                                vms.start(uid, work, &placed, &address, &self.platform()?, &image, Some(true), Some(balloon), None, permission_args)?;
                                ready(&placed, &address)
                            })().map_err(|e: Error| e.during(&exc)),
                            Err(exc) => Err(exc),
                        }
                    };
                    return Ok(Some(probes.submit(recheck)?));
                }
                vms.prepare_disk(work, &placed, &address, &image, &self.platform()?)?;
                launched.lock().unwrap().push(placed.id.clone());
                let balloon = self.boot_balloon(&placed)?;
                vms.start(uid, work, &placed, &address, &self.platform()?, &image, Some(true), Some(balloon), None, permission_args)?;
                Ok(Some(probes.submit(move || ready(&placed, &address))?))
            };
            let launch = &launch;
            std::thread::scope(|inner| -> Result<()> {
                let mut launches: Executor<'_, '_, Option<Future<()>>> = Executor::new(inner, 128)?;
                launches.finish_on_submit = self.tunables.finish_on_submit;
                let mut pending: Vec<Future<Option<Future<()>>>> = Vec::new();
                let body = (|| -> Result<()> {
                    let batch = self.tunables.create_batch_size;
                    if batch == 0 {
                        return Err(Error::value("range() arg 3 must not be zero"));
                    }
                    for chunk in machines.chunks(batch) {
                        stop_won("a stop won before VM launch")?;
                        abort()?; // the harness start, alongside, failed
                        // Stop admitting another batch after an observed failure.
                        // In-flight work drains; already-started VMs and disks
                        // remain owned for the stop.
                        for future in &pending {
                            if future.done() {
                                if let Some(probe) = future.result()? {
                                    if probe.done() {
                                        probe.result()?;
                                    }
                                }
                            }
                        }
                        let taps = chunk.iter().map(|vm| Ok(vm_address(addresses, &vm.id)?.clone()));
                        self.deps.network.taps(&taps.collect::<Result<Vec<_>>>()?)?;
                        for &vm in chunk {
                            pending.push(launches.submit(move || launch(vm))?);
                        }
                    }
                    stage("taps")?;
                    let mut readiness = Vec::new();
                    for future in as_completed(&pending) {
                        if let Some(probe) = future.result()? {
                            readiness.push(probe);
                        }
                    }
                    stage("launch_pipeline")?;
                    // Every VM is launched: the caller may start agents now; the
                    // guests finish booting while the first model turns run.
                    stop_won("a stop won before harness start")?;
                    if let Some(on_launched) = on_launched {
                        on_launched()?;
                    }
                    for future in as_completed(&readiness) {
                        future.result()?;
                    }
                    Ok(())
                })();
                if body.is_err() {
                    for future in &pending {
                        future.cancel();
                    }
                }
                drop(launches);
                body
            })
        })
    }

    /// Perform a cold stop of the fleet: checkpoint harness, sync/stop VMs, release mounts and allocations.
    pub fn stop(&self, op: &Operation) -> Result<Answer> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(recorder) = self.hook("Host.stop") {
            let answer = recorder.dispatch(Call { name: "Host.stop", args: vec![("request", Arg::Json(untyped(op)?))] });
            return answer.and_then(|answer| typed(&answer));
        }
        let (os, vms, harness) = (&self.deps.os, &self.deps.vms, &self.deps.harness);
        let work = system::lexical(&op.workspace);
        let uid = op.fleet_uid.as_str();
        // A stop operation's payload; a start or build stopping what it launched is cold.
        let (strategy, reason) = match &op.operation {
            Lifecycle::Stop(payload) => (payload.strategy.as_deref(), payload.reason.as_deref()),
            _ => (None, None),
        };
        if strategy.is_some_and(|s| s != "cold") {
            return Err(Error::control("a hot stop is not implemented"));
        }
        let begun = os.monotonic();
        let stop_id = op.operation_id.as_str();
        let started_at = os.time();
        let timing_path = work.join("runtime/lifecycle").join(format!("{stop_id}-stop.json"));
        // When each step was last reached.
        let steps = Arc::new(Mutex::new(BTreeMap::new()));
        let stage = |name: &str, details: &[(&str, i64)]| -> Result<()> {
            let mut steps = steps.lock().unwrap();
            let at = os.time();
            let seconds = os.monotonic() - begun;
            steps.insert(name.to_owned(), seconds);
            Ok(kernel::fs::atomic_json(&work.join("runtime/stop-progress.json"), &StopProgress {
                operation_id: stop_id.to_owned(),
                started_at: Some(started_at),
                stage: Some(name.to_owned()),
                at: Some(at),
                seconds: Some(seconds),
                details: Some(details.iter().map(|&(key, value)| (key.to_owned(), value)).collect()),
            })?)
        };
        let stop_begun = os.monotonic();
        let mut timing = OperationTiming::enter(&**os, timing_path.clone(), stop_id, "cold_stop")?;
        timing.track_steps(steps.clone());
        let outcome = (|| -> Result<Vec<resources::vms::records::StopReport>> {
            stage("harness_checkpoint", &[])?;
            let (_, slot) = vms.harness_found(uid)?;
            if let Some(slot) = slot {
                harness.record_memory(&work, &slot)?;
            }
            timing.stage("harness_checkpoint", |_| harness.pause(&work, Some(stop_id)))?;
            let stopped = timing.stage("vm_stop_and_sync", |_timing| {
                let net = network::record::read(&work)?.addresses;
                let known = resources::placement::placed_vms(&work)?;
                let mut stopped: Vec<resources::vms::records::StopReport> = Vec::new();
                // Fast teardown: stops do not pass through the host slot
                // gate (vms.stop takes no slot), so the whole fleet tears down at
                // once: each stop waits on its guest, not on the host, and 256 at
                // a time made 2048 VMs eight rounds of guest syncs. Every stop
                // is one bounded guest `sync`, then SIGKILL. The stop must flush
                // its disks for resume, and its disks are
                // archived by a reader that does not replay the ext4 journal:
                // writes still only in the journal would read as checksum
                // mismatches. A guest that does not answer costs the
                // sync's timeout (vms.SYNC_TIMEOUT_SECONDS), never a hang.
                let count = |stopped: usize| [("stopped", stopped as i64), ("total", known.len() as i64)];
                stage("vm_shutdown", &count(0))?;
                let mut failed: Vec<Error> = Vec::new();
                let work = &work;
                std::thread::scope(|scope| -> Result<()> {
                    let mut pool: Executor<'_, '_, resources::vms::records::StopReport> = Executor::new(scope, known.len().max(1))?;
                    pool.finish_on_submit = self.tunables.finish_on_submit;
                    let mut futures = Vec::new();
                    for name in &known {
                        let address = vm_address(&net, name)?.clone();
                        futures.push(pool.submit(move || vms.stop(work, name, &address, Some("sync"), Some(stop_id)))?);
                    }
                    for future in as_completed(&futures) {
                        match future.result() {
                            Ok(record) => stopped.push(record),
                            Err(exc) if exc.is_recoverable() => {
                                failed.push(exc);
                                continue;
                            }
                            Err(exc) => return Err(exc),
                        }
                        if stopped.len() % 32 == 0 || stopped.len() == known.len() {
                            stage("vm_shutdown", &count(stopped.len()))?;
                        }
                    }
                    Ok(())
                })?;
                if !failed.is_empty() {
                    // The VMs that did stop are not metered while the stop is
                    // retried for the rest, however long that takes.
                    let names = stopped.iter().map(|v| v.vm().to_owned()).collect();
                    self.metered(&work, meter::execution_meter::Update { remove_vms: Some(names), ..Default::default() })?;
                    return Err(failed.remove(0));
                }
                stopped.sort_by(|a, b| a.vm().cmp(b.vm()));
                // Harness and VMs are stopped: usage ends here, however long the
                // cleanup below waits.
                self.metered(&work, meter::execution_meter::Update { running: Some(false), ..Default::default() })?;
                let cause = reason
                    .filter(|s| !s.is_empty())
                    .unwrap_or("stopped");
                // The stop (up to here, inside the Multiplet window) with its cause, and the
                // harness's last calls: it has stopped, so every capture is complete. Usage
                // has closed above, so this cannot fail the stop: a failure is recorded in
                // the stop's timing, and what was not taken is taken at the pack (or the
                // next start). A retry records the stop once (the fold keys it by operation).
                let root = meter::execution_meter::root_of(&work);
                let took = ((os.monotonic() - stop_begun).max(0.0) * 1e9) as u64;
                if let Err(e) = meter::effects::ingest::record_lifecycle(&root, &work, "stop", cause, Some(stop_id.to_owned()), took, Vec::new())
                    .and_then(|_| meter::effects::ingest::ingest_workspace(&root, &work, true))
                {
                    eprintln!("stop {}: usage records not appended: {}: {}", work.display(), e.class(), e.message);
                    _timing.usage_ingest_error(format!("{}: {}", e.class(), e.message));
                }
                Ok(stopped)
            })?;
            timing.stage("logger_stop", |_| {
                nodecore::vm_exec::cleanup_fleet_control_sockets(&work);
                let _ = std::fs::remove_dir_all(work.join("ingress-last-seen"));
                self.stop_logger(&work)?;
                self.proxy_stop(&work)
            })?;
            // Its guests are gone: nothing waits on it (bounded, nfs.stop).
            timing.stage("nfs_stop", |_| self.deps.nfs.stop(uid, &work))?;
            // Nothing serves its images now (VMs and file server gone): unmount them, as
            // they were mounted for the run. A reader that holds one (a pack, a view)
            // mounts what it reads again; a busy one stays for the idle pass and does not
            // fail the stop.
            timing.stage("images_release", |_| {
                if let Err(error) = self.deps.exportfs.release(&work) {
                    eprintln!("stop {}: export images not unmounted now (the idle pass retries): {error}", work.display());
                }
                Ok(())
            })?;
            timing.stage("allocation_release", |_| {
                // Harness and VMs are gone: drop their cgroups and the fleet's
                // (each costs per-CPU memory; a start recreates them), and free
                // its CPU, memory and VMs now. Only the network slot stays leased
                // until the taps are gone: each bridge port's removal waits for an
                // RCU grace period under rtnl (nbp_vlan_flush), so releasing capacity
                // first avoids holding it through network teardown.
                vms.remove_fleet_cgroup(uid)?;
                // A leased network keeps an empty reservation (its published ports) until its teardown.
                self.release(uid, network::record::read(&work)?.lease == network::record::Lease::Leased)
            })?;
            timing.stage("network_cleanup", |_timing| {
                // Exactly what the section names, then its slot is released: a section already
                // released names nothing, so a repeated stop changes nothing.
                let progress: ProgressFn<'_> = &stage;
                self.deps.network.teardown(uid, &work, Some(progress))?;
                self.release(uid, false)
            })?;
            stage("complete", &[])?;
            Ok(stopped)
        })();
        let stopped = timing.exit(outcome)?;
        // A stop stops the machine and nothing else: the controller tells the
        // storage record of the stop, whose archive job packs it in the background
        // (run_storage), and a start never waits for it.
        let sync_failures = Some(stopped.iter().filter(|v| v.sync_failed()).map(|v| v.vm().to_owned()).collect());
        Ok(Answer { status: AnswerStatus::Stopped, retirement_verified: Some(true), timing: Some(untyped(&timing.record)?), sync_failures, ..Default::default() })
    }

    /// Reconcile the running fleet with its requested configuration.
    pub fn reconcile(&self, op: &Operation) -> Result<Answer> {
        let (os, vms, harness) = (&self.deps.os, &self.deps.vms, &self.deps.harness);
        let selected_config = self.runtime_config(op)?;
        // Added VMs raise a default quota: only that growth is admitted.
        self.disk_admit(op)?;
        let work = system::lexical(&op.workspace);
        let fleet = fleet_of(op)?;
        let wanted: BTreeSet<String> = fleet.vms.iter().map(|vm| vm.id.clone()).collect();
        // A spec applied before spec.coordination moved compares in the new shape.
        let applied = spec::upgrade::upgrade_spec(&system::read(&work.join("runtime/applied-spec.json"))?.unwrap_or(Value::Null));
        let live = live_changes(applied.as_object(), &op.spec.spec, true)?;
        // restart-harness (payload.restart) must restart; a lifetime change is applied
        // with the harness running without stopping and replaying agents, and the VM
        // add/move/remove and VM CPU changes live_changes also accepts are refused.
        // A harness that was told to pause (control/pause.json) cannot be resumed --
        // its pause is one-way -- so it gets the stopped path: wait for its checkpoint,
        // then start, never "applied live" on a harness about to exit.
        let held = resources::harness_record::read(&work).map_err(|e| Error::control(e.to_string()))?;
        let compatible = op.permission.as_ref().is_none_or(|p| held.permission.as_ref().map(|granted| granted.epoch) == Some(p.epoch));
        if compatible && live.is_some() {
            let restart = matches!(&op.operation, Lifecycle::Reconcile(p) if p.restart.as_deref().is_some_and(|r| !r.is_empty()));
            if !restart
                && !system::exists(&work.join("agents/control/pause.json"))
                && os.alive(held.process.as_ref())
            {
                let (moved, cpu) = live.unwrap();
                let same_vms = applied.get("vms").and_then(Value::as_array).ok_or_else(|| Error::key_str("vms"))?.iter()
                    .map(|vm| vm["id"].as_str().unwrap_or_default().to_owned()).collect::<BTreeSet<_>>() == wanted;
                if moved.is_empty() && same_vms && cpu.is_empty() {
                    // Lifetime only: no provisioning, rebinding or network work.
                    return self.live_update(op);
                }
                return Err(Error::control("resizing a running fleet (adding, moving or removing VMs, or changing VM CPU) is not supported; launch a new fleet and mount this run as a dataset"));
            }
        }
        let uid = op.fleet_uid.as_str();
        // A restart that would grow the fleet's model cache charge past the budget waits
        // (Capacity) before its harness is stopped; the start below then finds this
        // reservation and does not wait again.
        harness.cache_admit(uid, &work, &fleet, &selected_config)?;
        harness.pause(&work, None)?;
        let net = network::record::read(&work)?.addresses;
        let removed = resources::placement::placed_vms(&work)?.into_iter().filter(|name| !wanted.contains(name.as_str())).collect();
        // Stop removed VMs in parallel, as a fleet stop does, rather than serially.
        {
            let (net, work) = (&net, &work);
            std::thread::scope(|scope| -> Result<()> {
                let mut pool: Executor<'_, '_, resources::vms::records::StopReport> = Executor::new(scope, 64)?;
                pool.finish_on_submit = self.tunables.finish_on_submit;
                pool.map_list(removed, move |name| vms.stop(work, &name, vm_address(net, &name)?, None, None))?;
                Ok(())
            })?;
        }
        // The start below brings the fleet's NFS exports up to date (nfs.serve).
        self.deps.network.retire(uid, &work, &wanted)?;
        let mut active_agents: BTreeSet<String> = fleet.agents.iter().map(|agent| agent.id.clone()).collect();
        // The channel hub is the harness's own agent, never in the spec: retiring it lost the
        // fleet's channels, and the next reconcile refused.
        active_agents.insert(harness::harness::channel_hub(&active_agents.iter().cloned().collect::<Vec<_>>()));
        // An instance and its children (`name/...`) go with their agent.
        for instance in kernel::run_layout::instances(&work) {
            let directory = work.join(&instance.dir);
            let name = directory.file_name().unwrap_or_default();
            if !active_agents.contains(instance.name.split('/').next().unwrap_or_default()) {
                let dest = work.join("retired/agents").join(&name);
                if let Some(parent) = dest.parent() { system::mkdir_p(parent)?; }
                if system::exists(&dest) {
                    return Err(Error::control("retired identity already exists"));
                }
                std::fs::rename(&directory, &dest).map_err(|e| {
                    let mut error = Error::io(e, Some(&directory));
                    error.filename2 = Some(system::path_str(&dest).into());
                    error
                })?;
            }
        }
        self.start(op, (!selected_config.is_null()).then_some(selected_config))
    }

    /// Apply a lifetime change with the harness running (extending never pauses the agents).
    /// Resize of a running fleet is not supported, so nothing else is applied live.
    pub fn live_update(&self, op: &Operation) -> Result<Answer> {
        let work = system::lexical(&op.workspace);
        let spec = &Value::Object(op.spec.spec.clone());
        system::atomic_json(&work.join("runtime/applied-spec.json"), spec)?;
        let mut shape: meter::execution_meter::FleetShape = typed(spec)?;
        // Never re-bill sleeping VMs (or agents bound to them) on a lifetime extend.
        exclude_sleeping(&work, &mut shape);
        self.metered(&work, meter::execution_meter::Update { spec: Some(shape), running: Some(true), permission: op.permission.clone(), ready: true, ..Default::default() })?;
        Ok(Answer { status: AnswerStatus::Running, mode: Some("live-update".into()), ..Default::default() })
    }

    /// Deliver one message or a batch of messages to the fleet's harness mailbox.
    pub fn message(&self, work: &Path, op: &Operation) -> Result<Answer> {
        // "messages": a batch, one mailbox file per message (its own operation id), so a
        // batch delivered again writes nothing twice. request_id: the id agents answer
        // with publish(reply_to=...) (the fleet outbox).
        let batch = match &op.operation {
            Lifecycle::Message(m) => vec![(op.operation_id.as_str(), &m.targets, &m.text, &m.request_id)],
            Lifecycle::Messages(m) => m.messages.iter().map(|m| (m.operation_id.as_str(), &m.targets, &m.text, &m.request_id)).collect(),
            other => return Err(Error::control(format!("not a message operation: {}", other.kind()))),
        };
        for (operation, targets, text, request_id) in &batch {
            let targets = targets.as_deref().ok_or_else(|| Error::key_str("targets"))?;
            let text = text.as_deref().ok_or_else(|| Error::key_str("text"))?;
            let mut body = serde_json::json!({ "text": text });
            if let Some(request_id) = request_id.as_ref().filter(|r| crate::truthy(Some(r))) {
                body["request_id"] = request_id.clone();
            }
            self.deps.harness.message(work, operation, targets, &body)?;
        }
        let running = meter::execution_meter::running(work).map_err(meter_error)? == Some(true);
        Ok(Answer { status: if running { AnswerStatus::Running } else { AnswerStatus::Stopped }, delivery: Some("event".into()), messages: matches!(op.operation, Lifecycle::Messages(_)).then_some(batch.len()), ..Default::default() }) // taken by the running run (contract 9 control socket)
    }

    /// Stop what a start launched and release its disk quota.
    fn stop_launched(&self, op: &Operation) -> Result<()> {
        self.disk_stop(&op, false)?;
        let cold = Lifecycle::Stop(crate::hostops::StopPayload { strategy: Some("cold".into()), ..Default::default() });
        self.stop(&Operation { operation: cold, ..op.clone() })?;
        self.disk_stop(&op, true)
    }

    /// A refused start (gate_refused or capacity, wherever the gate refused it) holds
    /// nothing when its refusal is answered: the slot, cgroups, network, NFS, logger, proxy
    /// and VMs any attempt of it reserved are stopped and released first (the controller
    /// records `observed` stopped). A reservation is held exactly while the fleet has an
    /// allocation (a stop releases it last but the slot); one that reserved nothing only
    /// withdraws its disk admission. If the release fails, that error is the answer.
    fn refused_start_releases(&self, op: &Operation, body: impl FnOnce() -> Result<Answer>) -> Result<Answer> {
        match body() {
            Err(exc) if matches!(op.operation, Lifecycle::Start(_)) && matches!(exc.kind(), Kind::Refused | Kind::Capacity) => {
                let held = (|| Ok(self.resources.allocations().map_err(resource_error)?.contains_key(&op.fleet_uid)))();
                let released = held.and_then(|held| if held { self.stop_launched(op) } else { self.disk_withdraw(&op) });
                crate::errors::finally(Err(exc), released)
            }
            outcome => outcome,
        }
    }

    /// Execute one lifecycle operation under the workspace's lifecycle lock.
    pub fn execute(&self, op: &Operation) -> Result<Answer> {
        let (os, harness) = (&self.deps.os, &self.deps.harness);
        let work = system::resolve(&op.workspace)?;
        self.set_permission(op.permission.clone());
        if let Some(snapshot) = nodecore::authority::read(&op.workspace)?.filter(|s| s.mode == "managed") {
            if snapshot.uid != op.fleet_uid {
                return Err(Error::control("operation belongs to another execution scope"));
            }
        }
        let root = system::resolve(&Self::configured_path(&self.config, "controlRoot")?)?.join("projects");
        if !system::is_relative_to(&work, &root) {
            return Err(Error::control("workspace must be inside the configured project root"));
        }
        // A spec stored (or an operation context recorded) before spec.coordination
        // moved to spec.network and apps.session.config is read in the current shape.
        let mut op = op.clone();
        let document = spec::upgrade::upgrade(untyped(&op.spec)?);
        // Bounds apply when a fleet enters the system. A later bound cannot prevent its stop.
        spec::fleet::normalize(&document, false).map_err(|err| {
            if err.kind == "SpecError" { Error::control(err.message) } else { Error::from(err) }
        })?;
        op.spec = typed(document)?;
        let kind = op.operation.kind();
        if matches!(op.operation, Lifecycle::Start(_)) {
            stored_shape_warnings(&self.deps, &op.fleet_uid, &op.spec)?;
        }
        if matches!(op.operation, Lifecycle::Message(_) | Lifecycle::Messages(_)) {
            // Only an atomic write into the agents' durable mailbox: no lifecycle
            // lock, so a checkpoint request reaches agents during a long resize.
            return self.message(&work, &op);
        }
        system::locked(&work.join("runtime/lifecycle.lock"))?.with(|| self.refused_start_releases(&op, || {
            let held = op.permission.as_ref();
            nodecore::authority::check(&nodecore::authority::NodeHost, &work, kind, held, &Default::default())?;
            let current = nodecore::authority::read(&work)?;
            if let Some(current) = current.filter(|c| matches!(op.operation, Lifecycle::Stop(_)) && held.is_some_and(|p| i64::try_from(p.epoch).ok() != Some(c.epoch))) {
                return Ok(Answer { status: match current.effective { Requested::Running => AnswerStatus::Running, Requested::Stopped => AnswerStatus::Stopped }, disposition: Some("superseded".into()), retirement_verified: Some(false), ..Default::default() });
            }
            let start = |selected_config: Value| self.start(&op, (!selected_config.is_null()).then_some(selected_config));
            if matches!(op.operation, Lifecycle::Build(_)) {
                // Image copies and build disks are the fleet's overhead: admitted
                // while building, no reservation once it is done. A standalone build
                // is admitted under its own disk bound (disk_admit).
                self.disk_admit(&op)?;
                let outcome = (|| -> Result<Answer> {
                    let attempt = (|| -> Result<Answer> {
                        let result = self.build(&op)?;
                        self.trim_build(&op, true, None)?;
                        Ok(result)
                    })();
                    let exc = match attempt {
                        Ok(result) => return Ok(result),
                        Err(exc) => exc,
                    };
                    let cleanup = (|| {
                        let bound = self.build_bound_failure(&op, &exc)?; // before the cleanup writes
                        if held.is_some() { self.cleanup_build(&op, None)?; }
                        self.trim_build(&op, false, Some(bound.as_ref().unwrap_or(&exc)))?;
                        Ok(bound)
                    })();
                    let bound = match cleanup {
                        Ok(bound) => bound,
                        Err(error) => return crate::errors::finally(Err(exc), Err(error)),
                    };
                    match bound {
                        Some(bound) => Err(bound.from_cause(exc)),
                        None => Err(exc),
                    }
                })();
                return crate::errors::finally(outcome, self.disk_stop(&op, true));
            }
            if matches!(op.operation, Lifecycle::Start(_)) {
                return match self.start(&op, None) {
                    Ok(result) => Ok(result),
                    Err(exc) if exc.kind() == Kind::NotResumable => {
                        // Not even a from-files start is possible on this node's runtime
                        // (harness.start): the controller stops the fleet
                        // (runtime_incompatible). The VMs launched beside the failed
                        // harness are stopped and the allocation released through the stop path.
                        crate::errors::finally(Err(exc), self.stop_launched(&op))
                    }
                    Err(exc) => Err(exc),
                };
            }
            if matches!(op.operation, Lifecycle::Stop(_)) {
                // Headroom first, so a full fleet's checkpoint still completes.
                self.disk_stop(&op, false)?;
                let result = self.stop(&op)?;
                self.disk_stop(&op, true)?;
                return Ok(result);
            }
            if matches!(op.operation, Lifecycle::Reconcile(_)) {
                return self.reconcile(&op);
            }
            if matches!(op.operation, Lifecycle::Recover(_)) {
                let selected_config = self.runtime_config(&op)?;
                // A reset VM's preserved disk is the tenant's data (disk_quota.TENANT).
                if !node_work(&work) {
                    disk_quota::tenant_directory(&work, "crashed-unrecovered").map_err(export_error)?;
                }
                let Lifecycle::Recover(payload) = &op.operation else { unreachable!("a recover operation") };
                let operation_id = op.operation_id.as_str();
                let crashed = system::lexical(&work.join("crashed-unrecovered").join(operation_id));
                system::atomic_json(&crashed.join("incident.json"), &untyped(payload)?)?;
                // The harness keeps running: start() boots only the VMs that are
                // not running and leaves every other agent working, avoiding an
                // unnecessary full-fleet journal replay when a single VM exits.
                #[derive(serde::Deserialize)]
                struct Issue { kind: String, vm: String }
                let issues = payload.observation.as_ref().and_then(|o| o.get("issues")).and_then(Value::as_array).into_iter().flatten()
                    .filter(|issue| issue.is_object()).filter_map(|issue| <Issue as serde::Deserialize>::deserialize(issue).ok()).filter(|issue| issue.kind == "vm-process-exited");
                let fleet = fleet_of(&op)?;
                let wanted: BTreeSet<&str> = fleet.vms.iter().map(|vm| vm.id.as_str()).collect();
                #[derive(serde::Deserialize, serde::Serialize)]
                struct RecoveryAttempt {
                    at: f64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    operation: Option<String>,
                    #[serde(flatten)]
                    details: serde_json::Map<String, serde_json::Value>,
                }
                for Issue { vm, .. } in issues {
                    let vm_id = vm.as_str();
                    if !wanted.contains(vm_id) {
                        continue;
                    }
                    let gates = read_gates(&work)?;
                    if gates.blocked_vms.iter().any(|id| id == vm_id) {
                        continue;
                    }
                    let vm_root = system::lexical(&work.join("vms").join(vm_id));
                    // Observation and execution are separate: a reclaim restart
                    // or another lifecycle operation may already have revived
                    // this VM. A stale exit must not consume its failure budget
                    // or fail recovery for the whole fleet. start() still
                    // checks readiness for every VM below.
                    if os.alive(resources::vms::record::read(&work, vm_id)?.process.as_ref()) {
                        continue;
                    }
                    let path = vm_root.join("recovery.json");
                    let mut history = kernel::fs::read::<Vec<RecoveryAttempt>>(&path)?.unwrap_or_default();
                    history.push(RecoveryAttempt {
                        at: os.time(), operation: Some(operation_id.to_owned()), details: Default::default(),
                    });
                    kernel::fs::atomic_json(&path, &history)?;
                    let retry_at = gates.retry_at.get(vm_id).copied().unwrap_or_default();
                    let since = (os.time() - 300.0).max(retry_at);
                    if history.iter().filter(|attempt| attempt.at >= since).take(3).count() < 3 {
                        continue;
                    }
                    if os.alive(resources::vms::record::read(&work, vm_id)?.process.as_ref()) {
                        continue;
                    }
                    let mut archive = system::lexical(&crashed.join(vm_id));
                    system::mkdir_p(&archive)?;
                    // The VM's disk under either diskModel (an overlay
                    // VM's state is its upper layer; its image stays).
                    if let Some(disk) = resources::vms::disks::vm_disk(&vm_root) {
                        // Failed starts retry the same operation ID. Give
                        // each reset its own archive so a replacement disk
                        // never overwrites the original VM's saved work.
                        archive = mkdtemp(&archive, "attempt-")?;
                        os.run(&["cp".into(), "--reflink=always".into(), disk.as_os_str().to_owned(), archive.join(disk.file_name().unwrap_or_default()).into_os_string()], 120.0)?;
                        if let Some(preparation) = resources::vms::record::read(&work, vm_id)?.disk_preparation {
                            kernel::fs::atomic_json(&archive.join("disk-preparation.json"), &preparation)?;
                        }
                        std::fs::remove_file(&disk).map_err(|e| Error::io(e, Some(&disk)))?;
                        resources::vms::record::update(&work, vm_id, |held| Ok(held.disk_preparation = None))?;
                    }
                    let targets: Vec<String> = fleet.agents.iter().filter(|a| a.vm.as_deref() == Some(vm_id)).map(|a| a.id.clone()).collect();
                    let message_id = sha256_hex(&format!("{operation_id}{vm_id}"));
                    let text = format!(
                        "Your VM {} repeatedly failed and has a fresh disk. Its previous disk was preserved in crashed-unrecovered. Check your workspace; your volumes remain intact.",
                        vm_id
                    );
                    harness.message(&work, &message_id, &targets, &serde_json::json!({ "text": text }))?;
                }
                return start(selected_config);
            }
            Err(Error::control(format!("unsupported host operation: {kind}")))
        }))
    }
}

/// Remove currently-sleeping VMs (and agents bound to them) from a meter shape so
/// recovery, start, and live updates never silently re-bill sleeping VMs.
fn exclude_sleeping(work: &Path, shape: &mut meter::execution_meter::FleetShape) {
    let sleeping: std::collections::HashSet<String> = shape
        .vms
        .iter()
        .filter(|v| resources::vms::record::read(work, &v.id).is_ok_and(|r| r.is_sleeping()))
        .map(|v| v.id.clone())
        .collect();
    if !sleeping.is_empty() {
        shape.vms.retain(|v| !sleeping.contains(&v.id));
        shape.agents.retain(|a| a.vm.as_deref().is_none_or(|vm| !sleeping.contains(vm)));
    }
}

/// Eight characters of `[a-z0-9_]`, drawn from the OS random source.
fn temp_suffix() -> Result<String> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let mut raw = [0u8; 8];
    crate::system::random_bytes(&mut raw)?;
    Ok(raw.into_iter().map(|b| ALPHABET[b as usize % ALPHABET.len()] as char).collect())
}

/// A new directory (mode 0o700) named `{prefix}` plus eight characters of `[a-z0-9_]`.
pub fn mkdtemp(directory: &Path, prefix: &str) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    for _ in 0..libc::TMP_MAX {
        let name = temp_suffix()?;
        let path = directory.join(format!("{prefix}{name}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return std::path::absolute(path).map_err(|e| Error::io(e, None)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::io(e, Some(&path))),
        }
    }
    Err(Error::os_message(libc::EEXIST, "No usable temporary directory name found"))
}

/// Prefer `sendfile(2)` for file copies until the kernel reports `ENOTSOCK`.
static USE_SENDFILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn copy_stream(input: &mut std::fs::File, output: &mut std::fs::File, capacity: usize) -> Result<()> {
    use std::io::{Read, Write};
    let mut writer = std::io::BufWriter::with_capacity(capacity, output);
    let mut bytes = vec![0; 256 * 1024];
    let copied = (|| {
        loop {
            let mut filled = 0;
            while filled < bytes.len() {
                match input.read(&mut bytes[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(Error::io(e,None)),
                }
            }
            if filled == 0 { return Ok(()); }
            writer.write_all(&bytes[..filled]).map_err(|e| Error::io(e,None))?;
        }
    })();
    let flush = writer.flush().map_err(|e| Error::io(e,None));
    // The buffered object's close was explicit. Drop must not flush it again.
    let _ = writer.into_parts();
    crate::errors::finally(copied, flush)
}

fn copy_bytes(input: &mut std::fs::File, output: &mut std::fs::File, source: &Path, target: &Path,
              sendfile: &std::sync::atomic::AtomicBool, capacity: usize) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::Ordering;
    if sendfile.load(Ordering::Relaxed) {
        let size = loop {
            match input.metadata() {
                Ok(m) => break m.len().max(1 << 23) as usize,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break 1 << 27,
            }
        };
        let mut offset = 0;
        loop {
            let copied = unsafe { libc::sendfile(output.as_raw_fd(),input.as_raw_fd(),&mut offset,size) };
            if copied > 0 { continue; }
            if copied == 0 { return Ok(()); }
            let mut error = Error::last_os(Some(source));
            match error.errno {
                Some(libc::EINTR) => continue,
                Some(libc::ENOTSOCK) => { sendfile.store(false,Ordering::Relaxed); break; }
                Some(libc::ENOSPC) => error.suppress_context = true,
                _ if offset == 0 => break,
                _ => {}
            }
            error.filename2 = Some(system::path_str(target).into());
            return Err(error);
        }
    }
    copy_stream(input, output, capacity)
}

/// Copies file bytes from `source` to `target` with the default creation mode.
pub fn copyfile(source: &Path, target: &Path) -> Result<()> {
    copyfile_with_sendfile(source, target, &USE_SENDFILE)
}

pub fn copyfile_with_sendfile(source: &Path, target: &Path, sendfile: &std::sync::atomic::AtomicBool) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    system::check_path(source, "stat")?;
    system::check_path(target, "stat")?;
    if let Ok(a) = source.metadata() {
        if target.metadata().is_ok_and(|b| (a.dev(), a.ino()) == (b.dev(), b.ino())) {
            return Err(Error::new("SameFile", format!("{} and {} are the same file", system::path_repr(source), system::path_repr(target))));
        }
    }
    for path in [source, target] {
        if path.metadata().is_ok_and(|m| m.file_type().is_fifo()) {
            let message = format!("`{}` is a named pipe", system::lexical(path).display()).into();
            return Err(Error::with_args("SpecialFile", vec![message]));
        }
    }
    let mut input = std::fs::File::open(source).map_err(|e| Error::io(e, Some(source)))?;
    use std::os::fd::IntoRawFd;
    let result = (|| {
        system::fileio_metadata(&input, Some(source))?;
        let copy = (|| {
            let mut output = std::fs::File::create(target).map_err(|e| Error::io(e, Some(target)))?;
            let copied = system::fileio_metadata(&output, Some(target)).and_then(|metadata| {
                copy_bytes(&mut input, &mut output, source, target, sendfile, system::buffer_size(metadata))
            });
            crate::errors::finally(copied, system::close_fd(output.into_raw_fd()))
        })();
        match copy {
            Err(e) if e.errno == Some(libc::EISDIR) && !system::exists(target) =>
                Err(Error::with_args("NotFound", vec![format!("Directory does not exist: {}", system::lexical(target).display()).into()]).from_cause(e)),
            result => result,
        }
    })();
    crate::errors::finally(result, system::close_fd(input.into_raw_fd()))
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn host_cancels_queued_launches() {
        use std::{sync::mpsc, time::Duration};
        let root = tempfile::tempdir().unwrap();
        let work = &root.path().join("projects/f");
        let rec = crate::seam::Recorder::new();
        let host = Host::new(json!({"hostRoot": work}), Deps::recorded(&rec)).unwrap();
        rec.returns("recovery.gates_path", json!(work.join("gates")));
        rec.returns("authority.read", Value::Null);
        rec.returns("alive", Value::Bool(false));
        rec.returns("network.taps", Value::Null);
        let (entered, waiting) = mpsc::channel();
        let waiting = Mutex::new(waiting);
        let (cancel, cancelled) = mpsc::channel();
        let cancelled = Mutex::new(cancelled);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let events = trace.clone();
        rec.on("vms.prepare_disk", move |call| {
            events.lock().unwrap().push(call.get("vm")["id"].clone());
            entered.send(()).unwrap();
            cancelled.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
            events.lock().unwrap().push("drained".into());
            Err(Error::control("first finished"))
        });
        let plan = serde_json::from_str(r#"{"vms":[{"id":"a","image":"img","memoryMiB":512},{"id":"b","image":"img","memoryMiB":512}]}"#).unwrap();
        let addresses = serde_json::from_str(r#"{"a":{},"b":{}}"#).unwrap();
        crate::pool::LAUNCH_POOL.with(|p| p.replace(Some((1,cancel))));
        let error = host.launch_vms("uid",work,&plan,&addresses,&|stage| {
            assert_eq!(stage, "taps");
            waiting.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
            Err(Error::control("stop batch"))
        }, None,None,None).unwrap_err();
        crate::pool::LAUNCH_POOL.with(|p| p.replace(None));
        assert_eq!(json!([[error.class, error.to_string()], *trace.lock().unwrap()]),
            json!([["ControlError", "stop batch"], ["a", "drained"]]));
    }
}

#[cfg(test)]
mod build_disk_tests {
    use super::*;
    /// A build's disk bound and admission: each image's ``sizeMiB``, else (absent, null or
    /// zero) the golden disk's size; the golden disk's allocated MiB per image.
    #[test]
    fn a_build_is_bounded_by_its_images_sizes() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let golden = root.path().join("golden.ext4");
        let mut file = std::fs::File::create(&golden).unwrap();
        file.write_all(&vec![1u8; 3 << 20]).unwrap();
        file.set_len(5 << 20).unwrap();
        file.sync_all().unwrap();
        let rec = crate::seam::Recorder::new();
        let config = serde_json::json!({"hostRoot": root.path().join("projects"), "goldenImage": golden});
        let host = Host::new(config, Deps::recorded(&rec)).unwrap();
        let spec = serde_json::from_str(r#"{"vms": [{"id": "a"}], "images": {"big": {"base": "golden", "setup": {"asset": "x"}, "sizeMiB": 4096},
            "plain": {"base": "golden"}, "unset": {"sizeMiB": null}}}"#).unwrap();
        use std::os::unix::fs::MetadataExt;
        let allocated = (std::fs::metadata(&golden).unwrap().blocks() * 512).div_ceil(1 << 20) as i64;
        assert_eq!(host.build_disks(&spec).unwrap(), (4096 + 5 + 5, 3 * allocated));
        let none = serde_json::from_str(r#"{"vms": [{"id": "a"}]}"#).unwrap();
        assert_eq!(host.build_disks(&none).unwrap(), (0, 0));
        assert_eq!(setup_uid("fleet-uid", "big"), "1f36b67988a74a5064c02f499d57577f");
    }
}

#[cfg(test)]
mod answer_contract {
    use super::*;
    #[test]
    fn completed_answer_round_trips_opaque_timing_from_a_value() {
        for timing in [serde_json::json!({}), serde_json::json!({"z":1.0,"before":["old",4],"extra":false})] {
            let raw = serde_json::json!({"status":"stopped","timing":timing});
            let answer: Answer = typed(&raw).unwrap();
            assert_eq!(answer.timing.as_ref(), Some(&timing));
            assert_eq!(serde_json::to_value(&answer).unwrap().to_string(), raw.to_string());
            assert_eq!(serde_json::from_value::<Answer>(raw).unwrap().timing, Some(timing));
        }
    }

    #[test]
    fn status_preserves_unknown_strings_and_refuses_tagged_objects() {
        let raw = serde_json::json!({"status":"skipped"});
        let answer: Answer = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(answer).unwrap(), raw);
        assert!(serde_json::from_value::<Answer>(serde_json::json!({"status":{"running":null}})).is_err());
        assert_eq!(serde_json::to_value(Answer::default()).unwrap()["status"], "");
    }
}
