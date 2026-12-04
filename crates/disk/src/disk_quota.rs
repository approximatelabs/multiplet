//! XFS project quotas for guest data and image builds. A separate overhead
//! project tracks host records. Admission reserves room for journals and stops.

use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::FromPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::fd::RawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::Value;

use crate::amount::{amount, arithmetic, extremum, Operation};
use crate::errors::{Error, Result};
use crate::quota_records::FinalUsage;
pub use crate::amount::Amount;
pub use crate::quota_records::{Growth, GrowthParts, Limits, Project, Registry, State};
use crate::system::{self, locked, RunOptions};
use crate::exports::system::atomic_json;

pub type Map = serde_json::Map<String, Value>;

pub const MIB: i128 = 1 << 20;
pub const FIRST_PROJECT_ID: i64 = 1_000_000;
pub const LAST_PROJECT_ID: i64 = 0xFFFF_FFFE;
/// The workspace directories that are the tenant's data (see the module doc).
pub const TENANT: [&str; 3] = ["vms", "crashed-unrecovered", "volumes"];

/// A build whose project is within this of its block limit failed at the limit: the
/// write XFS refused is what would have crossed it (a guest's disk writes come in
/// pieces of at most a few MiB).
pub const BUILD_FULL_SLACK: i128 = 64 * MIB;
/// Without reserveMiB, the reserve is this share of the filesystem.
pub const RESERVE_FRACTION: f64 = 0.05;
pub const FSTAB: &str = "mount the node's data filesystem with prjquota: add prjquota to its options in /etc/fstab or \
the .mount unit (Options=loop,discard,prjquota for a loop file), then unmount and mount it \
again (XFS cannot turn quotas on by remount; drain the node first). For an XFS root filesystem, \
boot with rootflags=prjquota. node/docs/operations.md, Disk quotas";

pub(crate) fn path_field(record: &Map, key: &str) -> Result<PathBuf> {
    let value = record.get(key).ok_or_else(|| Error::Fault(crate::errors::Fault::MissingField, format!("{key:?}")))?;
    let text = value.as_str().ok_or_else(|| Error::Argument(format!("{key} must be a path string")))?;
    Ok(crate::exports::system::lexical_path(Path::new(&crate::exports::text::fsencode(text)?)))
}

pub(crate) fn indexed_record_error(value: &Value, key: &str) -> Error {
    if value.is_object() {
        Error::Fault(crate::errors::Fault::MissingField, format!("Missing field {key:?}"))
    } else {
        Error::Argument(format!("Expected an object with {key:?}"))
    }
}

fn positive_part(value: Amount) -> Result<Amount> {
    extremum(Amount::default(), value, true)
}

fn mib(value: &Amount) -> Result<Amount> {
    arithmetic(value, Operation::FloorDivide, &amount(MIB))
}

fn remaining(free: i128, committed: &Amount, need: &Amount) -> Result<Amount> {
    arithmetic(&arithmetic(&amount(free), Operation::Subtract, committed)?, Operation::Subtract, need)
}

fn at_least(used: &BigInt, bound: &Amount) -> Result<bool> {
    Ok(bound.cmp_int(used)?.is_le())
}

/// Whether an optional JSON field has a nonempty value.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(crate) fn integer(value: &Value) -> Result<BigInt> {
    let invalid = || Error::Invalid(format!("Expected an integer, got {value}"));
    match value {
        Value::Number(n) if n.is_f64() && n.as_f64().is_some() => {
            BigInt::from_f64(value.as_f64().ok_or_else(invalid)?).ok_or_else(invalid)
        }
        Value::Number(n) => n.as_str().parse().map_err(|_| invalid()),
        Value::Bool(b) => Ok(BigInt::from(u8::from(*b))),
        Value::String(s) => s.trim().parse().map_err(|_| invalid()),
        _ => Err(invalid()),
    }
}

fn checked_dict(value: &Value) -> Result<&Map> {
    value.as_object().ok_or_else(|| Error::Fault(crate::errors::Fault::MissingAttribute, "Expected a quota object".into()))
}

fn floor_div(a: impl Into<BigInt>, b: impl Into<BigInt>) -> BigInt {
    a.into().div_floor(&b.into()) // b is positive wherever this is used
}

// --------------------------------------------------------------------------- //
// Settings
// --------------------------------------------------------------------------- //
/// The disk settings published to the controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(rename = "fleetMiB")]
    pub fleet_mib: u64,
    #[serde(rename = "vmMiB")]
    pub vm_mib: u64,
    #[serde(rename = "fleetInodes")]
    pub fleet_inodes: u64,
    #[serde(rename = "vmInodes")]
    pub vm_inodes: u64,
    #[serde(rename = "maxMiB")]
    pub max_mib: u64,
    #[serde(rename = "maxInodes")]
    pub max_inodes: u64,
    #[serde(rename = "stopHeadroomMiB")]
    pub stop_headroom_mib: u64,
    #[serde(rename = "stopHeadroomInodes")]
    pub stop_headroom_inodes: u64,
    #[serde(rename = "journalMiB")]
    pub journal_mib: u64,
    #[serde(rename = "journalAgentMiB")]
    pub journal_agent_mib: u64,
    #[serde(rename = "growthIncidentGB")]
    pub growth_incident_gb: u64,
    #[serde(rename = "buildMiB")]
    pub build_mib: u64,
    #[serde(rename = "buildInodes")]
    pub build_inodes: u64,
    #[serde(rename = "reserveMiB")]
    pub reserve_mib: Option<u64>,
}

pub fn settings() -> Settings {
    let config = multiplet_config::get();
    let (l, q) = (&config.limits, &config.quota);
    Settings {
        fleet_mib: l.default_fleet_disk_mib,
        vm_mib: l.default_vm_disk_mib,
        fleet_inodes: l.default_fleet_inodes,
        vm_inodes: l.default_vm_inodes,
        max_mib: l.max_fleet_disk_mib,
        max_inodes: l.max_fleet_inodes,
        stop_headroom_mib: q.stop_headroom_mib,
        stop_headroom_inodes: q.stop_headroom_inodes,
        journal_mib: q.journal_mib,
        journal_agent_mib: q.journal_agent_mib,
        growth_incident_gb: q.growth_incident_gb,
        build_mib: q.build_mib.unwrap_or(l.default_fleet_disk_mib),
        build_inodes: q.build_inodes.unwrap_or(l.default_fleet_inodes),
        reserve_mib: q.reserve_mib,
    }
}

#[derive(Default, Deserialize)]
struct RequestedLimits {
    #[serde(rename = "diskMiB", default, deserialize_with = "requested_amount")]
    disk_mib: Option<Amount>,
    #[serde(default, deserialize_with = "requested_amount")]
    inodes: Option<Amount>,
}

fn requested_amount<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<Amount>, D::Error> {
    Amount::deserialize(de).map(Some)
}

#[derive(Deserialize)]
struct QuotaSpec {
    #[serde(rename = "diskQuota")]
    requested: Option<RequestedLimits>,
    vms: Option<Vec<serde::de::IgnoredAny>>,
    agents: Option<Vec<serde::de::IgnoredAny>>,
}

impl QuotaSpec {
    fn decode<'a>(body: impl serde::Deserializer<'a, Error = serde_json::Error>) -> Result<Self> {
        Self::deserialize(body).map_err(|e| Error::Invalid(format!("Invalid fleet quota: {e}")))
    }

    fn limits(&self, settings: &Settings) -> Result<Limits> {
        fn limit(field: &str, asked: Option<Amount>, max: u64, default: u128) -> Result<Amount> {
            if let Some(value) = asked {
                if value.cmp_int(&max.into())?.is_gt() {
                    return Err(Error::control(format!("storage.quota.{field} {value} exceeds this node's maximum {max}")));
                }
                Ok(value)
            } else {
                Ok(amount(default.min(max.into())))
            }
        }
        let count = self.vms.as_ref().map_or(0, Vec::len) as u128;
        let disk = u128::from(settings.fleet_mib) + u128::from(settings.vm_mib) * count;
        let inodes = u128::from(settings.fleet_inodes) + u128::from(settings.vm_inodes) * count;
        let asked = self.requested.as_ref();
        Ok(Limits {
            disk_mib: limit("diskMiB", asked.and_then(|a| a.disk_mib.clone()), settings.max_mib, disk)?,
            inodes: limit("inodes", asked.and_then(|a| a.inodes.clone()), settings.max_inodes, inodes)?,
            expected_mib: None,
        })
    }

    fn allowance(&self, settings: &Settings) -> BigInt {
        let agents = self.agents.as_ref().map_or(0, Vec::len);
        (BigInt::from(settings.journal_mib) + BigInt::from(settings.journal_agent_mib) * agents) * MIB
    }
}

/// A fleet's requested limits, or the node defaults scaled by the VM count.
pub fn limits_of(spec: &Value, _config: Option<&Value>) -> Result<Limits> {
    QuotaSpec::decode(spec)?.limits(&settings())
}

/// Hard limits include two copies of the image disks and the build allowance.
/// Admission holds the allocated blocks of those copies when known.
pub fn build_limits<T: Into<Value>>(disk_mib: T, _config: Option<&Value>, allocated_mib: Option<T>) -> Result<Limits> {
    let settings = settings();
    let base = BigInt::from(settings.build_mib);
    let limit: BigInt = integer(&disk_mib.into())? * 2 + &base;
    let expected = match allocated_mib.map(Into::into).filter(|v| !v.is_null()) {
        None => limit.clone(),
        Some(allocated) => limit.clone().min(integer(&allocated)? * 2 + base),
    };
    Ok(Limits { disk_mib: amount(limit), inodes: amount(settings.build_inodes), expected_mib: Some(amount(expected)) })
}

/// What a build that reached its bound failed with (failures.describe keeps it).
pub fn build_bound_error(limits: &Limits, what: &str) -> String {
    let (value, unit) = if what == "inodes" { (&limits.inodes, "files") } else { (&limits.disk_mib, "MiB") };
    let text = value.to_string();
    let end = text.find(['.', 'e', 'E']).unwrap_or(text.len());
    let start = usize::from(text.starts_with('-'));
    let mut formatted = text[..start].to_owned();
    for (i, c) in text[start..end].chars().enumerate() {
        if i > 0 && (end - start - i) % 3 == 0 { formatted.push(','); }
        formatted.push(c);
    }
    let bound = format!("{formatted}{} {unit}", &text[end..]);
    format!("storage: the image build exceeded its disk bound of {bound} (the image's disk and what the \
setup script writes there): write less during setup, or ask for a larger build bound on this \
node (diskQuota.buildMiB, buildInodes)")
}

/// The node API's ``limits`` additions.
pub fn published_limits(_config: Option<&Value>) -> Result<Map> {
    // Include defaults too so a control plane computes a fleet's quota the same way this
    // node does (`multiplet_spec::limits::seed_quota_errors`).
    let c = multiplet_config::get();
    let rows = multiplet_config::KEYS.iter().filter(|k| k.limit.is_some() && k.legacy.first().is_some_and(|(p, _)| p.starts_with("diskQuota.")));
    Ok(rows.map(|k| (k.name["limits.".len()..].to_string(), c.value(k.name).unwrap_or_default())).collect())
}

// --------------------------------------------------------------------------- //
// The filesystem
// --------------------------------------------------------------------------- //
fn unescape(field: &str) -> String {
    field.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
}

/// ``{mount, fstype, source, options}`` of a mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub mount: PathBuf,
    /// Flags on this mount itself, independent of filesystem-wide superblock options.
    pub vfs_options: BTreeSet<String>,
    pub fstype: String,
    pub source: String,
    pub options: BTreeSet<String>,
}

pub const MOUNTINFO: &str = "/proc/self/mountinfo";
pub const SYS_BLOCK: &str = "/sys/block";

/// ``{mount, fstype, source, options}`` of the mount holding ``path``.
pub fn mount_of(path: &Path, mountinfo: &Path) -> Result<Mount> {
    let mut path = system::resolve(path)?;
    while fs::metadata(&path).is_err() {
        match path.parent() {
            Some(parent) => path = parent.to_path_buf(),
            None => break,
        }
    }
    let mut best: Option<Mount> = None;
    let missing = || Error::Fault(crate::errors::Fault::MissingIndex, "index out of bounds".into());
    let text = system::read_text(mountinfo)?;
    for line in text.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let Some(dash) = fields.iter().position(|f| *f == "-") else {
            continue;
        };
        let point = PathBuf::from(unescape(fields.get(4).ok_or_else(missing)?));
        if path != point && !(path.starts_with(&point) && point.is_absolute()) {
            continue;
        }
        if best.as_ref().map(|b| point.components().count() >= b.mount.components().count()).unwrap_or(true) {
            let vfs_options: BTreeSet<String> = fields.get(5).ok_or_else(missing)?.split(',').map(str::to_string).collect();
            let mut options = vfs_options.clone();
            options.extend(fields.get(dash + 3).ok_or_else(missing)?.split(',').map(str::to_string));
            best = Some(Mount {
                mount: point.components().collect(),
                vfs_options,
                fstype: fields.get(dash + 1).ok_or_else(missing)?.to_string(),
                source: unescape(fields.get(dash + 2).ok_or_else(missing)?),
                options,
            });
        }
    }
    best.ok_or_else(|| Error::control(format!("no mount holds {}", crate::exports::text::fsdecode(path.as_os_str()))))
}

/// None, or what stops ``path`` from having enforced XFS project quotas.
pub fn quota_problem(path: &Path, mountinfo: &Path) -> Result<Option<String>> {
    let mount = match mount_of(path, mountinfo) {
        Ok(mount) => mount,
        Err(exc) if exc.is_os() || exc.is_control() => return Ok(Some(format!("cannot read the mount of {}: {}", crate::exports::text::fsdecode(path.as_os_str()), exc))),
        Err(exc) => return Err(exc),
    };
    if mount.fstype != "xfs" {
        return Ok(Some(format!(
            "{} is on {} ({}); per-fleet disk quotas need XFS project quotas: put controlRoot on XFS (node/docs/operations.md, Requirements)",
            crate::exports::text::fsdecode(path.as_os_str()), mount.fstype, crate::exports::text::fsdecode(mount.mount.as_os_str()))));
    }
    if !mount.options.contains("prjquota") {
        let state = if mount.options.contains("pqnoenforce") { "accounts project quota without enforcing it" } else { "is mounted without prjquota" };
        return Ok(Some(format!("{} ({}) {}: {}", crate::exports::text::fsdecode(mount.mount.as_os_str()), mount.source, state, FSTAB)));
    }
    Ok(None)
}

/// Return `(free bytes, size bytes)` from `statvfs(path)`.
pub fn statvfs_space(path: &Path) -> Result<(i128, i128)> {
    crate::exports::paths::check_path(path,"statvfs")?;
    let name = c_path(path)?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(name.as_ptr(), &mut st) } != 0 {
        return Err(Error::last_os(Some(path)));
    }
    Ok((st.f_bavail as i128 * st.f_frsize as i128, st.f_blocks as i128 * st.f_frsize as i128))
}

/// ``(free bytes, size bytes)`` the filesystem holding ``path`` can really use.
///
/// A loop-mounted file is bounded by its backing filesystem too: the file's
/// allocated but unused blocks can be reused, beyond that every new block needs
/// one on the backing filesystem.
pub fn space(backend: &dyn Backend, path: &Path, mountinfo: &Path, sys_block: &Path) -> Result<(i128, i128)> {
    let (mut free, mut size) = backend.space(path)?;
    let source = mount_of(path, mountinfo)?.source;
    if source.starts_with("/dev/loop") {
        let backing = (|| -> Result<(i128, (i128, i128))> {
            let name = Path::new(&source).file_name().map(OsStr::to_os_string).unwrap_or_default();
            let text = system::read_text(&sys_block.join(name).join("loop/backing_file"))?;
            let backing = PathBuf::from(text.trim());
            let allocated = fs::metadata(&backing).map_err(|e| Error::from_io(&e, Some(&backing)))?.blocks() as i128 * 512;
            let parent = backing.parent().map(Path::to_path_buf).unwrap_or_default();
            Ok((allocated, backend.space(if parent.as_os_str().is_empty() { Path::new(".") } else { &parent })?))
        })();
        let (allocated, (backing_free, backing_size)) = match backing {
            Ok(found) => found,
            Err(exc) if exc.is_os() => return Ok((free, size)),
            Err(exc) => return Err(exc),
        };
        let reusable = (allocated - (size - free)).max(0);
        free = free.min(backing_free + reusable);
        size = size.min(backing_size);
    }
    Ok((free, size))
}

// --------------------------------------------------------------------------- //
// Project labels
// --------------------------------------------------------------------------- //
use crate::exports::exportfs::{quota_attrs, quota_label, PROJINHERIT};

fn c_path(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Invalid("embedded null byte".into()))
}

fn open(path: &Path, flags: libc::c_int) -> Result<RawFd> {
    crate::exports::paths::check_path(path,"open")?;
    let name = c_path(path)?;
    let fd = loop {
        let fd = unsafe { libc::open(name.as_ptr(), flags) };
        if fd >= 0 || std::io::Error::last_os_error().kind()!=std::io::ErrorKind::Interrupted { break fd; }
    };
    if fd < 0 { Err(Error::last_os(Some(path))) } else { Ok(fd) }
}

fn close_fd(fd: RawFd) -> Result<()> {
    if unsafe { libc::close(fd) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
}

fn fstat(fd: RawFd) -> Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 { Err(Error::last_os(None)) } else { Ok(st) }
}

/// ``(fd, is directory)`` of ``name`` below ``dir_fd`` when it is a regular file or a
/// directory, else None. Never through a symlink; a device, fifo or socket is
/// never opened (it is looked at through O_PATH first, then reopened by descriptor).
fn open_labelable(name: &OsStr, dir_fd: RawFd) -> Result<Option<(RawFd, bool)>> {
    let c_name = CString::new(name.as_bytes()).map_err(|_| Error::Invalid("embedded null byte".into()))?;
    let handle = loop {
        let fd = unsafe { libc::openat(dir_fd, c_name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd >= 0 || std::io::Error::last_os_error().kind()!=std::io::ErrorKind::Interrupted {break fd;}
    };
    if handle < 0 {
        let error = Error::last_os(Some(Path::new(name)));
        return if error.errno() == Some(libc::ENOENT) { Ok(None) } else { Err(error) }; // removed meanwhile
    }
    let found = (|| {
        let mode = fstat(handle)?.st_mode & libc::S_IFMT;
        if mode != libc::S_IFREG && mode != libc::S_IFDIR {
            return Ok(None);
        }
        let directory = mode == libc::S_IFDIR;
        let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC | if directory { libc::O_DIRECTORY } else { 0 };
        Ok(Some((open(Path::new(&format!("/proc/self/fd/{handle}")), flags)?, directory)))
    })();
    close_fd(handle).and(found)
}

/// ``vms/<vm>/jail``: a VM's jail, whose chroot links files of both projects.
fn in_jail(trail: &[OsString], name: &OsStr) -> bool {
    name == "jail" && trail.len() >= 2 && trail[trail.len() - 2] == "vms"
}

fn names(fd: RawFd) -> Result<Vec<OsString>> {
    // Entry names in the directory, in the order the filesystem yields them.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(Error::last_os(None));
    }
    let stream = unsafe { libc::fdopendir(copy) };
    if stream.is_null() {
        let error = Error::last_os(None);
        unsafe { libc::close(copy) };
        return Err(error);
    }
    unsafe { libc::rewinddir(stream) };
    let mut out = Vec::new();
    loop {
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let errno = unsafe { *libc::__errno_location() };
            if errno != 0 {
                unsafe { libc::closedir(stream) };
                return Err(Error::from_errno(errno, None).with_fd(fd));
            }
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            out.push(OsString::from_vec(name.to_vec()));
        }
    }
    unsafe { libc::closedir(stream) };
    Ok(out)
}

/// The labeller ``label_tree`` calls for every file and directory: ``label`` unless a
/// test records instead.
pub type Labeller<'a> = &'a mut dyn FnMut(RawFd, u32, bool) -> Result<bool>;

struct Descriptors(Vec<(RawFd, std::vec::IntoIter<OsString>)>);

impl Drop for Descriptors {
    fn drop(&mut self) {
        for (fd, _) in &self.0 {
            unsafe { libc::close(*fd) };
        }
    }
}

/// Give ``path`` and everything below it ``project``, every directory the inherit
/// flag: what ``xfs_quota project -s`` does, except that it never descends into a
/// name in ``skip`` (directly below ``path``) or a VM's jail, never follows a symlink,
/// never opens a device, fifo or socket and never leaves the filesystem. A directory
/// is labelled before it is listed, so a file made in it meanwhile inherits the label.
/// Holds one descriptor per level and the names down to the current directory, at most
/// WALK_DEPTH_MAX levels: a directory nested deeper is labelled (so what is made in it
/// inherits) but not listed, and the walk says how many it left. Returns how many
/// labels changed.
pub fn label_tree(path: &Path, project: u32, skip: &[&str], labeller: Option<Labeller>) -> Result<usize> {
    label_tree_bounded(path, project, skip, labeller, system::WALK_DEPTH_MAX, &mut std::io::stderr())
}

/// `label_tree` with an explicit depth bound and log sink (for tests).
pub fn label_tree_bounded(path: &Path, project: u32, skip: &[&str], labeller: Option<Labeller>, depth_max: usize,
                          log: &mut dyn Write) -> Result<usize> {
    let mut real = quota_label;
    let labeller: Labeller = match labeller { Some(given) => given, None => &mut real };
    let top = open(path, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)?;
    let mut stack = Descriptors(vec![(top, Vec::new().into_iter())]);
    // the names of the open directories, top first
    let mut trail: Vec<OsString> = vec![path.file_name().map(OsStr::to_os_string).unwrap_or_default()];
    let mut skipped = 0usize;
    let device = fstat(top)?.st_dev;
    let mut changed = labeller(top, project, true)? as usize;
    stack.0[0].1 = names(top)?.into_iter();
    while let Some((fd, todo)) = stack.0.last_mut() {
        let fd = *fd;
        let Some(name) = todo.next() else {
            if let Some((done, _)) = stack.0.pop() {
                close_fd(done)?;
            }
            trail.pop();
            continue;
        };
        if (trail.len() == 1 && name.to_str().map(|n| skip.contains(&n)).unwrap_or(false)) || in_jail(&trail, &name) {
            continue;
        }
        let Some((child, directory)) = open_labelable(&name, fd)? else {
            continue;
        };
        let mut keep = false;
        let step = (|| -> Result<()> {
            if fstat(child)?.st_dev != device {
                return Ok(());
            }
            changed += labeller(child, project, directory)? as usize;
            if directory && stack.0.len() >= depth_max {
                skipped += 1;
            } else if directory {
                let listing = names(child)?.into_iter();
                stack.0.push((child, listing));
                trail.push(name.clone());
                keep = true;
            }
            Ok(())
        })();
        if !keep {
            close_fd(child)?;
        }
        step?;
    }
    if skipped > 0 {
        let _ = writeln!(log, "label_tree: {} directories under {} are nested deeper than {} and were not listed",
                         skipped, crate::exports::text::fsdecode(path.as_os_str()), depth_max);
    }
    Ok(changed)
}

/// ``(project id, inherits)`` of a directory or file, or None where the filesystem
/// has no project labels (or ``path`` is gone).
pub fn label_of(path: &Path) -> Option<(i64, bool)> {
    try_label_of(path).ok().flatten().map(|(project, inherit)| (i64::from(project), inherit))
}

fn try_label_of(path: &Path) -> Result<Option<(u32, bool)>> {
    let fd = match open(path, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) {
        Ok(fd) => fd,
        Err(e) if e.is_os() => return Ok(None),
        Err(e) => return Err(e),
    };
    let found = quota_attrs(fd).ok();
    if unsafe {libc::close(fd)} < 0 {return Err(Error::last_os(None));}
    Ok(found.map(|v| (v[3], v[0] & PROJINHERIT != 0)))
}

/// A VM's jail chroot links the image and kernel (overhead) and the VM's disk
/// (tenant): it must not inherit, or one of the links fails with EXDEV. Nothing to do
/// where the filesystem has no project labels.
pub fn inherit_off(path: &Path) -> Result<bool> {
    let fd = open(path, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)?;
    let out = (|| {
        let Ok(found) = quota_attrs(fd) else {
            return Ok(false);
        };
        if found[0] & PROJINHERIT == 0 {
            return Ok(false);
        }
        match quota_label(fd, found[3], false) {
            Err(exc) if exc.is_os() => Err(Error::control(format!("cannot clear the project inheritance of {}: {}", crate::exports::text::fsdecode(path.as_os_str()), exc))),
            other => other,
        }
    })();
    close_fd(fd).and(out)
}

/// ``<work>/<name>`` (created) as tenant data: in the project of ``<work>/vms``,
/// inheriting. For a TENANT directory first made while the fleet runs (a reset VM's
/// preserved disk, ``crashed-unrecovered``); the next start labels it in any case.
pub fn tenant_directory(work: &Path, name: &str) -> Result<PathBuf> {
    let path = system::path_join(work,Path::new(name));
    system::mkdir_p(&path)?;
    if let Some((project, true)) = try_label_of(&crate::exports::system::lexical_path(work).join("vms"))? {
        let fd = open(&path, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)?;
        if let Err(exc) = quota_label(fd, project, true) {
            if exc.is_os() {
                println!("disk quota: {} stays in the workspace's project: {}", crate::exports::text::fsdecode(path.as_os_str()), exc);
            } else {
                close_fd(fd)?;
                return Err(exc);
            }
        }
        close_fd(fd)?;
    }
    Ok(path)
}

/// One project's usage in a report.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Used {
    pub bytes: BigInt,
    pub inodes: BigInt,
}

/// ``{project id: {"bytes", "inodes"}}``.
pub type Usage = indexmap::IndexMap<BigInt, Used>;

/// Filesystem quota operations required by `Quotas` (`Xfs` in production, or a fake in tests).
pub trait Backend: Send + Sync {
    /// The mounted filesystem (``backend.mount``).
    fn mount(&self) -> String;
    /// ``path``'s tree (but ``skip``) into ``project``.
    fn assign(&self, path: &Path, project: BigInt, skip: &[&str]) -> Result<()>;
    fn has_label(&self, path: &Path, project: &BigInt) -> bool {
        self.label_of(path).is_some_and(|(id, inherit)| inherit && &id == project)
    }
    /// Hard limits; 0 removes a limit.
    fn limit(&self, project: BigInt, block_bytes: BigInt, inodes: BigInt) -> Result<()>;
    fn limit_amounts(&self, project: &BigInt, blocks: &Amount, files: &Amount) -> Result<()> {
        self.limit(project.clone(), blocks.integer()?, files.integer()?)
    }
    /// ``{project id: {"bytes", "inodes"}}`` of every project with a quota record.
    fn report(&self) -> Result<Usage>;
    fn label_of(&self, path: &Path) -> Option<(BigInt, bool)>;
    /// The project id the filesystem holds for ``path`` (0: none).
    fn project_of(&self, path: &Path) -> BigInt;
    /// ``(free bytes, size bytes)`` of the filesystem holding ``path``.
    fn space(&self, path: &Path) -> Result<(i128, i128)>;
    /// The same hard limits inside the export image mounted at ``path`` (an XFS of its
    /// own); false when no image is mounted there or it has no project.
    fn limit_export(&self, path: &Path, block_bytes: BigInt, inodes: BigInt) -> Result<bool>;
}

/// Quota limits and reports (``xfs_quota`` in expert mode) and project labels
/// (ioctl) on one mounted filesystem.
pub struct Xfs {
    pub mount: String,
}

impl Xfs {
    pub fn new(mount: impl Into<String>) -> Self {
        Xfs { mount: mount.into() }
    }

    fn run(&self, command: &str) -> Result<String> {
        let argv = ["xfs_quota", "-x", "-c", command, self.mount.as_str()].map(str::to_string);
        system::run(&argv, &RunOptions::timeout(multiplet_config::get().quota.tool_timeout_s))
    }
}

/// The ``xfs_quota`` command setting hard limits; block bytes round up to whole KiB.
pub fn limit_command(project: &BigInt, block_bytes: BigInt, inodes: &BigInt) -> String {
    format!("limit -p bhard={}k ihard={} {}", -floor_div(-block_bytes, 1024), inodes, project)
}

/// ``{project id: {"bytes", "inodes"}}`` from ``xfs_quota``'s block (KiB) and inode reports.
pub fn parse_report(blocks: &str, inodes: &str) -> Usage {
    let mut out = Usage::new();
    for (text, scale, is_blocks) in [(blocks, 1024i128, true), (inodes, 1, false)] {
        for line in text.lines() {
            // #id used soft hard warns [grace]. One kind per report: a running grace
            // period ("[7 days]") is several words.
            let mut fields = line.split_whitespace();
            let (Some(id), Some(used)) = (fields.next().and_then(|id| id.strip_prefix('#')), fields.next()) else {
                continue;
            };
            let Ok(id) = id.parse::<BigInt>() else {
                continue;
            };
            let entry = out.entry(id).or_default();
            let Ok(used) = used.parse::<BigInt>() else {
                continue;
            };
            if is_blocks { entry.bytes = used * scale } else { entry.inodes = used * scale }
        }
    }
    out
}
impl Backend for Xfs {
    fn mount(&self) -> String {
        self.mount.clone()
    }

    /// ``path``'s tree (but ``skip``) into ``project``: label_tree.
    fn assign(&self, path: &Path, project: BigInt, skip: &[&str]) -> Result<()> {
        let project = u32::try_from(project).map_err(|_| Error::Fault(crate::errors::Fault::InvalidProject,
            "XFS project ID must fit in an unsigned 32-bit integer".into()))?;
        label_tree(path, project, skip, None).map(|_| ())
    }

    /// Hard limits; 0 removes a limit.
    fn limit(&self, project: BigInt, block_bytes: BigInt, inodes: BigInt) -> Result<()> {
        self.run(&limit_command(&project, block_bytes, &inodes)).map(|_| ())
    }

    /// ``{project id: {"bytes", "inodes"}}`` of every project with a quota record.
    fn report(&self) -> Result<Usage> {
        Ok(parse_report(&self.run("report -p -b -n -N")?, &self.run("report -p -i -n -N")?))
    }

    fn label_of(&self, path: &Path) -> Option<(BigInt, bool)> {
        label_of(path).map(|(id,flag)|(id.into(),flag))
    }

    /// The project id XFS holds for ``path`` (0: none).
    fn project_of(&self, path: &Path) -> BigInt {
        label_of(path).map(|found| found.0.into()).unwrap_or_default()
    }

    fn space(&self, path: &Path) -> Result<(i128, i128)> {
        statvfs_space(path)
    }

    fn limit_export(&self, path: &Path, block_bytes: BigInt, inodes: BigInt) -> Result<bool> {
        Ok(exportfs().limit(path, block_bytes, inodes)?)
    }
}

/// Whether this workspace's local storage has been released.
fn storage_released(work: &Path) -> Result<bool> {
    #[derive(serde::Deserialize)]
    struct Record { local: Local }
    #[derive(serde::Deserialize)]
    struct Local {
        #[serde(rename = "state", deserialize_with = "released")]
        released: bool,
    }
    fn released<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<bool, D::Error> {
        Ok(String::deserialize(de)? == "released")
    }
    // The run storage record (nodecore::run_storage); none: a fleet that never stopped.
    let released = match system::read_text(&work.join("runtime/run-storage.json")) {
        Ok(text) => serde_json::from_str::<Record>(&text).is_ok_and(|r| r.local.released),
        Err(error) if error.is_os() || matches!(error, Error::Fault(crate::errors::Fault::Utf8, _)) => false,
        Err(error) => return Err(error),
    };
    Ok(released)
}

/// The process's one export module (one lock directory and unmount guard).
pub fn exportfs() -> &'static crate::exports::exportfs::Exportfs {
    static MODULE: std::sync::OnceLock<crate::exports::exportfs::Exportfs> = std::sync::OnceLock::new();
    MODULE.get_or_init(|| crate::exports::exportfs::Exportfs::new(Arc::new(crate::exports::unmounts::Unmounts::default())))
}

// --------------------------------------------------------------------------- //
// Fleet projects
// --------------------------------------------------------------------------- //
/// Whether a lifecycle operation holds ``work``'s lock (a start in progress).
pub fn busy(work: &Path) -> Result<bool> {
    crate::exports::paths::check_path(work,"")?;
    let Ok(handle) = fs::File::open(work.join("runtime/lifecycle.lock")) else {
        return Ok(false); // never created here
    };
    if !handle.metadata().is_ok_and(|m| !m.is_dir()) { return Ok(false); }
    use std::os::fd::AsRawFd;
    let result = loop {
        if unsafe { libc::flock(handle.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {break Ok(false);}
        let error = Error::last_os(None);
        if error.errno()==Some(libc::EINTR) {continue;}
        break if error.is_would_block() {Ok(true)} else {Err(error)};
    };
    multiplet_kernel::fs::unlock(&handle); // before the close: a child forked meanwhile shares it
    system::close_file(handle).and(result)
}

/// What of a fleet's overhead is its image copies (reflinked from the node's image
/// store, so mostly shared on disk), without walking its tree: one stat per image.
fn images_bytes(work: &Path) -> Result<i128> {
    crate::exports::paths::check_path(work,"scandir")?;
    let mut images = 0;
    let Ok(entries) = fs::read_dir(work.join("images")).and_then(|it| it.collect::<std::io::Result<Vec<_>>>()) else {
        return Ok(0);
    };
    for entry in entries {
        if let Ok(found) = fs::metadata(entry.path().join("prepared.ext4")) {
            images += found.blocks() as i128 * 512;
        }
    }
    Ok(images)
}

/// What grows, for the growth incident: the workspace's top directories by what they hold.
/// Anything else (the staged kernel, the run folder's small files) is ``other``.
pub const GROWTH_PARTS: [(&str, &str); 8] = [
    ("requests", "captures"), ("network", "egress"), ("agents", "journals"), ("executions", "commands"),
    ("telemetry", "telemetry"), ("history", "history"), ("images", "images"), ("preparations", "images"),
];

/// ``{part: allocated bytes}`` of a fleet's overhead (GROWTH_PARTS): one walk of its
/// workspace but the TENANT directories, never following a symlink or leaving the
/// filesystem. Files removed meanwhile are skipped.
pub fn growth_parts(work: &Path) -> Result<GrowthParts> {
    crate::exports::paths::check_path(work, "lstat")?;
    let mut out = GrowthParts::new();
    let Ok(device) = fs::symlink_metadata(work).map(|st| st.dev()) else {
        return Ok(out);
    };
    let tops: Vec<fs::DirEntry> = match fs::read_dir(work).and_then(|entries| entries.collect()) {
        Ok(tops) => tops,
        Err(_) => return Ok(out),
    };
    for top in tops {
        let name = top.file_name();
        if name.to_str().map(|n| TENANT.contains(&n)).unwrap_or(false) {
            continue;
        }
        let part = name.to_str().and_then(|n| GROWTH_PARTS.iter().find(|(dir, _)| *dir == n)).map(|(_, part)| *part).unwrap_or("other");
        let mut total: i128 = 0;
        let mut stack = vec![top.path()];
        while let Some(entry) = stack.pop() {
            let Ok(st) = fs::symlink_metadata(&entry) else {
                continue;
            };
            if st.dev() != device {
                continue;
            }
            total += st.blocks() as i128 * 512;
            if st.is_dir() {
                if let Ok(children) = fs::read_dir(&entry) {
                    stack.extend(children.map_while(std::result::Result::ok).map(|child| child.path()));
                }
            }
        }
        let before = out.get(part).map(Amount::integer).transpose()?.unwrap_or_default();
        out.insert(part.to_string(), amount(before + total));
    }
    Ok(out)
}

#[derive(Debug, Serialize)]
pub struct GrowthIncident {
    severity: &'static str,
    fleet: String,
    bytes: Amount,
    passed_bytes: Amount,
    growing: GrowthParts,
    summary: String,
}

pub fn growth_incident(name: &str, growth: &Growth) -> Result<GrowthIncident> {
    let mut parts = growth.parts.clone();
    for part in ["captures", "egress", "journals"] {
        parts.entry(part.into()).or_default();
    }
    let gb = |part: &Amount| part.as_float().map(|bytes| bytes / 1e9);
    let mut parts = parts.into_iter().map(|(part, size)| Ok((part, gb(&size)?, size)))
        .collect::<Result<Vec<_>>>()?;
    parts.sort_by(|a, b| b.1.total_cmp(&a.1));
    let default_step = amount(10i128.pow(12));
    let step = if growth.step_bytes.cmp_int(&0.into())?.is_eq() { &default_step } else { &growth.step_bytes };
    let passed_bytes = arithmetic(&growth.steps, Operation::Multiply, step)?;
    let passed_tb = passed_bytes.as_float()? / 1e12;
    let total_gb = gb(&growth.bytes)?;
    let named = parts.iter().map(|(part, gb, _)| format!("{part} {gb:.1} GB"))
        .collect::<Vec<_>>().join(", ");
    Ok(GrowthIncident {
        severity: "warning",
        fleet: name.into(),
        bytes: growth.bytes.clone(),
        passed_bytes,
        growing: parts.into_iter().map(|(part, _, bytes)| (part, bytes)).collect(),
        summary: format!("{name}: Multiplet's records for it passed {passed_tb} TB ({total_gb:.1} GB): {named}; it keeps running"),
    })
}

fn has_status_root(config: Option<&Value>) -> Result<bool> {
    let Some(value) = config.filter(|c| truthy(Some(c))) else { return Ok(false); };
    Ok(truthy(checked_dict(value)?.get("hostRoot")))
}

fn read_status(root: &Path, relative: &Path) -> Result<Option<Value>> {
    let result = system::read_record::<Value>(&root.join(relative));
    match result {
        Err(e) if e.is_os() || matches!(e, Error::Invalid(_) | Error::Fault(crate::errors::Fault::Encoding | crate::errors::Fault::Utf8 | crate::errors::Fault::InvalidJson, _)) => Ok(None),
        other => other,
    }
}

fn status_root(config: &Value) -> Result<PathBuf> {
    Ok(system::path_join(&path_field(config.as_object().ok_or_else(|| indexed_record_error(config, "hostRoot"))?, "hostRoot")?,Path::new("disk-quota")))
}

fn fleet_view_path(uid: &str) -> Result<PathBuf> {
    Ok(Path::new("fleets").join(crate::exports::text::fsencode(&format!("{uid}.json"))?))
}

/// A fleet's published quota view, or None. It lives under hostRoot, never in
/// the workspace: a full fleet could not take another file.
pub fn fleet_status(config: Option<&Value>, uid: &str) -> Result<Option<Value>> {
    if !has_status_root(config)? || uid.contains('/') || uid.is_empty() { return Ok(None); }
    let Ok(relative) = fleet_view_path(uid) else { return Ok(None) };
    read_status(&status_root(config.unwrap())?, &relative)
}

/// A fleet's whole footprint on the node from its published view: its tenant data
/// and Multiplet's records for it. None without a view.
pub fn footprint_bytes(status: Option<&Value>) -> Result<Option<Value>> {
    let Some(status) = status.filter(|v| truthy(Some(v))) else { return Ok(None); };
    let status = checked_dict(status)?;
    let Some(used) = status.get("used_bytes").filter(|v| v.is_boolean() || v.as_number().is_some_and(|n| !n.is_f64() || n.as_f64().is_none())) else { return Ok(None); };
    let extra = status.get("overhead").filter(|v| truthy(Some(v))).map(checked_dict).transpose()?
        .and_then(|o| o.get("bytes")).filter(|v| truthy(Some(v)));
    let used = amount(integer(used)?);
    let extra = extra.map(|v| Amount::deserialize(v).map_err(|e| Error::Invalid(e.to_string()))).transpose()?.unwrap_or_default();
    serde_json::to_value(arithmetic(&used, Operation::Add, &extra)?).map(Some).map_err(|e| Error::Invalid(e.to_string()))
}

/// The node's published disk view (``<hostRoot>/disk-quota/status.json``), or None.
pub fn node_status(config: Option<&Value>) -> Result<Option<Value>> {
    if !has_status_root(config)? { return Ok(None); }
    read_status(&status_root(config.unwrap())?, Path::new("status.json"))
}

pub type Clock = Arc<dyn Fn() -> Amount + Send + Sync>;

/// Project ids, limits and admission for the fleets of one node.
///
/// A record keeps the fleet's tenant ``project`` and its ``overhead`` project, its
/// spec limits (``diskMiB``, ``inodes``), what is applied to the tenant project
/// (``applied``: block bytes and inodes), whether the workspace is labelled
/// (``assigned``), the journal ``allowance`` admission holds while it runs, and the
/// last growth step its overhead passed (``growth``; see the module doc). A fleet
/// under its limit starts with the stop headroom free (``_applied``: max(limit, usage +
/// headroom), at most limit + headroom), so a fleet that filled itself can resume,
/// checkpoint and clean up; a stop allows the limit plus the headroom. ``backend`` (an
/// ``Xfs``) and ``mountinfo`` are replaceable for tests. Every change holds
/// ``<hostRoot>/disk-quota/lock``, which serializes admissions.
pub struct Quotas {
    pub root: PathBuf,
    pub projects: PathBuf,
    pub mountinfo: PathBuf,
    pub sys_block: PathBuf,
    clock: Mutex<Clock>,
    backend: Mutex<Option<Arc<dyn Backend>>>,
}

/// Configuration options for constructing `Quotas` (backend, mountinfo, sysfs block path, and clock).
pub struct QuotaOptions {
    pub backend: Option<Arc<dyn Backend>>,
    pub mountinfo: PathBuf,
    pub sys_block: PathBuf,
    pub clock: Clock,
}

impl Default for QuotaOptions {
    fn default() -> Self {
        QuotaOptions {
            backend: None,
            mountinfo: PathBuf::from(MOUNTINFO),
            sys_block: PathBuf::from(SYS_BLOCK),
            clock: Arc::new(|| Amount::from_float(multiplet_kernel::clock::wall_time()).expect("wall clock is finite")),
        }
    }
}

fn project_mut<'a>(records: &'a mut indexmap::IndexMap<String, Project>, uid: &str) -> Result<&'a mut Project> {
    records.get_mut(uid).ok_or_else(|| Error::Invalid(format!("Missing quota project for {uid}")))
}

fn already_measured(record: &Project, steps: &BigInt) -> Result<bool> {
    match &record.growth {
        Some(growth) => Ok(growth.steps.cmp_int(steps)?.is_ge()),
        None => Ok(steps <= &0.into()),
    }
}

impl Quotas {
    pub fn new(config: Value, options: QuotaOptions) -> Result<Self> {
        let root = status_root(&config)?;
        let projects = system::path_join(&path_field(config.as_object().ok_or_else(|| indexed_record_error(&config, "controlRoot"))?, "controlRoot")?, Path::new("projects"));
        Ok(Quotas {
            root,
            projects,
            mountinfo: options.mountinfo,
            sys_block: options.sys_block,
            clock: Mutex::new(options.clock),
            backend: Mutex::new(options.backend),
        })
    }

    /// Return the current clock reading in seconds.
    pub fn now(&self) -> f64 {
        self.timestamp().as_float().expect("clock is finite")
    }

    fn timestamp(&self) -> Amount {
        let clock = self.clock.lock().expect("the clock").clone();
        clock()
    }

    /// Replace the clock source (used by tests to advance past the refresh interval).
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.lock().expect("the clock") = clock;
    }

    /// The backend: an ``Xfs`` on the mount holding the projects, made at first use.
    pub fn backend(&self) -> Result<Arc<dyn Backend>> {
        let mut backend = self.backend.lock().expect("the backend");
        if backend.is_none() {
            let mount = mount_of(&self.projects, &self.mountinfo)?.mount;
            *backend = Some(Arc::new(Xfs::new(crate::exports::text::fsdecode(mount.as_os_str()))));
        }
        Ok(backend.as_ref().expect("made above").clone())
    }

    pub fn require(&self) -> Result<()> {
        match quota_problem(&self.projects, &self.mountinfo)? {
            Some(problem) => Err(Error::control(format!("disk quotas unavailable: {problem}"))),
            None => Ok(()),
        }
    }

    fn lock(&self) -> Result<system::Locked> {
        locked(&self.root.join("lock"))
    }

    pub fn registry(&self) -> Result<Registry> {
        Ok(system::read_record(&self.root.join("projects.json"))?.unwrap_or_default())
    }

    pub fn save(&self, registry: &Registry) -> Result<()> {
        atomic_json(&self.root.join("projects.json"), registry)
    }

    /// Release a deleted workspace's projects and inspection record.
    pub fn forget(&self, uid: &str, work: &Path) -> Result<()> {
        self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            if let Some(record) = registry.fleets.get_mut(uid) {
                if record.work != work || work.exists() {
                    return Err(Error::control("fleet workspace still holds its quota project"));
                }
                self.backend()?.limit(record.project.clone(), 0.into(), 0.into())?;
                registry.fleets.shift_remove(uid);
                self.save(&registry)?;
            }
            let path = self.root.join("fleets").join(format!("{uid}.json"));
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(Error::from_io(&err, Some(&path))),
            }
        })
    }

    pub fn reserve_bytes(&self, size: i128) -> BigInt {
        match settings().reserve_mib {
            Some(reserve) => BigInt::from(reserve) * MIB,
            None => BigInt::from_f64(size as f64 * RESERVE_FRACTION).unwrap(),
        }
    }

    fn headroom(&self) -> (BigInt, BigInt) {
        let settings = settings();
        (BigInt::from(settings.stop_headroom_mib) * MIB, settings.stop_headroom_inodes.into())
    }

    /// ``(block bytes, inodes)`` a running fleet's tenant project is held to: its
    /// limit, or its usage plus the stop headroom when that is more, and never more than
    /// the limit plus one headroom. Without that bound every re-admission of a fleet that
    /// had filled itself granted another headroom above its usage, so recovering or
    /// resuming it repeatedly would raise its limit without bound. A fleet whose one
    /// project still counts its whole workspace
    /// (``split`` false) has its journals in it and keeps the unbounded rule until its
    /// next start splits it.
    fn applied(&self, limits: &Limits, used: &Used, split: bool) -> Result<(Amount, Amount)> {
        let (blocks, inodes) = self.headroom();
        let disk = arithmetic(&limits.disk_mib, Operation::Multiply, &amount(MIB))?;
        let applied_bytes = extremum(disk.clone(), amount(&used.bytes + &blocks), true)?;
        let files = &limits.inodes;
        let applied_files = extremum(files.clone(), amount(&used.inodes + &inodes), true)?;
        if !split {
            return Ok((applied_bytes, applied_files));
        }
        Ok((extremum(applied_bytes, arithmetic(&disk, Operation::Add, &amount(blocks))?, false)?,
            extremum(applied_files, arithmetic(files, Operation::Add, &amount(inodes))?, false)?))
    }

    /// A stop gets a headroom above the larger of the last limit and current usage.
    /// The split tenant project may consume at most two headrooms over its spec.
    fn stop_limits(&self, record: &Project, used: &Used) -> Result<(Amount, Amount)> {
        let wanted = self.stop_headroom(record, used)?;
        if !record.split() { return Ok(wanted); }
        let limits = record.limits()?;
        let (blocks, inodes) = self.headroom();
        let disk = arithmetic(&limits.disk_mib, Operation::Multiply, &amount(MIB))?;
        let ceiling = arithmetic(&disk, Operation::Add, &amount(2 * blocks))?;
        let files = arithmetic(&limits.inodes, Operation::Add, &amount(2 * inodes))?;
        Ok((extremum(wanted.0, ceiling, false)?, extremum(wanted.1, files, false)?))
    }

    fn stop_headroom(&self, record: &Project, used: &Used) -> Result<(Amount, Amount)> {
        let (blocks, files) = self.headroom();
        let bytes = extremum(record.applied.0.clone(), amount(&used.bytes), true)?;
        let count = extremum(record.applied.1.clone(), amount(&used.inodes), true)?;
        Ok((arithmetic(&bytes, Operation::Add, &amount(blocks))?,
            arithmetic(&count, Operation::Add, &amount(files))?))
    }

    fn used(usage: &Usage, record: &Project) -> Used {
        usage.get(&record.project).cloned().unwrap_or_default()
    }

    fn overhead_used(usage: &Usage, record: &Project) -> Used {
        record.overhead.as_ref().and_then(|id| usage.get(id)).cloned().unwrap_or_default()
    }

    /// What a running fleet may still write with the stop and journal allowances.
    pub fn held(&self, record: &Project, usage: &Usage) -> Result<Amount> {
        let upper = arithmetic(&record.applied.0, Operation::Add, &amount(self.headroom().0))?;
        let tenant = positive_part(arithmetic(&upper, Operation::Subtract, &amount(Self::used(usage, record).bytes))?)?;
        let zero = Amount::default();
        let allowance = if record.split() { record.allowance.as_ref().unwrap_or(&zero) } else { &zero };
        arithmetic(&tenant, Operation::Add, allowance)
    }

    /// Reuse a recovered project's label only when no other record owns it.
    fn allocate(&self, registry: &mut Registry, usage: &Usage, path: Option<&Path>, also: &[BigInt]) -> Result<BigInt> {
        let taken: HashSet<_> = registry.fleets.values().chain(registry.builds.values())
            .flat_map(|record| std::iter::once(&record.project).chain(record.overhead.iter()))
            .chain(also)
            .collect();
        if let Some(path) = path.filter(|path| path.exists()) {
            let mine = self.backend()?.project_of(path);
            if mine >= FIRST_PROJECT_ID.into() && !taken.contains(&mine) {
                return Ok(mine);
            }
        }
        let project = usage.keys().filter(|id| **id >= FIRST_PROJECT_ID.into())
            .chain(taken)
            .max()
            .map_or_else(|| registry.next.clone(), |last| registry.next.clone().max(last + 1));
        if project > LAST_PROJECT_ID.into() {
            return Err(Error::control("disk quota: XFS project ids are exhausted"));
        }
        registry.next = &project + 1;
        Ok(project)
    }

    /// Forget removed workspaces and release stopped fleets whose run data has left.
    pub fn sweep(&self, registry: &mut Registry) -> Result<()> {
        let uids: Vec<_> = registry.fleets.keys().cloned().collect();
        for uid in uids {
            let record = registry.fleets.get_mut(&uid).expect("fleet in registry");
            if !record.work.exists() {
                self.backend()?.limit(record.project.clone(), 0.into(), 0.into())?;
                registry.fleets.shift_remove(&uid);
                let view = self.root.join("fleets").join(crate::exports::text::fsencode(&format!("{uid}.json"))?);
                match fs::remove_file(&view) {
                    Err(e) if e.raw_os_error() != Some(libc::ENOENT) => return Err(Error::from_io(&e, Some(&view))),
                    _ => {}
                }
            } else if !matches!(record.state, State::Released | State::Active) && storage_released(&record.work)? {
                let usage = self.backend()?.report()?;
                self.release(record, Some(&usage))?;
                self.publish(registry, &usage, Some(&uid))?;
            }
        }
        let uids: Vec<_> = registry.builds.keys().cloned().collect();
        for uid in uids {
            let record = &registry.builds[&uid];
            if !record.work.exists() {
                self.backend()?.limit(record.project.clone(), 0.into(), 0.into())?;
                registry.builds.shift_remove(&uid);
            }
        }
        Ok(())
    }

    fn commitments(&self, registry: &mut Registry, usage: &Usage, uid: &str, allocated: &HashSet<&str>) -> Result<Amount> {
        let mut total = Amount::default();
        for (other, record) in &mut registry.fleets {
            if other == uid || record.state != State::Active {
                continue;
            }
            if !allocated.contains(other.as_str()) && !busy(&record.work)? {
                record.state = State::Stopped;
                continue;
            }
            total = arithmetic(&total, Operation::Add, &self.held(record, usage)?)?;
        }
        arithmetic(&total, Operation::Add, &self.build_commitments(registry, usage, Some(uid))?)
    }

    /// Hold the rest of each live build's expected usage and stop headroom.
    fn build_commitments(&self, registry: &mut Registry, usage: &Usage, uid: Option<&str>) -> Result<Amount> {
        let mut total = Amount::default();
        for (other, record) in &mut registry.builds {
            if Some(other.as_str()) == uid || record.state != State::Active {
                continue;
            }
            if !busy(&record.work)? {
                record.state = State::Idle;
                continue;
            }
            let upper = arithmetic(&Self::build_expected(&record.limits()?)?, Operation::Add, &amount(self.headroom().0))?;
            let held = positive_part(arithmetic(&upper, Operation::Subtract, &amount(Self::used(usage, record).bytes))?)?;
            total = arithmetic(&total, Operation::Add, &held)?;
        }
        Ok(total)
    }

    /// A pre-split project's ID becomes overhead on the next start without a live VM.
    fn record(&self, registry: &mut Registry, usage: &Usage, uid: &str, work: &Path, limits: &Limits, running: bool) -> Result<Project> {
        if let Some(found) = registry.fleets.get_mut(uid) {
            if found.state == State::Released {
                found.state = State::Stopped;
                found.released_at = None;
                found.final_usage = None;
            }
            let mut record = found.clone();
            if !record.split() && !running {
                let old = record.project.clone();
                self.backend()?.limit(old.clone(), 0.into(), 0.into())?;
                record.project = self.allocate(registry, usage, None, std::slice::from_ref(&old))?;
                record.overhead = Some(old);
                record.applied = Default::default();
                record.assigned = false;
            }
            return Ok(record);
        }
        let overhead = self.allocate(registry, usage, Some(work), &[])?;
        let tenant_dir = TENANT.iter().map(|name| work.join(name)).find(|path| path.is_dir());
        let project = self.allocate(registry, usage, tenant_dir.as_deref(), std::slice::from_ref(&overhead))?;
        let mut record = Project::new(project, Some(overhead), work);
        record.set_limits(limits);
        Ok(record)
    }

    /// Label the workspace: the overhead project on it (TENANT directories aside)
    /// unless it has it already, then the tenant project on each TENANT directory. A
    /// labelled workspace is checked: each TENANT directory (a restore makes a volume
    /// again under the workspace's label) with each VM's directory, and every other
    /// directory at its top (a switch back to a release without the split put PINNED
    /// into the tenant project): one label read each, a walk only where one is wrong.
    fn label(&self, work: &Path, record: &Project) -> Result<()> {
        let backend = self.backend()?;
        let tenant = &record.project;
        let overhead = record.overhead.as_ref().expect("split project");
        // Pre-create `vms/` before labeling so it receives the tenant project instead of
        // inheriting the workspace's overhead project on first launch.
        let vms = work.join("vms");
        system::mkdir_one(&vms)?;
        let assigned = record.assigned;
        if !assigned {
            backend.assign(work, overhead.clone(), &TENANT)?;
        } else {
            let mut paths: Vec<PathBuf> = fs::read_dir(work).and_then(|entries| entries.map(|e| e.map(|e| e.path())).collect())
                .map_err(|e| Error::from_io(&e, Some(work)))?;
            paths.sort_by_cached_key(|path| crate::exports::paths::filename_key(path.as_os_str()));
            for path in paths {
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
                if !TENANT.contains(&name) && path.is_dir() && !path.is_symlink() && !backend.has_label(&path, overhead) {
                    backend.assign(&path, overhead.clone(), &[])?;
                }
            }
        }
        for name in TENANT {
            let path = work.join(name);
            if path.is_symlink() || !path.is_dir() {
                continue;
            }
            if !assigned || !backend.has_label(&path, tenant) {
                backend.assign(&path, tenant.clone(), &[])?;
            } else if name == "vms" {
                let children = fs::read_dir(&path).and_then(|it| it.collect::<std::io::Result<Vec<_>>>()).map_err(|e| Error::from_io(&e, Some(&path)))?;
                for child in children {
                    let vm = child.path();
                    if vm.is_dir() && !vm.is_symlink() && !backend.has_label(&vm, tenant) {
                        backend.assign(&vm, tenant.clone(), &[])?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Make ``work`` the fleet's projects, the tenant one at its limits, admitting
    /// it against free space unless it is running already (``allocated`` holds the
    /// uids with a host allocation); a running fleet is checked only for growth.
    /// Capacity when it does not fit now, ControlError when it never can.
    /// Returns its record. ``spec`` is the fleet spec as a JSON map or value.
    pub fn admit<'a>(&self, uid: &str, work: &Path, spec: impl serde::Deserializer<'a, Error = serde_json::Error>, allocated: &[&str]) -> Result<Project> {
        self.require()?;
        let normalized = crate::exports::system::lexical_path(work);
        let work = normalized.as_path();
        let settings = settings();
        let spec = QuotaSpec::decode(spec)?;
        let limits = spec.limits(&settings)?;
        let allowance = spec.allowance(&settings);
        let running = allocated.contains(&uid);
        let record = self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            self.sweep(&mut registry)?;
            let record = self.record(&mut registry, &self.backend()?.report()?, uid, work, &limits, running)?;
            // A waiting fleet keeps its project IDs.
            registry.fleets.insert(uid.into(), record.clone());
            self.save(&registry)?;
            Ok(record)
        })?;
        if record.split() && !running {
            // Walk outside the registry lock. The caller holds this fleet's lifecycle lock.
            self.label(work, &record)?;
            if !record.assigned || record.rollback_pinned.is_some() {
                self.lock()?.scope(|| {
                    let mut registry = self.registry()?;
                    let mine = project_mut(&mut registry.fleets, uid)?;
                    mine.assigned = true;
                    mine.rollback_pinned = None;
                    self.save(&registry)
                })?;
            }
        }
        let mut record = self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            let mut record = project_mut(&mut registry.fleets, uid)?.clone();
            let usage = self.backend()?.report()?;
            let used = Self::used(&usage, &record);
            let applied = self.applied(&limits, &used, record.split())?;
            let blocks = self.headroom().0;
            let kept = if record.split() { allowance.clone() } else { 0.into() };
            let zero = Amount::default();
            // Only allocated fleets can take the incremental admission path.
            let need = if record.state == State::Active && running {
                let block_change = positive_part(arithmetic(&applied.0, Operation::Subtract, &record.applied.0)?)?;
                let journal_change = positive_part(arithmetic(&amount(&kept), Operation::Subtract, record.allowance.as_ref().unwrap_or(&zero))?)?;
                arithmetic(&block_change, Operation::Add, &journal_change)?
            } else {
                let upper = arithmetic(&applied.0, Operation::Add, &amount(&blocks))?;
                arithmetic(&positive_part(arithmetic(&upper, Operation::Subtract, &amount(&used.bytes))?)?, Operation::Add, &amount(&kept))?
            };
            if !need.cmp_int(&0.into())?.is_eq() {
                let (free, size) = space(self.backend()?.as_ref(), &self.projects, &self.mountinfo, &self.sys_block)?;
                let reserve = self.reserve_bytes(size);
                let upper = arithmetic(&arithmetic(&applied.0, Operation::Add, &amount(blocks))?, Operation::Add, &amount(&kept))?;
                if upper.cmp_int(&(size - &reserve))?.is_gt() {
                    return Err(Error::control(format!(
                        "disk quota {} MiB can never fit on this node ({} MiB above the reserve, {} MiB of it kept for the fleet's journals)",
                        limits.disk_mib, floor_div(size - reserve, MIB), floor_div(kept, MIB))));
                }
                let allocated = allocated.iter().copied().collect();
                let committed = self.commitments(&mut registry, &usage, uid, &allocated)?;
                if remaining(free, &committed, &need)?.cmp_int(&reserve)?.is_lt() {
                    self.save(&registry)?;
                    return Err(Error::capacity(format!(
                        "waiting_disk: needs {} MiB; {} MiB free, {} MiB held by running fleets, reserve {} MiB",
                        mib(&need)?, floor_div(free, MIB), mib(&committed)?, floor_div(reserve, MIB))));
                }
            }
            record.set_limits(&limits);
            record.state = State::Active;
            record.applied = applied;
            record.at = Some(self.timestamp());
            if record.split() {
                record.allowance = Some(amount(&allowance));
            }
            registry.fleets.insert(uid.into(), record.clone());
            self.limit_amounts(&record, &record.applied.0, &record.applied.1)?;
            self.save(&registry)?;
            self.publish(&mut registry, &usage, Some(uid))?;
            Ok(record)
        })?;
        if !record.split() && !record.assigned {
            // A running pre-split fleet whose first walk never finished.
            self.backend()?.assign(work, record.project.clone(), &[])?;
            self.lock()?.scope(|| {
                let mut registry = self.registry()?;
                project_mut(&mut registry.fleets, uid)?.assigned = true;
                record.assigned = true;
                self.save(&registry)
            })?;
        }
        Ok(record)
    }

    fn build_expected(limits: &Limits) -> Result<Amount> {
        let limit = &limits.disk_mib;
        let expected = limits.expected_mib.as_ref().unwrap_or(limit);
        let selected = extremum(expected.clone(), limit.clone(), false)?;
        arithmetic(&selected, Operation::Multiply, &amount(MIB))
    }

    /// Make the build workspace ``work`` one project held to ``limits``
    /// (build_limits), admitted against free space as a fleet is, for what it is
    /// expected to write (``expectedMiB``; the limit is only where a runaway build
    /// stops): Capacity when that does not fit now (the build stays queued),
    /// ControlError when it never can or the workspace is past the bound already. The caller holds the
    /// workspace's lifecycle lock for the whole build. Returns its record.
    pub fn admit_build(&self, uid: &str, work: &Path, limits: &Limits) -> Result<Project> {
        self.require()?;
        let normalized = crate::exports::system::lexical_path(work);
        let work = normalized.as_path();
        let record = self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            self.sweep(&mut registry)?;
            let record = match registry.builds.get(uid) {
                Some(record) => record.clone(),
                None => {
                    let project = self.allocate(&mut registry, &self.backend()?.report()?, Some(work), &[])?;
                    let record = Project::new(project, None, work);
                    registry.builds.insert(uid.into(), record.clone());
                    record
                }
            };
            self.save(&registry)?;
            Ok(record)
        })?;
        // Walk outside the lock, as with a fleet's first walk.
        if !record.assigned || !self.backend()?.has_label(work, &record.project) {
            self.backend()?.assign(work, record.project, &[])?;
        }
        self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            let mut record = project_mut(&mut registry.builds, uid)?.clone();
            record.assigned = true;
            let usage = self.backend()?.report()?;
            let used = Self::used(&usage, &record);
            let applied = (arithmetic(&limits.disk_mib, Operation::Multiply, &amount(MIB))?, limits.inodes.clone());
            let blocks = self.headroom().0;
            self.backend()?.limit_amounts(&record.project, &applied.0, &applied.1)?;
            record.set_limits(limits);
            record.applied = applied;
            record.at = Some(self.timestamp());
            registry.builds.insert(uid.into(), record.clone());
            self.save(&registry)?;
            if at_least(&used.inodes, &record.applied.1)? {
                return Err(Error::control(build_bound_error(limits, "inodes")));
            }
            if at_least(&used.bytes, &record.applied.0)? {
                return Err(Error::control(build_bound_error(limits, "disk")));
            }
            let expected = Self::build_expected(limits)?;
            let upper = arithmetic(&expected, Operation::Add, &amount(blocks))?;
            let need = positive_part(arithmetic(&upper, Operation::Subtract, &amount(&used.bytes))?)?;
            let (free, size) = space(self.backend()?.as_ref(), &self.projects, &self.mountinfo, &self.sys_block)?;
            let reserve = self.reserve_bytes(size);
            if upper.cmp_int(&(size - &reserve))?.is_gt() {
                return Err(Error::control(format!(
                    "the image build's expected {} MiB of disk can never fit on this node ({} MiB above the reserve)",
                    mib(&expected)?, floor_div(size - reserve, MIB))));
            }
            let committed = self.commitments(&mut registry, &usage, uid, &HashSet::new())?;
            if remaining(free, &committed, &need)?.cmp_int(&reserve)?.is_lt() {
                record.state = State::Idle;
                registry.builds.insert(uid.into(), record);
                self.save(&registry)?;
                return Err(Error::capacity(format!(
                    "waiting_disk: the image build needs {} MiB; {} MiB free, {} MiB held by running fleets and builds, reserve {} MiB",
                    mib(&need)?, floor_div(free, MIB), mib(&committed)?, floor_div(reserve, MIB))));
            }
            record.state = State::Active;
            registry.builds.insert(uid.into(), record.clone());
            self.save(&registry)?;
            Ok(record)
        })
    }

    /// A bound is reached at the inode limit or within BUILD_FULL_SLACK of the byte limit.
    pub fn build_full(&self, uid: &str) -> Result<Option<String>> {
        let decision = self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            let Some(record) = registry.builds.shift_remove(uid) else { return Ok(None) };
            if record.applied.0.cmp_int(&0.into())?.is_eq() {
                return Ok(None);
            }
            let used = Self::used(&self.backend()?.report()?, &record);
            Ok(Some((record, used)))
        })?;
        let Some((record, used)) = decision else { return Ok(None) };
        if at_least(&used.inodes, &record.applied.1)? {
            return Ok(Some(build_bound_error(&record.limits()?, "inodes")));
        }
        if at_least(&(used.bytes + BUILD_FULL_SLACK), &record.applied.0)? {
            return Ok(Some(build_bound_error(&record.limits()?, "disk")));
        }
        Ok(None)
    }

    pub fn build_stopping(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let registry = self.registry()?;
            if let Some(record) = registry.builds.get(uid).filter(|r| r.assigned) {
                let backend = self.backend()?;
                let used = Self::used(&backend.report()?, record);
                let (blocks, files) = self.stop_headroom(record, &used)?;
                backend.limit_amounts(&record.project, &blocks, &files)?;
            }
            Ok(())
        })
    }

    /// The next build attempt reapplies the bounds. Only the reservation ends now.
    pub fn build_stopped(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            if let Some(record) = registry.builds.get_mut(uid).filter(|r| r.state == State::Active) {
                record.state = State::Idle;
                self.save(&registry)?;
            }
            Ok(())
        })
    }

    /// A stop starts: allow headroom so its checkpoint completes.
    pub fn stopping(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let registry = self.registry()?;
            if let Some(record) = registry.fleets.get(uid).filter(|r| r.assigned && r.state != State::Released) {
                let usage = self.backend()?.report()?;
                let (blocks, inodes) = self.stop_limits(record, &Self::used(&usage, record))?;
                self.limit_amounts(record, &blocks, &inodes)?;
            }
            Ok(())
        })
    }

    /// A stop finished: the fleet holds no reservation now.
    pub fn stopped(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            let Some(record) = registry.fleets.get_mut(uid).filter(|r| r.state != State::Released) else {
                return Ok(());
            };
            let usage = self.backend()?.report()?;
            if record.state == State::Active {
                record.state = State::Stopped;
            }
            self.save(&registry)?;
            self.publish(&mut registry, &usage, Some(uid))
        })
    }

    /// An admitted start placed nothing (Capacity elsewhere): drop its reservation.
    pub fn withdraw(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let mut registry = self.registry()?;
            if let Some(record) = registry.fleets.get_mut(uid).filter(|r| r.state == State::Active) {
                record.state = State::Stopped;
                self.save(&registry)?;
            }
            Ok(())
        })
    }

    fn release(&self, record: &mut Project, usage: Option<&Usage>) -> Result<()> {
        if record.assigned {
            self.limit(record, 0.into(), 0.into())?;
        }
        record.state = State::Released;
        record.released_at = Some(self.timestamp());
        if let Some(usage) = usage {
            let last = Self::used(usage, record);
            let overhead = Self::overhead_used(usage, record);
            record.final_usage = Some(FinalUsage {
                bytes: amount(last.bytes),
                inodes: amount(last.inodes),
                overhead_bytes: record.split().then(|| amount(overhead.bytes)),
                overhead_inodes: record.split().then(|| amount(overhead.inodes)),
            });
        }
        Ok(())
    }

    /// Hold the fleet's tenant data to hard limits (0 lifts one): its project on the
    /// data filesystem, and the same limits inside each of its export images that hold
    /// tenant data, the writable volumes (an export image is one file
    /// outside, so only the limit inside it counts its files, and a guest reads its
    /// quota there).
    pub fn limit(&self, record: &Project, block_bytes: BigInt, inodes: BigInt) -> Result<()> {
        self.limit_amounts(record, &amount(block_bytes), &amount(inodes))
    }

    fn limit_amounts(&self, record: &Project, blocks: &Amount, files: &Amount) -> Result<()> {
        self.backend()?.limit_amounts(&record.project, blocks, files)?;
        self.limit_exports_until_shutdown(&record.work, blocks, files, || ())
    }

    fn limit_exports_until_shutdown(&self, work: &Path, block_bytes: &Amount, inodes: &Amount, shutdown: impl FnOnce()) -> Result<()> {
        let mut tenant = Vec::new();
        for path in crate::exports::exportfs::exports(work)? {
            let relative = path.strip_prefix(work)
                .map_err(|_| Error::Invalid(format!("{} is not in the subpath of {}", format!("{:?}", crate::exports::text::fsdecode(path.as_os_str())), format!("{:?}", crate::exports::text::fsdecode(work.as_os_str())))))?;
            let first = relative.components().next().ok_or_else(|| Error::Fault(crate::errors::Fault::MissingIndex, "index out of bounds".into()))?;
            if first.as_os_str().to_str().map(|name| TENANT.contains(&name)).unwrap_or(false) {
                tenant.push(path);
            }
        }
        let backend = self.backend()?;
        crate::exports::system::map_batch(&tenant, 16, |path| {
            backend.limit_export(path, block_bytes.integer()?, inodes.integer()?)
        }, shutdown)?;
        Ok(())
    }

    /// Lift the tenant limit of the fleet (or the bound of the build) ``uid`` while
    /// the driver moves a directory into its export image (Host.export_images): the old
    /// content and its copy are both charged until the old is removed. Nothing of the
    /// fleet runs then, and ``restore`` (or the next admission) sets the limit again.
    pub fn lift(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let registry = self.registry()?;
            let record = registry.fleets.get(uid).or_else(|| registry.builds.get(uid));
            if let Some(record) = record.filter(|r| r.assigned && r.state != State::Released) {
                self.backend()?.limit(record.project.clone(), 0.into(), 0.into())?;
            }
            Ok(())
        })
    }

    /// Reapply the saved limits, including tenant export images made since admission.
    pub fn restore(&self, uid: &str) -> Result<()> {
        self.lock()?.scope(|| {
            let registry = self.registry()?;
            if let Some(record) = registry.fleets.get(uid).filter(|r| r.assigned && r.state != State::Released) {
                self.limit_amounts(record, &record.applied.0, &record.applied.1)?;
            }
            if let Some(record) = registry.builds.get(uid).filter(|r| r.assigned) {
                self.backend()?.limit_amounts(&record.project, &record.applied.0, &record.applied.1)?;
            }
            Ok(())
        })
    }

    /// Republish usage when the node's view is older than `quota.usage_refresh_s`.
    /// Observation calls this every few seconds per running fleet; one report
    /// covers every fleet. It never waits: while an admission or stop holds the
    /// lock, the last view stands.
    pub fn refresh(self: &Arc<Self>, uid: &str) -> Result<Option<Value>> {
        if uid.is_empty() || uid.contains('/') || !self.registry()?.fleets.contains_key(uid) {
            return Ok(None);
        }
        #[derive(Deserialize)]
        struct LastPublish {
            #[serde(default, deserialize_with = "multiplet_kernel::lenient::or_default")]
            at: Amount,
        }
        let now = self.timestamp();
        let at = read_status(&self.root, Path::new("status.json"))?
            .filter(|value| truthy(Some(value)))
            .map(|value| LastPublish::deserialize(value).map_err(|e| Error::Invalid(e.to_string())))
            .transpose()?.map(|status| status.at).unwrap_or_default();
        let elapsed = arithmetic(&now, Operation::Subtract, &at)?.cmp_int(&multiplet_config::get().quota.usage_refresh_s.into())?.is_ge();
        if elapsed {
            system::mkdir_p(&self.root)?;
            let path = self.root.join("lock");
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;
            let lock = fs::OpenOptions::new().append(true).create(true).mode(0o666).open(&path).map_err(|e| Error::from_io(&e, Some(&path)))?;
            let refresh = (|| {
                loop {
                    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 { break; }
                    let error = Error::last_os(None);
                    if error.errno()==Some(libc::EINTR) { continue; }
                    if error.is_would_block() {
                        return Ok(Err(read_status(&self.root, &fleet_view_path(uid)?)?));
                    }
                    return Err(error);
                }
                let mut registry = self.registry()?;
                let usage = self.backend()?.report()?;
                self.publish(&mut registry, &usage, None)?;
                Ok(Ok((registry, usage)))
            })();
            multiplet_kernel::fs::unlock(&lock);
            let (registry,usage) = match system::close_file(lock).and(refresh)? {
                Ok(snapshot) => snapshot,
                Err(view) => return Ok(view),
            };
            // Outside the lock and off the caller's thread: a fleet that passed another
            // growth step has its records walked for the incident.
            start_growth_pass(self, registry, usage)?;
        }
        read_status(&self.root, &fleet_view_path(uid)?)
    }

    /// Each running or stopped fleet whose overhead passed another
    /// ``growthIncidentGB`` since the last: what grows (growth_parts), kept in its
    /// record as ``growth`` and published. One walk per step and fleet; one fleet's
    /// failure costs only that fleet.
    pub fn measure_growth(&self, registry: &Registry, usage: &Usage) -> Result<()> {
        let step = BigInt::from(settings().growth_incident_gb) * 10i128.pow(9);
        if step == 0.into() {
            return Ok(());
        }
        for (uid, record) in &registry.fleets {
            if record.state == State::Released || !record.split() || record.work.as_os_str().is_empty() {
                continue;
            }
            let total = Self::overhead_used(usage, record).bytes;
            let steps = total.div_floor(&step);
            if already_measured(record, &steps)? {
                continue;
            }
            let measured = (|| -> Result<()> {
                let parts = growth_parts(&record.work)?;
                self.lock()?.scope(|| {
                    let mut current = self.registry()?;
                    let Some(mine) = current.fleets.get_mut(uid) else { return Ok(()) };
                    if already_measured(mine, &steps)? {
                        return Ok(());
                    }
                    mine.growth = Some(Growth {
                        steps: amount(steps), step_bytes: amount(&step), bytes: amount(total), parts, at: Some(self.timestamp()),
                    });
                    self.save(&current)?;
                    self.publish(&mut current, usage, Some(uid))
                })
            })();
            match measured {
                Err(exc) if exc.is_os() || exc.is_control() => println!("disk quota: growth of fleet {uid}: {exc}"),
                other => other?,
            }
        }
        Ok(())
    }

    /// Every stopped or running fleet's view (``fleets/<uid>.json``; a released
    /// one only when ``changed``) and the node's (``status.json``).
    pub fn publish(&self, registry: &mut Registry, usage: &Usage, changed: Option<&str>) -> Result<()> {
        let now = self.timestamp();
        let (free, size) = space(self.backend()?.as_ref(), &self.projects, &self.mountinfo, &self.sys_block)?;
        let reserve = self.reserve_bytes(size);
        let (mut committed, mut tenant_total, mut overhead_total) = (Amount::default(), BigInt::default(), BigInt::default());
        for (uid, record) in &registry.fleets {
            let used = Self::used(usage, record);
            let overhead = Self::overhead_used(usage, record);
            tenant_total += &used.bytes;
            overhead_total += &overhead.bytes;
            if record.state == State::Active {
                committed = arithmetic(&committed, Operation::Add, &self.held(record, usage)?)?;
            }
            if record.state == State::Released && Some(uid.as_str()) != changed {
                continue;
            }
            let overhead = match &record.overhead {
                Some(project) => Some(OverheadView {
                    project: amount(project),
                    bytes: amount(overhead.bytes),
                    inodes: amount(overhead.inodes),
                    allowance_mib: mib(record.allowance.as_ref().unwrap_or(&Amount::default()))?,
                    images_bytes: images_bytes(&record.work)?,
                    growth: record.growth.as_ref(),
                }),
                None => None,
            };
            let limits = record.limits()?;
            let full = record.state != State::Released && !record.applied.0.cmp_int(&0.into())?.is_eq()
                && (at_least(&used.bytes, &record.applied.0)? || at_least(&used.inodes, &record.applied.1)?);
            let body = FleetView {
                version: 1, at: &now, project: amount(&record.project), state: record.state,
                accounting: if overhead.is_some() { "tenant" } else { "workspace" },
                limit_mib: limits.disk_mib, limit_inodes: limits.inodes,
                used_bytes: amount(used.bytes), used_inodes: amount(used.inodes), full, overhead,
                released_at: record.released_at.as_ref(), final_usage: record.final_usage.as_ref(),
            };
            atomic_json(&self.root.join(fleet_view_path(uid)?), &body)?;
        }
        committed = arithmetic(&committed, Operation::Add, &self.build_commitments(registry, usage, None)?)?;
        let fleets = registry.fleets.values().filter(|record| record.state != State::Released).count();
        let body = NodeView {
            version: 1, at: now, ready: true, filesystem: self.backend()?.mount(),
            free_mib: amount(floor_div(free, MIB)), size_mib: amount(floor_div(size, MIB)),
            reserve_mib: amount(floor_div(reserve.clone(), MIB)), committed_mib: mib(&committed)?,
            available_mib: mib(&positive_part(remaining(free, &committed, &amount(reserve))?)?)?,
            used_mib: amount(floor_div(&tenant_total + &overhead_total, MIB)),
            tenant_mib: amount(floor_div(tenant_total, MIB)),
            overhead_mib: amount(floor_div(overhead_total, MIB)),
            fleets, limits: published_limits(None)?,
        };
        atomic_json(&self.root.join("status.json"), &body)
    }
}

#[derive(Serialize)]
struct OverheadView<'a> {
    project: Amount,
    bytes: Amount,
    inodes: Amount,
    allowance_mib: Amount,
    images_bytes: i128,
    growth: Option<&'a Growth>,
}

#[derive(Serialize)]
struct FleetView<'a> {
    version: u8,
    at: &'a Amount,
    project: Amount,
    state: State,
    accounting: &'static str,
    limit_mib: Amount,
    limit_inodes: Amount,
    used_bytes: Amount,
    used_inodes: Amount,
    full: bool,
    overhead: Option<OverheadView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    released_at: Option<&'a Amount>,
    #[serde(rename = "final", skip_serializing_if = "Option::is_none")]
    final_usage: Option<&'a FinalUsage>,
}

#[derive(Serialize)]
struct NodeView {
    version: u8,
    at: Amount,
    ready: bool,
    filesystem: String,
    free_mib: Amount,
    size_mib: Amount,
    reserve_mib: Amount,
    committed_mib: Amount,
    available_mib: Amount,
    used_mib: Amount,
    tenant_mib: Amount,
    overhead_mib: Amount,
    fleets: usize,
    #[serde(flatten)]
    limits: Map,
}

/// Process-wide background growth worker.
pub struct GrowthWorker {
    // 0 = not started, 1 = running, 2 = finished.
    state: std::sync::atomic::AtomicU8,
    handle: Mutex<Option<JoinHandle<()>>>,
    started: std::sync::Condvar,
}

impl GrowthWorker {
    pub fn is_alive(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::SeqCst) == 1
    }

    pub fn join(&self) -> Result<()> {
        let mut handle = self.handle.lock().unwrap();
        if self.state.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            return Err(Error::Fault(crate::errors::Fault::Runtime, "cannot join thread before it is started".into()));
        }
        while self.is_alive() && handle.is_none() {
            handle = self.started.wait(handle).unwrap();
        }
        if let Some(thread) = handle.as_ref() {
            if thread.thread().id() == std::thread::current().id() {
                return Err(Error::Fault(crate::errors::Fault::Runtime, "cannot join current thread".into()));
            }
        }
        if let Some(thread) = handle.take() { let _ = thread.join(); }
        Ok(())
    }
}

static GROWTH_PASS: Mutex<Option<Arc<GrowthWorker>>> = Mutex::new(None);

pub fn start_growth_pass(quota: &Arc<Quotas>, registry: Registry, usage: Usage) -> Result<Option<Arc<GrowthWorker>>> {
    use std::sync::atomic::Ordering::SeqCst;
    let previous = GROWTH_PASS.lock().unwrap().clone();
    if previous.is_some_and(|worker| worker.is_alive()) {
        return Ok(None);
    }
    let worker = Arc::new(GrowthWorker { state: 0.into(), handle: Mutex::new(None), started: Default::default() });
    *GROWTH_PASS.lock().unwrap() = Some(worker.clone());
    let running = worker.clone();
    let quota = quota.clone();
    let config = multiplet_config::get(); // the walk reads the snapshot its caller had
    let thread = std::thread::Builder::new().name("overhead-growth".into()).spawn(move || {
        running.state.store(1, SeqCst);
        if let Err(exc) = multiplet_config::with(config, || quota.measure_growth(&registry, &usage)) {
            eprintln!("overhead-growth: {exc}");
        }
        running.state.store(2, SeqCst);
    }).map_err(|_| Error::Fault(crate::errors::Fault::Runtime, "can't start new thread".into()))?;
    let _ = worker.state.compare_exchange(0, 1, SeqCst, SeqCst);
    *worker.handle.lock().unwrap() = Some(thread);
    worker.started.notify_all();
    Ok(Some(worker))
}

/// Wait for the thread currently named by _GROWTH_PASS.
pub fn join_growth_pass() {
    let worker = GROWTH_PASS.lock().unwrap().clone();
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod export_tests {
    use serde_json::json;
    use super::*;
    use std::sync::{Condvar, atomic::{AtomicUsize, Ordering}};

    /// XFS whose export limits wait for a release; the first export's fails.
    #[derive(Default)]
    struct Exports {
        released: Mutex<bool>,
        changed: Condvar,
        attempted: AtomicUsize,
    }

    impl Backend for Exports {
        fn mount(&self) -> String { "/".into() }
        fn assign(&self, _: &Path, _: BigInt, _: &[&str]) -> Result<()> { Ok(()) }
        fn limit(&self, _: BigInt, _: BigInt, _: BigInt) -> Result<()> { Ok(()) }
        fn report(&self) -> Result<Usage> { Ok(Usage::new()) }
        fn label_of(&self, _: &Path) -> Option<(BigInt, bool)> { None }
        fn project_of(&self, _: &Path) -> BigInt { 0.into() }
        fn space(&self, _: &Path) -> Result<(i128, i128)> { Ok((0, 0)) }
        fn limit_export(&self, path: &Path, _: BigInt, _: BigInt) -> Result<bool> {
            self.attempted.fetch_add(1, Ordering::Relaxed);
            if path.ends_with("volumes/0") {
                return Err(Error::control("first export failed"));
            }
            drop(self.changed.wait_while(self.released.lock().unwrap(), |r| !*r).unwrap());
            Ok(true)
        }
    }

    #[test]
    fn quota_helpers_carry_large_balances_through_stop_and_reserve() {
        let big = |bits: u32| amount(BigInt::from(1) << bits);
        let dir = tempfile::tempdir().unwrap();
        // The settings are the config store's, at the top of their ranges; the balances are larger.
        multiplet_config::set_thread(multiplet_config::config_with(json!({
            "quota.reserve_mib": 1u64 << 30, "quota.stop_headroom_mib": 1u64 << 30, "quota.stop_headroom_inodes": 1u64 << 31,
        })));
        let quotas = Quotas::new(
            json!({"controlRoot": dir.path(), "hostRoot": dir.path()}),
            Default::default(),
        )
        .unwrap();
        let record = json!({
            "project": big(190),
            "work": dir.path(),
            "overhead": big(180),
            "state": "active",
            "assigned": true,
            "applied": [big(245), big(179)],
            "diskMiB": big(222),
            "inodes": big(176),
            "allowance": big(193),
        });
        let record: Project = serde_json::from_value(record).unwrap();
        let used = Used { bytes: BigInt::from(1) << 231, inodes: BigInt::from(1) << 171 };
        let (blocks, files) = quotas.stop_limits(&record, &used).unwrap();
        let usage = [(BigInt::from(1) << 190, used)].into_iter().collect();

        let mib = BigInt::from(MIB);
        let headroom_bytes = (BigInt::from(1) << 30) * &mib;
        let headroom_inodes = BigInt::from(1) << 31;
        let expected_reserve = (BigInt::from(1) << 30) * &mib;
        let expected_held = (BigInt::from(1) << 245) + &headroom_bytes - (BigInt::from(1) << 231) + (BigInt::from(1) << 193);
        let a_blocks: BigInt = (BigInt::from(1) << 245) + &headroom_bytes;
        let b_blocks: BigInt = (BigInt::from(1) << 222) * &mib + BigInt::from(2) * &headroom_bytes;
        let expected_blocks = a_blocks.min(b_blocks);
        let a_files: BigInt = (BigInt::from(1) << 179) + &headroom_inodes;
        let b_files: BigInt = (BigInt::from(1) << 176) + BigInt::from(2) * &headroom_inodes;
        let expected_files = a_files.min(b_files);
        assert_eq!(quotas.reserve_bytes(1024), expected_reserve);
        assert_eq!(quotas.held(&record, &usage).unwrap(), amount(expected_held));
        assert_eq!(blocks, amount(expected_blocks));
        assert_eq!(files, amount(expected_files));
    }

    #[test]
    fn export_failure_cancels_pending_limits() {
        let effects = Arc::new(Exports::default());
        let dir = tempfile::tempdir().unwrap();
        for i in 0..40 {
            fs::create_dir_all(dir.path().join(format!("volumes/{i}"))).unwrap();
        }
        let quotas = Quotas::new(
            json!({"hostRoot": dir.path(), "controlRoot": dir.path()}),
            QuotaOptions { backend: Some(effects.clone()), ..Default::default() },
        )
        .unwrap();
        let error = quotas
            .limit_exports_until_shutdown(
                dir.path(),
                &amount(10),
                &amount(4),
                || {
                    *effects.released.lock().unwrap() = true;
                    effects.changed.notify_all();
                },
            )
            .unwrap_err();
        assert!(matches!(error, Error::Control(ref message) if message == "first export failed"), "{error:?}");
        assert!(effects.attempted.load(Ordering::Relaxed) <= 17);
    }
}

#[cfg(test)]
mod release_state_tests {
    use super::*;
    #[test]
    fn stale_directory_lock_and_archived_tier() {
        use std::os::fd::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path();
        let lock = work.join("runtime/lifecycle.lock");
        fs::create_dir_all(&lock).unwrap();
        let file = fs::File::open(lock).unwrap();
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        let text = format!(r#"{{"local":{{"state":"released","revision":1}},"unused":{}0{}}}"#, "[".repeat(150), "]".repeat(150));
        fs::write(work.join("runtime/run-storage.json"), text).unwrap();
        assert!(!busy(work).unwrap());
        assert!(storage_released(work).unwrap());
        fs::write(work.join("runtime/run-storage.json"), r#"{"local":{"state":"releas\u0065d"}}"#).unwrap();
        assert!(storage_released(work).unwrap());
        fs::write(work.join("runtime/run-storage.json"), r#"{"local":{"state":{"released":null}}}"#).unwrap();
        assert!(!storage_released(work).unwrap());
    }
}
