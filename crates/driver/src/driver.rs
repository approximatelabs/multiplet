//! What the host driver shares across its operations: the capabilities it advertises, the
//! fleet registry and private paths it writes, the timing record of an operation, live
//! changes of a running fleet, and the operating system as the driver reaches it
//! (`RealOs`). The `Host` is host.rs; the request entry is dispatch.rs.

use crate::hostops::Rest as Fields;
use crate::errors::{Error, Result};
use crate::seam::{Deps, Os, Process};
use crate::system;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const CAPABILITIES: &[&str] = &[
    "cold_stop",
    "vm_startup",
    "vm_ports",
    "message",
    // The fleet outbox (multiplet_archive.outbox): agents publish, callers read and collect.
    "outbox",
    // Operation "messages": several messages of one fleet in one call.
    "message_batch",
    "wait_state",
    "setup_internet",
    "network_isolation",
    "connection_logging",
    "internet",
    // This host driver can force egress through a per-fleet intercepting
    // proxy (capture: proxy) and cap per-node bandwidth. validate_capabilities
    // requires these before it will admit such a spec.
    "proxy_capture",
    "bandwidth_limit",
    "observe",
    // spec.network: solo agents (no send), isolated peers; and
    // apps.session.config.channels.
    "coordination",
    // Per-agent Affordance app and prompt; the apps are listed in the receipt.
    "agent_apps",
    // spec.apps.<name>.config: session fold thresholds and channels, other apps'
    // config. Appended, so the earlier capabilities keep their wire order.
    "app_config",
];

pub const GUEST_UID: u32 = 2500;
pub const GUEST_GID: u32 = 2500;

/// control.VERSION.
pub const CONTROL_VERSION: i64 = 1;

// Default cgroup and network slot constants used across host seams.
/// vms.CG.
pub const CG: &str = "/sys/fs/cgroup/multiplet.slice/multiplet-host.service/vm-pool";
/// vms.HARNESS_CG.
pub const HARNESS_CG: &str = "/sys/fs/cgroup/multiplet.slice/multiplet-host.service/harness";
/// network.LEASE_SLOTS: `range(128, 240)`.
pub const LEASE_SLOTS: std::ops::Range<i128> = 128..240;
/// network.CREATE_BATCH_SIZE.
pub const CREATE_BATCH_SIZE: usize = 128;
/// egress.CA_CERT, POLICY_FILE, FEATURES_FILE, EGRESS_DIR.
pub const CA_CERT: &str = "mitmproxy-ca-cert.pem";
pub const POLICY_FILE: &str = "egress-policy.json";
pub const FEATURES_FILE: &str = "proxy-features.json";
pub const EGRESS_DIR: &str = "egress";
/// exportfs.PRIVATE, exportfs.IMAGE.
pub const EXPORTFS_PRIVATE: &str = "runtime/private-volumes.json";
pub const EXPORTFS_IMAGE: &str = "export.img";
/// nfs.SUPERVISOR.
pub const NFS_SUPERVISOR: &str = "supervisor.json";
/// The process identity the record at `path` holds (`Identity::from_record`).
pub fn read_identity(path: &Path) -> Result<Option<kernel::process::Identity>> {
    Ok(system::read(path)?.as_ref().and_then(kernel::process::Identity::from_record))
}
/// disk_quota.MIB.
pub const DISK_MIB: i128 = 1048576;

pub use hostbase::values::{id_text, path_of, typed, untyped};
pub use hostbase::records::{read_gate_file, rebind_notice, RecoveryGates, StopProgress, PROTOCOL};

pub(crate) use hostbase::system::{cleanup_children, poll_child, ACTIVE};

// ------------------------------------------------------------------ multiplet_spec.fleet

/// What the volume layout reads of a fleet spec: its volumes and its VMs' ids.
#[derive(serde::Deserialize)]
pub struct Layout {
    #[serde(default)]
    volumes: Option<BTreeMap<String, spec::normalized::VolumeSpec>>,
    #[serde(default)]
    pub vms: Vec<network::policy::Vm>,
}

impl Layout {
    /// The layout of a spec (its JSON value or object).
    pub fn of<'de>(spec: impl serde::Deserializer<'de, Error = serde_json::Error>) -> Result<Layout> {
        typed(spec)
    }
    /// The private volumes (scope `vm`: each VM its own directory), in name order: a fleet
    /// with any is a fleet of independent VMs, each VM's registry listing only itself.
    pub fn private_volumes(&self) -> Vec<String> {
        self.volumes()
            .filter(|(_, v)| v.scope == spec::normalized::VolumeScope::Vm)
            .map(|(name, _)| name.clone())
            .collect()
    }
    fn volumes(&self) -> impl Iterator<Item = (&String, &spec::normalized::VolumeSpec)> {
        self.volumes.iter().flatten()
    }
}

// ------------------------------------------------------------------ recovery, intent, prompts

/// The fleet's recovery gates (none without a control home).
pub fn read_gates(work: &Path) -> Result<RecoveryGates> {
    Ok(read_gate_file(nodecore::recovery::gates_path(work).as_deref())?)
}

/// The VMs a recovery gate holds.
pub fn blocked_vms(work: &Path) -> Result<BTreeSet<String>> {
    Ok(read_gates(work)?.blocked_vms.into_iter().collect())
}


/// The published authority holds the fleet stopped (no published authority asks nothing).
pub fn explicit_stop_requested(work: &Path) -> Result<bool> {
    Ok(nodecore::authority::read(work)?.is_some_and(|snapshot| snapshot.effective == nodecore::intents::Requested::Stopped))
}


#[derive(serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum TimingStatus { Running, Complete, Failed }

#[derive(serde::Serialize)]
pub(crate) struct OperationRecord<'a> {
    operation_id: &'a str,
    kind: &'static str,
    started_at: f64,
    status: TimingStatus,
    seconds_cumulative: BTreeMap<String, f64>,
    seconds_by_stage: BTreeMap<String, f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attempts: Vec<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage_started_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_completed_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<BTreeMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_ingest_error: Option<String>,
}

type StopSteps = std::sync::Arc<std::sync::Mutex<BTreeMap<String, f64>>>;

/// Durable timings for a build or stop. An unfinished stage has no completed measurement.
pub(crate) struct OperationTiming<'a> {
    os: &'a dyn Os,
    path: PathBuf,
    begun: f64,
    pub(crate) record: OperationRecord<'a>,
    steps: Option<StopSteps>,
}

impl<'a> OperationTiming<'a> {
    pub(crate) fn enter(os: &'a dyn Os, path: PathBuf, operation_id: &'a str, kind: &'static str) -> Result<Self> {
        let begun = os.monotonic();
        let started_at = os.time();
        let previous = match kernel::fs::read::<BTreeMap<String, Box<RawValue>>>(&path) {
            Ok(value) => value,
            Err(error) if error.kind == kernel::Kind::Invalid => None,
            Err(error) => return Err(error.into()),
        };
        let mut attempts = Vec::new();
        // Read previous measurements as raw JSON so their diagnostic fields survive retries.
        if let Some(mut previous) = previous.filter(|previous| {
            previous.get("operation_id")
                .and_then(|id| serde_json::from_str::<String>(id.get()).ok()).as_deref() == Some(operation_id)
        }) {
            if let Some(history) = previous.remove("attempts") {
                attempts = serde_json::from_str(history.get()).map_err(kernel::Error::from)?;
            }
            attempts.push(serde_json::value::to_raw_value(&previous).map_err(kernel::Error::from)?);
        }
        let mut timing = Self { os, path, begun, steps: None, record: OperationRecord {
            operation_id, kind, started_at, status: TimingStatus::Running, seconds_cumulative: BTreeMap::new(),
            seconds_by_stage: BTreeMap::new(), attempts, stage: None, stage_started_at: None,
            last_completed_stage: None, finished_at: None, total_seconds: None, error: None,
            steps: None, usage_ingest_error: None,
        }};
        timing.save()?;
        Ok(timing)
    }

    pub(crate) fn track_steps(&mut self, steps: StopSteps) {
        self.steps = Some(steps);
    }

    pub(crate) fn usage_ingest_error(&mut self, message: String) {
        self.record.usage_ingest_error = Some(message);
    }

    fn save(&mut self) -> Result<()> {
        self.record.steps = self.steps.as_ref().map(|s| s.lock().unwrap().clone());
        Ok(kernel::fs::atomic_json(&self.path, &self.record)?)
    }

    pub(crate) fn stage<T>(&mut self, name: &str, body: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.record.stage = Some(name.into());
        self.record.stage_started_at = Some(self.os.time());
        self.save()?;
        let begun = self.os.monotonic();
        let value = body(self)?;
        let finished = self.os.monotonic();
        kernel::clock::slow(&format!("{} stage {name}", self.record.kind), finished - begun);
        self.record.seconds_by_stage.insert(name.into(), finished - begun);
        self.record.seconds_cumulative.insert(name.into(), finished - self.begun);
        self.record.last_completed_stage = Some(name.into());
        self.save()?;
        Ok(value)
    }

    pub(crate) fn exit<T>(&mut self, outcome: Result<T>) -> Result<T> {
        self.record.status = if outcome.is_err() { TimingStatus::Failed } else { TimingStatus::Complete };
        self.record.finished_at = Some(self.os.time());
        self.record.total_seconds = Some(self.os.monotonic() - self.begun);
        let saved = (|| -> Result<()> {
            if let Err(error) = &outcome {
                self.record.error = Some(error.serialized_text()?);
            }
            self.save()
        })();
        crate::errors::finally(outcome, saved)
    }


}


/// The per-operation start timing, also read by controller stage reporting.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct StartTiming {
    pub(crate) operation_id: String,
    pub(crate) started_at: Option<f64>,
    #[serde(default = "first_attempt", deserialize_with = "kernel::lenient::int")]
    pub(crate) attempt: i64,
    pub(crate) seconds_cumulative: BTreeMap<String, f64>,
    pub(crate) stage_order: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_completed_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) harness_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) finished_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total_seconds: Option<f64>,
}

fn first_attempt() -> i64 { 1 }

impl StartTiming {
    pub(crate) fn previous(path: &Path) -> Result<Option<Self>> {
        let raw = match kernel::fs::read_text(path) {
            Ok(raw) => raw,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if raw.trim().strip_prefix('{').and_then(|text| text.strip_suffix('}')).is_some_and(|text| text.trim().is_empty()) {
            return Ok(None);
        }
        serde_json::from_str(&raw).map_err(|error| {
            // Keep the existing diagnostic for malformed timing files from older nodes.
            serde_json::from_str::<serde_json::Value>(&raw).err().map(|e| Error::value(e.to_string()))
                .unwrap_or_else(|| kernel::Error::from(error).into())
        })
    }

    pub fn reclaim_wait(&self) -> Option<f64> {
        self.seconds_cumulative.get("reclaim_wait").copied()
    }
}

// ------------------------------------------------------------------ contracts

/// The placement engine must supply all three resource maps and the VM list.
pub fn validate_allocation(plan: &resources::manager::Allocation) -> Result<()> {
    for key in ["resources", "cpuByNode", "memoryByNode"] {
        if !plan.rest.get(key).is_some_and(serde_json::Value::is_object) {
            return Err(Error::contract(format!("placement plan: expected an object for {key}")));
        }
    }
    if plan.vms.is_none() {
        return Err(Error::contract("placement plan: expected a vms array"));
    }
    Ok(())
}

// ------------------------------------------------------------------ volumes

/// Return the fleet's volumes (`spec.volumes`) as its NFS server exports them, in name
/// order: `[{name, mount, path, readOnly, scope}]`. A read-only volume is its dataset
/// version in the node's cache, `<controlRoot>/datasets/<digest>` (read-only on the host,
/// exported read-only); a writable one is the fleet's own `volumes/<name>` (created by the
/// controller before the fleet's first start), and a private one (scope `vm`) holds each
/// VM's directory in `vms/<id>`. Returns an empty list for a fleet without volumes.
pub fn volume_exports(work: &Path, layout: &Layout, control_root: Option<&Path>) -> Result<Vec<multiplet_disk::exports::nfs::Volume>> {
    let mut out = Vec::new();
    for (name, volume) in layout.volumes() {
        let path = if volume.read_only {
            let digest = volume.seed.as_ref().and_then(spec::normalized::VolumeSeed::dataset_digest).unwrap_or_default();
            if !nodecore::digest_hex(digest) {
                return Err(Error::control(format!("volumes.{name}: the dataset digest is not a SHA256")));
            }
            let datasets = system::resolve(control_root.ok_or_else(|| Error::value("controlRoot must be a path"))?)?.join("datasets");
            let path = datasets.join(digest);
            if !datasets.join(format!("{digest}.json")).is_file() || !path.is_dir() {
                return Err(Error::control(format!("volumes.{name}: dataset version {} is not in this node's cache", &digest[..12])));
            }
            path
        } else {
            let path = system::lexical(&work.join("volumes").join(name));
            if !path.is_dir() {
                return Err(Error::control(format!("volumes.{name}: the volume's directory was not made")));
            }
            path
        };
        let scope = match volume.scope {
            spec::normalized::VolumeScope::Fleet => multiplet_disk::exports::nfs::Scope::Fleet,
            spec::normalized::VolumeScope::Vm => multiplet_disk::exports::nfs::Scope::Vm,
        };
        let mount = multiplet_disk::exports::nfs::VolumeMount { name: name.clone(), mount: volume.mount.clone(), read_only: volume.read_only, scope };
        out.push(multiplet_disk::exports::nfs::Volume { path: system::lexical(&path).to_string_lossy().into_owned(), mount });
    }
    Ok(out)
}

/// Ownership-change callback `(path, uid, gid, follow_symlinks)`.
pub type Chown<'a> = &'a (dyn Fn(&Path, i128, i128, bool) -> Result<()> + Sync);
pub type Chmod<'a> = &'a (dyn Fn(&Path, u32) -> Result<()> + Sync);

fn c_name(name: &[u8]) -> Result<CString> { CString::new(name).map_err(|_| Error::value("embedded null byte")) }

fn os_error(name: &[u8]) -> Error { Error::last_os(Some(Path::new(std::ffi::OsStr::from_bytes(name)))) }

/// Make a writable volume owned by the guest user so guests can write over `no_root_squash` NFS.
///
/// The controller copies seeds as the host operator user, so seeded directories are
/// unwritable by agents. Every directory becomes guest-owned and at least `0o775`; files keep
/// their modes. Symlinks are never followed.
///
/// After a fleet has run, a volume is agent-written: paths longer than `PATH_MAX`, deep
/// nesting and symlinks are normal there (deep extraction trees would otherwise fail
/// with `ENAMETOOLONG`). Every syscall is relative to its parent directory's descriptor, and
/// an entry that cannot be inspected or changed is reported rather than failing a start.
/// Optional `chown`/`chmod` callbacks override the real operations in tests.
pub fn own_volume(os: &dyn Os, shared: &Path, uid: i128, gid: i128, chown: Option<Chown>, chmod: Option<Chmod>, walk_depth_max: usize) -> Result<i64> {
    let system_id = |id: i128, name: &str| -> Result<u32> {
        if id == -1 { return Ok(u32::MAX); }
        u32::try_from(id).map_err(|_| {
            let bound = if id < 0 { "less than minimum" } else { "greater than maximum" };
            Error::new("Overflow", format!("{name} is {bound}"))
        })
    };
    let shared_path = system::lexical(shared);
    let shared = shared_path.as_path();
    if !shared.is_dir() {
        return Ok(0);
    }
    let mut changed: i64 = 0;
    // a count and one example: never a list an agent can grow
    let mut skipped: u64 = 0;
    let mut first: Option<Error> = None;
    let mut skip = |error: Error, skipped: &mut u64, first: &mut Option<Error>| {
        *skipped += 1;
        // Keep only the first error encountered as a representative example.
        if first.is_none() {
            *first = Some(error);
        }
    };
    // The names from ``shared`` down to the directory being listed: one list for the whole
    // walk, so memory is linear in the depth (a path object per level was quadratic, and an
    // agent's 100,000-deep chain took the node's memory at the next start).
    let mut trail: Vec<Vec<u8>> = Vec::new();

    let whole = |trail: &[Vec<u8>], name: &[u8], dir_fd: Option<RawFd>| -> PathBuf {
        match dir_fd {
            None => shared.to_path_buf(),
            Some(_) => {
                let mut path = shared.to_path_buf();
                for part in trail {
                    path.push(std::ffi::OsStr::from_bytes(part));
                }
                path.push(std::ffi::OsStr::from_bytes(name));
                path
            }
        }
    };

    // Update ownership and directory permissions for one entry relative to `dir_fd`.
    let fix = |trail: &[Vec<u8>], name: &[u8], dir_fd: Option<RawFd>, changed: &mut i64| -> Result<()> {
        let c = c_name(name)?;
        let at = dir_fd.unwrap_or(libc::AT_FDCWD);
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(at, c.as_ptr(), &mut info, libc::AT_SYMLINK_NOFOLLOW) } < 0 {
            return Err(os_error(name));
        }
        if i128::from(info.st_uid) != uid || i128::from(info.st_gid) != gid {
            match chown {
                Some(chown) => chown(&whole(trail, name, dir_fd), uid, gid, false)?,
                None => {
                    let (uid, gid) = (system_id(uid, "uid")?, system_id(gid, "gid")?);
                    if unsafe { libc::fchownat(at, c.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW) } < 0 {
                        return Err(os_error(name));
                    }
                }
            }
            *changed += 1;
        }
        let mode = info.st_mode & 0o7777;
        if info.st_mode & libc::S_IFMT == libc::S_IFDIR && mode & 0o775 != 0o775 {
            match chmod {
                Some(chmod) => chmod(&whole(trail, name, dir_fd), mode | 0o775)?,
                None => {
                    let fd = system::retry_eintr(|| unsafe { libc::openat(at, c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) });
                    if fd < 0 {
                        return Err(os_error(name));
                    }
                    let result = system::retry_eintr(|| unsafe { libc::fchmod(fd, mode | 0o775) });
                    let error = if result < 0 { Some(Error::last_os(None)) } else { None };
                    crate::errors::finally(error.map_or(Ok(()), Err), system::close_fd(fd))?;
                }
            }
            *changed += 1;
        }
        Ok(())
    };

    // children(fd): "Fix every entry of an open directory; return its real subdirectory names."
    let children = |trail: &[Vec<u8>], fd: RawFd, changed: &mut i64, skipped: &mut u64, first: &mut Option<Error>, skip: &mut dyn FnMut(Error, &mut u64, &mut Option<Error>)| -> Result<Vec<Vec<u8>>> {
        let mut subdirs = Vec::new();
        let copy = unsafe { libc::dup(fd) };
        if copy < 0 {
            return Err(Error::last_os(None));
        }
        let dir = unsafe { libc::fdopendir(copy) };
        if dir.is_null() {
            let error = Error::last_os(None);
            unsafe { libc::close(copy) };
            return Err(error);
        }
        unsafe { libc::rewinddir(dir) };
        let mut failure = None;
        loop {
            unsafe { *libc::__errno_location() = 0 };
            let entry = unsafe { libc::readdir64(dir) };
            if entry.is_null() {
                if unsafe { *libc::__errno_location() } != 0 {
                    failure = Some(Error::last_os(None));
                }
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes().to_vec();
            if name == b"." || name == b".." {
                continue;
            }
            let d_type = unsafe { (*entry).d_type };
            let outcome = (|| -> Result<bool> {
                fix(trail, &name, Some(fd), changed)?;
                // Check directory type without following symlinks, falling back to fstatat
                // when d_type is unknown (returning false if the entry disappeared).
                if d_type != libc::DT_UNKNOWN {
                    return Ok(d_type == libc::DT_DIR);
                }
                let c = c_name(&name)?;
                let mut info: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstatat(fd, c.as_ptr(), &mut info, libc::AT_SYMLINK_NOFOLLOW) } < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::ENOENT) {
                        return Ok(false);
                    }
                    return Err(Error::io(error, Some(Path::new(std::ffi::OsStr::from_bytes(&name)))));
                }
                Ok(info.st_mode & libc::S_IFMT == libc::S_IFDIR)
            })();
            match outcome {
                Ok(true) => subdirs.push(name),
                Ok(false) => {}
                Err(error) if error.is_os() => skip(error, skipped, first),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        unsafe { libc::closedir(dir) };
        match failure {
            Some(error) => Err(error),
            None => Ok(subdirs),
        }
    };

    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let shared_bytes = shared.as_os_str().as_bytes().to_owned();
    let top = match (|| -> Result<RawFd> {
        fix(&trail, &shared_bytes, None, &mut changed)?;
        let c = CString::new(shared.as_os_str().as_bytes()).map_err(|_| Error::value("embedded null byte"))?;
        let fd = system::retry_eintr(|| unsafe { libc::open(c.as_ptr(), flags) });
        if fd < 0 {
            return Err(Error::last_os(Some(shared)));
        }
        Ok(fd)
    })() {
        Ok(fd) => Some(fd),
        Err(error) if error.is_os() => {
            skip(error, &mut skipped, &mut first);
            None
        }
        Err(error) => return Err(error),
    };
    // Iterative depth-first walk (avoids recursion-depth limits on deep
    // agent-made nesting). One descriptor per level, at most WALK_DEPTH_MAX levels: what
    // lies deeper, or cannot be opened, is reported and skipped (its entries were fixed
    // by the pass over their parent; only an agent makes such a tree, as its own user).
    let mut stack: Vec<(RawFd, Vec<Vec<u8>>)> = Vec::new();
    if let Some(top) = top {
        // Propagate errors reading the top directory directly.
        let pending = children(&trail, top, &mut changed, &mut skipped, &mut first, &mut skip)?;
        stack.push((top, pending));
    }
    while !stack.is_empty() {
        let depth = stack.len();
        let (fd, pending) = stack.last_mut().unwrap();
        let fd = *fd;
        let Some(name) = pending.pop() else {
            system::close_fd(fd)?;
            stack.pop();
            if !stack.is_empty() {
                trail.pop();
            }
            continue;
        };
        if depth >= walk_depth_max {
            let shown = String::from_utf8_lossy(&name);
            skip(Error::os_plain(format!("{shown:?}: nested deeper than {walk_depth_max} directories")), &mut skipped, &mut first);
            continue;
        }
        let child = match c_name(&name) {
            Ok(c) => system::retry_eintr(|| unsafe { libc::openat(fd, c.as_ptr(), flags) }),
            Err(error) => return Err(error),
        };
        if child < 0 {
            skip(os_error(&name), &mut skipped, &mut first);
            continue;
        }
        trail.push(name);
        match children(&trail, child, &mut changed, &mut skipped, &mut first, &mut skip) {
            Ok(subdirs) => stack.push((child, subdirs)),
            Err(error) if error.is_os() => {
                skip(error.clone(), &mut skipped, &mut first);
                if let Err(close) = system::close_fd(child) { return crate::errors::finally(Err(error), Err(close)); }
                trail.pop();
            }
            Err(error) => return Err(error),
        }
    }
    if skipped > 0 {
        let example = first.map(|e| e.to_string()).unwrap_or_default();
        os.stderr(&format!("own_volume: skipped {skipped} entries under {}; first: {}", shared.display(), example.chars().take(300).collect::<String>()));
    }
    Ok(changed)
}

pub const SETUP_DIR: &str = "/var/tmp/multiplet-setup";
/// Default maximum duration of an image build setup script (`max_build_setup_s`).
pub const SETUP_DEADLINE_S: i64 = 4 * 3600;
pub const MIB: i64 = 1024 * 1024;

const LOG_BREAKS: [char; 10] = ['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];

fn setup_space(c: char) -> bool { c.is_whitespace() || ('\x1c'..='\x1f').contains(&c) }

/// The last forty lines of a guest setup transcript.
pub(crate) fn setup_tail(text: &str) -> String {
    let mut rest = text.trim_matches(setup_space);
    let mut lines = Vec::new();
    while lines.len() < 40 {
        let Some((before, after)) = rest.rsplit_once(LOG_BREAKS) else {
            lines.push(rest);
            break;
        };
        lines.push(after);
        rest = if rest.as_bytes()[before.len()] == b'\n' {
            before.strip_suffix('\r').unwrap_or(before)
        } else { before };
    }
    lines.reverse();
    lines.join("\n")
}

/// Run `setup.sh` detached in the build VM and return `(exit code, transcript)`.
///
/// A build used to run inside one SSH call capped at 900 s, so heavy builds (freshbrew: 12
/// Maven repos plus a 24k-test oracle, 20-40 min) always failed, and a saturated guest
/// could also drop the session on a missed keepalive. The script now runs under `setsid` in
/// the guest and records its exit code; the host polls with short SSH calls, tolerating
/// failed polls while the VM lives. `ssh` returns stdout and may fail on timeout or error.
#[allow(clippy::too_many_arguments)]
pub fn run_setup(
    ssh: &dyn Fn(&str, i64) -> Result<String>,
    script: &str,
    vm_alive: &dyn Fn() -> Result<bool>,
    deadline_s: f64,
    poll_s: f64,
    clock: &dyn Fn() -> f64,
    sleep: &dyn Fn(f64),
) -> Result<(i64, String)> {
    if !deadline_s.is_finite() { return Err(Error::value("setup deadline must be finite")); }
    ssh(&format!("set -e\nmkdir -p {SETUP_DIR}\nsudo -n rm -f {SETUP_DIR}/setup.rc {SETUP_DIR}/setup.log\ncat > {SETUP_DIR}/setup.sh <<'MULTIPLET_SETUP_SCRIPT'\n{script}\nMULTIPLET_SETUP_SCRIPT\nsudo -n setsid bash -c 'bash -e {SETUP_DIR}/setup.sh > {SETUP_DIR}/setup.log 2>&1; echo $? > {SETUP_DIR}/setup.rc' < /dev/null > /dev/null 2>&1 &\n"), 60)?;
    let end = clock() + deadline_s;
    let mut rc: Option<i64> = None;
    while clock() < end {
        sleep(poll_s);
        if !vm_alive()? {
            return Err(Error::control("build VM exited while setup.sh was running"));
        }
        let out = match ssh(&format!("cat {SETUP_DIR}/setup.rc 2>/dev/null || echo RUNNING"), 30) {
            Ok(out) => out,
            // a saturated guest may miss a poll; the VM is still alive
            Err(e) if e.is_control() || e.kind() == kernel::Kind::Timeout => continue,
            Err(e) => return Err(e),
        };
        let last = out.trim_matches(setup_space).rsplit(LOG_BREAKS).next().unwrap_or("").trim_matches(setup_space);
        if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
            rc = last.parse().ok();
            break;
        }
    }
    let log = match ssh(&format!("tail -c 8000000 {SETUP_DIR}/setup.log"), 120) {
        Ok(log) => log,
        Err(e) if e.is_control() || e.kind() == kernel::Kind::Timeout => format!("[setup.log unavailable: {e}]"),
        Err(e) => return Err(e),
    };
    let Some(rc) = rc else {
        let tail = setup_tail(&log);
        return Err(Error::control(format!("setup.sh still running after {deadline_s} s; last output:\n{tail}")));
    };
    Ok((rc, log))
}

pub const REGISTRY: &str = "fleet";
pub const REGISTRY_README: &str = "# /fleet

This fleet's registry, kept current by the host. Read-only.

- fleet.json        the fleet: id, task, size, model, network, start time
- agents.json       every agent: id, VM, IP, app, model
- agents/<id>.json  one agent
- vms.json          every VM: id, IP, size, image, the agents on it; with a
                    per-VM network policy also its groups, peers (the groups
                    it may connect to: all, none or a list) and expose (ports
                    it opens to an audience of groups)
- egress-ca.pem     the egress proxy's CA certificate, when egress goes through it

Each file has a sequence number and writtenAt; the sequence goes up whenever
the fleet changes (a start, a resize).
";

/// A VM's network policy as its registry entry relays it.
#[derive(serde::Serialize, Clone, Default)]
struct VmPolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    groups: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<spec::normalized::Audience>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expose: Option<Vec<spec::normalized::ExposeRule>>,
}

/// Wire view of a volume seed in `volumes.json` (renames `source` -> `origin`).
#[derive(serde::Serialize, Clone)]
struct RegistryVolumeSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    dataset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<spec::normalized::SeedSource>,
}

impl RegistryVolumeSource {
    fn from_seed(seed: &spec::normalized::VolumeSeed) -> Option<Self> {
        match seed {
            spec::normalized::VolumeSeed::Dataset { dataset, digest, source } => Some(Self {
                dataset: dataset.clone(),
                digest: digest.clone(),
                origin: source.clone(),
            }),
            spec::normalized::VolumeSeed::Asset { .. } | spec::normalized::VolumeSeed::Fleet { .. } => None,
        }
    }
}

/// `fleet.json`.
#[derive(serde::Serialize, Clone)]
pub struct RegistryFleet {
    id: Option<String>,
    task: Option<String>,
    agents: usize,
    vms: usize,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    models: Option<Vec<String>>,
    network: serde_json::Map<String, serde_json::Value>,
    #[serde(rename = "lifetimeSeconds")]
    lifetime_seconds: Option<serde_json::Number>,
}

/// An entry of `agents.json` (and `agents/<id>.json`).
#[derive(serde::Serialize, Clone)]
pub struct RegistryAgentEntry {
    pub id: String,
    pub vm: Option<String>,
    pub ip: Option<String>,
    pub app: String,
    pub model: String,
}

/// An entry of `vms.json`.
#[derive(serde::Serialize, Clone)]
pub struct RegistryVmEntry {
    pub id: String,
    pub ip: Option<String>,
    pub vcpus: serde_json::Number,
    #[serde(rename = "cpuQuota")]
    pub cpu_quota: serde_json::Number,
    #[serde(rename = "cpuLimit")]
    pub cpu_limit: serde_json::Number,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: serde_json::Number,
    pub image: Option<String>,
    pub agents: Vec<String>,
    #[serde(rename = "memoryLimitMiB", skip_serializing_if = "Option::is_none")]
    pub memory_limit_mib: Option<serde_json::Number>,
    #[serde(flatten)]
    policy: VmPolicy,
}

/// An entry of `volumes.json`.
#[derive(serde::Serialize)]
struct RegistryVolumeEntry {
    name: String,
    mount: String,
    access: &'static str,
    scope: spec::normalized::VolumeScope,
    source: Option<RegistryVolumeSource>,
}

/// The fleet registry and the volumes visible from each VM.
pub struct RegistryView {
    pub fleet: RegistryFleet,
    pub agents: Vec<RegistryAgentEntry>,
    pub vms: Vec<RegistryVmEntry>,
    volumes: Vec<RegistryVolumeEntry>,
}

pub fn registry_view(spec: &crate::hostops::FleetDocument, plan: &resources::manager::Allocation, addresses: &network::network::AddressMap, name: Option<&str>)
    -> Result<RegistryView> {
    let fleet_spec: spec::normalized::NormalizedFleet = typed(&spec.spec)?;
    let ip_of = |vm: &str| addresses.get(vm).and_then(|a| a.ip).map(|ip| ip.to_string());
    let mut placed = BTreeMap::new();
    for vm in plan.vms.iter().flatten() {
        for key in ["cpuQuota", "cpuLimit"] {
            if vm.rest.get(key).is_some_and(|v| !v.is_null() && !v.is_number()) {
                return Err(Error::value(format!("placed {key} must be a number")));
            }
        }
        placed.insert(vm.id.as_str(), &vm.rest);
    }
    let mut bound = BTreeMap::<&str, Vec<&str>>::new();
    for agent in &fleet_spec.agents {
        if let Some(vm) = agent.vm.as_deref() { bound.entry(vm).or_default().push(&agent.id); }
    }
    let raw_vms = spec.spec.get("vms").and_then(serde_json::Value::as_array);
    let mut vms = Vec::with_capacity(fleet_spec.vms.len());
    for (idx, vm) in fleet_spec.vms.iter().enumerate() {
        let plan_vm = placed.get(vm.id.as_str());
        let placed_num = |key: &str| plan_vm.and_then(|p| p.get(key)).and_then(|v| v.as_number()).cloned();
        let cpu_quota = placed_num("cpuQuota")
            .or_else(|| vm.cpu_quota.clone())
            .unwrap_or_else(|| vm.vcpu.clone());
        let cpu_limit = placed_num("cpuLimit")
            .or_else(|| vm.cpu_limit.clone())
            .unwrap_or_else(|| vm.vcpu.clone());
        let has_image = raw_vms
            .and_then(|arr| arr.get(idx))
            .is_some_and(|raw| raw.get("image").is_some_and(|v| !v.is_null()));
        vms.push(RegistryVmEntry {
            ip: ip_of(&vm.id),
            vcpus: vm.vcpu.clone(),
            cpu_quota,
            cpu_limit,
            memory_mib: vm.memory_mib.clone(),
            image: has_image.then(|| vm.image.clone()),
            agents: bound.get(vm.id.as_str()).into_iter().flatten().map(|id| (*id).to_owned()).collect(),
            memory_limit_mib: vm.memory_limit_mib.clone(),
            policy: VmPolicy {
                groups: vm.network.groups.clone(),
                peers: vm.network.peers.clone(),
                expose: vm.network.expose.clone(),
            },
            id: vm.id.clone(),
        });
    }
    let model = if fleet_spec.model.profile.is_empty() { "default".to_owned() } else { fleet_spec.model.profile.clone() };
    let agents: Vec<RegistryAgentEntry> = fleet_spec.agents.iter().map(|a| {
        RegistryAgentEntry {
            id: a.id.clone(),
            ip: a.vm.as_deref().filter(|vm| !vm.is_empty()).and_then(ip_of),
            vm: a.vm.clone(),
            app: a.app.clone().unwrap_or_else(|| "session".into()),
            // The agent's own model profile (a hybrid fleet), else the fleet's.
            model: a.model.clone().unwrap_or_else(|| model.clone()),
        }
    }).collect();
    // A hybrid fleet lists every profile its agents use (the fleet's first).
    let mut used = vec![model.clone()];
    for agent in &agents {
        if !used.contains(&agent.model) {
            used.push(agent.model.clone());
        }
    }
    let network = spec::fleet::network_of(&serde_json::Value::Object(spec.spec.clone()));
    let task = (!fleet_spec.command.is_empty() || spec.spec.contains_key("command")).then(|| fleet_spec.command.clone());
    let fleet = RegistryFleet {
        id: name.map(str::to_owned),
        task,
        agents: agents.len(),
        vms: vms.len(),
        model,
        models: (used.len() > 1).then_some(used),
        network,
        lifetime_seconds: fleet_spec.lifetime.seconds.clone(),
    };
    // spec.volumes: each volume's mount, access, scope and dataset (volumes.json), sorted by name.
    let mut vol_entries: Vec<_> = fleet_spec.volumes.iter().collect();
    vol_entries.sort_by_key(|(name, _)| *name);
    let volumes: Vec<RegistryVolumeEntry> = vol_entries.into_iter().map(|(name, v)| RegistryVolumeEntry {
        name: name.clone(),
        mount: v.mount.clone(),
        access: if v.read_only { "read" } else { "write" },
        scope: v.scope,
        source: v.seed.as_ref().and_then(RegistryVolumeSource::from_seed),
    }).collect();
    Ok(RegistryView { fleet, agents, vms, volumes })
}

/// Publish the fleet to its agents at `/fleet`: the host's `work/fleet`, exported
/// read-only and mounted by `agent-boot`.
///
/// Default: one registry listing every agent and VM. A fleet with a private volume (scope
/// `vm`): each VM gets its own (`fleet/vms/<id>`) listing only itself. An agent that can
/// neither message nor reach another VM sees the fleet but no other agents or VMs.
pub fn write_registry(deps: &Deps, work: &Path, view: RegistryView) -> Result<()> {
    let RegistryView { fleet, agents, vms, volumes } = view;
    let root = work.join(REGISTRY);
    system::mkdir_exist_ok(&root)?;
    if volumes.iter().any(|volume| volume.scope == spec::normalized::VolumeScope::Vm) {
        for vm in &vms {
            let mine: Vec<_> = agents.iter().filter(|a| a.vm.as_deref() == Some(&vm.id)).cloned().collect();
            write_view(deps, &root, &Path::new("vms").join(&vm.id), &fleet, &mine, std::slice::from_ref(vm), &volumes)?;
        }
        return Ok(());
    }
    let messaging = fleet.network.get("messaging").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let peer_network = fleet.network.get("peerNetwork").and_then(serde_json::Value::as_bool).unwrap_or(false);
    if !messaging && !peer_network {
        return write_view(deps, &root, Path::new(""), &fleet, &[], &[], &volumes);
    }
    write_view(deps, &root, Path::new(""), &fleet, &agents, &vms, &volumes)
}


/// The sequence and start time a view's previous `fleet.json` carries.
#[derive(serde::Deserialize, Default)]
struct Previous {
    #[serde(default)]
    sequence: i64,
    #[serde(default, rename = "startedAt")]
    started_at: Option<serde_json::Number>,
}

fn write_view(deps: &Deps, root: &Path, within: &Path, fleet: &RegistryFleet, agents: &[RegistryAgentEntry], vms: &[RegistryVmEntry], volumes: &[RegistryVolumeEntry]) -> Result<()> {
    let time = deps.os.time();
    let here = root.join(within);
    let previous = system::read(&here.join("fleet.json"))?.filter(|v| crate::truthy(Some(v))).map(|p| typed::<Previous>(&p)).transpose()?.unwrap_or_default();
    let sequence = previous.sequence + 1;
    let put = |name: &Path, text: &str| system::write_beneath(root, &within.join(name), text.as_bytes(), true, Some(0o755), 0o644);
    let put_record = |name: &Path, doc: &mut serde_json::Value| -> Result<()> {
        let fields = doc.as_object_mut().ok_or_else(|| Error::value("registry entry must be an object"))?;
        fields.insert("sequence".into(), sequence.into());
        fields.insert("writtenAt".into(), time.into());
        doc.sort_all_objects();
        put(name, &(crate::json_text(doc, false)? + "\n"))
    };
    put(Path::new("README.md"), REGISTRY_README)?;
    let mut entry = untyped(fleet)?;
    entry["startedAt"] = previous.started_at.map_or_else(|| time.into(), serde_json::Value::Number);
    put_record(Path::new("fleet.json"), &mut entry)?;
    let list = |key: &str, rows| serde_json::Value::Object([(key.to_owned(), rows)].into_iter().collect());
    let mut roster = list("agents", untyped(&agents)?);
    put_record(Path::new("agents.json"), &mut roster)?;
    put_record(Path::new("vms.json"), &mut list("vms", untyped(&vms)?))?;
    put_record(Path::new("volumes.json"), &mut list("volumes", untyped(&volumes)?))?;
    let ids: BTreeSet<&str> = agents.iter().map(|agent| agent.id.as_str()).collect();
    if let Some(rows) = roster["agents"].as_array_mut() {
        for (agent, row) in agents.iter().zip(rows) {
            put_record(&Path::new("agents").join(format!("{}.json", agent.id)), row)?;
        }
    }
    let folder = here.join("agents");
    if folder.is_dir() {
        for path in crate::host::checked_glob(&folder, "*.json")? {
            let name = path.file_name().unwrap().as_bytes();
            let base = name.strip_suffix(b".json").unwrap();
            let stem = if base.iter().all(|&b| b == b'.') { name } else { base };
            if !std::str::from_utf8(stem).is_ok_and(|name| ids.contains(name)) {
                std::fs::remove_file(&path).map_err(|e| Error::io(e, Some(&path)))?;
            }
        }
    }
    Ok(())
}

/// `runtime/private-volumes.json` (exportfs.PRIVATE): which volumes are private.
#[derive(serde::Deserialize, serde::Serialize, Default)]
struct PrivateRecord {
    #[serde(default)]
    volumes: Vec<String>,
    #[serde(default, skip_deserializing)]
    at: f64,
}

/// Give every VM its own directory of each private volume (scope `vm`).
///
/// The host directory is `volumes/<name>/vms/<vm-id>/`, exported to that VM alone.
/// A directory is created once, as a copy of the volume's seed (copied by the controller
/// into `volumes/<name>`); later starts, resumes and resizes keep what the VM wrote.
/// Results stay in these directories, so the node API files endpoints show them as
/// `vms/<vm-id>/...`. `runtime/private-volumes.json` records which volumes are private.
/// Returns a map of `{volume: [VMs created]}`.
pub fn make_private(deps: &Deps, work: &Path, layout: &Layout) -> Result<BTreeMap<String, Vec<String>>> {
    let marker = work.join(EXPORTFS_PRIVATE);
    let mut record: PrivateRecord = system::read(&marker)?.filter(|v| crate::truthy(Some(v))).map(|r| typed(&r)).transpose()?.unwrap_or_default();
    let mut created = BTreeMap::new();
    for name in layout.private_volumes() {
        let volume = system::lexical(&work.join("volumes").join(&name));
        let root = volume.join("vms");
        if !record.volumes.contains(&name) {
            if system::exists(&root) || std::fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(Error::control(format!(
                    "volumes.{name} is private (scope vm) and keeps each VM's files in vms/<vm-id>; its seed must not contain a top-level vms entry"
                )));
            }
            // Create the vms root directory, failing with AlreadyExists if it appeared concurrently.
            system::mkdir(&root, true, false)?;
            record.volumes.push(name.clone());
            record.volumes.sort();
            record.volumes.dedup();
            record.at = deps.os.time();
            system::atomic_json(&marker, &untyped(&record)?)?;
        }
        let fd = system::open_beneath(&volume, &["vms".to_string()], false)?; // refuses a symlink planted since
        let result = system::retry_eintr(|| unsafe { libc::fchmod(fd, 0o777) });
        let error = if result < 0 { Some(Error::last_os(None)) } else { None };
        crate::errors::finally(error.map_or(Ok(()), Err), system::close_fd(fd))?;
        let mut seed: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&volume).map_err(|e| Error::io(e, Some(&volume)))? {
            let entry = entry.map_err(|e| Error::io(e, Some(&volume)))?;
            if entry.file_name() != "vms" {
                seed.push(entry.path());
            }
        }
        seed.sort();
        let mut made = Vec::new();
        for network::policy::Vm { id, .. } in &layout.vms {
            let target = system::lexical(&root.join(id));
            if system::exists(&target) {
                continue;
            }
            let partial = system::lexical(&root.join(format!(".{id}.partial")));
            if system::exists(&partial) {
                deps.os.run(&["rm".into(), "-rf".into(), "--one-file-system".into(), partial.clone().into_os_string()], 600.0)?;
            }
            system::mkdir(&partial, false, false)?;
            if !seed.is_empty() {
                let mut argv: Vec<std::ffi::OsString> = vec!["cp".into(), "-a".into(), "--reflink=auto".into()];
                argv.extend(seed.iter().map(|p| p.as_os_str().to_owned()));
                argv.push(partial.clone().into_os_string());
                deps.os.run(&argv, 600.0)?;
            }
            chmod(&partial, 0o777)?;
            std::fs::rename(&partial, &target).map_err(|e| {
                let mut error = Error::io(e, Some(&partial));
                error.filename2 = Some(target.to_string_lossy().into_owned().into());
                error
            })?;
            made.push(id.clone());
        }
        created.insert(name, made);
    }
    Ok(created)
}

/// Set permissions on `path` via `chmod(2)`.
pub fn chmod(path: &Path, mode: u32) -> Result<()> {
    system::check_path(path, "chmod")?;
    let name = c_name(path.as_os_str().as_bytes())?;
    if unsafe { libc::chmod(name.as_ptr(), mode as libc::mode_t) } == -1 {
        return Err(Error::last_os(Some(path)));
    }
    Ok(())
}

/// Return each VM's own export directories in a fleet with private volumes:
/// its registry `fleet/vms/<id>` and `volumes/<name>/vms/<id>` for each private volume.
pub fn private_paths(work: &Path, layout: &Layout) -> Vec<PathBuf> {
    let names = layout.private_volumes();
    if names.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for network::policy::Vm { id, .. } in &layout.vms {
        out.push(system::lexical(&work.join(REGISTRY).join("vms").join(id)));
        for name in &names {
            out.push(system::lexical(&work.join("volumes").join(name).join("vms").join(id)));
        }
    }
    out
}

/// Write the egress CA certificate into the read-only registry each VM mounts at `/fleet`,
/// so `agent-boot` can trust it and no guest can replace it (a guest-writable volume would
/// let any VM swap in its own CA for every VM that booted after it). With private volumes,
/// write it into each VM's own registry.
pub fn egress_ca(work: &Path, layout: &Layout) -> Result<()> {
    let ca = work.join("network").join("proxy-ca").join(CA_CERT);
    if !system::exists(&ca) {
        return Ok(());
    }
    let cert = system::read_file(&ca, Ok)?;
    let places = if layout.private_volumes().is_empty() {
        vec![PathBuf::new()]
    } else {
        layout.vms.iter().map(|vm| Path::new("vms").join(&vm.id)).collect()
    };
    for within in places {
        system::write_beneath_bytes(&work.join(REGISTRY), &within.join("egress-ca.pem"), cert.as_deref(), true, Some(0o755), 0o644)?;
    }
    Ok(())
}

// The rebind drain and the in-place reclaim wait are config driver.* keys (Tunables).

/// applied to a running VM's cgroup in place
pub const LIVE_VM_KEYS: &[&str] = &["cpuQuota", "cpuLimit"];

/// Compare the open spec fields as written. Deserializing a harness Fleet would equate
/// absent fields with defaults and lose changes that require pausing the harness.
fn same_fields(before: &Fields, after: &Fields, skip: &[&str]) -> bool {
    let kept = |key: &str| !skip.contains(&key);
    before.iter().all(|(k, v)| !kept(k) || after.get(k) == Some(v))
        && after.keys().all(|k| !kept(k) || before.contains_key(k))
}

fn members<'a>(body: &'a Fields, key: &str) -> Result<Vec<(&'a str, &'a Fields)>> {
    let Some(rows) = body.get(key) else { return Ok(Vec::new()) };
    rows.as_array().ok_or_else(|| Error::value(format!("{key} must be a list")))?.iter().map(|row| {
        let fields = row.as_object().ok_or_else(|| Error::value(format!("{key} entry must be an object")))?;
        let id = fields.get("id").and_then(serde_json::Value::as_str).ok_or_else(|| Error::value(format!("{key} entry needs an id")))?;
        if key == "agents" && fields.get("vm").is_some_and(|v| !v.is_null() && !v.is_string()) {
            return Err(Error::value("agent vm must be a string"));
        }
        Ok((id, fields))
    }).collect()
}

/// Agent moves and CPU changes safe to apply with the harness running. A plain rebind
/// permits only VM additions/removals and moves between existing bindings.
pub fn live_changes(applied: Option<&Fields>, spec: &Fields, allow_cpu_and_lifetime: bool) -> Result<Option<(BTreeMap<String, String>, Vec<String>)>> {
    let Some(before) = applied.filter(|b| !b.is_empty()) else { return Ok(None) };
    let old_agents = members(before, "agents")?;
    let agents = members(spec, "agents")?;
    let old_vms = members(before, "vms")?;
    let vms = members(spec, "vms")?;
    let skip: &[&str] = if allow_cpu_and_lifetime { &["agents", "vms", "lifetime"] } else { &["agents", "vms"] };
    if !same_fields(before, spec, skip) || old_agents.len() != agents.len() { return Ok(None); }
    let wanted: BTreeMap<_, _> = vms.iter().copied().collect();
    let keys = if allow_cpu_and_lifetime { LIVE_VM_KEYS } else { &[] };
    if old_vms.iter().any(|(id, vm)| wanted.get(id).is_some_and(|now| !same_fields(vm, now, keys))) {
        return Ok(None);
    }
    let mut moved = BTreeMap::new();
    for ((id, old), (next, new)) in old_agents.into_iter().zip(agents) {
        if id != next || !same_fields(old, new, &["vm"]) { return Ok(None); }
        match (old.get("vm").and_then(|v| v.as_str()), new.get("vm").and_then(|v| v.as_str())) {
            (a, b) if a == b => (),
            (Some(_), Some(vm)) if wanted.contains_key(vm) => { moved.insert(id.to_owned(), vm.to_owned()); }
            _ => return Ok(None),
        }
    }
    let prior: BTreeMap<_, _> = old_vms.into_iter().collect();
    let mut cpu: Vec<_> = vms.into_iter().filter(|(id, vm)| prior.get(id).is_some_and(|old| keys.iter().any(|k| vm.get(*k) != old.get(*k))))
        .map(|(id, _)| id.to_owned()).collect();
    cpu.sort();
    Ok(Some((moved, cpu)))
}

/// Log each VM of a stored fleet whose memory shape the current grammar refuses
/// (`fleet::memory_shape_error` applies at create and resize). The fleet starts as it was
/// stored so resume is never stranded. Returns the lines logged.
pub fn stored_shape_warnings(deps: &Deps, uid: &str, document: &crate::hostops::FleetDocument) -> Result<Vec<String>> {
    let spec: spec::normalized::NormalizedFleet = typed(&document.spec)?;
    // one line per shape, not per VM: a group repeats one shape
    let mut shapes: Vec<((serde_json::Number, serde_json::Number), Vec<String>)> = Vec::new();
    for vm in spec.vms {
        if !(vm.memory_mib.is_i64() || vm.memory_mib.is_u64()) {
            continue;
        }
        let guarantee = vm.memory_mib;
        let key = (guarantee.clone(), vm.memory_limit_mib.unwrap_or(guarantee));
        match shapes.iter_mut().find(|(k, _)| *k == key) {
            Some((_, ids)) => ids.push(vm.id),
            None => shapes.push((key, vec![vm.id])),
        }
    }
    let mut lines = Vec::new();
    for ((guarantee, ceiling), ids) in &shapes {
        let problem = spec::fleet::memory_shape_error(&guarantee.clone().into(), &ceiling.clone().into());
        if let Some(problem) = problem.filter(|p| !p.is_empty()) {
            lines.push(format!(
                "fleet {uid}: {} VM(s) ({}...): {problem} (stored before this rule: started as stored; a resize is held to it)",
                ids.len(), ids[0]
            ));
        }
    }
    for line in &lines {
        deps.os.stderr(line);
    }
    Ok(lines)
}

/// Report whether a workspace is the node's own work rather than a fleet's run: a
/// standalone image build (`projects/_build-*`) or an image preparation VM inside any
/// workspace (`<work>/preparations/<name>`). Node work is not a fleet (no fleet quota,
/// though a build workspace has a disk bound of its own) and is never packed into a run archive.
pub fn node_work(workspace: &Path) -> bool { build_work(workspace) || workspace.parent().is_some_and(|parent| parent.ends_with("preparations")) }

/// Report whether a workspace belongs to a standalone image build (`projects/_build-*`):
/// one XFS project with the build's disk bound. Its preparation VM's workspace
/// (`_build-*/preparations/<name>`) is inside it and inherits that project; it is never
/// admitted on its own.
pub fn build_work(workspace: &Path) -> bool { workspace.file_name().is_some_and(|name| name.as_bytes().starts_with(b"_build-")) }

// ------------------------------------------------------------------ the real operating system

// Dropping a child polls once; still-running children are parked and reaped on the next spawn.

struct RealChild { child: Option<std::process::Child>, returncode: Option<i32> }
impl Process for RealChild {
    fn pid(&self) -> i64 { self.child.as_ref().unwrap().id() as i64 }
    fn poll(&mut self) -> Option<i32> {
        self.returncode = self.returncode.or_else(|| poll_child(self.child.as_mut().unwrap()));
        self.returncode
    }
}
impl Drop for RealChild {
    fn drop(&mut self) {
        if self.poll().is_none() {
            ACTIVE.lock().unwrap().push(self.child.take().unwrap());
        }
    }
}

/// The operating system itself. `launcher` and `connection_log` are the command
/// prefixes used to launch helper processes.
#[derive(Clone)]
pub struct RealOs {
    pub launcher: Vec<String>,
    pub connection_log: Vec<String>,
}

impl RealOs {
    /// Reap retained job children even when no new subprocesses are started.
    pub fn reap_children() {
        cleanup_children();
    }
}

impl Default for RealOs {
    fn default() -> Self {
        Self { launcher: vec!["launcher".into()], connection_log: vec!["connection_log".into()] }
    }
}

pub(crate) fn clock_ns(clock: libc::clockid_t) -> i128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(clock, &mut ts) };
    i128::from(ts.tv_sec) * 1_000_000_000 + i128::from(ts.tv_nsec)
}

/// Convert nanoseconds to seconds without rounding exact integral seconds.
pub fn clock_seconds(ns: i128) -> f64 {
    if ns % 1_000_000_000 == 0 { (ns / 1_000_000_000) as f64 } else { ns as f64 / 1e9 }
}

impl Os for RealOs {
    fn time(&self) -> f64 { clock_seconds(self.time_ns()) }
    fn monotonic(&self) -> f64 { clock_seconds(clock_ns(libc::CLOCK_MONOTONIC)) }
    fn sleep(&self, seconds: f64) {
        if seconds > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
    }
    fn time_ns(&self) -> i128 { clock_ns(libc::CLOCK_REALTIME) }
    fn alive(&self, identity: Option<&kernel::process::Identity>) -> bool { identity.is_some_and(kernel::process::Identity::alive) }
    fn process_identity(&self, pid: i64) -> Option<system::ProcessIdentity> { system::process_identity(pid) }
    fn signal_owned(&self, identity: &kernel::process::Identity, signum: i32) -> Result<bool> { Ok(identity.signal(signum)?) }
    fn run(&self, argv: &[std::ffi::OsString], timeout: f64) -> Result<String> { Ok(system::run_os(argv, &system::RunOptions { timeout: Some(timeout), ..Default::default() })?) }
    fn getpid(&self) -> i64 { std::process::id() as i64 }
    fn geteuid(&self) -> u32 { unsafe { libc::geteuid() } }
    fn waitpid_nohang(&self, pid: i64) -> Result<()> {
        let pid = i32::try_from(pid).map_err(|_| Error::new("Overflow", "pid out of range for waitpid"))?;
        let mut status = 0;
        if system::retry_eintr(|| unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) }) < 0 {
            return Err(Error::last_os(None));
        }
        Ok(())
    }
    fn which(&self, name: &str) -> Option<String> {
        let executable = |path: &Path| {
            CString::new(path.as_os_str().as_bytes()).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
                && !path.is_dir()
        };
        if name.contains('/') { return executable(Path::new(name)).then(|| name.into()); }
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
        if path.is_empty() { return None; }
        std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| executable(p))
            .map(|p| p.to_string_lossy().into_owned())
    }
    fn popen(&self, argv: &[std::ffi::OsString], stdout: Option<&std::fs::File>, stderr: &std::fs::File) -> Result<Box<dyn Process>> {
        use std::os::unix::process::CommandExt;
        use std::process::Command;
        use std::os::fd::AsRawFd;
        let Some(program) = argv.first() else { return Err(Error::index("command argv is empty")) };
        cleanup_children();
        let mut command = Command::new(program);
        command.args(&argv[1..]);
        let null = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null").map_err(|e| Error::io(e, None))?;
        let input = null.as_raw_fd();
        let out = stdout.unwrap_or(&null).as_raw_fd();
        let err = stderr.as_raw_fd();
        // Borrow parent descriptors; only the child redirects them in pre_exec.
        unsafe {
            command.pre_exec(move || {
                let duplicate = |fd| {
                    let copy = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
                    if copy < 0 { Err(std::io::Error::last_os_error()) } else { Ok(copy) }
                };
                let out = if out == 0 { duplicate(out)? } else { out };
                let err = if err <= 1 { duplicate(err)? } else { err };
                for (src,dst) in [(input,0),(out,1),(err,2)] {
                    let rc = if src == dst { libc::fcntl(dst, libc::F_SETFD, 0) } else { libc::dup2(src,dst) };
                    if rc < 0 { return Err(std::io::Error::last_os_error()); }
                }
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = system::spawn_command(&mut command, argv)?;
        Ok(Box::new(RealChild { child: Some(child), returncode: None }))
    }
    fn launcher(&self) -> Vec<String> { self.launcher.clone() }
    fn connection_log(&self) -> Vec<String> { self.connection_log.clone() }
    fn stderr(&self, line: &str) { eprintln!("{line}") }
    fn print_exc(&self, error: &Error) { eprintln!("{}", error.traceback()) }
}

#[cfg(test)]
mod large_fleet_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn large_fleet_indexes() {
        let size = 2048usize;
        let machines: Vec<_> = (0..size).map(|i| json!({"id": i.to_string()})).collect();
        let agents: Vec<_> = (0..size).map(|i| json!({"id": i.to_string(), "vm": i.to_string()})).collect();
        let spec = json!({"vms": machines, "agents": agents});
        let RegistryView { fleet, agents, vms, .. } = registry_view(&crate::hostops::FleetDocument { spec: spec.as_object().unwrap().clone(), ..Default::default() }, &serde::Deserialize::deserialize(&spec).unwrap(), &Default::default(), None).unwrap();
        assert_eq!((fleet.vms, fleet.agents, vms.len(), agents.len()), (size, size, size, size));
        assert_eq!(vms[0].agents, ["0"]);
        assert_eq!(vms[size - 1].agents, [(size - 1).to_string()]);
        let (moved, cpu) = live_changes(spec.as_object(), spec.as_object().unwrap(), true).unwrap().unwrap();
        assert_eq!(json!([moved, cpu]), json!([{}, []]));
        assert_eq!(json!(live_changes(spec.as_object(), spec.as_object().unwrap(), false).unwrap().unwrap().0), json!({}));
    }
}

// ------------------------------------------------------------------ resources

/// A refusal or failure of the resource ledger or placement, under the class the host
/// protocol reports it as. A shortfall keeps its MiB (`mib`: a whole count stays an
/// integer) and a refusal its cause.
pub fn resource_error(error: resources::Error) -> Error {
    use resources::Kind::*;
    let class = match error.kind {
        Control => "ControlError",
        Capacity => "Capacity",
        ReclaimNeeded => "ReclaimNeeded",
        AwaitingReclaim => "AwaitingReclaim",
        Deferred => "Deferred",
        BurstHeld => "BurstHeld",
        Unavailable => "Unavailable",
        StopPreempted => "StopPreempted",
        PermissionStale => "PermissionStale",
        GateRefused => "GateRefused",
        Busy => "Busy",
        Io => "IoError",
        NotFound => "NotFound",
        WouldBlock => "WouldBlock",
        Denied => "PermissionDenied",
        Invalid => "InvalidValue",
        Other => "Runtime",
    };
    let mut out = Error::from_rendered(class, error.message);
    out.errno = error.errno;
    if let Some(mib) = error.mib {
        let whole = mib.is_finite() && mib.fract() == 0.0 && mib.abs() < 9.0e15;
        out.attrs.set("mib", if whole { (mib as i64).into() } else { mib.into() });
    }
    if let Some(cause) = error.cause {
        out.attrs.set("cause", cause.into());
    }
    out.cause = error.source.map(|e| Box::new(resource_error(*e)));
    out
}

/// A VM crate failure under the class the host protocol reports (a refused VMM request keeps its `status`).
pub fn vms_error(err: resources::vms::Error) -> Error {
    let mut out = Error::from_rendered(resources::vms::recovery_class(&err), err.message.clone());
    out.errno = err.errno;
    if let Some(status) = resources::vms::firecracker_status(&err) {
        out.attrs.set("status", serde_json::Value::from(status));
    }
    out
}

/// A failure of the memory reclaimer's reads, under the class it names (a refused VMM
/// request keeps its HTTP `status`).
pub fn reclaim_error(error: crate::memreclaim::Error) -> Error {
    let mut out = Error::from_rendered(&error.class, error.text);
    out.errno = error.errno;
    if let Some(status) = error.status {
        out.attrs.set("status", status.into());
    }
    out
}

/// A failure of the execution meter, under the class it names (a refusal keeps its cause).
pub fn meter_error(error: meter::errors::Error) -> Error {
    let mut out = Error::from_rendered(error.class(), error.message);
    out.errno = error.errno;
    if let Some(cause) = error.cause {
        out.attrs.set("cause", cause.into());
    }
    out
}

#[cfg(test)]
mod registry_contract {
    use super::*;

    #[test]
    fn repeated_vm_ids_keep_the_same_agents_in_manifest_order() {
        let raw = serde_json::json!({"vms":[{"id":"v"},{"id":"v"},{"id":"empty"}],
            "agents":[{"id":"z","vm":"v"},{"id":"a","vm":"v"}]});
        let view = registry_view(&crate::hostops::FleetDocument { spec: raw.as_object().unwrap().clone(), ..Default::default() }, &Default::default(), &Default::default(), None).unwrap();
        assert_eq!(view.vms[0].agents, ["z","a"]);
        assert_eq!(view.vms[1].agents, view.vms[0].agents);
        assert!(view.vms[2].agents.is_empty());
    }

    #[test]
    fn registry_relays_typed_network_and_cpu_fields() {
        let raw = serde_json::json!({"vms":[{"id":"w","vcpu":4,"network":{"groups":["web"],"peers":"none",
            "expose":[{"port":8080,"protocol":"tcp","to":["api"]}]}}]});
        let view = registry_view(&crate::hostops::FleetDocument { spec: raw.as_object().unwrap().clone(), ..Default::default() }, &Default::default(), &Default::default(), None).unwrap();
        let vm = serde_json::to_value(&view.vms[0]).unwrap();
        assert_eq!(vm["vcpus"], 4);
        assert_eq!(vm["groups"], serde_json::json!(["web"]));
        assert_eq!(vm["peers"], "none");
        assert_eq!(vm["expose"][0]["port"], 8080);
    }
}
