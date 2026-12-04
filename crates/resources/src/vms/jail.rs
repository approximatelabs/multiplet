//! Every Firecracker VMM runs under the Firecracker jailer.
//!
//! The chroot is `<vm>/jail/<exec>/<id>/root`, on the same filesystem as the VM's
//! disk so its files hard-link in. The uid comes from a reserved range leased for
//! as long as the VM's tap exists. The jailer gets Firecracker's default seccomp
//! filters: this crate never passes `--no-seccomp`. The cgroup is the VM's existing
//! leaf; the jailer only moves itself there.
//!
//! Device nodes: the fleet workspace is mounted nodev. The jailer starts in its own
//! mount namespace and bind-mounts the chroot with device nodes allowed. The host's
//! view stays nodev. Teardown does not follow a symlink the VMM planted.

use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use crate::vms::model::BalloonStats;

use crate::vms::errors::{self, Error, Result};
use crate::vms::lifecycle::Spawned;
use crate::vms::peers::Peers;
use crate::vms::model::{FirecrackerConfig, PidIdentity, Platform};
use crate::vms::records::JailRecord;
use crate::vms::system;

pub const CGROUP_FS: &str = "/sys/fs/cgroup";
pub const STATE: &str = "/run/multiplet-jail";
pub const ID_BASE: i64 = 1_900_000_000;
pub const ID_COUNT: i64 = 65_536;
pub const SOCKET: &str = "run/firecracker.socket";
pub const VSOCK: &str = "run/v.sock";
pub const SNAP_FILE: &str = "vm.snap";
pub const MEM_FILE: &str = "vm.mem";
pub const CONFIG: &str = "firecracker.json";
/// The VM monitor's own log in its chroot: a link to `vms/<vm>/vmm.log`, which outlives the
/// jail. The guest's console stream (console.log) then holds the guest's output alone.
pub const LOG: &str = "firecracker.log";
pub const KERNEL: &str = "vmlinux";
pub const TAP: &str = "tap0";

pub const TUNSETIFF: libc::c_ulong = 0x400454CA;
pub const TUNSETOWNER: libc::c_ulong = 0x400454CC;
pub const TUNSETGROUP: libc::c_ulong = 0x400454CE;
pub const IFF_TAP: u16 = 0x0002;
pub const IFF_NO_PI: u16 = 0x1000;

pub const UNSHARE: [&str; 5] = ["unshare", "--mount", "--propagation", "private", "--"];
pub const DEVICES_FAILED: i32 = 70;
pub const DEVICES: &str = "mount --bind -o dev,nosuid \"$1\" \"$1\" || exit 70; shift; exec \"$@\"";

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn jailer(config: &Platform) -> Result<String> {
    match config.jailer.as_deref().filter(|path| !path.is_empty()) {
        Some(path) => Ok(path.to_string()),
        None => Err(Error::control(
            "platform jailer is not set: every VM runs under the Firecracker jailer; install it with images/fetch.sh and set platform.json jailer",
        )),
    }
}

pub fn id_range(config: &Platform) -> Result<(i64, i64)> {
    let (base, count) = match &config.jail_ids {
        Some(ids) => (ids.base.unwrap_or(ID_BASE), ids.count.unwrap_or(ID_COUNT)),
        None => (ID_BASE, ID_COUNT),
    };
    if base < 65_536 || count < 1 || base.checked_add(count).is_none_or(|end| end > (1i64 << 31) - 1) {
        return Err(Error::control("platform jailIds must lie within [65536, 2^31 - 1)"));
    }
    Ok((base, count))
}

pub fn jail_id(fleet_uid: &str, vm_id: &str) -> String {
    format!("mp-{}", &sha256_hex(format!("{fleet_uid}:{vm_id}").as_bytes())[..24])
}

pub fn exec_name(config: &Platform) -> Result<String> {
    file_name(&executable_path(config)?)
}

fn executable_path(config: &Platform) -> Result<PathBuf> {
    let path = config.firecracker.as_deref().filter(|p| !p.is_empty()).ok_or_else(|| Error::control("platform firecracker is not set"))?;
    system::resolve(Path::new(path))
}

#[derive(Debug, Clone, PartialEq)]
pub struct JailPaths {
    pub base: PathBuf,
    pub chroot: PathBuf,
    pub socket: PathBuf,
    pub config: PathBuf,
    pub pid_file: PathBuf,
}

pub fn paths(root: &Path, config: &Platform, jid: &str) -> Result<JailPaths> {
    let base = root.join("jail");
    let executable = executable_path(config)?;
    let exec = file_name(&executable)?;
    let chroot = base.join(&exec).join(jid).join("root");
    Ok(JailPaths {
        socket: chroot.join(SOCKET),
        config: chroot.join(CONFIG),
        pid_file: chroot.join(format!("{exec}.pid")),
        base,
        chroot,
    })
}

fn file_name(path: &Path) -> Result<String> {
    path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()).map(str::to_string).ok_or_else(|| Error::invalid("path has an empty name"))
}

pub fn link_exists(name: &str) -> bool {
    Path::new("/sys/class/net").join(name).exists()
}

pub fn lease_start(tap: &str, count: i64) -> i64 {
    let mut remainder: u128 = 0;
    for byte in Sha256::digest(tap.as_bytes()) {
        remainder = (remainder * 256 + u128::from(byte)) % count as u128;
    }
    remainder as i64
}

pub fn lease(tap: &str, config: &Platform) -> Result<i64> {
    let (base, count) = id_range(config)?;
    let state = PathBuf::from(STATE);
    let (ids, taps) = (state.join("ids"), state.join("taps"));
    multiplet_kernel::fs::locked(&state.join("ids.lock"))?.run(|| {
        multiplet_kernel::fs::mkdirs(&ids)?;
        multiplet_kernel::fs::mkdirs(&taps)?;
        let held = (|| -> Result<Option<i64>> {
            let text = multiplet_kernel::fs::read_text(&taps.join(tap))?;
            let Ok(held) = text.trim().parse::<i64>() else { return Ok(None) };
            if base <= held && held < base + count && multiplet_kernel::fs::read_text(&ids.join(held.to_string()))?.trim() == tap {
                return Ok(Some(held));
            }
            Ok(None)
        })();
        match held {
            Ok(Some(held)) => return Ok(held),
            Ok(None) => {}
            Err(error) if error.is_os() || error.kind == errors::Kind::Invalid => {}
            Err(error) => return Err(error),
        }
        let start = lease_start(tap, count);
        for step in 0..count {
            let n = base + (start + step) % count;
            let owner = match multiplet_kernel::fs::read_text(&ids.join(n.to_string())) {
                Ok(owner) => Some(owner),
                Err(error) if error.is_not_found() => None,
                Err(error) => return Err(error),
            };
            let free = match &owner {
                None => true,
                Some(owner) => owner.trim() == tap || !link_exists(owner.trim()),
            };
            if free {
                if let Some(owner) = owner.as_deref().map(str::trim).filter(|o| !o.is_empty() && *o != tap) {
                    multiplet_kernel::fs::remove_file(&taps.join(owner))?;
                }
                multiplet_kernel::fs::write(&ids.join(n.to_string()), tap)?;
                multiplet_kernel::fs::write(&taps.join(tap), &n.to_string())?;
                return Ok(n);
            }
        }
        Err(Error::control(format!("no free jail uid in [{base}, {}): every one is leased", base + count)))
    })
}

pub fn release(names: &[String]) -> Result<()> {
    let state = PathBuf::from(STATE);
    let (ids, taps) = (state.join("ids"), state.join("taps"));
    if !taps.is_dir() {
        return Ok(());
    }
    multiplet_kernel::fs::locked(&state.join("ids.lock"))?.run(|| {
        for tap in names {
            let n = match multiplet_kernel::fs::read_text(&taps.join(tap)) {
                Ok(n) => n,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error),
            };
            let id_path = ids.join(n.trim());
            match multiplet_kernel::fs::read_text(&id_path) {
                Ok(owner) if owner.trim() == tap => fs::remove_file(&id_path).map_err(|e| Error::os(&e, Some(&id_path)))?,
                Ok(_) => {}
                Err(error) if error.is_not_found() || error.kind == errors::Kind::Invalid => {}
                Err(error) => return Err(error),
            }
            multiplet_kernel::fs::remove_file(&taps.join(tap))?;
        }
        Ok(())
    })
}

pub fn setns(fd: i32) -> Result<()> {
    if unsafe { libc::setns(fd, libc::CLONE_NEWNET) } != 0 {
        return Err(Error::os(&std::io::Error::last_os_error(), None));
    }
    Ok(())
}

/// Run `function` on a short-lived thread that has joined `path`'s network namespace.
/// The thread ends afterwards, so no other work runs in the VM's namespace.
pub fn in_netns(path: &Path, function: &(dyn Fn() -> Result<()> + Sync)) -> Result<()> {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().name("jail-netns".into()).spawn_scoped(scope, || {
            let file = OpenOptions::new().read(true).custom_flags(libc::O_CLOEXEC).open(path).map_err(|e| Error::os(&e, Some(path)))?;
            let joined = setns(file.as_raw_fd());
            multiplet_kernel::fs::close_file(file).and(joined)?;
            if unsafe { libc::unshare(libc::CLONE_FILES) } != 0 {
                return Err(Error::os(&std::io::Error::last_os_error(), None));
            }
            function()
        });
        match thread {
            Ok(thread) => thread.join().unwrap_or_else(|_| Err(Error::other("jail-netns thread panicked"))),
            Err(_) => Err(Error::other("can't start new thread")),
        }
    })
}

pub fn own(uid: i64, gid: i64) -> Result<()> {
    let tun = OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open("/dev/net/tun").map_err(|e| Error::os(&e, Some(Path::new("/dev/net/tun"))))?;
    own_descriptor(tun, uid, gid)
}

pub fn own_descriptor(tun: File, uid: i64, gid: i64) -> Result<()> {
    let result = own_with(uid, gid, |op, arg| {
        if unsafe { libc::ioctl(tun.as_raw_fd(), op, arg) } < 0 {
            return Err(Error::os(&std::io::Error::last_os_error(), None));
        }
        Ok(())
    });
    multiplet_kernel::fs::close_file(tun).and(result)
}

fn own_with(uid: i64, gid: i64, mut ioctl: impl FnMut(libc::c_ulong, usize) -> Result<()>) -> Result<()> {
    let mut ioctl = |op, arg| loop {
        match ioctl(op, arg) {
            Err(error) if error.errno == Some(libc::EINTR) => continue,
            result => break result,
        }
    };
    let mut request = tap_request();
    ioctl(TUNSETIFF, request.as_mut_ptr() as usize)?;
    ioctl(TUNSETOWNER, uid as usize)?;
    ioctl(TUNSETGROUP, gid as usize)
}

pub fn own_tap(netns: &Path, uid: i64, gid: i64, timeout: f64) -> Result<bool> {
    let deadline = multiplet_kernel::clock::monotonic() + timeout;
    loop {
        match in_netns(netns, &|| own(uid, gid)) {
            Ok(()) => return Ok(true),
            Err(error) if error.is_os() && error.errno != Some(libc::EBUSY) => {
                return Err(Error::control(format!("cannot set the owner of {TAP} in {}: {error}", netns.display())));
            }
            Err(error) if error.is_os() => {}
            Err(error) => return Err(error),
        }
        if multiplet_kernel::clock::monotonic() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(0.05));
    }
}

pub fn stage_key(dev: u64, ino: u64, size: u64, mtime_ns: i64) -> String {
    sha256_hex(format!("{dev}:{ino}:{size}:{mtime_ns}").as_bytes())[..16].to_string()
}

fn open_regular_nofollow(path: &Path) -> Result<(File, fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                Error::control(format!("refusing to follow symbolic link {}", path.display()))
            } else {
                Error::os(&e, Some(path))
            }
        })?;
    let st = match file.metadata() {
        Ok(st) => st,
        Err(e) => {
            let _ = multiplet_kernel::fs::close_file(file);
            return Err(Error::os(&e, Some(path)));
        }
    };
    if !st.file_type().is_file() {
        let _ = multiplet_kernel::fs::close_file(file);
        return Err(Error::control(format!("{} is not a regular file", path.display())));
    }
    Ok((file, st))
}

fn fchown(file: &File, uid: i64, gid: i64, path: &Path) -> Result<()> {
    let uid = libc::uid_t::try_from(uid).map_err(|_| Error::invalid("uid does not fit"))?;
    let gid = libc::gid_t::try_from(gid).map_err(|_| Error::invalid("gid does not fit"))?;
    loop {
        if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(Error::os(&err, Some(path)));
    }
}

fn fchmod(file: &File, mode: u32, path: &Path) -> Result<()> {
    loop {
        if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(Error::os(&err, Some(path)));
    }
}

fn file_sha256_fd(mut file: File, path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let read_res = loop {
        match file.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) => break Err(Error::os(&e, Some(path))),
        }
    };
    multiplet_kernel::fs::close_file(file).and(read_res)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn staged_kernel_valid(staged: &Path, kernel: &Path, kernel_st: &fs::Metadata) -> Result<bool> {
    let meta = match fs::symlink_metadata(staged) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::os(&e, Some(staged))),
    };
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let euid = unsafe { libc::geteuid() };
    let egid = unsafe { libc::getegid() };
    let (expected_uid, expected_gid) = if euid == 0 { (0, 0) } else { (euid, egid) };
    if meta.uid() != expected_uid || meta.gid() != expected_gid {
        return Ok(false);
    }
    if meta.mode() & 0o022 != 0 {
        return Ok(false);
    }
    if (meta.dev(), meta.ino()) == (kernel_st.dev(), kernel_st.ino()) {
        return Ok(true);
    }
    if meta.size() != kernel_st.size() {
        return Ok(false);
    }
    let Ok((file, fmeta)) = open_regular_nofollow(staged) else {
        return Ok(false);
    };
    if (fmeta.dev(), fmeta.ino()) != (meta.dev(), meta.ino())
        || fmeta.uid() != expected_uid
        || fmeta.gid() != expected_gid
        || fmeta.mode() & 0o022 != 0
        || fmeta.size() != kernel_st.size()
    {
        let _ = multiplet_kernel::fs::close_file(file);
        return Ok(false);
    }
    let staged_hash = file_sha256_fd(file, staged)?;
    let kernel_hash = file_sha256(kernel)?;
    Ok(staged_hash == kernel_hash)
}

fn copy_kernel_nofollow(kernel: &Path, temporary: &Path) -> Result<()> {
    const FICLONE: libc::c_ulong = 0x4004_9409;
    let mut src = File::open(kernel).map_err(|e| Error::os(&e, Some(kernel)))?;
    let mut dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(temporary)
        .map_err(|e| Error::os(&e, Some(temporary)))?;
    let res = (|| -> Result<()> {
        let cloned = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE, src.as_raw_fd()) } == 0;
        if !cloned {
            std::io::copy(&mut src, &mut dst).map_err(|e| Error::os(&e, Some(temporary)))?;
        }
        if unsafe { libc::geteuid() } == 0 {
            fchown(&dst, 0, 0, temporary)?;
        }
        fchmod(&dst, 0o444, temporary)?;
        Ok(())
    })();
    let close_dst = multiplet_kernel::fs::close_file(dst);
    let close_src = multiplet_kernel::fs::close_file(src);
    close_dst.and(close_src).and(res)
}

fn verify_assets_dir(assets: &Path) -> Result<()> {
    match fs::symlink_metadata(assets) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(Error::control(format!("{} is not a real directory", assets.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::os(&e, Some(assets))),
    }
}

pub fn stage_kernel(work: &Path, kernel: &Path) -> Result<PathBuf> {
    let st = std::fs::metadata(kernel).map_err(|e| Error::os(&e, Some(kernel)))?;
    if !st.file_type().is_file() {
        return Err(Error::control(format!("kernel {} is not a regular file", kernel.display())));
    }
    let key = stage_key(st.dev(), st.ino(), st.size(), st.mtime() * 1_000_000_000 + st.mtime_nsec());
    let assets = work.join("jail-assets");
    verify_assets_dir(&assets)?;
    let staged = assets.join(format!("{KERNEL}-{key}"));
    if staged_kernel_valid(&staged, kernel, &st)? {
        return Ok(staged);
    }
    multiplet_kernel::fs::mkdirs(&assets)?;
    verify_assets_dir(&assets)?;
    multiplet_kernel::fs::locked(&assets.join(".lock"))?.run(|| {
        verify_assets_dir(&assets)?;
        if staged_kernel_valid(&staged, kernel, &st)? {
            return Ok(staged);
        }
        // Remove any untrusted file, symlink, or directory sitting at `staged`.
        if let Ok(meta) = fs::symlink_metadata(&staged) {
            if meta.file_type().is_dir() {
                remove_tree(&staged)?;
            } else {
                multiplet_kernel::fs::remove_file(&staged)?;
            }
        }
        let temporary = assets.join(format!(".{}.{}.partial", staged.file_name().and_then(|n| n.to_str()).unwrap_or(KERNEL), std::process::id()));
        multiplet_kernel::fs::remove_file(&temporary)?;
        match system::link(kernel, &temporary) {
            Ok(()) => {}
            Err(error) if error.is_os() && matches!(error.errno, Some(libc::EXDEV) | Some(libc::EPERM)) => {
                copy_kernel_nofollow(kernel, &temporary)?;
            }
            Err(error) => return Err(error),
        }
        let replaced = fs::rename(&temporary, &staged).map_err(|e| Error::os(&e, Some(&staged)));
        multiplet_kernel::fs::remove_file(&temporary)?;
        replaced?;
        Ok(staged)
    })
}

fn read_only(path: &Path) -> Result<()> {
    let (file, st) = open_regular_nofollow(path)?;
    let res = (|| {
        if st.uid() != 0 || st.gid() != 0 {
            fchown(&file, 0, 0, path)?;
        }
        if st.mode() & 0o133 != 0 || st.mode() & libc::S_IROTH == 0 {
            fchmod(&file, 0o644, path)?;
        }
        Ok(())
    })();
    multiplet_kernel::fs::close_file(file).and(res)
}

fn writable_by(path: &Path, uid: i64, gid: i64) -> Result<()> {
    let (file, st) = open_regular_nofollow(path)?;
    let res = (|| {
        if (i64::from(st.uid()), i64::from(st.gid())) != (uid, gid) {
            fchown(&file, uid, gid, path)?;
        }
        if st.mode() & 0o7777 != 0o600 {
            fchmod(&file, 0o600, path)?;
        }
        Ok(())
    })();
    multiplet_kernel::fs::close_file(file).and(res)
}

pub fn disown(path: &Path, config: &Platform) -> Result<()> {
    let (base, count) = id_range(config)?;
    let (file, st) = open_regular_nofollow(path)?;
    let res = (|| {
        let uid = i64::from(st.uid());
        if base <= uid && uid < base + count {
            fchown(&file, 0, 0, path)?;
            fchmod(&file, 0o644, path)?;
        }
        Ok(())
    })();
    multiplet_kernel::fs::close_file(file).and(res)
}

fn hard_link(source: &Path, target: &Path) -> Result<()> {
    match system::link(source, target) {
        Err(error) if error.is_os() && error.errno == Some(libc::EXDEV) => Err(Error::control(format!(
            "cannot hard-link {} into its VM's jail {}: another filesystem, or the chroot inherits another XFS project (VM disks and images live in the fleet's workspace; disk_quota.inherit_off)",
            source.display(),
            target.parent().unwrap_or(Path::new("")).display()
        ))),
        other => other,
    }
}

pub fn chroot_config(fc: &FirecrackerConfig) -> FirecrackerConfig {
    let mut jailed = fc.clone();
    jailed.boot_source.kernel_image_path = format!("/{KERNEL}");
    for drive in &mut jailed.drives {
        drive.path_on_host = format!("/{}.ext4", drive.drive_id);
    }
    for interface in &mut jailed.network_interfaces {
        interface.host_dev_name = TAP.into();
    }
    jailed
}

#[allow(clippy::too_many_arguments)]
pub fn prepare<H: Peers>(
    h: &H,
    root: &Path,
    jid: &str,
    config: &Platform,
    fc: &FirecrackerConfig,
    uid: i64,
    gid: i64,
    group: &Path,
    netns: &Path,
) -> Result<JailPaths> {
    let place = paths(root, config, jid)?;
    cleanup(root)?;
    multiplet_kernel::fs::mkdirs(&place.base)?;
    chmod(&place.base, 0o700)?;
    // `<base>/<exec>/<id>/root`: the jailer names the last two components, and
    // the disks are linked in before it runs.
    if let Some(parent) = place.chroot.parent() {
        multiplet_kernel::fs::mkdirs(parent)?;
    }
    multiplet_kernel::fs::make_dir(&place.chroot, 0o755)?;
    h.inherit_off(&place.chroot)?;
    let fleet = root.parent().and_then(Path::parent).filter(|p| !p.as_os_str().is_empty()).unwrap_or(if root.is_absolute() { Path::new("/") } else { Path::new(".") });
    let kernel_path = config.kernel.as_deref().filter(|p| !p.is_empty()).ok_or_else(|| Error::control("platform kernel is not set"))?;
    let kernel = stage_kernel(fleet, Path::new(kernel_path))?;
    read_only(&kernel)?;
    hard_link(&kernel, &place.chroot.join(KERNEL))?;
    for drive in &fc.drives {
        let source = PathBuf::from(&drive.path_on_host);
        if drive.is_read_only {
            read_only(&source)?;
        } else {
            writable_by(&source, uid, gid)?;
        }
        hard_link(&source, &place.chroot.join(format!("{}.ext4", drive.drive_id)))?;
    }
    // The monitor appends its log to the VM's own file, writable by the jail uid alone.
    let log = root.join("vmm.log");
    multiplet_kernel::fs::close_file(OpenOptions::new().append(true).create(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).mode(0o600).open(&log).map_err(|e| Error::os(&e, Some(&log)))?)?;
    writable_by(&log, uid, gid)?;
    hard_link(&log, &place.chroot.join(LOG))?;
    let mut handle = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).mode(0o644).open(&place.config).map_err(|e| Error::os(&e, Some(&place.config)))?;
    let body = serde_json::to_vec(&chroot_config(fc)).map_err(Error::from)?;
    let wrote = handle.write_all(&body).map_err(|e| Error::os(&e, Some(&place.config)));
    multiplet_kernel::fs::close_file(handle).and(wrote)?;
    let record = JailRecord {
        id: jid.to_string(),
        uid,
        gid,
        chroot: place.chroot.display().to_string(),
        cgroup: group.display().to_string(),
        netns: netns.display().to_string(),
        at: multiplet_kernel::clock::wall_time(),
    };
    let temporary = root.join(format!(".jail.json.{}.{}.tmp", std::process::id(), unsafe { libc::pthread_self() }));
    multiplet_kernel::fs::write(&temporary, &serde_json::to_string(&record).map_err(Error::from)?)?;
    fs::rename(&temporary, root.join("jail.json")).map_err(|e| Error::os(&e, Some(&root.join("jail.json"))))?;
    Ok(place)
}

fn chmod(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| Error::os(&e, Some(path)))
}

#[allow(clippy::too_many_arguments)]
pub fn argv(config: &Platform, jid: &str, uid: i64, gid: i64, base: &Path, group: &Path, netns: &Path) -> Result<Vec<String>> {
    let cgroup_fs = PathBuf::from(CGROUP_FS);
    if !system::is_relative_to(group, &cgroup_fs) || group == cgroup_fs {
        return Err(Error::control(format!("VM cgroup {} is not below {}", group.display(), cgroup_fs.display())));
    }
    let parent = group.strip_prefix(&cgroup_fs).unwrap_or(group);
    let parent = if parent.as_os_str().is_empty() { ".".to_string() } else { parent.display().to_string() };
    let executable = executable_path(config)?;
    let chroot = base.join(file_name(&executable)?).join(jid).join("root");
    let mut out: Vec<String> = UNSHARE.iter().map(|s| (*s).to_string()).collect();
    out.extend(["/bin/sh".into(), "-c".into(), DEVICES.into(), "jail".into(), chroot.display().to_string(), jailer(config)?, "--id".into(), jid.to_string(), "--exec-file".into(), executable.display().to_string(), "--uid".into(), uid.to_string(), "--gid".into(), gid.to_string(), "--chroot-base-dir".into(), base.display().to_string(), "--cgroup-version".into(), "2".into(), "--parent-cgroup".into(), parent, "--netns".into(), netns.display().to_string(), "--new-pid-ns".into(), "--".into(), "--api-sock".into(), format!("/{SOCKET}"), "--config-file".into(), format!("/{CONFIG}"), "--log-path".into(), format!("/{LOG}")]);
    Ok(out)
}

/// Jailer command line for cold snapshot restore (omits `--config-file`; Firecracker waits
/// on `--api-sock` for `PUT /snapshot/load`). Uses `exec_override` if a pinned binary path
/// differs from the node's current `platform.json`.
#[allow(clippy::too_many_arguments)]
pub fn argv_restore(
    config: &Platform,
    exec_override: Option<&Path>,
    jid: &str,
    uid: i64,
    gid: i64,
    base: &Path,
    group: &Path,
    netns: &Path,
) -> Result<Vec<String>> {
    let cgroup_fs = PathBuf::from(CGROUP_FS);
    if !system::is_relative_to(group, &cgroup_fs) || group == cgroup_fs {
        return Err(Error::control(format!("VM cgroup {} is not below {}", group.display(), cgroup_fs.display())));
    }
    let parent = group.strip_prefix(&cgroup_fs).unwrap_or(group);
    let parent = if parent.as_os_str().is_empty() { ".".to_string() } else { parent.display().to_string() };
    let executable = match exec_override {
        Some(p) => system::resolve(p)?,
        None => executable_path(config)?,
    };
    let chroot = base.join(file_name(&executable)?).join(jid).join("root");
    let mut out: Vec<String> = UNSHARE.iter().map(|s| (*s).to_string()).collect();
    out.extend([
        "/bin/sh".into(), "-c".into(), DEVICES.into(), "jail".into(), chroot.display().to_string(),
        jailer(config)?, "--id".into(), jid.to_string(),
        "--exec-file".into(), executable.display().to_string(),
        "--uid".into(), uid.to_string(), "--gid".into(), gid.to_string(),
        "--chroot-base-dir".into(), base.display().to_string(),
        "--cgroup-version".into(), "2".into(), "--parent-cgroup".into(), parent,
        "--netns".into(), netns.display().to_string(), "--new-pid-ns".into(),
        "--".into(), "--api-sock".into(), format!("/{SOCKET}"), "--log-path".into(), format!("/{LOG}"),
    ]);
    Ok(out)
}

/// Prepare a jailer chroot for restoring a VM from `snap_src` and `mem_src` without writing
/// `firecracker.json`. Drives and kernel are hard-linked into the exact canonical paths
/// expected by the snapshot.
#[allow(clippy::too_many_arguments)]
pub fn prepare_restore<H: Peers>(
    h: &H,
    root: &Path,
    jid: &str,
    config: &Platform,
    exec_override: Option<&Path>,
    kernel_override: Option<&Path>,
    drives: &[crate::vms::model::Drive],
    snap_src: &Path,
    mem_src: &Path,
    uid: i64,
    gid: i64,
    group: &Path,
    netns: &Path,
) -> Result<JailPaths> {
    let base = root.join("jail");
    let executable = match exec_override {
        Some(p) => system::resolve(p)?,
        None => executable_path(config)?,
    };
    let exec = file_name(&executable)?;
    let chroot = base.join(&exec).join(jid).join("root");
    let place = JailPaths {
        socket: chroot.join(SOCKET),
        config: chroot.join(CONFIG),
        pid_file: chroot.join(format!("{exec}.pid")),
        base,
        chroot,
    };
    cleanup(root)?;
    multiplet_kernel::fs::mkdirs(&place.base)?;
    chmod(&place.base, 0o700)?;
    if let Some(parent) = place.chroot.parent() {
        multiplet_kernel::fs::mkdirs(parent)?;
    }
    multiplet_kernel::fs::make_dir(&place.chroot, 0o755)?;
    h.inherit_off(&place.chroot)?;
    let fleet = root.parent().and_then(Path::parent).filter(|p| !p.as_os_str().is_empty()).unwrap_or(if root.is_absolute() { Path::new("/") } else { Path::new(".") });
    let kernel_path = match kernel_override {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(config.kernel.as_deref().filter(|p| !p.is_empty()).ok_or_else(|| Error::control("platform kernel is not set"))?),
    };
    let kernel = stage_kernel(fleet, &kernel_path)?;
    read_only(&kernel)?;
    hard_link(&kernel, &place.chroot.join(KERNEL))?;
    for drive in drives {
        let source = PathBuf::from(&drive.path_on_host);
        if drive.is_read_only {
            read_only(&source)?;
        } else {
            writable_by(&source, uid, gid)?;
        }
        hard_link(&source, &place.chroot.join(format!("{}.ext4", drive.drive_id)))?;
    }
    writable_by(snap_src, uid, gid)?;
    writable_by(mem_src, uid, gid)?;
    hard_link(snap_src, &place.chroot.join(SNAP_FILE))?;
    hard_link(mem_src, &place.chroot.join(MEM_FILE))?;
    let log = root.join("vmm.log");
    multiplet_kernel::fs::close_file(OpenOptions::new().append(true).create(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).mode(0o600).open(&log).map_err(|e| Error::os(&e, Some(&log)))?)?;
    writable_by(&log, uid, gid)?;
    hard_link(&log, &place.chroot.join(LOG))?;
    let record = JailRecord {
        id: jid.to_string(),
        uid,
        gid,
        chroot: place.chroot.display().to_string(),
        cgroup: group.display().to_string(),
        netns: netns.display().to_string(),
        at: multiplet_kernel::clock::wall_time(),
    };
    let temporary = root.join(format!(".jail.json.{}.{}.tmp", std::process::id(), unsafe { libc::pthread_self() }));
    multiplet_kernel::fs::write(&temporary, &serde_json::to_string(&record).map_err(Error::from)?)?;
    fs::rename(&temporary, root.join("jail.json")).map_err(|e| Error::os(&e, Some(&root.join("jail.json"))))?;
    Ok(place)
}

pub fn read_pid(pid_file: &Path) -> Result<Option<i64>> {
    let Ok(mut file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(pid_file) else {
        return Ok(None);
    };
    let parsed = (|| {
        let st = file.metadata().map_err(|e| Error::os(&e, None))?;
        if !st.is_file() || st.uid() != 0 {
            return Ok(None);
        }
        let mut buffer = [0u8; 32];
        let n = file.read(&mut buffer).map_err(|e| Error::os(&e, Some(pid_file)))?;
        let text = std::str::from_utf8(&buffer[..n]).map_err(|_| Error::invalid("VMM pid file is not utf-8"))?.trim();
        if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
            return Ok(None);
        }
        Ok(text.parse::<i64>().ok())
    })();
    multiplet_kernel::fs::close_file(file).and(parsed)
}

fn proc_status(pid: i64) -> Result<BTreeMap<String, Vec<String>>> {
    let text = match multiplet_kernel::fs::read_text(Path::new(&format!("/proc/{pid}/status"))) {
        Ok(text) => text,
        Err(error) if error.is_os() => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    Ok(text.lines().filter_map(|line| line.split_once(':')).map(|(k, v)| (k.to_string(), v.split_whitespace().map(str::to_string).collect())).collect())
}

pub fn verified(pid: i64, uid: i64, group: Option<&Path>) -> Result<Option<PidIdentity>> {
    let Some(identity) = PidIdentity::of(pid) else { return Ok(None) };
    if multiplet_kernel::process::cgroup_of(pid).as_deref() != group {
        return Ok(None);
    }
    let status = proc_status(pid)?;
    let ns = status.get("NSpid").map(Vec::as_slice).unwrap_or(&[]);
    let uid_ok = status.get("Uid").and_then(|words| words.first()).is_some_and(|word| word == &uid.to_string());
    if !uid_ok || ns.len() < 2 || ns.last().map(String::as_str) != Some("1") {
        return Ok(None);
    }
    Ok(identity.alive().then_some(identity))
}

pub fn handoff(process: &mut Spawned, place: &JailPaths, uid: i64, group: &Path, timeout: Option<f64>) -> Result<PidIdentity> {
    let seconds = timeout.unwrap_or_else(|| multiplet_config::get().vm.handoff_timeout_s);
    let code = match process.wait(Some(seconds))? {
        Some(code) => code,
        None => {
            system::signal_child_group(process.pid(), process.returncode(), libc::SIGKILL)?;
            let _ = process.wait(None)?;
            return Err(Error::control(format!("jailer did not finish within {seconds} s")));
        }
    };
    if code != 0 {
        if code == DEVICES_FAILED {
            return Err(Error::control("its chroot could not be mounted to allow device nodes (mount --bind -o dev)"));
        }
        return Err(Error::control(format!("jailer exited {code}")));
    }
    let Some(pid) = read_pid(&place.pid_file)?.filter(|pid| *pid != 0) else {
        return Err(Error::control("the jailer recorded no VMM"));
    };
    let deadline = multiplet_kernel::clock::monotonic() + seconds;
    loop {
        if let Some(identity) = verified(pid, uid, Some(group))? {
            return Ok(identity);
        }
        if PidIdentity::of(pid).is_none() || multiplet_kernel::clock::monotonic() >= deadline {
            return Err(Error::control("the jailed VMM exited during launch"));
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(0.002));
    }
}

pub fn adopt(root: &Path) -> Result<Option<PidIdentity>> {
    let Some(record) = multiplet_kernel::fs::read::<JailRecord>(&root.join("jail.json"))? else { return Ok(None) };
    if record.uid < 65_536 {
        return Ok(None);
    }
    let Some(validated_cg) = crate::vms::snapshot::validated_sleep_cgroup(&record.cgroup) else {
        return Ok(None);
    };
    let chroot = PathBuf::from(&record.chroot);
    if chroot
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
    {
        return Ok(None);
    }
    if !system::is_relative_to(&chroot, &root.join("jail")) {
        return Ok(None);
    }
    if !fs::symlink_metadata(&chroot).is_ok_and(|m| m.file_type().is_dir()) {
        return Ok(None);
    }
    let Ok(entries) = fs::read_dir(&chroot) else { return Ok(None) };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.file_name().and_then(|n| n.to_str()).unwrap_or("").ends_with(".pid") {
            continue;
        }
        let Some(pid) = read_pid(&path)?.filter(|pid| *pid != 0) else { continue };
        if let Some(identity) = verified(pid, record.uid, Some(Path::new(&validated_cg)))? {
            return Ok(Some(identity));
        }
    }
    Ok(None)
}

pub fn cleanup(root: &Path) -> Result<()> {
    match remove_tree(&root.join("jail")) {
        Err(error) if error.is_not_found() => Ok(()),
        result => result,
    }
}

fn remove_tree(base: &Path) -> Result<()> {
    use std::os::fd::RawFd;
    enum Step {
        Visit(Option<RawFd>, PathBuf, PathBuf),
        Finish(Option<RawFd>, PathBuf, PathBuf, File),
    }
    fn anchored(parent: Option<RawFd>, name: &Path) -> PathBuf {
        match parent {
            Some(fd) => PathBuf::from(format!("/proc/self/fd/{fd}")).join(name),
            None => name.to_path_buf(),
        }
    }
    let mut stack = vec![Step::Visit(None, base.to_path_buf(), base.to_path_buf())];
    let result = (|| {
        while let Some(step) = stack.pop() {
            match step {
                Step::Finish(parent, name, path, file) => {
                    multiplet_kernel::fs::close_file(file)?;
                    if let Err(error) = fs::remove_dir(anchored(parent, &name)) {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            return Err(Error::os(&error, Some(&path)));
                        }
                    }
                }
                Step::Visit(parent, name, path) => {
                    let target = anchored(parent, &name);
                    let visit = (|| {
                        let original = fs::symlink_metadata(&target).map_err(|e| Error::os(&e, Some(&path)))?;
                        let file = OpenOptions::new()
                            .read(true)
                            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
                            .open(&target)
                            .map_err(|e| {
                                if matches!(e.raw_os_error(), Some(libc::ELOOP)) || original.file_type().is_symlink() {
                                    Error::control(format!("Cannot call rmtree on a symbolic link: {}", path.display()))
                                } else {
                                    Error::os(&e, Some(&path))
                                }
                            })?;
                        let st = file.metadata().map_err(|e| Error::os(&e, Some(&path)))?;
                        if (original.dev(), original.ino()) != (st.dev(), st.ino()) {
                            return Err(Error::control(format!("Cannot call rmtree on a symbolic link: {}", path.display())));
                        }
                        let fd = file.as_raw_fd();
                        stack.push(Step::Finish(parent, name, path.clone(), file));
                        let entries = fs::read_dir(format!("/proc/self/fd/{fd}")).and_then(|it| it.collect::<std::io::Result<Vec<_>>>()).map_err(|e| Error::os(&e, Some(&path)))?;
                        for entry in entries {
                            let child = entry.file_name();
                            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                                stack.push(Step::Visit(Some(fd), PathBuf::from(&child), path.join(&child)));
                            } else if let Err(error) = fs::remove_file(entry.path()) {
                                if error.kind() != std::io::ErrorKind::NotFound {
                                    return Err(Error::os(&error, Some(&path)));
                                }
                            }
                        }
                        Ok(())
                    })();
                    if !matches!(&visit, Err(error) if parent.is_some() && error.is_not_found()) {
                        visit?;
                    }
                }
            }
        }
        Ok(())
    })();
    let mut result = result;
    while let Some(step) = stack.pop() {
        if let Step::Finish(_, _, _, file) = step {
            result = multiplet_kernel::fs::close_file(file).and(result);
        }
    }
    result
}

fn open_at(dir_fd: Option<i32>, path: &Path, flags: i32) -> Result<File> {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| Error::invalid("embedded null byte in path"))?;
    let fd = loop {
        let fd = unsafe { libc::openat(dir_fd.unwrap_or(libc::AT_FDCWD), name.as_ptr(), flags) };
        if fd >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break fd;
        }
    };
    if fd < 0 {
        return Err(Error::os(&std::io::Error::last_os_error(), Some(path)));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[derive(Debug)]
pub struct Connection {
    socket: UnixStream,
    timeout: std::time::Duration,
}

impl AsRawFd for Connection {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.socket.as_raw_fd()
    }
}

impl Connection {
    fn perform<T>(&self, events: libc::c_short, operation: impl FnMut(&UnixStream) -> std::io::Result<T>) -> std::io::Result<T> {
        self.perform_since(std::time::Instant::now(), events, operation)
    }

    fn perform_since<T>(&self, start: std::time::Instant, events: libc::c_short, mut operation: impl FnMut(&UnixStream) -> std::io::Result<T>) -> std::io::Result<T> {
        use std::io::{Error, ErrorKind};
        if self.timeout.is_zero() {
            return loop {
                match operation(&self.socket) {
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    result => break result,
                }
            };
        }
        let mut poll = libc::pollfd { fd: self.as_raw_fd(), events, revents: 0 };
        loop {
            let remaining = self.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(Error::new(ErrorKind::TimedOut, "timed out"));
            }
            let millis = remaining.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut poll, 1, millis) };
            if ready == 0 {
                continue;
            }
            if ready < 0 {
                let error = Error::last_os_error();
                if error.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            loop {
                match operation(&self.socket) {
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    result => return result,
                }
            }
        }
    }
}

impl Read for Connection {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.perform(libc::POLLIN, |mut socket| socket.read(bytes))
    }
}

impl Write for Connection {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.perform(libc::POLLOUT, |mut socket| socket.write(bytes))
    }
    fn write_all(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        let start = std::time::Instant::now();
        while !bytes.is_empty() {
            let n = self.perform_since(start, libc::POLLOUT, |mut socket| socket.write(bytes))?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn connect(sock: &Path, timeout: f64) -> Result<Connection> {
    if !timeout.is_finite() || timeout < 0.0 {
        return Err(Error::invalid("socket timeout must be a non-negative number"));
    }
    let mut descriptors = Vec::with_capacity(3);
    let mut attempt = || -> Result<Connection> {
        let run = sock.parent().unwrap_or(Path::new(""));
        let chroot = run.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        descriptors.push(open_at(None, chroot, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)?);
        descriptors.push(open_at(Some(descriptors[0].as_raw_fd()), Path::new(&file_name(run)?), libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)?);
        descriptors.push(open_at(Some(descriptors[1].as_raw_fd()), Path::new(&file_name(sock)?), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)?);
        let meta = descriptors[2].metadata().map_err(|e| Error::os(&e, Some(sock)))?;
        use std::os::unix::fs::FileTypeExt;
        // O_PATH|O_NOFOLLOW opens a trailing symlink itself (no ELOOP). A VMM
        // that swapped its socket for a symlink must not be followed.
        if meta.file_type().is_symlink() {
            return Err(Error::control(format!("{}: a symlink in the jail", sock.display())));
        }
        if !meta.file_type().is_socket() {
            return Err(Error::control(format!("{} is not a socket", sock.display())));
        }
        use socket2::{Domain, SockAddr, Socket, Type};
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None).map_err(|e| Error::os(&e, None))?;
        socket.set_nonblocking(true).map_err(|e| Error::os(&e, None))?;
        let through = format!("/proc/self/fd/{}", descriptors[2].as_raw_fd());
        let address = SockAddr::unix(through).map_err(|e| Error::os(&e, None))?;
        let pending = socket.connect(&address);
        let connection = Connection { socket: UnixStream::from(std::os::fd::OwnedFd::from(socket)), timeout: std::time::Duration::from_secs_f64(timeout) };
        if let Err(error) = pending {
            if connection.timeout.is_zero() || !matches!(error.raw_os_error(), Some(libc::EINTR | libc::EINPROGRESS)) {
                return Err(Error::os(&error, None));
            }
            connection.perform(libc::POLLOUT, |stream| match stream.take_error()? {
                Some(error) if error.raw_os_error() != Some(libc::EISCONN) => Err(error),
                _ => Ok(()),
            }).map_err(socket_error)?;
        }
        Ok(connection)
    };
    let result = match attempt() {
        Err(error) if matches!(error.errno, Some(libc::ELOOP) | Some(libc::ENOTDIR)) => Err(Error::control(format!("{}: a symlink in the jail", sock.display()))),
        other => other,
    };
    let descriptors: Vec<_> = descriptors.into_iter().map(File::into_raw_fd).collect();
    for fd in descriptors {
        multiplet_kernel::fs::close_file(unsafe { File::from_raw_fd(fd) })?;
    }
    result
}

pub(crate) fn balloon_stats(sock: &Path) -> Result<BalloonStats> {
    let mut connection = connect(sock, 2.0)?;
    connection.write_all(b"GET /balloon/statistics HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: identity\r\nContent-Type: application/json\r\nAccept: application/json\r\n\r\n").map_err(socket_error)?;
    let (status, data) = read_response(&mut BufReader::new(connection))?;
    if status >= 300 {
        let text = String::from_utf8_lossy(&data[..data.len().min(300)]);
        return Err(errors::firecracker(status, format!("firecracker GET /balloon/statistics: {status} {text}")));
    }
    // Firecracker may send other fields, including a repeated measurement. JSON objects
    // keep the last value for a key before the guest measurements are interpreted.
    let reply = serde_json::from_slice(&data)?;
    Ok(serde_json::from_value(reply).unwrap_or_default())
}

fn api_request(sock: &Path, method: &str, path: &str, body: Option<&[u8]>, timeout_s: f64) -> Result<(u16, Vec<u8>)> {
    let mut connection = connect(sock, timeout_s)?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: identity\r\nAccept: application/json\r\n"
    );
    if let Some(payload) = body {
        head.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", payload.len()));
    }
    head.push_str("\r\n");
    connection.write_all(head.as_bytes()).map_err(socket_error)?;
    if let Some(payload) = body {
        connection.write_all(payload).map_err(socket_error)?;
    }
    read_response(&mut BufReader::new(connection))
}

pub fn pause_vm(sock: &Path) -> Result<()> {
    let (status, data) = api_request(sock, "PATCH", "/vm", Some(br#"{"state":"Paused"}"#), 10.0)?;
    if status >= 300 {
        let text = String::from_utf8_lossy(&data[..data.len().min(300)]);
        return Err(errors::firecracker(status, format!("firecracker PATCH /vm Paused: {status} {text}")));
    }
    Ok(())
}

pub fn resume_vm(sock: &Path) -> Result<()> {
    let (status, data) = api_request(sock, "PATCH", "/vm", Some(br#"{"state":"Resumed"}"#), 10.0)?;
    if status >= 300 {
        let text = String::from_utf8_lossy(&data[..data.len().min(300)]);
        return Err(errors::firecracker(status, format!("firecracker PATCH /vm Resumed: {status} {text}")));
    }
    Ok(())
}

/// Capture a paused VM's state and RAM directly into `out_dir/{vm.snap,vm.mem}` by creating
/// the target files in `out_dir` (inheriting the fleet's XFS project quota) and hard-linking
/// them into `chroot` (which has `inherit_off`, so XFS `link(2)` always succeeds zero-copy).
pub fn snapshot_create(
    sock: &Path,
    chroot: &Path,
    out_dir: &Path,
    uid: i64,
    gid: i64,
    diff: bool,
) -> Result<(PathBuf, PathBuf)> {
    let snap_dst = out_dir.join(SNAP_FILE);
    let mem_dst = out_dir.join(MEM_FILE);
    let snap_in = chroot.join(SNAP_FILE);
    let mem_in = chroot.join(MEM_FILE);
    for (dst, chroot_link) in [(&snap_dst, &snap_in), (&mem_dst, &mem_in)] {
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o600)
            .open(dst)
            .map_err(|e| Error::os(&e, Some(dst)))?;
        multiplet_kernel::fs::close_file(f)?;
        writable_by(dst, uid, gid)?;
        let _ = fs::remove_file(chroot_link);
        hard_link(dst, chroot_link)?;
    }
    let kind = if diff { "Diff" } else { "Full" };
    let body = format!(
        r#"{{"snapshot_type":"{kind}","snapshot_path":"/{SNAP_FILE}","mem_file_path":"/{MEM_FILE}"}}"#
    );
    let (status, data) = api_request(sock, "PUT", "/snapshot/create", Some(body.as_bytes()), 60.0)?;
    if status >= 300 {
        let text = String::from_utf8_lossy(&data[..data.len().min(300)]);
        return Err(errors::firecracker(status, format!("firecracker PUT /snapshot/create: {status} {text}")));
    }
    Ok((snap_dst, mem_dst))
}

/// Load a snapshot into a freshly started jailed Firecracker (no `--config-file`) and resume.
pub fn snapshot_load(sock: &Path, resume: bool) -> Result<()> {
    let body = format!(
        r#"{{"snapshot_path":"/{SNAP_FILE}","mem_backend":{{"backend_type":"File","backend_path":"/{MEM_FILE}"}},"enable_diff_snapshots":true,"resume_vm":{resume}}}"#
    );
    let (status, data) = api_request(sock, "PUT", "/snapshot/load", Some(body.as_bytes()), 30.0)?;
    if status >= 300 {
        let text = String::from_utf8_lossy(&data[..data.len().min(300)]);
        return Err(errors::firecracker(status, format!("firecracker PUT /snapshot/load: {status} {text}")));
    }
    Ok(())
}

/// Punch zero-filled 64 KiB ranges out of `path` in-place via `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`
/// so a dense Firecracker `mem_file` becomes sparse while remaining directly `mmap`-able.
/// Returns the actual allocated bytes on disk (`st_blocks * 512`).
pub fn dig_holes(path: &Path) -> Result<u64> {
    use std::io::Seek;
    const CHUNK: usize = 64 * 1024;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| Error::os(&e, Some(path)))?;
    let total = file.metadata().map_err(|e| Error::os(&e, Some(path)))?.len();
    let fd = file.as_raw_fd();
    let mut buf = vec![0u8; CHUNK];
    let mut offset: u64 = 0;
    let mut hole_start: Option<u64> = None;
    let punch = |start: u64, len: u64| {
        if len >= 4096 {
            unsafe {
                libc::fallocate(
                    fd,
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    start as libc::off_t,
                    len as libc::off_t,
                );
            }
        }
    };
    while offset < total {
        let n = file.read(&mut buf).map_err(|e| Error::os(&e, Some(path)))?;
        if n == 0 {
            break;
        }
        let all_zero = buf[..n].iter().all(|&b| b == 0);
        if all_zero {
            if hole_start.is_none() {
                hole_start = Some(offset);
            }
        } else if let Some(start) = hole_start.take() {
            punch(start, offset - start);
        }
        offset += n as u64;
    }
    if let Some(start) = hole_start.take() {
        punch(start, offset - start);
    }
    let _ = file.rewind();
    let st = file.metadata().map_err(|e| Error::os(&e, Some(path)))?;
    multiplet_kernel::fs::close_file(file)?;
    Ok(st.blocks() * 512)
}

/// Compute SHA-256 hex digest of a file on disk (used to verify pinned Firecracker & kernel binaries).
pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|e| Error::os(&e, Some(path)))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| Error::os(&e, Some(path)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn socket_error(error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::TimedOut {
        return errors::timed_out("timed out");
    }
    Error::os(&error, None)
}

fn http_line(reader: &mut impl BufRead) -> Result<String> {
    let mut line = Vec::new();
    reader.take(65537).read_until(b'\n', &mut line).map_err(socket_error)?;
    if line.len() > 65536 {
        return Err(Error::invalid("HTTP line is longer than 65536 bytes"));
    }
    String::from_utf8(line).map_err(|_| Error::invalid("HTTP line is not utf-8"))
}

fn read_response(reader: &mut impl BufRead) -> Result<(u16, Vec<u8>)> {
    let (status, length) = loop {
        let line = http_line(reader)?;
        if line.is_empty() {
            return Err(errors::remote_disconnected("firecracker closed the connection"));
        }
        let mut fields = line.split_whitespace();
        let version = fields.next().unwrap_or("");
        let status = fields.next().and_then(|s| s.parse::<u16>().ok());
        if !version.starts_with("HTTP/") || !matches!(status, Some(100..=999)) {
            return Err(Error::invalid(format!("bad HTTP status line: {line}")));
        }
        let status = status.unwrap();
        let mut length = None;
        loop {
            let header = http_line(reader)?;
            if matches!(header.as_str(), "\n" | "\r\n" | "") {
                break;
            }
            if status == 100 {
                continue;
            }
            let header = header.trim_end_matches(['\r', '\n']);
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse::<u64>().ok();
                }
            }
        }
        if status == 100 {
            continue;
        }
        break (status, length);
    };
    if status < 200 || matches!(status, 204 | 304) {
        return Ok((status, Vec::new()));
    }
    let mut data = Vec::new();
    match length {
        Some(limit) => {
            let n = reader.take(limit).read_to_end(&mut data).map_err(socket_error)? as u64;
            if n != limit {
                return Err(Error::invalid(format!("firecracker response ended after {n} of {limit} bytes")));
            }
        }
        None => {
            reader.read_to_end(&mut data).map_err(socket_error)?;
        }
    }
    Ok((status, data))
}

fn tap_request() -> [u8; std::mem::size_of::<libc::ifreq>()] {
    let mut request = [0u8; std::mem::size_of::<libc::ifreq>()];
    request[..TAP.len()].copy_from_slice(TAP.as_bytes());
    request[16..18].copy_from_slice(&(IFF_TAP | IFF_NO_PI).to_ne_bytes());
    request
}

#[cfg(test)]
mod jail_guard_tests {
    use super::*;

    #[test]
    fn tap_ioctl_buffer() {
        let request = tap_request();
        let expected: [u8; 18] = [b't', b'a', b'p', b'0', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 16];
        assert_eq!(&request[..18], &expected);
        assert!(request.len() >= std::mem::size_of::<libc::ifreq>());
    }

    #[test]
    fn tap_ioctl_effect_order() {
        let expected_ops = [TUNSETIFF, TUNSETOWNER, TUNSETGROUP];
        for fail_at in 0..=3usize {
            let mut ops = Vec::new();
            let result = own_with(1_900_000_005, 1_900_000_006, |op, _| {
                ops.push(op);
                if ops.len() == fail_at + 1 {
                    return Err(Error::os(&std::io::Error::from_raw_os_error(libc::EPERM), None));
                }
                Ok(())
            });
            if fail_at < 3 {
                assert_eq!(ops, expected_ops[..=fail_at]);
                assert_eq!(result.unwrap_err().errno, Some(libc::EPERM));
            } else {
                assert_eq!(ops, expected_ops);
                assert!(result.is_ok());
            }
        }
    }

    #[test]
    fn read_only_writable_by_disown_refuse_symlinks_and_non_regular_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"secret").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();

        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();

        let euid = i64::from(unsafe { libc::geteuid() });
        let egid = i64::from(unsafe { libc::getegid() });
        let cfg = Platform::default();

        assert!(read_only(&link).unwrap_err().message.contains("symbolic link"));
        assert!(writable_by(&link, euid, egid).unwrap_err().message.contains("symbolic link"));
        assert!(disown(&link, &cfg).unwrap_err().message.contains("symbolic link"));
        // Target mode must be completely untouched.
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o640);

        // Directories must also be rejected as non-regular files.
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(read_only(&sub).unwrap_err().message.contains("not a regular file"));
        assert!(writable_by(&sub, euid, egid).unwrap_err().message.contains("not a regular file"));
        assert!(disown(&sub, &cfg).unwrap_err().message.contains("not a regular file"));

        // Regular file succeeds with writable_by for current euid/egid.
        writable_by(&target, euid, egid).unwrap();
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn stage_kernel_rejects_symlink_assets_and_replaces_untrusted_staged() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("fleet");
        fs::create_dir_all(&work).unwrap();
        let kernel = dir.path().join("vmlinux");
        fs::write(&kernel, b"real-kernel-bytes-123456").unwrap();
        fs::set_permissions(&kernel, fs::Permissions::from_mode(0o444)).unwrap();

        // Case 1: jail-assets is a symlink -> must fail.
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, work.join("jail-assets")).unwrap();
        let err = stage_kernel(&work, &kernel).unwrap_err();
        assert!(err.message.contains("not a real directory"), "{err}");
        fs::remove_file(work.join("jail-assets")).unwrap();

        // Case 2: legitimate stage succeeds.
        let staged = stage_kernel(&work, &kernel).unwrap();
        assert_eq!(fs::read(&staged).unwrap(), b"real-kernel-bytes-123456");

        // Case 3: attacker replaces staged with a symlink -> stage_kernel unlinks and re-stages.
        let evil = dir.path().join("evil-kernel");
        fs::write(&evil, b"evil-kernel-bytes-123456").unwrap();
        fs::remove_file(&staged).unwrap();
        symlink(&evil, &staged).unwrap();
        let restaged = stage_kernel(&work, &kernel).unwrap();
        assert_eq!(restaged, staged);
        assert!(!fs::symlink_metadata(&staged).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&staged).unwrap(), b"real-kernel-bytes-123456");

        // Case 4: attacker replaces staged with a different regular file of same size -> re-staged.
        fs::remove_file(&staged).unwrap();
        fs::write(&staged, b"evil-kernel-bytes-123456").unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o444)).unwrap();
        let restaged = stage_kernel(&work, &kernel).unwrap();
        assert_eq!(fs::read(&restaged).unwrap(), b"real-kernel-bytes-123456");

        // Case 5: attacker makes staged group/world writable (0o666) -> re-staged.
        fs::remove_file(&staged).unwrap();
        fs::write(&staged, b"real-kernel-bytes-123456").unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o666)).unwrap();
        let restaged = stage_kernel(&work, &kernel).unwrap();
        assert_eq!(fs::symlink_metadata(&restaged).unwrap().mode() & 0o022, 0);

        // Case 6: copy_kernel_nofollow refuses pre-existing symlink and sets 0o444 on new file.
        let tmp_link = dir.path().join("partial-link");
        symlink(&evil, &tmp_link).unwrap();
        assert!(copy_kernel_nofollow(&kernel, &tmp_link).is_err());
        assert_eq!(fs::read(&evil).unwrap(), b"evil-kernel-bytes-123456");
        let copied = dir.path().join("copied-kernel");
        copy_kernel_nofollow(&kernel, &copied).unwrap();
        assert_eq!(fs::read(&copied).unwrap(), b"real-kernel-bytes-123456");
        assert_eq!(fs::symlink_metadata(&copied).unwrap().mode() & 0o777, 0o444);
    }

    #[test]
    fn remove_tree_refuses_symlinks_without_traversing_target() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("keep"), b"important").unwrap();

        let link = dir.path().join("jail");
        symlink(&victim, &link).unwrap();
        let err = remove_tree(&link).unwrap_err();
        assert!(err.message.contains("symbolic link"), "{err}");
        assert!(victim.join("keep").is_file());
        assert!(link.is_symlink());
    }
}
