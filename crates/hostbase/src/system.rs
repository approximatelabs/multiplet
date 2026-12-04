//! Small OS boundary: bounded commands, durable files, and process identity.
//! Also provides JSON encoding and `atomic_json`, which the host layer uses to
//! persist records.
//!
//! Process syscalls go through `Kernel` so signal guards can be tested with
//! fakes (`pidfd_send`, `kill`, `killpg`, `pid_identity`) as well as real
//! child processes.

use crate::errors::{Error, Result};
use crate::doc::DocExt as _;
use crate::doc::{self, Value};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The deepest directory nesting a host walk of a guest-written tree descends (one open
/// descriptor per level): driver.own_volume and disk_quota.label_tree skip what lies deeper.
pub const WALK_DEPTH_MAX: usize = 512;

pub const DIRECTORY_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

pub fn path_str(path: &Path) -> String { path.to_string_lossy().into_owned() }

// ------------------------------------------------------------------ run, capture

/// Child exit status: non-negative exit code, or `-signal` if terminated by a signal.
pub fn returncode(status: std::process::ExitStatus) -> i32 {
    match status.code() {
        Some(code) => code,
        None => -status.signal().unwrap_or(0),
    }
}

/// Wait for a child process until `deadline`; returns `None` if the deadline passes first.
fn wait_until(child: &mut Child, deadline: Option<Instant>) -> Result<Option<i32>> {
    fn waited(status: std::io::Result<Option<std::process::ExitStatus>>) -> Result<Option<i32>> {
        match status {
            Ok(status) => Ok(status.map(returncode)),
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Ok(Some(0)),
            Err(e) => Err(Error::io(e, None)),
        }
    }
    let Some(deadline) = deadline else { return waited(child.wait().map(Some)); };
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as RawFd;
    let descriptor = (fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
    loop {
        if let Some(code) = waited(child.try_wait())? { return Ok(Some(code)); }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return Ok(None); }
        if let Some(fd) = &descriptor {
            let mut poll = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut poll, 1, left.as_millis().min(i32::MAX as u128).max(1) as i32) };
        } else {
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
    }
}

pub fn retry_eintr(mut call: impl FnMut() -> i32) -> i32 {
    loop {
        let result = call();
        if result != -1 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return result;
        }
    }
}

// Mark file descriptors >= 3 close-on-exec so Rust's internal exec-error pipe stays open until exec.
pub fn close_fds(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
                let mut limit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for fd in 3..limit.rlim_max.min(i32::MAX as u64) as i32 {
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        let e = std::io::Error::last_os_error();
                        if e.raw_os_error() != Some(libc::EBADF) { return Err(e); }
                    }
                }
            }
            Ok(())
        })
    }
}

/// Search PATH with `execv` rather than `execvp` (which falls back to `/bin/sh` on `ENOEXEC`).
/// Prepare all storage before forking a threaded host.
pub fn spawn_command(command: &mut Command, argv: &[std::ffi::OsString]) -> Result<Child> {
    use std::os::unix::process::CommandExt;
    let program = Path::new(&argv[0]);
    let c_arg = |arg: &std::ffi::OsStr| CString::new(arg.as_bytes()).map_err(|_| Error::value("embedded null byte"));
    let args = argv.iter().map(|a| c_arg(a)).collect::<Result<Vec<_>>>()?;
    let pointers: Vec<_> = args.iter().map(|s| s.as_ptr() as usize).chain([0]).collect();
    let files = if argv[0].as_bytes().contains(&b'/') {
        vec![c_arg(&argv[0])?]
    } else {
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
        std::env::split_paths(&path).map(|dir| c_arg(dir.join(program).as_os_str())).collect::<Result<Vec<_>>>()?
    };
    let command = close_fds(command);
    unsafe {
        command.pre_exec(move || {
            // Restore default signal dispositions (SIGPIPE and SIGXFSZ) before execv.
            for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            // Keep the C strings behind the argv pointer table alive through exec.
            let _keep = &args;
            let mut first = None;
            let mut last = libc::ENOENT;
            for file in &files {
                libc::execv(file.as_ptr(), pointers.as_ptr().cast());
                last = *libc::__errno_location();
                if !matches!(last, libc::ENOENT | libc::ENOTDIR) { first.get_or_insert(last); }
            }
            Err(std::io::Error::from_raw_os_error(first.unwrap_or(last)))
        });
    }
    command.spawn().map_err(|e| Error::io(e, Some(program)))
}

fn spawn(argv: &[std::ffi::OsString], stdin: Stdio) -> Result<Child> {
    let Some(program) = argv.first() else { return Err(Error::index("index out of bounds")) };
    if argv.iter().any(|a| a.as_bytes().contains(&0)) { return Err(Error::value("embedded null byte")); }
    cleanup_children();
    let mut command = Command::new(program);
    command.args(&argv[1..]).stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped());
    spawn_command(&mut command, argv)
}

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub timeout: Option<f64>,
    pub input: Option<String>,
    pub check: bool,
    /// Limits each captured stream independently while continuing to drain both.
    pub limit: Option<usize>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self { timeout: Some(60.0), input: None, check: true, limit: None }
    }
}

/// Run a tool and return its stdout. A timeout terminates and reaps the child.
pub fn run(argv: &[String], options: &RunOptions) -> kernel::Result<String> {
    run_os(&argv.iter().map(std::ffi::OsString::from).collect::<Vec<_>>(), options)
}

pub fn run_os(argv: &[std::ffi::OsString], options: &RunOptions) -> kernel::Result<String> {
    let program = argv.first().ok_or_else(|| kernel::Error::invalid("a tool command is empty"))?;
    let deadline = options.timeout.map(|seconds| {
        let duration = Duration::try_from_secs_f64(seconds.max(0.0))
            .map_err(|_| kernel::Error::invalid("invalid tool timeout"))?;
        Instant::now().checked_add(duration)
            .ok_or_else(|| kernel::Error::invalid("tool timeout is too large"))
    }).transpose()?;
    let expired = || kernel::Error::new(kernel::Kind::Timeout, format!("{} timed out", program.to_string_lossy()));
    let stdin = match (&options.input, options.limit) {
        (Some(_), _) => Stdio::piped(),
        (None, Some(_)) => Stdio::null(),
        (None, None) => Stdio::inherit(),
    };
    let mut child = spawn(argv, stdin)?;
    let mut capture = || -> kernel::Result<(i32, [Vec<u8>; 2])> {
        let streams = read_tool_pipes(&mut child, options, deadline)?.ok_or_else(&expired)?;
        let code = wait_until(&mut child, deadline)?.ok_or_else(&expired)?;
        Ok((code, streams))
    };
    let (code, [out, err]) = match capture() {
        Ok(value) => value,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let stdout = String::from_utf8_lossy(&out);
    if options.check && code != 0 {
        let stderr = String::from_utf8_lossy(&err);
        return Err(kernel::Error::control(format!(
            "{} failed ({code}): {} {}",
            program.to_string_lossy(),
            doc::tail_chars(&stderr, 1500),
            doc::tail_chars(&stdout, 500),
        )));
    }
    Ok(stdout.into_owned())
}

fn read_tool_pipes(
    child: &mut Child,
    options: &RunOptions,
    deadline: Option<Instant>,
) -> kernel::Result<Option<[Vec<u8>; 2]>> {
    let mut input = options.input.as_deref().unwrap_or_default().as_bytes();
    let mut stdin = child.stdin.take().filter(|_| !input.is_empty());
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut streams = [Vec::new(), Vec::new()];
    let limit = options.limit.unwrap_or(usize::MAX);
    while stdin.is_some() || stdout.is_some() || stderr.is_some() {
        let millis = match deadline {
            None => -1,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                left.as_millis().clamp(1, i32::MAX as u128) as i32
            }
        };
        let mut fds = [
            poll_pipe(stdin.as_ref(), libc::POLLOUT),
            poll_pipe(stdout.as_ref(), libc::POLLIN),
            poll_pipe(stderr.as_ref(), libc::POLLIN),
        ];
        let readied = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) };
        if readied < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(kernel::Error::os(&error, None));
        }
        if fds[0].revents != 0 {
            if let Some(pipe) = stdin.as_mut() {
                match pipe.write(&input[..input.len().min(libc::PIPE_BUF)]) {
                    Ok(written) => input = &input[written..],
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => input = &[],
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(kernel::Error::os(&e, None)),
                }
                if input.is_empty() {
                    stdin.take();
                }
            }
        }
        if fds[1].revents != 0 {
            read_tool_pipe(&mut stdout, &mut streams[0], limit)?;
        }
        if fds[2].revents != 0 {
            read_tool_pipe(&mut stderr, &mut streams[1], limit)?;
        }
    }
    Ok(Some(streams))
}

fn poll_pipe(pipe: Option<&impl AsRawFd>, events: i16) -> libc::pollfd {
    libc::pollfd { fd: pipe.map_or(-1, AsRawFd::as_raw_fd), events, revents: 0 }
}

fn read_tool_pipe(
    pipe: &mut Option<impl Read>,
    captured: &mut Vec<u8>,
    limit: usize,
) -> kernel::Result<()> {
    let Some(reader) = pipe.as_mut() else { return Ok(()) };
    let mut chunk = [0u8; 32 * 1024];
    match reader.read(&mut chunk) {
        Ok(0) => { pipe.take(); }
        Ok(n) => captured.extend_from_slice(&chunk[..n.min(limit.saturating_sub(captured.len()))]),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
        Err(e) => return Err(kernel::Error::os(&e, None)),
    }
    Ok(())
}

// ------------------------------------------------------------------ files

/// Read UTF-8 text (`InvalidUtf8`, an `InvalidValue`, otherwise) with universal newlines.
pub fn read_text(path: &Path) -> Result<String> {
    read_file(path, |bytes| {
        let bytes = bytes.ok_or_else(|| Error::new("WouldBlock", "Read returned None."))?;
        decode_text(&bytes)
    })
}

/// Read all bytes from `path`, passing `None` on an initial `EAGAIN` and the prefix after
/// partial progress, then run `finish` while the descriptor is still open.
pub fn read_file<T>(path: &Path, finish: impl FnOnce(Option<Vec<u8>>) -> Result<T>) -> Result<T> {
    let path = lexical(path);
    if path.as_os_str().as_bytes().contains(&0) { return Err(Error::value("embedded null byte")); }
    let file = File::open(&path).map_err(|e| Error::io(e, Some(&path)))?;
    let read = (|| {
        let meta = fileio_metadata(&file, Some(&path))?;
        let size = meta.and_then(|m| usize::try_from(m.len()).ok()).unwrap_or(0);
        let mut bytes = Vec::new();
        bytes.try_reserve(size.saturating_add(1)).map_err(|_| Error::new("OutOfMemory", ""))?;
        match (&file).take(u64::MAX).read_to_end(&mut bytes) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && bytes.is_empty() => finish(None),
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => Err(Error::io(e, None)),
            _ => finish(Some(bytes)),
        }
    })();
    crate::errors::finally(read, close_fd(file.into_raw_fd()))
}

/// Inspect file metadata for buffer sizing and directory rejection.
/// Devices that do not support `fstat` remain usable; `EBADF` fails immediately.
pub fn fileio_metadata(file: &File, path: Option<&Path>) -> Result<Option<fs::Metadata>> {
    match file.metadata() {
        Ok(m) if m.is_dir() => Err(Error::os(libc::EISDIR, path)),
        Ok(m) => Ok(Some(m)),
        Err(e) if e.raw_os_error() == Some(libc::EBADF) => Err(Error::io(e, None)),
        Err(_) => Ok(None),
    }
}

pub fn buffer_size(metadata: Option<fs::Metadata>) -> usize {
    metadata.map_or(128 * 1024, |m| m.blksize().clamp(128 * 1024, 8 * 1024 * 1024) as usize)
}


fn decode_text(bytes: &[u8]) -> Result<String> {
    let text = doc::decode_utf8(bytes)?;
    Ok(if text.contains('\r') { text.replace("\r\n", "\n").replace('\r', "\n") } else { text })
}

// Retain the unwritten suffix on a flush error so a retry or closing flush
// operates on that suffix, including after a short write.
fn flush_bytes(out: &mut File, pending: &mut &[u8]) -> Result<()> {
    while !pending.is_empty() {
        match out.write(pending) {
            Ok(0) => return Err(Error::os(libc::EIO, None)),
            Ok(n) => *pending = &pending[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut error = Error::os_message(libc::EAGAIN, "write could not complete without blocking");
                error.args.push(0.into());
                error.attrs.set("characters_written", 0.into());
                return Err(error);
            }
            Err(e) => return Err(Error::io(e, None)),
        }
    }
    Ok(())
}

/// Write `text` as UTF-8 to `path`, creating or truncating it.
pub fn write_text(path: &Path, text: &str) -> Result<()> {
    let normalized = lexical(path);
    let path = normalized.as_path();
    if path.as_os_str().as_bytes().contains(&0) { return Err(Error::value("embedded null byte")); }
    let mut file = File::create(path).map_err(|e| Error::io(e, Some(path)))?;
    let written = fileio_metadata(&file, Some(path)).and_then(|metadata| {
        let mut pending = text.as_bytes();
        let buffered = buffer_size(metadata);
        match flush_bytes(&mut file, &mut pending) {
            Err(e) if text.len() < buffered => crate::errors::finally(Err(e), flush_bytes(&mut file, &mut pending)),
            result => result,
        }
    });
    crate::errors::finally(written, close_fd(file.into_raw_fd()))
}

pub fn close_fd(fd: RawFd) -> Result<()> {
    if unsafe { libc::close(fd) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
}

/// Read and parse a JSON file; returns `None` only when the file does not exist.
pub fn read(path: &Path) -> Result<Option<Value>> {
    match read_text(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| Error::value(e.to_string())),
        Err(e) if e.errno == Some(libc::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A platform file, as everything but the config store's importer reads it: its bootstrap
/// and identity keys only (`multiplet_config::bootstrap`).
pub fn read_platform(path: &Path) -> Result<Option<Value>> {
    let Some(mut platform) = read(path)? else { return Ok(None) };
    for owned in multiplet_config::owned_paths() {
        let (parents, last) = owned.rsplit_once('.').unwrap_or(("", owned));
        let mut parent = Some(&mut platform);
        for part in parents.split('.').filter(|p| !p.is_empty()) {
            parent = parent.and_then(|value| value.get_mut(part));
        }
        if let Some(d) = parent.and_then(|value| value.as_object_mut()) {
            d.shift_remove(last);
        }
    }
    Ok(Some(platform))
}

/// Read a JSON file, returning `default` if it does not exist.
pub fn read_or(path: &Path, default: Value) -> Result<Value> { Ok(read(path)?.unwrap_or(default)) }

/// Read a file its writer replaces without fsync, by design:
/// the harness's status feed (`agents/observed.json`, rewritten every second by
/// Affordance) and memreclaim's per-VM accounting samples (`vms/<id>/memory.json`).
/// After a crash, return `default` for an empty or incomplete sample so the observer can
/// detect a failed harness and recover the fleet. Read durable state with `read` so
/// malformed data raises an error.
pub fn read_unsynced(path: &Path, default: Value) -> Result<Value> {
    match read(path) {
        Ok(value) => Ok(value.unwrap_or(default)),
        Err(e) if e.is_value() => Ok(default),
        Err(e) => Err(e),
    }
}

/// Create `path` and any missing parent directories, ignoring an existing directory.
pub fn mkdir_p(path: &Path) -> Result<()> {
    mkdir(&lexical(path), true, true)
}

/// Try creating the leaf directory first, creating parents only on `ENOENT`.
/// With `exist_ok`, checks `is_dir()` after any OS error, including `EACCES`.
pub fn mkdir(path: &Path, parents: bool, exist_ok: bool) -> Result<()> {
    check_path(path, "mkdir")?;
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if parents && e.kind() == std::io::ErrorKind::NotFound => {
            let normalized = lexical(path);
            let parent = normalized.parent().map(lexical).unwrap_or(normalized);
            if parent == path { return Err(Error::io(e, Some(path))); }
            let missing = Error::io(e, Some(path));
            mkdir(&parent, true, true).and_then(|_| mkdir(path, false, exist_ok))
                .map_err(|error| error.during(&missing))
        }
        Err(_) if exist_ok && path.is_dir() => Ok(()),
        Err(e) => Err(Error::io(e, Some(path))),
    }
}

pub fn mkdir_exist_ok(path: &Path) -> Result<()> { mkdir(path, false, true) }

/// Remove `path`, ignoring `ENOENT`.
pub fn unlink_missing_ok(path: &Path) -> Result<()> {
    check_path(path, "unlink")?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(e, Some(path))),
    }
}

pub fn check_path(path: &Path, syscall: &str) -> Result<()> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(Error::value(format!("{syscall}: embedded null character in path")));
    }
    Ok(())
}

pub fn stat(path: &Path) -> Result<fs::Metadata> {
    check_path(path, "stat")?;
    fs::metadata(path).map_err(|e| Error::io(e, Some(path)))
}

/// Return true if `stat(path)` succeeds.
pub fn exists(path: &Path) -> bool { fs::metadata(path).is_ok() }

/// Non-strict symlink resolution. Track links currently being expanded separately
/// from cached targets so that only an actual cycle stops expansion.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    enum Part {
        Name(std::ffi::OsString),
        Resolved(PathBuf),
    }
    let parts = |p: &Path| p.components().rev().map(|c| Part::Name(c.as_os_str().to_owned())).collect::<Vec<_>>();
    let mut pending = parts(path);
    let mut done = if path.is_absolute() { PathBuf::from("/") } else { std::env::current_dir().map_err(|e| Error::io(e, None))? };
    let mut seen = std::collections::HashMap::<PathBuf, Option<PathBuf>>::new();
    while let Some(part) = pending.pop() {
        match part {
            Part::Resolved(link) => { seen.insert(link, Some(done.clone())); }
            Part::Name(name) if name == "/" => done = PathBuf::from("/"),
            Part::Name(name) if name == "." => {}
            Part::Name(name) if name == ".." => { done.pop(); }
            Part::Name(name) => {
                if name.as_bytes().contains(&0) {
                    return Err(Error::value("lstat: embedded null character in path"));
                }
                done.push(name);
                if !fs::symlink_metadata(&done).is_ok_and(|m| m.is_symlink()) {
                    continue;
                }
                if let Some(cached) = seen.get(&done) {
                    if let Some(target) = cached { done = target.clone(); }
                } else if let Ok(target) = fs::read_link(&done) {
                    seen.insert(done.clone(), None);
                    pending.push(Part::Resolved(done.clone()));
                    done.pop();
                    pending.extend(parts(&target));
                }
            }
        }
    }
    Ok(done)
}

/// Return true if `path` is lexically beneath `root`.
pub fn is_relative_to(path: &Path, root: &Path) -> bool { parts(path).starts_with(&parts(root)) }

pub fn random_bytes(mut destination: &mut [u8]) -> Result<()> {
    while !destination.is_empty() {
        let count = unsafe { libc::getrandom(destination.as_mut_ptr().cast(), destination.len(), 0) };
        if count > 0 {
            destination = &mut destination[count as usize..];
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted { continue; }
        if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) {
            return File::open("/dev/urandom").and_then(|mut file| file.read_exact(destination)).map_err(|e| Error::io(e,None));
        }
        return Err(Error::io(error, None));
    }
    Ok(())
}

/// Write a complete JSON record durably.
pub fn atomic_json(path: &Path, value: &Value) -> Result<()> {
    atomic_line(path, doc::encode(value)?)
}

/// Write an encoded JSON record through the shared atomic writer.
pub fn atomic_line(path: &Path, encoded: String) -> Result<()> {
    let record = serde_json::value::RawValue::from_string(encoded).map_err(kernel::Error::from)?;
    Ok(kernel::fs::atomic_json(path, &record)?)
}

/// An exclusive `flock` on `path` (made with its directories), waited for at
/// most `driver.lock_wait_s` and held while the guard lives.
pub struct Locked(kernel::fs::Locked);

impl Locked {
    pub fn with<T>(self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::errors::finally(body(), self.0.finish().map_err(Into::into))
    }
}

pub fn open_append(path: &Path) -> Result<File> {
    if path.as_os_str().as_bytes().contains(&0) { return Err(Error::value("embedded null byte")); }
    let file = OpenOptions::new().append(true).create(true).open(path).map_err(|e| Error::io(e, Some(path)))?;
    if let Err(error) = fileio_metadata(&file, Some(path)) {
        return crate::errors::finally(Err(error), close_fd(file.into_raw_fd()));
    }
    Ok(file)
}

pub fn locked(path: &Path) -> Result<Locked> {
    if let Some(parent) = path.parent() {
        mkdir_p(parent)?;
    }
    let file = open_append(path)?;
    match kernel::fs::flock_within(&file, path, libc::LOCK_EX, multiplet_config::lock_wait()) {
        Ok(()) => Ok(Locked(kernel::fs::Locked::held(file))),
        Err(error) => crate::errors::finally(Err(error.into()), close_fd(file.into_raw_fd())),
    }
}

/// Try a non-blocking exclusive `flock` (`LOCK_EX | LOCK_NB`) on `path` opened for append;
/// returns `Ok(false)` when another holder has it (`WouldBlock`). The lock is dropped with the handle.
pub fn try_flock(path: &Path) -> Result<bool> {
    let file = open_append(path)?;
    crate::errors::finally(try_flock_file(&file), kernel::fs::release(file).map_err(Into::into))
}

pub fn try_flock_file(file: &File) -> Result<bool> {
    if retry_eintr(|| unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }) == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EWOULDBLOCK | libc::EALREADY | libc::EINPROGRESS) => Ok(false),
        _ => Err(Error::io(error, None)),
    }
}

/// An exclusive POSIX record lock (`F_SETLKW`/`F_SETLK`) held by this process only.
/// Unlike `locked` (`flock`, which is tied to the open file description and inherited across
/// `fork`), POSIX record locks are not inherited by child processes, so the kernel always
/// releases the lock when the owning process exits—even if spawned workers outlive it.
/// Returns `WouldBlock` when `blocking` is false and the lock is held elsewhere.
pub struct ProcessLock(File);

impl ProcessLock {
    pub fn with<T>(self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::errors::finally(body(), close_fd(self.0.into_raw_fd()))
    }
}

pub fn process_lock(path: &Path, blocking: bool) -> Result<ProcessLock> {
    if let Some(parent) = path.parent() {
        mkdir_p(parent)?;
    }
    check_path(path, "open")?;
    let file = OpenOptions::new().read(true).write(true).create(true).mode(0o644).custom_flags(libc::O_CLOEXEC).open(path).map_err(|e| Error::io(e, Some(path)))?;
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    loop {
        if unsafe { libc::fcntl(file.as_raw_fd(), if blocking { libc::F_SETLKW } else { libc::F_SETLK }, &lock) } == 0 {
            // closing any descriptor of the file releases this process's lock
            return Ok(ProcessLock(file));
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return crate::errors::finally(Err(Error::io(error, None)), close_fd(file.into_raw_fd()));
        }
    }
}

/// Write `value` formatted as text to `path`.
pub fn write(path: &Path, value: impl std::fmt::Display) -> Result<()> { write_text(path, &value.to_string()) }

// ------------------------------------------------------------------ process identity

/// Process syscalls behind a trait so signal guards can be tested without touching live processes.
pub trait Kernel: Send + Sync {
    fn getpid(&self) -> i64 { unsafe { libc::getpid() as i64 } }
    fn getpgrp(&self) -> i64 { unsafe { libc::getpgrp() as i64 } }
    /// Session ID of the calling process (`getsid(0)`).
    fn getsid(&self) -> i64 { unsafe { libc::getsid(0) as i64 } }
    fn getpgid(&self, pid: i64) -> Result<i64> {
        let value = unsafe { libc::getpgid(pid as libc::pid_t) };
        if value < 0 { Err(Error::last_os(None)) } else { Ok(value as i64) }
    }
    /// Read `/proc/<name>/stat`.
    fn proc_stat(&self, name: &str) -> Result<String> { read_text(Path::new(&format!("/proc/{name}/stat"))) }
    fn boot_id(&self) -> Result<String> { read_text(Path::new("/proc/sys/kernel/random/boot_id")) }
    fn proc_cgroup(&self, pid: i64) -> Result<String> { read_text(Path::new(&format!("/proc/{pid}/cgroup"))) }
    /// The names in /proc.
    fn proc_entries(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir("/proc").map_err(|e| Error::io(e, Some(Path::new("/proc"))))? {
            names.push(entry.map_err(|e| Error::io(e, None))?.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }
    /// Open a process file descriptor for `pid` via `pidfd_open`.
    fn pidfd_open(&self, pid: i64) -> Result<RawFd> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 { Err(Error::last_os(None)) } else { Ok(fd as RawFd) }
    }
    /// Send `signum` to a process via `pidfd_send_signal`.
    fn pidfd_send(&self, descriptor: RawFd, signum: i32) -> Result<()> {
        let result = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, descriptor, signum, std::ptr::null::<libc::siginfo_t>(), 0) };
        if result < 0 { Err(Error::last_os(None)) } else { Ok(()) }
    }
    fn close(&self, descriptor: RawFd) -> Result<()> {
        if unsafe { libc::close(descriptor) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
    }
    /// Send `signum` to process group `pgid`. `signal_child_group` has refused every group
    /// but a child's own before this; a group of 1 or less is refused here again because
    /// `killpg(1)` is equivalent to `kill(-1)` and signals every process.
    fn killpg(&self, pgid: i64, signum: i32) -> Result<()> {
        if pgid <= 1 {
            return Err(kernel::process::refuse_signal("process group", &pgid.to_string()).into());
        }
        if unsafe { libc::killpg(pgid as libc::pid_t, signum) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
    }
    fn sleep(&self, seconds: f64) { std::thread::sleep(Duration::from_secs_f64(seconds)) }
    /// `pid_identity(pid)`, the name tests replace.
    fn pid_identity(&self, pid: &Value) -> Option<Value> {
        process_identity_with(self, pid.as_i64()?).and_then(|identity| serde_json::to_value(identity).ok())
    }
}

pub struct RealKernel;
impl Kernel for RealKernel {}

/// The process incarnation recorded before an owned program is executed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessIdentity {
    pub pid: i64,
    pub start_ticks: String,
    #[serde(default, deserialize_with = "boot_id_field", skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

fn boot_id_field<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}

impl ProcessIdentity {
    pub fn matches(&self, current: &Self) -> bool {
        self.pid > 1 && self.pid == current.pid && self.start_ticks == current.start_ticks
            && (self.boot_id.is_none() || self.boot_id == current.boot_id)
    }
}

fn process_identity_with<K: Kernel + ?Sized>(kernel: &K, pid: i64) -> Option<ProcessIdentity> {
    let raw = kernel.proc_stat(&pid.to_string()).ok()?;
    let mut fields = raw.rsplit_once(')')?.1.split_whitespace();
    // proc_pid_stat fields 3 (state) and 22 (starttime).
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        start_ticks: fields.nth(18)?.to_owned(),
        boot_id: Some(kernel.boot_id().ok()?.trim().to_owned()),
    })
}

pub fn process_identity(pid: i64) -> Option<ProcessIdentity> {
    process_identity_with(&RealKernel, pid)
}

/// `pid_identity(pid)` of the real kernel.
pub fn pid_identity(pid: i64) -> Option<Value> { process_identity(pid).and_then(|identity| serde_json::to_value(identity).ok()) }

/// A positive integral PID above init, including oversized values refused at the syscall boundary.
fn process_number(pid: &Value) -> bool {
    pid.as_number().is_some_and(|n| n.as_str().bytes().all(|b| b.is_ascii_digit()) && n.as_u64().is_none_or(|v| v > 1))
}

/// Return true for a PID that names one other process: an integer above 1 (0, 1, and
/// negative values mean a process group, init, or every process to `kill(2)`), never this process.
pub fn valid_pid(kernel: &dyn Kernel, pid: &Value) -> bool {
    // An integer (a bool is not a PID).
    process_number(pid) && pid.as_i64() != Some(kernel.getpid())
}

/// Whether the recorded incarnation still runs. A record requires both its PID
/// and start time so a bare `{"pid": 1}` cannot match init.
pub fn alive(kernel: &dyn Kernel, identity: &Value) -> bool {
    let Value::Object(record) = identity else { return false };
    if !record.contains_key("start_ticks") {
        return false;
    }
    let pid = match record.get("pid") {
        Some(pid) if process_number(pid) => pid,
        _ => return false,
    };
    let Some(current) = pid.as_i64().and_then(|pid| process_identity_with(kernel, pid)) else { return false };
    record.iter().all(|(key, value)| match key.as_str() {
        "pid" => true,
        "start_ticks" => value.as_str() == Some(&current.start_ticks),
        "boot_id" => value.as_str().is_some_and(|boot| current.boot_id.as_deref() == Some(boot)),
        _ => value.is_null(),
    })
}

fn descriptor_pid(pid: &Value) -> Result<i64> {
    pid.as_i64().ok_or_else(|| Error::new("ArgumentError", "argument 1: integer out of range for i64"))
}

/// Signal the recorded incarnation through a PID descriptor, never a reused PID.
///
/// The only way the node signals one process. Refuses (`ControlError`) a record whose PID is
/// 0, 1, negative, ours, or not an integer; returns `false` for a record without a start time
/// (never provably ours, so never alive) and for a process that has exited.
pub fn signal_owned(kernel: &dyn Kernel, identity: &Value, signum: i32) -> Result<bool> {
    if !identity.truthy() {
        return Ok(false);
    }
    let Value::Object(record) = identity else { return Err(kernel::process::refuse_signal("record", &identity.to_string()).into()) };
    let pid = record.get("pid").unwrap_or(&Value::Null);
    if !valid_pid(kernel, pid) {
        return Err(kernel::process::refuse_signal("record", &identity.to_string()).into());
    }
    if !record.contains_key("start_ticks") {
        return Ok(false);
    }
    signal_incarnation(kernel, descriptor_pid(pid)?, signum, || alive(kernel, identity))
}

fn signal_incarnation(kernel: &dyn Kernel, pid: i64, signum: i32, alive: impl FnOnce() -> bool) -> Result<bool> {
    let descriptor = match kernel.pidfd_open(pid) {
        Ok(descriptor) => descriptor,
        Err(e) if e.errno == Some(libc::ESRCH) => return Ok(false),
        Err(e) => return Err(e),
    };
    // The descriptor pins this process: checked after opening it, the start time proves it
    // is the recorded incarnation and not a reused PID.
    let result = if !alive() {
        Ok(false)
    } else {
        match kernel.pidfd_send(descriptor, signum) {
            Ok(()) => Ok(true),
            Err(e) if e.errno == Some(libc::ESRCH) => Ok(false),
            Err(e) => Err(e),
        }
    };
    crate::errors::finally(result, kernel.close(descriptor))
}

/// The cgroup v2 directory of `pid` under `/sys/fs/cgroup`, or `None`.
pub fn cgroup_of(kernel: &dyn Kernel, pid: i64) -> Result<Option<PathBuf>> {
    let text = match kernel.proc_cgroup(pid) {
        Ok(text) => text,
        Err(e) if e.is_os() => return Ok(None),
        Err(e) => return Err(e),
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            return Ok(Some(PathBuf::from(format!("/sys/fs/cgroup{}", rest.trim()))));
        }
    }
    Ok(None)
}

/// Signal `pid` only while it is a member of cgroup `group`: opened by PID descriptor
/// first, so a PID reused after the group listed it is caught by the membership check
/// and never signalled. Returns `false` when it is gone or not a member.
pub fn signal_member(kernel: &dyn Kernel, pid: &Value, group: &Path, signum: i32) -> Result<bool> {
    if !valid_pid(kernel, pid) { return Err(kernel::process::refuse_signal("pid", &pid.to_string()).into()); }
    let number = descriptor_pid(pid)?;
    let descriptor = match kernel.pidfd_open(number) {
        Ok(descriptor) => descriptor,
        Err(e) if e.errno == Some(libc::ESRCH) => return Ok(false),
        Err(e) => return Err(e),
    };
    let result = cgroup_of(kernel, number).and_then(|own| if !own.is_some_and(|p| parts(&p) == parts(group)) {
        Ok(false)
    } else {
        match kernel.pidfd_send(descriptor, signum) {
            Ok(()) => Ok(true),
            Err(e) if e.errno == Some(libc::ESRCH) => Ok(false),
            Err(e) => Err(e),
        }
    });
    crate::errors::finally(result, kernel.close(descriptor))
}

/// Signal the process group of a child process started in its own session: its PID is its
/// group's ID, reserved while the child is unreaped. Refuses group 0, 1, a negative value,
/// and our own group.
pub fn signal_child_group(kernel: &dyn Kernel, pid: &Value, returncode: Option<i32>, signum: i32) -> Result<bool> {
    let own = |value: i64| pid.as_i64() == Some(value);
    if returncode.is_some() || !valid_pid(kernel, pid) || own(kernel.getpgrp()) || own(kernel.getsid()) {
        return Err(kernel::process::refuse_signal("process group", &pid.to_string()).into());
    }
    let pgid = pid.as_i64().filter(|n| i32::try_from(*n).is_ok()).ok_or_else(|| Error::new("Overflow", "integer out of range for i32"))?;
    let outcome = (|| {
        if kernel.getpgid(pgid)? != pgid {
            // not the leader of its own group: never started that way
            return Err(kernel::process::refuse_signal("process group", &pid.to_string()).into());
        }
        kernel.killpg(pgid, signum)
    })();
    match outcome {
        Ok(()) => Ok(true),
        Err(e) if e.errno == Some(libc::ESRCH) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The other processes in this session, with their recorded start times.
fn session_members(kernel: &dyn Kernel, sid: i64) -> Result<Vec<ProcessIdentity>> {
    let mut members = Vec::new();
    for name in kernel.proc_entries()? {
        if !name.bytes().all(|b| b.is_ascii_digit()) { continue; }
        let Ok(pid) = name.parse::<i64>() else { continue };
        if pid == kernel.getpid() { continue; }
        let Ok(raw) = kernel.proc_stat(&name) else { continue };
        let Some((_, fields)) = raw.rsplit_once(')') else { continue };
        if fields.split_whitespace().nth(3).and_then(|s| s.parse::<i64>().ok()) == Some(sid) {
            if let Some(identity) = process_identity_with(kernel, pid) {
                members.push(identity);
            }
        }
    }
    Ok(members)
}

/// Send `SIGKILL` to every process of this process's own session (it must lead it),
/// one at a time by PID descriptor; never `killpg` of our own group.
pub fn kill_own_session(kernel: &dyn Kernel) -> Result<()> {
    if kernel.getsid() != kernel.getpid() {
        return Err(kernel::process::refuse_signal("own session of", &kernel.getpid().to_string()).into());
    }
    for identity in session_members(kernel, kernel.getsid())? {
        let pid = identity.pid;
        if pid <= 1 || pid == kernel.getpid() {
            return Err(kernel::process::refuse_signal("record", &pid.to_string()).into());
        }
        signal_incarnation(kernel, pid, libc::SIGKILL, || {
            process_identity_with(kernel, pid).is_some_and(|current| identity.matches(&current))
        })?;
    }
    Ok(())
}

// ------------------------------------------------------------------ beneath

fn cstring(name: &std::ffi::OsStr) -> Result<CString> { CString::new(name.as_bytes()).map_err(|_| Error::value("embedded null byte")) }

fn os_error_named(name: &std::ffi::OsStr) -> Error { Error::last_os(Some(Path::new(name))) }

/// Path components with `.` and empty segments dropped, starting with `/` for an absolute path.
pub fn parts(path: &Path) -> Vec<std::ffi::OsString> {
    path.components()
        .filter_map(|c| match c {
            Component::RootDir => Some(if double_anchor(path) { "//" } else { "/" }.into()),
            Component::Normal(n) => Some(n.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

fn double_anchor(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    bytes.starts_with(b"//") && !bytes.starts_with(b"///")
}

/// Normalize a path lexically without resolving links or folding parent components.
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    // POSIX reserves exactly two leading slashes as a distinct anchor.
    if double_anchor(path) { out.push("//"); }
    for part in path.components() {
        match part {
            Component::CurDir => (),
            Component::RootDir if !out.as_os_str().is_empty() => (),
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() { out.push("."); }
    out
}

/// The normalized path in a diagnostic.
pub fn path_repr(path: &Path) -> String { lexical(path).display().to_string() }

/// Open the directory `root/parts...` without following any symlink.
///
/// `root` is a trusted host path; every component below it is opened relative to its
/// parent's descriptor with `O_NOFOLLOW`, so a symlink a guest planted anywhere on the way
/// returns `ControlError` instead of redirecting a root write outside the fleet. `create`
/// makes missing directories (`0o755`). Returns an open descriptor the caller must close.
pub fn open_beneath(root: &Path, names: &[String], create: bool) -> Result<RawFd> {
    let names: Vec<_> = names.iter().map(std::ffi::OsStr::new).collect();
    open_beneath_names(root, &names, create)
}

fn open_beneath_names(root: &Path, names: &[&std::ffi::OsStr], create: bool) -> Result<RawFd> {
    let normalized = lexical(root);
    let root = normalized.as_path();
    for name in names {
        if matches!(name.as_bytes(), b"" | b"." | b"..") || name.as_bytes().contains(&b'/') {
            return Err(Error::control(format!("invalid path component {name:?} under {}", root.display())));
        }
    }
    check_path(root, "open")?;
    let c_root = CString::new(root.as_os_str().as_bytes()).map_err(|_| Error::value("embedded null byte"))?;
    let mut fd = retry_eintr(|| unsafe { libc::open(c_root.as_ptr(), DIRECTORY_FLAGS | libc::O_CLOEXEC) });
    if fd < 0 {
        return Err(Error::last_os(Some(root)));
    }
    let walk = (|| {
        for name in names {
            check_path(Path::new(name), if create { "mkdir" } else { "open" })?;
            let c_name = cstring(name)?;
            if create && unsafe { libc::mkdirat(fd, c_name.as_ptr(), 0o755) } < 0 {
                let error = os_error_named(name);
                if error.errno != Some(libc::EEXIST) { return Err(error); }
            }
            let child = retry_eintr(|| unsafe { libc::openat(fd, c_name.as_ptr(), DIRECTORY_FLAGS | libc::O_CLOEXEC) });
            if child < 0 {
                let error = os_error_named(name);
                if matches!(error.errno, Some(libc::ELOOP | libc::ENOTDIR)) {
                    let whole = names.iter().fold(root.to_owned(), |p, part| p.join(part));
                    let message = format!("refusing to write through {}: {} is a symlink or not a directory (guest-writable path)", whole.display(), name.to_string_lossy());
                    return Err(Error::control(message).from_cause(error));
                }
                return Err(error);
            }
            close_fd(fd)?;
            fd = child;
        }
        Ok(())
    })();
    if let Err(error) = walk { return crate::errors::finally(Err(error), close_fd(fd)); }
    Ok(fd)
}

/// Durably replace the file `root/relative` with `data` without following symlinks,
/// for host writes into guest-writable trees (a volume). Directories are opened by
/// `open_beneath`; the bytes go to an exclusively created temporary file that is renamed
/// over the final name (a rename replaces a symlink there, never follows it).
/// `dir_mode` is applied to the file's directory through its descriptor.
pub fn write_beneath(root: &Path, relative: &Path, data: &[u8], create: bool, dir_mode: Option<u32>, file_mode: u32) -> Result<()> {
    write_beneath_bytes(root, relative, Some(data), create, dir_mode, file_mode)
}

pub fn write_beneath_bytes(root: &Path, relative: &Path, data: Option<&[u8]>, create: bool, dir_mode: Option<u32>, file_mode: u32) -> Result<()> {
    let names: Vec<_> = relative.components().filter(|p| *p != Component::CurDir).map(|p| p.as_os_str()).collect();
    if names.is_empty() || relative.is_absolute() {
        return Err(Error::control(format!("invalid relative path {}", path_repr(relative))));
    }
    let name = *names.last().unwrap();
    if matches!(name.as_bytes(), b"" | b"." | b"..") {
        return Err(Error::control(format!("invalid file name {name:?}")));
    }
    let fd = open_beneath_names(root, &names[..names.len() - 1], create)?;
    let result = (|| {
        if let Some(mode) = dir_mode {
            if retry_eintr(|| unsafe { libc::fchmod(fd, mode as libc::mode_t) }) < 0 {
                return Err(Error::last_os(None));
            }
        }
        let mut random = [0u8; 6];
        random_bytes(&mut random)?;
        let mut temporary = std::ffi::OsString::from(".");
        temporary.push(name);
        temporary.push(format!(".{}.tmp", random.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        check_path(Path::new(&temporary), "open")?;
        let c_temporary = cstring(&temporary)?;
        let c_name = cstring(&name)?;
        let out = retry_eintr(|| unsafe { libc::openat(fd, c_temporary.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, file_mode as libc::c_uint) });
        if out < 0 {
            return Err(os_error_named(&temporary));
        }
        let written = (|| {
            let mut handle = unsafe { File::from_raw_fd(out) };
            let buffered = match fileio_metadata(&handle, None) {
                Ok(metadata) => buffer_size(metadata),
                Err(error) => {
                    let _ = handle.into_raw_fd();
                    return Err(error);
                }
            };
            // Retain the unwritten suffix if an explicit flush fails so the
            // closing retry flushes that remaining suffix once more.
            let Some(data) = data else {
                return crate::errors::finally(Err(Error::type_error("expected bytes, got null")), close_fd(handle.into_raw_fd()));
            };
            let mut pending = data;
            let mut flush = || flush_bytes(&mut handle, &mut pending);
            let flushed = match flush() {
                Err(e) if data.len() < buffered => crate::errors::finally(Err(e), flush()),
                Err(e) => Err(e),
                Ok(()) => handle.sync_all().map_err(|e| Error::io(e,None)),
            };
            crate::errors::finally(flushed, close_fd(handle.into_raw_fd()))?;
            if unsafe { libc::renameat(fd, c_temporary.as_ptr(), fd, c_name.as_ptr()) } < 0 {
                let mut error = os_error_named(&temporary);
                error.filename2 = Some(name.to_string_lossy().into_owned().into());
                return Err(error);
            }
            Ok(())
        })();
        if let Err(error) = written {
            if unsafe { libc::unlinkat(fd, c_temporary.as_ptr(), 0) } < 0 {
                let cleanup = os_error_named(&temporary);
                if cleanup.errno != Some(libc::ENOENT) { return crate::errors::finally(Err(error), Err(cleanup)); }
            }
            return Err(error);
        }
        if retry_eintr(|| unsafe { libc::fsync(fd) }) < 0 {
            return Err(Error::last_os(None));
        }
        Ok(())
    })();
    crate::errors::finally(result, close_fd(fd))
}

// ------------------------------------------------------------------ cpus, groups

/// CPU numbers in a kernel CPU list such as `0-3,8`.
pub fn cpus(value: &str) -> kernel::Result<Vec<usize>> {
    let mut cpus = std::collections::BTreeSet::new();
    let parse = |id: &str| id.parse::<u32>().map(|id| id as usize)
        .map_err(|_| kernel::Error::invalid(format!("invalid CPU number {id:?}")));
    for part in value.trim().split(',').filter(|part| !part.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last) = (parse(first)?, parse(last)?);
        if last < first {
            return Err(kernel::Error::invalid(format!("invalid CPU range {part:?}")));
        }
        cpus.extend(first..=last);
    }
    Ok(cpus.into_iter().collect())
}

/// Format sorted unique CPU numbers as a comma-separated list.
pub fn cpulist<T: Ord + ToString>(values: &[T]) -> String {
    let set: std::collections::BTreeSet<_> = values.iter().collect();
    set.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",")
}

/// Prefix `argv` with `launcher` and `group` so the process and its children start
/// inside cgroup `group`; returns `argv` unchanged when `group` is `None`.
pub fn in_group(launcher: &[impl AsRef<std::ffi::OsStr>], group: Option<&Path>, argv: &[impl AsRef<std::ffi::OsStr>]) -> Vec<std::ffi::OsString> {
    let mut out = Vec::new();
    if let Some(group) = group {
        out.extend(launcher.iter().map(|arg| arg.as_ref().to_owned()));
        out.push(lexical(group).into_os_string());
    }
    out.extend(argv.iter().map(|arg| arg.as_ref().to_owned()));
    out
}

/// Children the node started and stopped waiting for; reaped as they exit.
pub static ACTIVE: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

pub fn poll_child(child: &mut std::process::Child) -> Option<i32> {
    match child.try_wait() {
        Ok(status) => status.map(returncode),
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Some(0),
        Err(_) => None,
    }
}

pub fn cleanup_children() {
    ACTIVE.lock().unwrap().retain_mut(|child| poll_child(child).is_none());
}

/// Whether `workspace` is a standalone image build workspace (`projects/_build-*`).
pub fn build_work(workspace: &Path) -> bool {
    workspace
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("_build-"))
        && workspace.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("projects")
}

/// Whether `workspace` is node-internal work (a standalone image build or a `<work>/preparations/<name>` VM).
pub fn node_work(workspace: &Path) -> bool {
    build_work(workspace)
        || workspace.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("preparations")
}

