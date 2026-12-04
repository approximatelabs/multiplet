//! Prepare a trusted golden disk. User setup runs only inside a temporary VM.
//! Root-only host actions go through `Sys`.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::errors::{Error, Result};
use crate::system::{self, capture, returncode, RunOptions};
use crate::exports::system::atomic_json;

pub const GUEST_FEATURES_MARK: &str = "# multiplet-guest-features:";
pub const GUEST_BOOT_PATH: &str = "/usr/local/sbin/agent-boot";
pub const GUEST_BOOT_BYTES: usize = 64 << 10; // its features line is in its first 20 lines
pub const REQUIRED_GUEST_FEATURE: &str = "volume-mounts"; // what the host's boot arguments need (vms.mount_arguments)
pub const IMAGE_TOOL_OUTPUT: usize = 1 << 20; // a memory bound on what the node reads back from e2fsprogs
pub const GUEST_KEY_OWNER: u32 = 2500; // the guest's agent user and group
/// e2fsprogs on a guest-written image run as this uid (= gid): no account, no files of its
/// own, used by nothing else; above every login, systemd and jail range (jail.id_range ends
/// below it).
pub const IMAGE_TOOL_ID: u32 = (1 << 31) - 1;
pub const IMAGE_TOOL_ENV: [(&str, &str); 2] = [("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"), ("LC_ALL", "C")];
/// Process launch specification produced by `image_tool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProcess {
    pub argv: Vec<String>,
    pub pass_fds: Vec<RawFd>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub start_new_session: bool,
    /// Pipe stdin when true (otherwise `/dev/null`); stdout and stderr are always piped.
    pub stdin_pipe: bool,
}

/// What the image functions do on the host that only root can: a loop mount of an
/// image, its unmount, and e2fsprogs run confined on a guest-written image (owned by
/// IMAGE_TOOL_ID for the run, in new namespaces under setpriv). It exists because a
/// test cannot do these without root; tests put their own in its place (a plain
/// directory for a mount, the tool unconfined). Everything else is called directly.
pub trait Sys: Send + Sync {
    /// ``mount -o loop image mount``.
    fn mount(&self, image: &Path, mount: &Path) -> Result<()>;
    /// Unmount ``mount`` if something is mounted on it (unmounts: never lazily, a loop
    /// image; one that is busy is a ControlError, a refused or stuck one Unavailable).
    fn unmount(&self, mount: &Path) -> Result<()>;
    /// ``Images::image_tool``: ``(returncode, stdout, stderr)``.
    fn image_tool(&self, tool: &[&str], image: &Path, input: Option<&str>, timeout: f64) -> Result<(i32, String, String)>;
}

/// The host's own: what `Sys` names, done as root.
#[derive(Default)]
pub struct HostSys;

impl Sys for HostSys {
    fn mount(&self, image: &Path, mount: &Path) -> Result<()> {
        run_os(&["mount".as_ref(), "-o".as_ref(), "loop".as_ref(), image.as_os_str(), mount.as_os_str()], &RunOptions::default())
    }

    fn unmount(&self, mount: &Path) -> Result<()> {
        if ismount(mount) {
            crate::disk_quota::exportfs().unmounts.unmount(mount, &Default::default())?;
        }
        Ok(())
    }

    fn image_tool(&self, tool: &[&str], image: &Path, input: Option<&str>, timeout: f64) -> Result<(i32, String, String)> {
        image_tool_confined(tool, image, input, timeout)
    }
}

fn run_os(args: &[&OsStr], options: &RunOptions) -> Result<()> {
    system::run_os(&args.iter().map(|a| a.to_os_string()).collect::<Vec<_>>(), options).map(|_| ())
}

/// ``Images::image_tool`` as the host runs it (see there).
fn image_tool_confined(tool: &[&str], image: &Path, input: Option<&str>, timeout: f64) -> Result<(i32, String, String)> {
    crate::exports::paths::check_path(image,"open")?;
    let name = c_path(image)?;
    let fd = loop {
        let fd = unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd >= 0 || std::io::Error::last_os_error().kind()!=std::io::ErrorKind::Interrupted { break fd; }
    };
    if fd < 0 {
        return Err(Error::last_os(Some(image)));
    }
    let ran = (|| -> Result<(i32, String, String)> {
        let before = fstat(fd)?;
        if before.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Error::control(format!("{} is not a regular file", image.display())));
        }
        fchown(fd, IMAGE_TOOL_ID, IMAGE_TOOL_ID)?;
        fchmod(fd, 0o600)?;
        let body = (|| -> Result<(i32, String, String)> {
            let process = ToolProcess {
                argv: image_tool_argv(tool, fd, before.st_size as u64, timeout)?,
                pass_fds: vec![fd],
                env: IMAGE_TOOL_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                cwd: "/".into(),
                start_new_session: true,
                stdin_pipe: input.is_some(),
            };
            let mut child = popen(&process)?;
            let (out, err) = capture(&mut child, &process.argv, input.map(|text| text.as_bytes().to_vec()), Some(timeout), IMAGE_TOOL_OUTPUT)?;
            Ok((returncode(&mut child), out, err))
        })();
        let restored = (|| -> Result<()> {
            // An image left the tool's by a run that never got here is the node's again.
            let owner = if before.st_uid == IMAGE_TOOL_ID { (0, 0) } else { (before.st_uid, before.st_gid) };
            fchown(fd, owner.0, owner.1)?; // first: it clears any setuid bit the tool set
            fchmod(fd, before.st_mode & 0o7777)?;
            unsafe { libc::fremovexattr(fd, c"system.posix_acl_access".as_ptr()) };
            Ok(())
        })();
        restored?; // an error while giving the image back is the one raised
        body
    })();
    if unsafe { libc::close(fd) } < 0 { return Err(Error::last_os(None)); }
    ran
}

fn fchown(fd: RawFd, uid: u32, gid: u32) -> Result<()> {
    if unsafe { libc::fchown(fd, uid, gid) } != 0 { Err(Error::last_os(None)) } else { Ok(()) }
}
/// The default guest watcher lives beside the configured boot program.
fn watch_beside(boot: &Path) -> Result<PathBuf> {
    let boot = crate::exports::system::lexical_path(boot);
    if matches!(boot.components().last(), Some(std::path::Component::ParentDir)) {
        return Ok(boot.parent().unwrap_or(Path::new(".")).join("aff-watch"));
    }
    if boot.file_name().is_none() {
        return Err(Error::Invalid(format!("Guest boot path {boot:?} has no file name")));
    }
    Ok(boot.with_file_name("aff-watch"))
}

fn chmod_guest(target: &Path) -> Result<()> {
    let name=c_path(target)?;
    if unsafe { libc::chmod(name.as_ptr(),0o755) } < 0 {
        Err(Error::last_os(Some(target)))
    } else { Ok(()) }
}

fn copy_destination(target: &Path) -> Result<fs::File> {
    fs::File::create(target).map_err(|error| {
        if error.raw_os_error()==Some(libc::EISDIR) && !target.exists() {
            Error::Fault(crate::errors::Fault::MissingFile, format!("Directory does not exist: {}",crate::exports::text::fsdecode(target.as_os_str())))
        } else { Error::from_io(&error,Some(target)) }
    })
}


/// What base_copy puts into the golden disk mounted at ``mount``: the node's agent-boot
/// (``guestBoot``) and guest watcher, mode 0755; no ssh host keys (a
/// clone must make its own); no swap line in /etc/fstab (inherited guest swap can hide an
/// undersized VM).
pub fn prepare_mounted(mount: &Path, boot: &Path, watch: Option<&Path>) -> Result<()> {
    let copy = |source: &Path, target: &Path| -> Result<()> {
        crate::exports::paths::check_path(source,"")?;
        if let (Ok(a), Ok(b)) = (fs::metadata(source), fs::metadata(target)) {
            if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
                return Err(Error::Fault(crate::errors::Fault::SameFile, format!("{} and {} are the same file",
                    crate::exports::text::fsdecode(source.as_os_str()), crate::exports::text::fsdecode(target.as_os_str()))));
            }
        }
        for path in [source, target] {
            if fs::metadata(path).is_ok_and(|st| st.mode() & libc::S_IFMT == libc::S_IFIFO) {
                return Err(Error::Fault(crate::errors::Fault::SpecialFile, format!("`{}` is a named pipe", path.display())));
            }
        }
        let mut input = fs::File::open(source).map_err(|e| Error::from_io(&e, Some(source)))?;
        if input.metadata().is_ok_and(|st| st.is_dir()) {
            return Err(Error::from_errno(libc::EISDIR, Some(source)));
        }
        let mut output = copy_destination(target)?;
        let copied = std::io::copy(&mut input, &mut output).map_err(|e| Error::from_io(&e, None));
        let destination = system::close_file(output).and(copied);
        system::close_file(input).and(destination)?;
        chmod_guest(target)
    };
    copy(boot, &mount.join("usr/local/sbin/agent-boot"))?;
    system::mkdir_p(&mount.join("usr/local/bin"))?;
    let fallback;
    let watch = match watch {
        Some(path) => path,
        None => { fallback = watch_beside(boot)?; &fallback }
    };
    copy(watch, &mount.join("usr/local/bin/aff-watch"))?;
    if let Ok(entries) = fs::read_dir(mount.join("etc/ssh")).and_then(|it| it.collect::<std::io::Result<Vec<_>>>()) {
        for entry in entries {
            if entry.file_name().to_string_lossy().starts_with("ssh_host_") {
                fs::remove_file(entry.path()).map_err(|e| Error::from_io(&e, Some(&entry.path())))?;
            }
        }
    }
    let fstab = mount.join("etc/fstab");
    if fstab.exists() {
        let text = system::read_text(&fstab)?;
        let kept: Vec<&str> = text.lines().filter(|line| {
            let words = line.split_whitespace().collect::<Vec<_>>();
            line.trim().starts_with('#') || words.len() < 3 || words[2] != "swap"
        }).collect();
        let mut file = fs::File::create(&fstab).map_err(|e| Error::from_io(&e, Some(&fstab)))?;
        let written = system::write_buffered(&mut file, &(kept.join("\n") + "\n"));
        system::close_file(file).and(written)?;
    }
    Ok(())
}

/// A mount has a different device from its parent, or is its own parent. A symlink is skipped.
pub fn ismount(path: &Path) -> bool {
    let Ok(st) = fs::symlink_metadata(path) else {
        return false;
    };
    if st.file_type().is_symlink() {
        return false;
    }
    let parent = path.join("..");
    let above = match fs::symlink_metadata(&parent) {
        Ok(st) => st,
        Err(_) => {
            let Ok(resolved) = system::resolve(&parent) else { return false };
            let Ok(st) = fs::symlink_metadata(resolved) else { return false };
            st
        }
    };
    st.dev() != above.dev() || st.ino() == above.ino()
}

/// Own the NUL-terminated string vector used by execve. All allocations and
/// pointer initialization happen in the parent, before fork.
struct ExecStrings {
    _strings: Vec<CString>,
    pointers: Vec<*const libc::c_char>,
}

// The pointers refer only to immutable buffers in _strings. Moving ExecStrings
// does not relocate those buffers, and they outlive every use of pointers.
unsafe impl Send for ExecStrings {}
unsafe impl Sync for ExecStrings {}

impl ExecStrings {
    fn new(strings: Vec<CString>) -> Self {
        let pointers = strings.iter().map(|s| s.as_ptr()).chain(std::iter::once(std::ptr::null())).collect();
        Self { _strings: strings, pointers }
    }
    fn pointer(&self) -> *const *const libc::c_char { self.pointers.as_ptr() }
}

fn popen(process: &ToolProcess) -> Result<Child> {
    popen_with_close_range(process, c"/proc/self/fd", |low, high| unsafe {
        libc::syscall(libc::SYS_close_range, low, high, 0u32) == 0
    })
}

fn popen_with_close_range(process: &ToolProcess, fd_directory: &'static std::ffi::CStr, close_range: fn(u32, u32) -> bool) -> Result<Child> {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    let cstring = |s: &str| CString::new(s).map_err(|_| Error::Invalid("embedded null byte".into()));
    let mut keep = process.pass_fds.clone();
    keep.sort_unstable();
    keep.dedup();
    for &fd in &keep {
        if fd < 0 { return Err(Error::Invalid("bad value(s) in fds_to_keep".into())); }
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 { return Err(Error::last_os(None)); }
    }
    let (program, _) = process.argv.split_first().ok_or_else(|| Error::Fault(crate::errors::Fault::MissingIndex, "index out of bounds".into()))?;
    let args = ExecStrings::new(process.argv.iter().map(|s|cstring(s)).collect::<Result<_>>()?);
    let environment = ExecStrings::new(process.env.iter().map(|(k,v)|cstring(&format!("{k}={v}"))).collect::<Result<_>>()?);
    let cwd = cstring(&process.cwd)?;
    let paths = if program.contains('/') { vec![cstring(program)?] } else {
        let search = process.env.iter().find(|(k,_)| k=="PATH").map(|(_,p)|p.as_str()).unwrap_or("/bin:/usr/bin");
        search.split(':').map(|dir| cstring(&Path::new(dir).join(program).to_string_lossy())).collect::<Result<Vec<_>>>()?
    };
    let (mut reader, writer) = UnixStream::pair().map_err(|e|Error::from_io(&e,None))?;
    let error_fd = writer.as_raw_fd();
    let mut survivors = keep.clone();
    survivors.push(error_fd);
    survivors.sort_unstable();
    let session = process.start_new_session;
    let mut command = Command::new(program);
    system::child_signals(&mut command)?;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.stdin(if process.stdin_pipe { Stdio::piped() } else { Stdio::null() });
    unsafe {
        command.pre_exec(move || {
            // This pipe takes over spawn error reporting before close_fds closes
            // the standard library's private pipe. Successful exec closes it.
            let fail = |stage: i32, errno: i32| -> ! {
                let pair = [stage, errno];
                let mut written = 0usize;
                while written < 8 {
                    let n = libc::write(error_fd, pair.as_ptr().cast::<u8>().add(written).cast(), 8-written);
                    if n>0 {written += n as usize;}
                    else if std::io::Error::last_os_error().kind()!=std::io::ErrorKind::Interrupted {break;}
                }
                libc::_exit(255)
            };
            let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
            if libc::chdir(cwd.as_ptr()) < 0 { fail(1,errno()); }
            if session && libc::setsid() < 0 { fail(0,errno()); }
            for &fd in &keep {
                if fd>=3 && libc::fcntl(fd,libc::F_SETFD,0)<0 { fail(0,errno()); }
            }
            let mut low = 3;
            for high in survivors.iter().filter(|&&fd|fd>=3).map(|&fd|fd as u32).chain(std::iter::once(u32::MAX)) {
                let last = if high==u32::MAX { high } else {high-1};
                if low<=last && !close_range(low,last) {
                    if let Err(e) = close_open_fds(&survivors, fd_directory) { fail(0,e.raw_os_error().unwrap_or(libc::EIO)); }
                    break;
                }
                low = high.saturating_add(1);
            }
            let mut first = None;
            let mut last = libc::ENOENT;
            for path in &paths {
                libc::execve(path.as_ptr(),args.pointer(),environment.pointer());
                last=errno();
                if !matches!(last,libc::ENOENT|libc::ENOTDIR) && first.is_none() { first=Some(last); }
            }
            fail(2,first.unwrap_or(last))
        });
    }
    let mut child = command.spawn().map_err(|e|Error::from_io(&e,None))?;
    drop(writer);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(|e|Error::from_io(&e,None))?;
    if bytes.is_empty() { return Ok(child); }
    let _ = child.wait();
    if bytes.len()!=8 { return Err(Error::Fault(crate::errors::Fault::Process, "bad exception data from child".into())); }
    let stage=i32::from_ne_bytes(bytes[..4].try_into().unwrap());
    let errno=i32::from_ne_bytes(bytes[4..].try_into().unwrap());
    Err(Error::from_errno(errno, match stage {1=>Some(Path::new(&process.cwd)),2=>Some(Path::new(program)),_=>None}))
}

/// Linux getdents64, using only stack storage and system calls after fork.
fn close_open_fds(keep: &[RawFd], fd_directory: &std::ffi::CStr) -> std::io::Result<()> {
    let close = |fd| {
        if fd >= 3 && keep.binary_search(&fd).is_err() && unsafe { libc::close(fd) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
        Ok(())
    };
    let dir = unsafe { libc::open(fd_directory.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if dir < 0 {
        let mut limit = std::mem::MaybeUninit::uninit();
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in 3..unsafe { limit.assume_init() }.rlim_max.min(i32::MAX as u64) as i32 {
            close(fd)?;
        }
        return Ok(());
    }
    use std::os::fd::{FromRawFd, OwnedFd};
    let dir = unsafe { OwnedFd::from_raw_fd(dir) };
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dir.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
        if n == 0 { return Ok(()); }
        if n < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(error);
        }
        let mut entries = &buf[..n as usize];
        while !entries.is_empty() {
            let len = u16::from_ne_bytes([entries[16], entries[17]]) as usize;
            let name = entries[19..len].split(|&b| b == 0).next().unwrap();
            if let Some(fd) = std::str::from_utf8(name).ok().and_then(|s| s.parse().ok()) { if fd != dir.as_raw_fd() { close(fd)?; } }
            entries = &entries[len..];
        }
    }
}

/// Features an agent-boot declares on its ``# multiplet-guest-features:`` line.
pub fn parse_guest_features(text: &str) -> BTreeSet<String> {
    for line in text.lines().take(20) {
        if let Some(rest) = line.strip_prefix(GUEST_FEATURES_MARK) {
            return rest.split_whitespace().map(str::to_string).collect();
        }
    }
    BTreeSet::new()
}

/// The authorized_keys line for the public key file ``pubkey``: its type and key,
/// without its comment (a key made before comments were empty names the node).
pub fn authorized_line(pubkey: &Path) -> Result<String> {
    let text = system::read_text(pubkey)?;
    Ok(text.split_whitespace().take(2).collect::<Vec<_>>().join(" ") + "\n")
}

/// Maximum tasks (processes + threads) for `IMAGE_TOOL_ID`.
///
/// `e2fsprogs` 1.47+ (`libext2fs` `ext2fs_rw_bitmaps`) spawns up to
/// `sysconf(_SC_NPROCESSORS_CONF)` pthreads when reading ext4 allocation
/// bitmaps whenever `group_desc_count >= flex_bg_size * ncpus` (which hits
/// a 16 GiB golden image on any 2-8 CPU host), and fails with `EAGAIN` if
/// `pthread_create` is rejected by `RLIMIT_NPROC`. Because `RLIMIT_NPROC`
/// is accounted per real UID across concurrent tool runs, bound it tightly
/// enough to prevent fork-bombs while allowing `libext2fs` worker threads
/// on the host's CPU count.
pub fn image_tool_nproc() -> u64 {
    let configured = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    let cpus = if configured > 0 { configured as u64 } else { 4 };
    cpus.saturating_mul(4).clamp(32, 1024)
}

/// The command running e2fsprogs ``tool`` on the image open as descriptor ``fd`` (of
/// ``size`` bytes): in new mount, network, IPC, UTS and PID namespaces (no interface but
/// a down loopback, no other process to see or signal), as IMAGE_TOOL_ID with no groups,
/// no capabilities and no new privileges, with at most ``cpu_s`` s of CPU, `images.guest_tool_memory_mib`
/// of address space, no core, a bounded task limit (`image_tool_nproc()`) and no file grown
/// past the image's size.
/// The tool is given the image as ``/proc/self/fd/<fd>``; it can open nothing else a
/// world-readable file would not give it.
pub fn image_tool_argv(tool: &[&str], fd: RawFd, size: u64, cpu_s: f64) -> Result<Vec<String>> {
    // The tool dies with unshare, so killing unshare alone (a timeout) leaves nothing behind
    // and no process-group signal is needed: --kill-child, and
    // setpriv's --pdeathsig after its uid change (a uid change clears the one unshare set).
    // A slave copy of the mount table (unshare's default is a private one): the tool can run for minutes,
    // and a private copy would keep every filesystem mounted at its start alive until it ends, so a
    // fleet stopped meanwhile could not have its volume mounted again for its saved run.
    let mut argv: Vec<String> = ["unshare", "--mount", "--propagation", "slave", "--net", "--ipc", "--uts", "--pid", "--fork", "--kill-child", "--mount-proc", "--", "setpriv"]
        .map(str::to_string).to_vec();
    argv.push(format!("--reuid={IMAGE_TOOL_ID}"));
    argv.push(format!("--regid={IMAGE_TOOL_ID}"));
    argv.extend(["--clear-groups", "--inh-caps=-all", "--bounding-set=-all", "--no-new-privs", "--pdeathsig=KILL", "--", "prlimit"].map(str::to_string));
    if cpu_s.is_nan() {
        return Err(Error::Invalid("cannot convert float NaN to integer".into()));
    }
    if cpu_s.is_infinite() {
        return Err(Error::Fault(crate::errors::Fault::Overflow, "cannot convert float infinity to integer".into()));
    }
    let seconds = cpu_s.trunc();
    argv.push(if seconds == 0.0 { "--cpu=0".to_owned() } else { format!("--cpu={seconds:.0}") });
    argv.push(format!("--as={}", multiplet_config::get().images.guest_tool_memory_mib << 20));
    argv.push("--core=0".into());
    argv.push(format!("--nproc={}", image_tool_nproc()));
    argv.push(format!("--fsize={size}"));
    argv.push("--".into());
    argv.extend(tool.iter().map(|part| part.to_string()));
    argv.push(format!("/proc/self/fd/{fd}"));
    Ok(argv)
}

type FeatureKey = (PathBuf, u64, i128, u64);
static FEATURES_CACHE: Mutex<Option<HashMap<FeatureKey, BTreeSet<String>>>> = Mutex::new(None);

fn c_path(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Invalid("embedded null byte".into()))
}

fn fstat(fd: RawFd) -> Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 { Err(Error::last_os(None)) } else { Ok(st) }
}

fn fchmod(fd: RawFd, mode: u32) -> Result<()> {
    if unsafe { libc::fchmod(fd, mode) } != 0 { Err(Error::last_os(None)) } else { Ok(()) }
}

fn random_name(length: usize) -> String {
    // tempfile's names: characters of [a-z0-9_].
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let mut bytes = vec![0u8; length];
    if fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes)).is_err() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (nanos >> (index * 5)) as u8 ^ std::process::id() as u8;
        }
    }
    bytes.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect()
}

/// Create a new temporary file in `dir` with mode `0600` and return the handle and path.
fn mkstemp(prefix: &OsStr, suffix: &str, dir: &Path) -> Result<(fs::File, PathBuf)> {
    let absolute = if dir.is_absolute() { dir.to_path_buf() } else {
        std::env::current_dir().map_err(|e| Error::from_io(&e, None))?.join(dir)
    };
    let double_root = absolute.as_os_str().as_encoded_bytes().starts_with(b"//")
        && !absolute.as_os_str().as_encoded_bytes().starts_with(b"///");
    let mut dir = PathBuf::new();
    for component in absolute.components() {
        if component == std::path::Component::ParentDir { dir.pop(); }
        else if double_root && component == std::path::Component::RootDir { dir.push("//"); }
        else { dir.push(component.as_os_str()); }
    }
    loop {
        let mut name = prefix.to_owned();
        name.push(random_name(8));
        name.push(suffix);
        let path = dir.join(name);
        crate::exports::paths::check_path(&path,"open")?;
        match OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
            Err(e) => return Err(Error::from_io(&e, Some(&path))),
        }
    }
}

/// Remove `path`, ignoring `ENOENT` but propagating any other error.
fn unlink_temporary(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::from_io(&e, Some(path))),
    }
}

/// Find and cache a writable temporary directory by probing file creation, write, and unlink.
fn default_tempdir() -> Result<PathBuf> {
    static DIRECTORY: Mutex<Option<PathBuf>> = Mutex::new(None);
    let mut cached = DIRECTORY.lock().unwrap();
    if let Some(dir) = cached.as_ref() { return Ok(dir.clone()); }
    let mut candidates: Vec<PathBuf> = ["TMPDIR", "TEMP", "TMP"].into_iter()
        .filter_map(std::env::var_os).filter(|s| !s.is_empty()).map(PathBuf::from).collect();
    candidates.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from));
    candidates.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    for candidate in &candidates {
        let Ok(dir) = std::path::absolute(candidate) else { continue };
        for _ in 0..100 {
            let probe = dir.join(random_name(8));
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&probe) {
                Ok(mut file) => {
                    let written = file.write_all(b"blat");
                    let closed = system::close_file(file);
                    if fs::remove_file(probe).is_ok() && written.is_ok() && closed.is_ok() {
                        *cached = Some(dir.clone());
                        return Ok(dir);
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
    }
    let names = candidates.iter().map(|p| format!("{:?}", crate::exports::text::fsdecode(p.as_os_str()))).collect::<Vec<_>>().join(", ");
    Err(Error::os(libc::ENOENT, format!("No usable temporary directory found in [{names}]")))
}

fn with_temporary<T>(prefix: &str, use_file: impl FnOnce(&mut fs::File, &Path) -> Result<T>) -> Result<T> {
    use std::os::fd::IntoRawFd;
    let (mut file, path) = mkstemp(prefix.as_ref(), "", &default_tempdir()?)?;
    let result = use_file(&mut file, &path);
    let close = unsafe { libc::close(file.into_raw_fd()) };
    let closed = if close == 0 { Ok(()) } else { Err(Error::last_os(None)) };
    unlink_temporary(&path)?;
    closed?;
    result
}



/// The image functions of one node, over its ``Sys``.
#[derive(Clone)]
pub struct Images {
    pub sys: Arc<dyn Sys>,
}

impl Default for Images {
    fn default() -> Self { Self::new(Arc::new(HostSys)) }
}

impl Images {
    pub fn new(sys: Arc<dyn Sys>) -> Self {
        Images { sys }
    }

    /// Grow an unmounted ext4 image to ``size_mib`` (sparse; the new space costs
    /// nothing until written). A smaller size than the image is an error: ext4 here is
    /// never shrunk.
    pub fn grow(&self, image: &Path, size_mib: i64) -> Result<()> {
        let normalized = crate::exports::system::lexical_path(image);
        crate::exports::paths::check_path(&normalized,"stat")?;
        let current = fs::metadata(&normalized).map_err(|e| Error::from_io(&e, Some(&normalized)))?.len() as i128;
        let overflow = || Error::Invalid("Image size exceeds the filesystem limit".into());
        let shrink = || Error::control(format!("image sizeMiB {size_mib} is smaller than the golden disk ({} MiB)", current / (1024 * 1024)));
        if size_mib < 0 {
            return Err(shrink());
        }
        let target = size_mib.checked_mul(1024 * 1024).ok_or_else(overflow)?;
        if (target as i128) < current {
            return Err(shrink());
        }
        if target as i128 == current {
            return Ok(());
        }
        let name = c_path(image)?;
        if unsafe { libc::truncate(name.as_ptr(), target) } != 0 {
            return Err(Error::last_os(Some(image)));
        }
        // resize2fs requires a freshly checked filesystem; -p: fix safe problems only.
        run_os(&["e2fsck".as_ref(), "-f".as_ref(), "-p".as_ref(), image.as_os_str()], &RunOptions::timeout(multiplet_config::get().images.grow_timeout_s))?;
        run_os(&["resize2fs".as_ref(), image.as_os_str()], &RunOptions::timeout(multiplet_config::get().images.grow_timeout_s))?;
        Ok(())
    }

    /// Reflink the golden disk and apply only fleet-INDEPENDENT boot config.
    ///
    /// This must NOT bake any fleet's ssh authorized_keys into the image.
    /// The bytes produced here (plus the setup results) are what gets published to the
    /// content-addressed store, so they must equal what the tag's hash names -- golden
    /// base + agent-boot + removed clone-specific host keys + the fstab swap fix, and
    /// nothing fleet-specific. The consuming fleet's key is applied separately to its
    /// OWN per-fleet copy via ``authorize()`` (see driver.build / reuse_from_store),
    /// never here: a key baked here would put the building fleet's credential into a
    /// stored tag's bytes, which would then not be the bytes the hash names, and a
    /// reusing fleet would inherit the wrong key.
    ///
    /// The loop mount needs root: tests run it over their own Sys (prepare_mounted is the
    /// work inside the mount).
    pub fn base_copy(&self, work: &Path, name: &str, config: &Value, size_mib: Option<i64>) -> Result<PathBuf> {
        let root = system::path_join(work,Path::new("images")).join(name);
        system::mkdir_p(&root)?;
        let image = root.join("prepared.ext4");
        if root.join("prepared.json").exists() {
            return Ok(image);
        }
        let mount = root.join("mount");
        system::mkdir_one(&mount)?;
        // An earlier attempt whose unmount failed or was refused left the image mounted here:
        // unmounted first (it raises if it cannot be), never a second loop mount on top.
        self.unmount(&mount)?;
        // If a previous prepare crashed before completion, restart from the immutable golden disk.
        if image.exists() {
            fs::remove_file(&image).map_err(|e| Error::from_io(&e, Some(&image)))?;
        }
        let golden = config.get("goldenImage").ok_or_else(|| crate::disk_quota::indexed_record_error(config, "goldenImage"))?;
        let spelling;
        let golden = match golden.as_str() {
            Some(path) => path,
            None => { spelling = golden.to_string(); &spelling }
        };
        run_os(&["cp".as_ref(), "--reflink=always".as_ref(), "--sparse=auto".as_ref(), crate::exports::text::fsencode(golden)?.as_ref(), image.as_os_str()], &RunOptions::timeout(multiplet_config::get().images.golden_copy_timeout_s))?;
        if let Some(size) = size_mib.filter(|size| *size != 0) {
            self.grow(&image, size)?;
        }
        self.sys.mount(&image, &mount)?;
        let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let boot = config.get("guestBoot").ok_or_else(|| crate::disk_quota::indexed_record_error(config, "guestBoot"))?;
            let boot = crate::exports::text::fsencode(boot.as_str().ok_or_else(|| Error::Argument("guestBoot must be a path".into()))?)?;
            let watch = config.get("guestWatch").filter(|v| crate::disk_quota::truthy(Some(v)))
                .map(|v| v.as_str().ok_or_else(|| Error::Argument("guestWatch must be a path".into()))
                    .and_then(|s| Ok(PathBuf::from(crate::exports::text::fsencode(s)?)))).transpose()?;
            prepare_mounted(&mount, Path::new(&boot), watch.as_deref())
        }));
        let prepared = match prepared {
            Ok(result) => result,
            Err(unwind) => {
                if let Err(failed) = self.sys.unmount(&mount) {
                    if !failed.is_control() { return Err(failed); }
                    eprintln!("image build {name}: {} left mounted after interruption: {failed}", mount.display());
                }
                std::panic::resume_unwind(unwind)
            }
        };
        if let Err(exc) = prepared {
            match self.sys.unmount(&mount) {
                // the next attempt unmounts it first; this error is the one to report
                Err(failed) if failed.is_control() => {
                    eprintln!("image build {}: {} left mounted after {}: {}", name, mount.display(), exc, failed);
                }
                Err(failed) => return Err(failed),
                Ok(()) => {}
            }
            return Err(exc);
        }
        self.sys.unmount(&mount)?;
        Ok(image)
    }

    /// What the agent-boot inside an ext4 image supports (empty if unknown).
    ///
    /// ``ready-marker``: it prints MULTIPLET_READY on the serial console when the
    /// guest is ready (vms readiness "auto"). ``overlay-root``: it can run as init
    /// and build an overlay root over a read-only image (diskModel "overlay").
    /// ``volume-mounts``: it mounts every volume its boot arguments list
    /// (vms.mount_arguments; required, renew_guest_boot). Images built before
    /// ready-marker or overlay-root have neither, so the host keeps the old
    /// behaviour for them. A built image is written by its setup VM, a guest: it is
    /// read in userspace (multiplet_archive.ext4), never by the node's kernel or by
    /// e2fsprogs as root; cached per process against the file's identity. Any
    /// failure means no features. (``authorize`` must write the image, which only
    /// e2fsprogs can: it runs them confined, see ``image_tool``.)
    pub fn guest_features(&self, image: &Path) -> BTreeSet<String> {
        self.try_guest_features(image).unwrap_or_default()
    }

    pub fn try_guest_features(&self, image: &Path) -> Result<BTreeSet<String>> {
        let spelling = crate::exports::system::lexical_path(image);
        let image = spelling.as_path();
        crate::exports::paths::check_path(image, "stat")?;
        let Ok(info) = fs::metadata(image) else {
            return Ok(BTreeSet::new());
        };
        let key: FeatureKey = (image.to_owned(), info.len(), info.mtime() as i128 * 1_000_000_000 + info.mtime_nsec() as i128, info.ino());
        if let Some(found) = FEATURES_CACHE.lock().expect("the features cache").get_or_insert_with(HashMap::new).get(&key) {
            return Ok(found.clone());
        }
        let text = match crate::ext4::read_file(image, GUEST_BOOT_PATH, GUEST_BOOT_BYTES) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        };
        let features = parse_guest_features(&text);
        FEATURES_CACHE.lock().expect("the features cache").get_or_insert_with(HashMap::new).insert(key, features.clone());
        Ok(features)
    }

    /// The fleet's own SSH keypair, made once. Its comment is empty: ssh-keygen's default
    /// is ``user@<this machine's name>``, and the public key is written into every VM.
    pub fn keys(&self, work: &Path) -> Result<()> {
        let root = work.join("keys");
        system::mkdir_mode(&root, 0o700)?;
        if !root.join("id_ed25519").exists() {
            let key = root.join("id_ed25519");
            let mut args: Vec<&OsStr> = ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "", "-f"].iter().map(OsStr::new).collect();
            args.push(key.as_os_str());
            run_os(&args, &RunOptions::default())?;
        }
        Ok(())
    }

    /// Drop a file's clean cached pages (POSIX_FADV_DONTNEED); dirty ones stay.
    pub fn drop_cache(&self, fd: RawFd) {
        unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED) };
    }

    /// A leftover `.{name}.<random>.partial` for this target. The name is literal.
    fn matches_partial(name: &OsStr, prefix: &OsStr) -> bool {
        let name = name.as_bytes();
        let prefix = prefix.as_bytes();
        let suffix = b".partial";
        name.len() >= prefix.len() + suffix.len() && name.starts_with(prefix) && name.ends_with(suffix)
    }

    /// Copy `source` to `target` so `target` is complete or absent.
    ///
    /// A copy killed or timed out midway must not leave a truncated file under the
    /// final name. The bytes go to a hidden `.partial` beside the target, are
    /// fsynced, and only then renamed over it. Returns false when `target` already
    /// existed.
    pub fn copy_atomic(&self, source: &Path, target: &Path, timeout: f64) -> Result<bool> {
        let normalized = crate::exports::system::lexical_path(target);
        let target = normalized.as_path();
        if target.exists() {
            return Ok(false);
        }
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        system::mkdir_p(&parent)?;
        let mut prefix = OsString::from(".");
        prefix.push(target.file_name().unwrap_or_default());
        prefix.push(".");
        let suffix = ".partial";
        if let Ok(entries) = fs::read_dir(&parent).and_then(|it| it.collect::<std::io::Result<Vec<_>>>()) {
            for entry in entries {
                if Self::matches_partial(&entry.file_name(), &prefix) {
                    if let Ok(st) = fs::metadata(entry.path()) {
                        let mtime = st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9;
                        if multiplet_kernel::clock::wall_time() - mtime > multiplet_config::get().images.stale_partial_s {
                            let _ = fs::remove_file(entry.path());
                        }
                    }
                }
            }
        }
        let (handle, temporary) = mkstemp(&prefix, suffix, &parent)?;
        system::close_file(handle)?;
        let copied = (|| -> Result<()> {
            run_os(&["cp".as_ref(), "--reflink=auto".as_ref(), "--sparse=auto".as_ref(), source.as_os_str(), temporary.as_os_str()], &RunOptions::timeout(timeout))?;
            {
                let handle = fs::File::open(&temporary).map_err(|e| Error::from_io(&e, Some(&temporary)))?;
                let synced = handle.sync_all().map_err(|e| Error::from_io(&e, None));
                // A full copy (no reflink) leaves the whole image in page cache, charged
                // to the copying daemon; once synced it is clean and nobody reads it
                // through this path again, so it is dropped now instead of being protected.
                if synced.is_ok() { self.drop_cache(handle.as_raw_fd()); }
                system::close_file(handle).and(synced)?;
            }
            if let Ok(handle) = fs::File::open(source) {
                self.drop_cache(handle.as_raw_fd());
            }
            fs::rename(&temporary, target).map_err(|e| Error::two_paths(&e, &temporary, target))?;
            system::fsync_directory(&parent)
        })();
        unlink_temporary(&temporary)?;
        copied?;
        Ok(true)
    }

    /// Copy a freshly built image into the content-addressed store.
    ///
    /// This is a pure immutable copy -- the stored tag's bytes are exactly
    /// the prepared bytes, so the bytes equal what the tag's hash names. The caller
    /// MUST publish BEFORE applying any fleet key to the per-fleet copy: the source
    /// prepared.ext4 is fleet-independent at this point (base_copy bakes no key, and
    /// the setup VM strips its authorized_keys before poweroff), and driver.build only
    /// calls authorize() on the per-fleet copy afterwards. The invariant is therefore
    /// image-store/<tag>/root.ext4 never contains a fleet key.
    ///
    /// Not covered by unit tests (real image bytes). The store is a flat folder now; an
    /// OCI-style registry or object store can replace this behind the same call.
    /// On a reflink-capable filesystem (XFS) the copy is CoW, so publishing a
    /// multi-GB image costs no extra space; elsewhere it is a full copy. The copy is
    /// atomic (copy_atomic): the tag's root.ext4 is complete or absent.
    pub fn publish_to_store(&self, work: &Path, name: &str, store_dir: &Path) -> Result<()> {
        system::mkdir_p(store_dir)?;
        let source = work.join("images").join(name).join("prepared.ext4");
        self.copy_atomic(&source, &store_dir.join("root.ext4"), multiplet_config::get().images.copy_timeout_s)?;
        #[derive(serde::Serialize)]
        struct ImageManifest<'a> {
            image: &'a str,
            metadata: Option<Value>,
        }
        let metadata = system::read_record::<serde_json::Value>(&work.join("images").join(name).join("prepared.json"))?;
        atomic_json(&store_dir.join("manifest.json"), &ImageManifest { image: name, metadata })
    }

    /// Write the agent's authorized_keys inside an ext4 image to the key in ``pubkey``
    /// (authorized_line).
    ///
    /// The stored image is fleet-INDEPENDENT (base_copy bakes no key), so a fleet's
    /// own key is applied here to that fleet's per-fleet copy -- this is the single
    /// discipline for getting a key into an image. Both the reuse path
    /// (reuse_from_store) and the fresh-build path (driver.build, after the key-free
    /// bytes are published) call this on ``work/images/<name>/prepared.ext4``; the
    /// setup path also calls it on the build image so the setup VM can be reached
    /// over ssh. Each fleet trusts only its own controller keypair, so without this a
    /// fleet's controller cannot ssh in and every VM hangs un-ready at start.
    ///
    /// debugfs edits the unmounted image directly: a loop mount can take minutes to
    /// release under load, which made reusing an existing image take minutes too.
    ///
    /// The image was written by a setup VM, a guest. Writing it needs e2fsprogs: the
    /// journal replay (e2fsck) and the edit (debugfs -w). Both parse the guest's
    /// filesystem, so both run confined (``image_tool``: no root, no network, bounded
    /// output, CPU and memory). Everything read back from the image (what exists, the
    /// key as written) is read in userspace (`multiplet_archive::ext4`) with a size bound:
    /// a key path left as a directory of terabyte length must not stream that many
    /// bytes into this process.
    pub fn authorize(&self, image: &Path, pubkey: &Path) -> Result<()> {
        // A loop mount left by the earlier mount-based writer must not be written under.
        self.unmount(&image.with_file_name("mount"))?;
        // A published image is a powered-off guest's disk with its journal still
        // to replay (a loop mount replayed it); guests mount it read-only, so an
        // unreplayed journal fails their boot with EROFS.
        let (code, out, err) = self.image_tool(&["e2fsck", "-E", "journal_only", "-y"], image, None, multiplet_config::get().images.guest_tool_timeout_s)?;
        if code > 1 {
            return Err(Error::control(format!("could not replay the journal of {}: {}", image.display(), system::tail(&(out + &err), 500))));
        }
        let key = "/home/agent/.ssh/authorized_keys";
        // mkdir of an existing directory leaks an inode: create only what is missing.
        let mut missing = Vec::new();
        for directory in ["/home", "/home/agent", "/home/agent/.ssh"] {
            if self.entry(image, directory, 0)?.is_none() {
                missing.push(directory);
            }
        }
        let line = authorized_line(pubkey)?;
        let (code, out, err) = with_temporary("authorized-key-", |file, path| {
            file.write_all(line.as_bytes()).map_err(|e| Error::from_io(&e, None))?;
            file.flush().map_err(|e| Error::from_io(&e, None))?;
            fchmod(file.as_raw_fd(), 0o644)?; // a public key, read by the confined debugfs
            let temp = debugfs_path(path)?;
            let mut script = String::new();
            for directory in &missing {
                script.push_str(&format!("mkdir {directory}\n"));
            }
            script.push_str(&format!("rm {key}\n"));
            script.push_str(&format!("write \"{temp}\" {key}\n"));
            script.push_str(&format!("sif {key} mode 0100600\n"));
            script.push_str(&format!("sif {key} uid 2500\n"));
            script.push_str(&format!("sif {key} gid 2500\n"));
            self.image_tool(&["debugfs", "-w", "-f", "-"], image, Some(&script), multiplet_config::get().images.guest_tool_timeout_s)
        })?;
        if code != 0 {
            return Err(Error::control(format!("debugfs failed ({}) on {}: {} {}", code, image.display(), system::tail(&err, 1500), system::tail(&out, 500))));
        }
        // debugfs reports a failed command only in its output: read the key back.
        if self.entry(image, key, line.len() + 1)? != Some((0o100600, GUEST_KEY_OWNER, GUEST_KEY_OWNER, line.as_bytes().to_vec())) {
            let detail = system::tail(err.trim(), 500);
            if detail.is_empty() {
                return Err(Error::control(format!("could not write the fleet key into {}", image.display())));
            }
            return Err(Error::control(format!("could not write the fleet key into {}: {detail}", image.display())));
        }
        Ok(())
    }

    /// Put the node's own agent-boot (platform ``guestBoot``) into the ext4 ``image``
    /// when the one in it lacks REQUIRED_GUEST_FEATURE: a fleet's own copy of an image built
    /// before it, or a stopped fleet's clone disk. A base_copy puts the same file in
    /// every image it makes; this re-derives an older one the same way, so every disk a
    /// VM boots has the agent-boot the host's boot arguments are written for. The image
    /// is guest-written: edited by the confined debugfs (image_tool), read back in
    /// userspace. Returns whether it was changed. Never on a disk a running VM has.
    pub fn renew_guest_boot(&self, image: &Path, config: &Value) -> Result<bool> {
        if self.try_guest_features(image)?.contains(REQUIRED_GUEST_FEATURE) {
            return Ok(false);
        }
        self.unmount(&image.with_file_name("mount"))?;
        let (code, out, err) = self.image_tool(&["e2fsck", "-E", "journal_only", "-y"], image, None, multiplet_config::get().images.guest_tool_timeout_s)?;
        if code > 1 {
            return Err(Error::control(format!("could not replay the journal of {}: {}", image.display(), system::tail(&(out + &err), 500))));
        }
        let boot = crate::disk_quota::path_field(config.as_object().ok_or_else(|| crate::disk_quota::indexed_record_error(config, "guestBoot"))?, "guestBoot")?;
        let data = system::read_bytes(&boot)?;
        let (code, out, err) = with_temporary("agent-boot-", |file, path| {
            let data = data.as_ref().ok_or_else(|| Error::Argument("expected bytes, got null".into()))?;
            file.write_all(data).map_err(|e| Error::from_io(&e, None))?;
            file.flush().map_err(|e| Error::from_io(&e, None))?;
            fchmod(file.as_raw_fd(), 0o644)?; // read by the confined debugfs
            let temp = debugfs_path(path)?;
            let script = format!(
                "rm {p}\nwrite \"{temp}\" {p}\nsif {p} mode 0100755\nsif {p} uid 0\nsif {p} gid 0\n", p = GUEST_BOOT_PATH);
            self.image_tool(&["debugfs", "-w", "-f", "-"], image, Some(&script), multiplet_config::get().images.guest_tool_timeout_s)
        })?;
        if code != 0 {
            return Err(Error::control(format!("debugfs failed ({}) on {}: {} {}", code, image.display(), system::tail(&err, 1500), system::tail(&out, 500))));
        }
        let data = data.expect("the binary write succeeded");
        if self.entry(image, GUEST_BOOT_PATH, data.len() + 1)? != Some((0o100755, 0, 0, data)) {
            let detail = system::tail(err.trim(), 500);
            if detail.is_empty() {
                return Err(Error::control(format!("could not write the node's agent-boot into {}", image.display())));
            }
            return Err(Error::control(format!("could not write the node's agent-boot into {}: {detail}", image.display())));
        }
        Ok(true)
    }

    /// Run e2fsprogs ``tool`` (argv without the device) on the guest-written ext4 ``image``,
    /// confined (image_tool_argv): ``(returncode, stdout, stderr)``, each output kept to
    /// IMAGE_TOOL_OUTPUT bytes. The one way the node runs e2fsprogs on such an image.
    ///
    /// Reopening ``/proc/self/fd/<n>`` checks the file's own permissions, so for the run the
    /// image is IMAGE_TOOL_ID's, 0600; its owner and mode are put back after, and any ACL
    /// the tool set is dropped.
    pub fn image_tool(&self, tool: &[&str], image: &Path, input: Option<&str>, timeout: f64) -> Result<(i32, String, String)> {
        self.sys.image_tool(tool, image, input, timeout)
    }

    /// ``(mode, uid, gid, first limit bytes)`` of ``path`` in the ext4 image, or None when
    /// it is not there (or cannot be read). Read in userspace, no symlink followed; the
    /// bytes only of a regular file no longer than ``limit``.
    pub fn entry(&self, image: &Path, path: &str, limit: usize) -> Result<Option<(u32, u32, u32, Vec<u8>)>> {
        let found = (|| -> Result<Option<(u32, u32, u32, Vec<u8>)>> {
            let mut fs = crate::ext4::Image::open(image)?;
            let result = (|| {
            let mut inode = fs.inode(crate::ext4::ROOT_INO)?;
            let encoded = crate::exports::text::fsencode(path)?;
            let bytes = encoded.as_bytes();
            let start = bytes.iter().position(|b| *b != b'/').unwrap_or(bytes.len());
            let end = bytes.iter().rposition(|b| *b != b'/').map(|i| i + 1).unwrap_or(start);
            for part in bytes[start..end].split(|b| *b == b'/') {
                let ino = if inode.st_mode & libc::S_IFMT == libc::S_IFDIR { fs.lookup(&inode, part)? } else { None };
                let Some(ino) = ino else {
                    return Ok(None);
                };
                inode = fs.inode(ino)?;
            }
            let short = |offset: usize| u16::from_le_bytes([
                inode.raw.get(offset).copied().unwrap_or(0),
                inode.raw.get(offset + 1).copied().unwrap_or(0)
            ]) as u32;
            let uid = short(0x02) | short(0x78) << 16;
            let gid = short(0x18) | short(0x7A) << 16;
            let mut data = Vec::new();
            if limit != 0 && inode.st_mode & libc::S_IFMT == libc::S_IFREG && inode.st_size <= limit as u64 {
                data = fs.pread(&inode, limit, 0)?;
            }
            Ok(Some((inode.st_mode, uid, gid, data)))
            })();
            fs.close().and(result)
        })();
        match found {
            Err(Error::Os { .. }) | Err(Error::Invalid(_)) => Ok(None),
            other => other,
        }
    }

    /// Unmount `mount` if something is mounted on it (never lazily; a busy
    /// loop image fails so the caller can retry later).
    pub fn unmount(&self, mount: &Path) -> Result<()> {
        self.sys.unmount(mount)
    }

    /// Reflink an already-built image out of the store into a fleet workspace.
    ///
    /// This is the repeat-launch fast path: no build VM, just a CoW copy, so
    /// reusing an image is effectively instant. Marking prepared.json lets the shared
    /// prepare() path skip the image entirely. Not covered by unit tests.
    pub fn reuse_from_store(&self, work: &Path, name: &str, store_dir: &Path) -> Result<()> {
        self.keys(work)?; // ensure this fleet's controller keypair exists before re-authorizing
        let source = store_dir.join("root.ext4");
        if !source.exists() {
            return Err(Error::control(format!("image store is missing bytes for reuse of {name}")));
        }
        let root = work.join("images").join(name);
        system::mkdir_p(&root)?;
        let image = root.join("prepared.ext4");
        let copied = self.copy_atomic(&source, &image, multiplet_config::get().images.copy_timeout_s)?;
        if !copied && root.join("prepared.json").exists() {
            // Already this fleet's authorized copy (prepared.json follows authorize).
            // diskModel "overlay" VMs boot it read-only as their lower layer, so a
            // repeated build op must not remount and rewrite it under them.
            return Ok(());
        }
        // The stored bytes are fleet-independent (key-free). Apply THIS
        // fleet's key to its own per-fleet copy so its controller can ssh into the
        // booted VMs; the per-VM reflink clones inherit the key from this copy.
        self.authorize(&image, &work.join("keys/id_ed25519.pub"))?;
        atomic_json(&root.join("prepared.json"), &json!({"base": "golden", "setup_executed": true, "reused_from_store": true}))
    }
}

fn debugfs_path(path: &Path) -> Result<&str> {
    let text = path.to_str().ok_or_else(|| Error::control("temporary path is not valid UTF-8 for debugfs"))?;
    if text.contains(['"', '\n', '\r']) {
        return Err(Error::control("temporary path contains a quote or newline unsupported by debugfs"));
    }
    Ok(text)
}

#[cfg(test)]
mod launcher_tests {
    use super::*;

    #[test]
    fn debugfs_path_rejects_quotes_and_newlines() {
        assert_eq!(debugfs_path(Path::new("/tmp/authorized-key-123")).unwrap(), "/tmp/authorized-key-123");
        assert!(debugfs_path(Path::new("/tmp/bad\"path")).is_err());
        assert!(debugfs_path(Path::new("/tmp/bad\npath")).is_err());
        assert!(debugfs_path(Path::new("/tmp/bad\rpath")).is_err());
    }

    #[test]
    fn image_launcher_contains_descriptors_and_reports_setup_failures() {
        let mut process = ToolProcess {
            argv: vec!["/bin/true".into()], cwd: "/".into(), env: Vec::new(),
            start_new_session: true, pass_fds: vec![50000], stdin_pipe: false,
        };
        let failure = match popen(&process) {
            Ok(mut child) => { child.wait().unwrap(); panic!("accepted invalid descriptor") }
            Err(err) => err,
        };
        assert!(failure.errno() == Some(libc::EBADF), "{failure:?}");
        let extra = tempfile::tempfile().unwrap();
        let image = tempfile::tempfile().unwrap();
        assert_eq!(unsafe { libc::fcntl(extra.as_raw_fd(), libc::F_SETFD, 0) }, 0);
        process.pass_fds = vec![image.as_raw_fd()];
        process.argv = vec!["/bin/sh".into(), "-c".into(), "test -e /proc/self/fd/$1 && test ! -e /proc/self/fd/$2".into(),
                            "sh".into(), image.as_raw_fd().to_string(), extra.as_raw_fd().to_string()];
        for child in [popen(&process), popen_with_close_range(&process, c"/proc/self/fd", |_, _| false),
                      popen_with_close_range(&process, c"/dev/null", |_, _| false)] {
            assert_eq!(child.unwrap().wait().unwrap().code(), Some(0));
        }
    }
}
