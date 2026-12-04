//! The sealed start of a fleet's file server: `multiplet-nfs-sealed STATE CONF` (root).
//!
//! Ganesha's VFS FSAL opens files by handle (`open_by_handle_at`) and does not confine
//! a handle to the exported directory: a guest that forges one reaches any file of any
//! filesystem the server process knows, and the server follows a lookup across a mount
//! boundary (`..` above an export, a name below) into any filesystem of its table. So
//! the server never sees the host, and its table (`/etc/mtab`, the fleet's `mtab` in
//! `/conf`, nfs mtab) lists the exports alone: the mounts below are in its namespace
//! but unknown to it. Every (re)start of `ganesha.nfsd` goes through
//! this program, which the fleet's supervisor loop runs (nfs):
//!
//! 1. a new mount namespace and a new UTS namespace (the hostname becomes `HOSTNAME`, so
//!    the server's identity does not name the node), with private propagation;
//! 2. a root assembled from three kinds of mount, and nothing else:
//!    - `/`: the program root (`root`), a read-only tmpfs shared by every fleet's
//!      server, holding only `ganesha.nfsd`, the VFS FSAL, their libraries and a
//!      minimal `/etc`. No `/proc`, `/dev`, `/sys` and no D-Bus socket;
//!    - `/conf`: the fleet's configuration tmpfs, which the host writes (nfs),
//!      bound read-only (a guest that could rewrite the configuration could make the
//!      server load a plugin as root; it is out of its reach, and read-only besides);
//!    - `/var`: the fleet's state tmpfs, read-write: the pid file, the recovery
//!      records, `tmp`. Out of a guest's reach too; the host trusts nothing in it;
//!    - each export of the plan (`STATE/plan.json`: `[[source, target, read-only]]`),
//!      one mount each, bound at its `target` under `/conf/x`. A source must be a
//!      filesystem of its own (an export image, exportfs): a plain directory of the
//!      node's data filesystem is refused, since binding one would put that whole
//!      filesystem back within reach. A read-only one is remounted read-only here,
//!      whatever the server's own access checks do;
//! 3. `pivot_root` into it, the host's tree detached, and `exec` of the server.
//!
//! The mounts are made with direct system calls: after the pivot no host tool exists.
//! The one unmount not made through unmounts is the detach of the host's tree after the
//! pivot, inside the server's new namespace: it drops that namespace's copies of mounts
//! that stay mounted on the host, so it shuts down no filesystem.

use crate::exports::errors::{Error, Result};
use crate::exports::paths;
use crate::exports::system;
use crate::exports::unmounts::{Options, Unmounts};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const GANESHA: &str = "/usr/bin/ganesha.nfsd";
/// Neutral: a guest reads the server's hostname in its NFSv4 server owner.
pub const HOSTNAME: &[u8] = b"fileserver";
pub const ROOTS: &str = "/run/multiplet/nfs-root";
pub const ROOT_SIZE: &str = "128m";
pub const COMPLETE: &str = ".complete";
pub const CONF: &str = "/conf";
pub const VAR: &str = "/var";
pub const EXPORTS: &str = "/conf/x";
pub const PID_FILE: &str = "/var/ganesha.pid";
pub const RECOVERY: &str = "/var/recovery";
pub const PLAN: &str = "plan.json";

pub const PASSWD: &str = "root:x:0:0:root:/:/bin/false\nnobody:x:65534:65534:nobody:/:/bin/false\n";
pub const GROUP: &str = "root:x:0:\nnogroup:x:65534:\n";
pub const NSSWITCH: &str = "passwd: files\ngroup: files\n";
pub const IDMAPD: &str = "[General]\nDomain = localdomain\n[Translation]\nMethod = nsswitch\n";
pub const NETCONFIG: &str = "udp tpi_clts v inet udp - -\ntcp tpi_cots_ord v inet tcp - -\nudp6 tpi_clts v inet6 udp - -\ntcp6 tpi_cots_ord v inet6 tcp - -\n";
pub const ETC: [(&str, &str); 5] =
    [("passwd", PASSWD), ("group", GROUP), ("nsswitch.conf", NSSWITCH), ("idmapd.conf", IDMAPD), ("netconfig", NETCONFIG)];
/// Links inside the root: the server reads its filesystem table at /etc/mtab (the fleet's
/// own, a static file listing the exports alone) and tests its lock support in /tmp.
pub const LINKS: [(&str, &str); 2] = [("etc/mtab", "/conf/mtab"), ("tmp", "/var/tmp")];

pub const CLONE_NEWNS: i32 = 0x0002_0000;
pub const CLONE_NEWUTS: i32 = 0x0400_0000;
pub const MS_RDONLY: u64 = 0x1;
pub const MS_NOSUID: u64 = 0x2;
pub const MS_NODEV: u64 = 0x4;
pub const MS_NOEXEC: u64 = 0x8;
pub const MS_REMOUNT: u64 = 0x20;
pub const MS_NOATIME: u64 = 0x400;
pub const MS_BIND: u64 = 0x1000;
pub const MS_REC: u64 = 0x4000;
pub const MS_PRIVATE: u64 = 1 << 18;
pub const MNT_DETACH: i32 = 2;
pub const ST_RDONLY: u64 = 1;

fn c(text: &str) -> CString {
    CString::new(text.split('\0').next().unwrap_or("")).unwrap()
}

fn mount_path(path: &Path) -> CString {
    use std::os::unix::ffi::OsStrExt;
    CString::new(path.as_os_str().as_bytes().split(|&b| b == 0).next().unwrap()).unwrap()
}

/// Convert a non-zero libc syscall return code into an OS error naming `what`.
fn check(result: i32, what: &str) -> Result<()> {
    if result != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(Error::os(errno, format!("{what}: {}", crate::exports::errors::strerror(errno))));
    }
    Ok(())
}

/// Invoke `mount(2)`.
pub fn mount(source: Option<&str>, target: &str, kind: Option<&str>, flags: u64, data: Option<&str>) -> Result<()> {
    let source = source.map(crate::exports::text::fsencode).transpose()?;
    mount_paths(source.as_deref().map(Path::new), Path::new(&crate::exports::text::fsencode(target)?), kind, flags, data)
}

pub(crate) fn mount_paths(source: Option<&Path>, target: &Path, kind: Option<&str>, flags: u64, data: Option<&str>) -> Result<()> {
    let (source, kind, data, place) = (source.map(mount_path), kind.map(c), data.map(c), mount_path(target));
    let pointer = |value: &Option<CString>| value.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null());
    let result = unsafe { libc::mount(pointer(&source), place.as_ptr(), pointer(&kind), flags as libc::c_ulong, pointer(&data).cast()) };
    check(result, &format!("mount {}", crate::exports::text::fsdecode(target.as_os_str())))
}

#[cfg(test)]
#[test]
fn embedded_nul_mount() {
    assert_eq!(mount_path(Path::new("/conf/name\0suffix")).to_str().unwrap(), "/conf/name");
}

/// Whether the directory `path` (never a symlink) is the root of a
/// filesystem other than its parent's.
pub fn is_mount(path: &Path) -> Result<bool> {
    paths::check_path(path,"lstat")?;
    Ok(mount_point(path))
}

pub(crate) fn mount_point(path: &Path) -> bool {
    let (Ok(here), Ok(above)) = (std::fs::symlink_metadata(path), std::fs::symlink_metadata(path.join(".."))) else {
        return false;
    };
    path.is_dir() && !path.is_symlink() && here.dev() != above.dev()
}

/// Ganesha's plugin directory under the multiarch library directory of the target
/// this program was built for.
pub fn plugins_dir() -> String {
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-gnu"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-linux-gnu"
    } else {
        ""
    };
    if arch.is_empty() {
        "/usr/lib/ganesha".into()
    } else {
        format!("/usr/lib/{arch}/ganesha")
    }
}

/// The server's command line inside the root: in the foreground,
/// logging to its standard error (the supervisor's journal stream).
pub fn arguments(conf: &str) -> Vec<String> {
    ["ganesha.nfsd", "-F", "-f", &format!("{CONF}/{conf}"), "-p", PID_FILE, "-L", "STDERR", "-N", "NIV_EVENT"]
        .iter()
        .map(|a| a.to_string())
        .collect()
}

// The system calls of the entry and of the program root, and the one tool it runs.

fn root_metadata(path: &str) -> Result<(PathBuf, u64, i128, u64)> {
    let real = paths::realpath(Path::new(path));
    let info = std::fs::metadata(&real).map_err(|e| Error::from_io(&e, Some(&real)))?;
    let mtime = i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec());
    Ok((real, info.size(), mtime, info.ino()))
}
fn unshare(flags: i32) -> Result<()> {
    check(unsafe { libc::unshare(flags) }, "unshare")
}
fn sethostname(name: &[u8]) -> Result<()> {
    check(unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) }, "sethostname")
}
fn pivot_root(new: &str, old: &str) -> Result<()> {
    let (new, old) = (c(new), c(old));
    unsafe extern "C" { fn pivot_root(new: *const libc::c_char, old: *const libc::c_char) -> libc::c_int; }
    check(unsafe { pivot_root(new.as_ptr(), old.as_ptr()) }, "pivot_root")
}
fn umount2(target: &str, flags: i32) -> Result<()> {
    let target = c(target);
    check(unsafe { libc::umount2(target.as_ptr(), flags) }, "umount the host's tree")
}
fn chdir(path: &Path) -> Result<()> {
    std::env::set_current_dir(path).map_err(|e| Error::from_io(&e, Some(Path::new(path))))
}
/// Invoke `execv(2)`; returns only on failure.
fn execv(path: &str, argv: &[std::ffi::OsString]) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let nul = |_| Error::Invalid("embedded null byte".into());
    let program = CString::new(path).map_err(nul)?;
    let arguments = argv.iter().map(|arg| CString::new(arg.as_bytes()).map_err(nul)).collect::<Result<Vec<_>>>()?;
    let mut pointers: Vec<*const libc::c_char> = arguments.iter().map(|a| a.as_ptr()).collect();
    pointers.push(std::ptr::null());
    unsafe { libc::execv(program.as_ptr(), pointers.as_ptr()) };
    Err(Error::last_os(None))
}
/// Run `ldd <program>` and return its stdout.
fn ldd(program: &str) -> Result<String> {
    system::collect_children();
    let output = system::exec_command(system::command("ldd").arg(program).stdin(std::process::Stdio::inherit()), true).and_then(std::process::Command::output).map_err(|e| Error::from_io(&e, Some(Path::new("ldd"))))?;
    let stdout = system::decode_text(&output.stdout)?;
    system::decode_text(&output.stderr)?;
    if !output.status.success() {
        let code = system::returncode(output.status);
        let reason = if code < 0 {
            unsafe extern "C" { fn sigabbrev_np(signum: libc::c_int) -> *const libc::c_char; }
            let name = unsafe { sigabbrev_np(-code) };
            if name.is_null() { format!("died with unknown signal {}", -code) }
            else { format!("died with <Signals.SIG{}: {}>", unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy(), -code) }
        } else { format!("returned non-zero exit status {code}") };
        return Err(Error::Fault(crate::exports::errors::Fault::CommandFailed, format!("Command '['ldd', {}]' {reason}.", paths::quote(program)),
        ));
    }
    Ok(stdout)
}

pub struct Sealed {
    sendfile_supported: std::sync::atomic::AtomicBool,
    pub roots: PathBuf,
    /// `ETC`, which a test changes to show that the layout is part of a root's name.
    pub etc: Vec<(String, String)>,
    pub links: Vec<(String, String)>,
    pub unmounts: Arc<Unmounts>,
}

impl Default for Sealed {
    fn default() -> Self {
        Sealed::new(Arc::new(Unmounts::default()))
    }
}

impl Sealed {
    pub fn new(unmounts: Arc<Unmounts>) -> Self {
        Sealed {
            sendfile_supported: true.into(),
            roots: PathBuf::from(ROOTS),
            etc: ETC.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            links: LINKS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            unmounts,
        }
    }

    // ----------------------------------------------------------------------- //
    // The program root
    // ----------------------------------------------------------------------- //

    /// The files the server runs from, by absolute path: the server,
    /// the VFS FSAL, the libnfsidmap name-service plugin and libnss_files, and every
    /// library they load.
    pub fn program_files(&self) -> Result<Vec<String>> {
        let plugins = plugins_dir();
        let library = Path::new(&plugins).parent().map(paths::display_path).unwrap_or_default();
        let mut programs = vec![GANESHA.to_string(), format!("{plugins}/libfsalvfs.so")];
        for optional in [format!("{library}/libnfsidmap/nsswitch.so"), format!("{library}/libnss_files.so.2")] {
            if Path::new(&optional).exists() {
                programs.push(optional);
            }
        }
        let mut files: BTreeSet<String> = programs.iter().cloned().collect();
        for program in &programs {
            let listed = ldd(program)?;
            for line in listed.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.contains(&"=>") && fields.len() > 2 && fields[2].starts_with('/') {
                    files.insert(fields[2].to_string());
                } else if fields.first().map(|f| f.starts_with('/')).unwrap_or(false) {
                    files.insert(fields[0].to_string()); // the loader
                }
            }
        }
        Ok(files.into_iter().collect())
    }

    /// Names one build of the program root: the layout here and each
    /// file's identity, so a package update (or a change to this layout) builds a new one.
    pub fn root_key(&self, files: &[String]) -> Result<String> {
        let object = |pairs: &[(String, String)]| pairs.iter().cloned().collect::<BTreeMap<_, _>>();
        let layout = (object(&self.etc), object(&self.links), ROOT_SIZE);
        let mut digest = Sha256::new();
        digest.update(serde_json::to_vec(&layout).expect("sealed root layout serializes"));
        for path in files {
            let (real, size, mtime_ns, ino) = root_metadata(path)?;
            let line = format!("{path}\0{}\0{}\0{mtime_ns}\0{}\n", crate::exports::text::fsdecode(real.as_os_str()), size, ino);
            digest.update(crate::exports::text::utf8(&line)?.as_bytes());
        }
        Ok(hex::encode(digest.finalize())[..24].to_string())
    }

    /// Return whether `target` is a read-only mount point containing the completion marker.
    fn complete(&self, target: &Path) -> bool {
        mount_point(target) && target.join(COMPLETE).exists() && read_only(target).unwrap_or(false)
    }

    /// Copy file contents using Linux `sendfile` with a chunked read/write fallback.
    /// An error after a partial copy carries both filenames.
    fn copy_contents(&self, source: &mut std::fs::File, destination: &mut std::fs::File, from: &Path, to: &Path) -> Result<()> {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering;
        let (src, dst) = (source.as_raw_fd(), destination.as_raw_fd());
        if self.sendfile_supported.load(Ordering::Relaxed) {
            let block = crate::exports::exportfs::fstat(src).map(|s| s.st_size.max(1 << 23) as usize).unwrap_or(1 << 27);
            let mut offset = 0;
            loop {
                let sent = system::retry_eintr(|| unsafe { libc::sendfile(dst, src, &mut offset, block) });
                if sent == 0 { return Ok(()); }
                if sent > 0 { continue; }
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ENOTSOCK) {
                    self.sendfile_supported.store(false, Ordering::Relaxed);
                    break;
                }
                if error.raw_os_error() != Some(libc::ENOSPC) && offset == 0
                    && unsafe { libc::lseek(dst, 0, libc::SEEK_CUR) } == 0 { break; }
                return Err(Error::two_paths(&error, from, to));
            }
        }
        // Read complete chunks before writing; flush buffered data even on a read error.
        use std::io::{Read, Write};
        let mut chunk = vec![0; 256 * 1024];
        let mut writer = std::io::BufWriter::new(destination);
        let copied = (|| {
            loop {
                let mut filled = 0;
                while filled < chunk.len() {
                    match source.read(&mut chunk[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(Error::from_io(&e, None)),
                    }
                }
                if filled == 0 { return Ok(()); }
                writer.write_all(&chunk[..filled]).map_err(system::buffered_write_error)?;
            }
        })();
        let flushed = writer.flush().map_err(system::buffered_write_error);
        // Attempt the final flush at most once before closing.
        let _ = writer.into_parts();
        crate::exports::errors::finally(copied, flushed)
    }

    /// Populate `target` with the program files, libraries, and support directories.
    pub fn populate(&self, target: &Path, files: &[String]) -> Result<()> {
        use std::os::fd::IntoRawFd;
        let binding = paths::path(target);
        let target = binding.as_path();
        let io = |path: &Path| {
            let path = path.to_path_buf();
            move |e: std::io::Error| Error::from_io(&e, Some(&path))
        };
        for path in files {
            // Under the directory's real path, with the host's top-level links (/lib ->
            // usr/lib) made again, so every path the loader uses resolves as on the host.
            let encoded = crate::exports::text::fsencode(path)?;
            let file = Path::new(&encoded);
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            let dir = if dir.is_empty() && path.starts_with('/') { "/" } else { dir };
            let directory = paths::realpath(Path::new(&crate::exports::text::fsencode(dir)?));
            let mut place = target.join(directory.strip_prefix("/").unwrap_or(&directory));
            if !name.is_empty() { place.push(crate::exports::text::fsencode(name)?); }
            let parent = place.parent().unwrap_or(target);
            paths::mkdirs(parent)?;
            let real = paths::realpath(file);
            // Copy file contents alone into a new file.
            use std::os::unix::fs::FileTypeExt;
            let src = std::fs::metadata(&real).ok();
            let dst = std::fs::metadata(&place).ok();
            if src.iter().zip(dst.iter()).any(|(a,b)| (a.dev(), a.ino()) == (b.dev(), b.ino())) {
                return Err(Error::Fault(crate::exports::errors::Fault::SameFile, format!("{} and {} are the same file", paths::quote(&paths::display_path(&real)), paths::quote(&paths::display_path(&place)))));
            }
            for path in [&real, &place] {
                if std::fs::metadata(path).ok().is_some_and(|m| m.file_type().is_fifo()) {
                    return Err(Error::Fault(crate::exports::errors::Fault::SpecialFile, format!("`{}` is a named pipe", paths::display_path(path))));
                }
            }
            let mut source = std::fs::File::open(&real).map_err(io(&real))?;
            system::file_stream(&source, &real, false)?;
            let mut destination = std::fs::File::create(&place).map_err(|e| {
                if e.kind() == std::io::ErrorKind::IsADirectory && !place.exists() {
                    Error::Fault(crate::exports::errors::Fault::MissingFile, format!("Directory does not exist: {}",paths::display_path(&place)))
                } else { io(&place)(e) }
            })?;
            let copied = system::file_stream(&destination, &place, false)
                .and_then(|_| self.copy_contents(&mut source, &mut destination, &real, &place));
            let written = crate::exports::errors::finally(copied, system::close_fd(destination.into_raw_fd()));
            crate::exports::errors::finally(written, system::close_fd(source.into_raw_fd()))?;
            let pathname = mount_path(&place);
            if unsafe { libc::chmod(pathname.as_ptr(),0o755) } != 0 { return Err(Error::last_os(Some(&place))); }
        }
        for name in ["lib", "lib64", "bin", "sbin"] {
            let host = PathBuf::from(format!("/{name}"));
            if host.is_symlink() && !paths::lexists(&target.join(name)) {
                let to = std::fs::read_link(&host).map_err(io(&host))?;
                if target.as_os_str().as_encoded_bytes().contains(&0) { return Err(Error::Invalid("symlink: embedded null character in dst".into())); }
                std::os::unix::fs::symlink(&to, target.join(name)).map_err(|e| Error::two_paths(&e,&to,&target.join(name)))?;
            }
        }
        let etc = target.join("etc");
        if !etc.is_dir() {
            std::fs::create_dir(&etc).map_err(io(&etc))?;
        }
        for (name, text) in &self.etc {
            system::write(&etc.join(name), text)?;
        }
        for (name, to) in &self.links {
            std::os::unix::fs::symlink(to, target.join(name)).map_err(|e| Error::two_paths(&e,Path::new(to),&target.join(name)))?;
        }
        for point in [CONF, VAR] {
            let path = target.join(point.trim_start_matches('/'));
            std::fs::create_dir(&path).map_err(io(&path))?;
        }
        system::write(&target.join(COMPLETE), "")
    }

    /// Build or reuse the program root once per boot and per version of the server's files:
    /// a tmpfs filled, marked complete and only then remounted read-only, under a lock; a
    /// build that stopped half way is neither marked nor read-only, and is made again. Roots
    /// of earlier versions are detached (a running server keeps its own mount of the one it
    /// started in).
    pub fn root(&self, base: Option<&Path>) -> Result<PathBuf> {
        let base = paths::path(base.unwrap_or(&self.roots));
        let files = self.program_files()?;
        let target = base.join(self.root_key(&files)?);
        paths::check_path(&target, "lstat")?;
        if self.complete(&target) {
            return Ok(target);
        }
        paths::mkdirs(&base)?;
        use std::os::unix::ffi::OsStrExt;
        let directory = CString::new(base.as_os_str().as_bytes()).map_err(|_| Error::Invalid("embedded null byte".into()))?;
        let lock = unsafe { libc::open(directory.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if lock < 0 {
            return Err(Error::last_os(Some(&base)));
        }
        let built = (|| {
            if crate::exports::system::retry_eintr(|| unsafe { libc::flock(lock, libc::LOCK_EX) }) != 0 {
                return Err(Error::last_os(None));
            }
            if self.complete(&target) {
                return Ok(target.clone());
            }
            for name in crate::exports::exportfs::listdir(&base)? {
                let other = base.join(name);
                if mount_point(&other) {
                    self.unmounts.unmount(&other, &Options::lazy())?;
                }
                let _ = std::fs::remove_dir(&other);
            }
            if !target.is_dir() {
                std::fs::create_dir(&target).map_err(|e| Error::from_io(&e, Some(&target)))?;
            }
            let place = &target;
            mount_paths(Some(Path::new("tmpfs")), place, Some("tmpfs"), MS_NOSUID | MS_NODEV, Some(&format!("size={ROOT_SIZE},mode=755")))?;
            let filled = self
                .populate(&target, &files)
                .and_then(|()| mount_paths(None, place, None, MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV, None));
            if let Err(error) = filled {
                self.unmounts.unmount(&target, &Options::lazy())?;
                return Err(error);
            }
            Ok(target.clone())
        })();
        unsafe { libc::flock(lock, libc::LOCK_UN) }; // a child forked meanwhile shares the lock until its exec
        crate::exports::errors::finally(built, system::close_fd(lock))
    }

    // ----------------------------------------------------------------------- //
    // The entry
    // ----------------------------------------------------------------------- //

    /// Enter the sealed root and exec the NFS server. Returns only on error: `Error::Exit`
    /// carries the message the program prints before it exits 1.
    pub fn enter(&self, state: &Path, conf: impl AsRef<std::ffi::OsStr>) -> Result<()> {
        self.enter_traced(state, conf).map_err(|(error, _)| error)
    }

    /// Report the operation that raised while preserving the library exception.
    pub fn enter_traced(&self, state: &Path, conf: impl AsRef<std::ffi::OsStr>)
        -> std::result::Result<(), (Error, &'static str)> {
        let mut frame = "read NFS mount plan";
        macro_rules! at {
            ($call:expr) => {{ frame = stringify!($call); $call? }};
        }
        let result = (|| {
            let state = &paths::path(state);
            let raw = system::read_text(&state.join(PLAN))?;
            let plan: Vec<crate::exports::nfs::Mount> = serde_json::from_str(&raw)
                .map_err(|error| Error::Fault(crate::exports::errors::Fault::InvalidJson, format!("Invalid NFS mount plan: {error}")))?;
            frame = "validate NFS mount plan";
            for (source, target, _) in &plan {
                if source.contains('\0') {
                    return Err(Error::Invalid("NFS source path contains NUL".into()));
                }
                let source_path = crate::exports::text::fsencode(source)?;
                if !mount_point(Path::new(&source_path)) {
                    return Err(Error::Exit(format!("sealed: {source} is not a filesystem of its own; it is not served")));
                }
                if !target.starts_with(&format!("{EXPORTS}/")) || target.split('/').any(|part| part == "..") {
                    return Err(Error::Exit(format!("sealed: {target} is not below {EXPORTS}")));
                }
            }
            let base = at!(self.root(None));
            let location = |target: &str| -> Result<PathBuf> {
                let mut joined = base.as_os_str().to_owned();
                joined.push(crate::exports::text::fsencode(target)?);
                Ok(PathBuf::from(joined))
            };
            let mut command: Vec<std::ffi::OsString> = arguments("").into_iter().map(Into::into).collect();
            command[3].push(conf);
            at!(unshare(CLONE_NEWNS | CLONE_NEWUTS));
            at!(sethostname(HOSTNAME));
            at!(mount_paths(None, Path::new("/"), None, MS_REC | MS_PRIVATE, None));
            let quiet = MS_NOSUID | MS_NODEV | MS_NOATIME;
            at!(mount_paths(Some(&paths::path(&state.join("conf"))), &location(CONF)?, None, MS_BIND, None));
            at!(mount_paths(Some(&paths::path(&state.join("var"))), &location(VAR)?, None, MS_BIND, None));
            at!(mount_paths(None, &location(VAR)?, None, MS_REMOUNT | MS_BIND | MS_NOEXEC | quiet, None));
            for (source, target, read_only) in &plan {
                // Not recursive: nothing mounted below an export comes with it.
                at!(mount_paths(Some(Path::new(&crate::exports::text::fsencode(source)?)), &location(target)?, None, MS_BIND, None));
                let flags = MS_REMOUNT | MS_BIND | quiet | if *read_only { MS_RDONLY } else { 0 };
                at!(mount_paths(None, &location(target)?, None, flags, None));
            }
            at!(mount_paths(None, &location(CONF)?, None, MS_REMOUNT | MS_BIND | MS_RDONLY | MS_NOEXEC | quiet, None));
            at!(chdir(&base));
            at!(pivot_root(".", "."));
            // The host's tree, stacked on the new root by the pivot: this namespace's copy of it
            // (module doc: no filesystem is shut down, so not through unmounts, which needs
            // host tools and /proc).
            at!(umount2(".", MNT_DETACH));
            at!(chdir(Path::new("/")));
            at!(execv(GANESHA, &command));
            Ok(())
        })();
        result.map_err(|error| (error, frame))
    }
}

/// True when `statvfs(path)` reports `ST_RDONLY`.
pub fn read_only(path: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    paths::check_path(path, "statvfs")?;
    let place = CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(place.as_ptr(), &mut info) } != 0 {
        return Err(Error::last_os(Some(path)));
    }
    Ok(info.f_flag as u64 & ST_RDONLY != 0)
}
