//! Host process, file, and lock operations.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};


use crate::errors::{Error, Result};
use crate::exports::system::{decode_text, lexical_path};
use crate::exports::paths::check_path;

/// The deepest directory nesting a host walk of a guest-written tree descends (one open
/// descriptor per level): driver.own_volume and disk_quota.label_tree skip what lies deeper.
pub const WALK_DEPTH_MAX: usize = 512;

/// Options controlling subprocess execution in `system::run`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOptions {
    pub timeout: f64,
    pub input: Option<String>,
    pub check: bool,
    /// For a tool reading something a guest wrote (an image): keep at most that many
    /// bytes of each output stream (``capture``).
    pub limit: Option<usize>,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions { timeout: 60.0, input: None, check: true, limit: None }
    }
}

impl RunOptions {
    pub fn timeout(seconds: f64) -> Self {
        RunOptions { timeout: seconds, ..Default::default() }
    }
}

/// Run a tool; its stdout. ``limit``: for a tool reading something a guest wrote (an
/// image), keep at most that many bytes of each output stream (``capture``).
pub fn run(argv: &[String], options: &RunOptions) -> Result<String> {
    run_os(&argv.iter().map(std::ffi::OsString::from).collect::<Vec<_>>(), options)
}

// Preserve the calling thread's signal mask across fork and restore default
// SIGPIPE/SIGXFSZ dispositions in the child process.
pub(crate) fn child_signals(command: &mut Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    unsafe {
        let mut mask = std::mem::zeroed();
        let err = libc::pthread_sigmask(libc::SIG_SETMASK,std::ptr::null(),&mut mask);
        if err != 0 { return Err(Error::from_errno(err, None)); }
        command.pre_exec(move || {
            let err = libc::pthread_sigmask(libc::SIG_SETMASK,&mask,std::ptr::null_mut());
            if err != 0 { return Err(std::io::Error::from_raw_os_error(err)); }
            for sig in [libc::SIGPIPE,libc::SIGXFSZ] {
                if libc::signal(sig,libc::SIG_DFL) == libc::SIG_ERR {return Err(std::io::Error::last_os_error());}
            }
            Ok(())
        });
    }
    Ok(())
}

pub fn run_os(args: &[std::ffi::OsString], options: &RunOptions) -> Result<String> {
    use std::os::unix::process::CommandExt;
    let program = args.first().ok_or_else(||Error::Fault(crate::errors::Fault::MissingIndex, "index out of bounds".into()))?;
    if args.iter().any(|arg| arg.as_encoded_bytes().contains(&0)) {
        return Err(Error::Invalid("embedded null byte".into()));
    }
    let rendered: Vec<_> = args.iter().map(|a| crate::exports::text::fsdecode(a)).collect();
    let argv = &rendered[..];
    let mut command = Command::new(program);
    child_signals(&mut command)?;
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.max(3);
    unsafe {
        command.pre_exec(move || {
            // Inherited descriptors must not reach a guest-controlled tool.
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
                for fd in 3..limit.min(i32::MAX as i64) as i32 {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
    command.args(&args[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.stdin(if options.input.is_some() { Stdio::piped() } else if options.limit.is_some() { Stdio::null() } else { Stdio::inherit() });
    let mut child = command.spawn().map_err(|e| Error::from_io(&e, Some(Path::new(program))))?;
    let input = options.input.as_ref().map(|text| text.as_bytes().to_vec());
    let (stdout, stderr) = match options.limit {
        Some(limit) => capture(&mut child, argv, input, Some(options.timeout), limit)?,
        None => {
            let result = communicate(&mut child, argv, input.as_deref().unwrap_or_default(), options.timeout);
            if result.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            result?
        }
    };
    let code = returncode(&mut child);
    if options.check && code != 0 {
        return Err(Error::control(format!("{} failed ({}): {} {}", argv[0], code, tail(&stderr, 1500), tail(&stdout, 500))));
    }
    Ok(stdout)
}

/// Multiplex stdin, stdout, and stderr until the child finishes or the deadline expires.
fn timeout_error(argv: &[String], timeout: f64, stdout: Option<Vec<u8>>, stderr: Option<Vec<u8>>) -> Error {
    Error::Timeout { message: format!("Command {argv:?} timed out after {timeout} seconds"), stdout, stderr }
}

fn communicate(child: &mut Child, argv: &[String], mut input: &[u8], timeout: f64) -> Result<(String, String)> {
    use std::os::fd::OwnedFd;
    // Round timeout up to whole milliseconds before passing to poll(2).
    let ms = (timeout * 1000.0).ceil();
    if ms.is_nan() { return Err(Error::Invalid("cannot convert float NaN to integer".into())); }
    if ms == f64::INFINITY { return Err(Error::Fault(crate::errors::Fault::Overflow, "cannot convert float infinity to integer".into())); }
    if ms >= (1u64 << 63) as f64 / 1e6 { return Err(Error::Fault(crate::errors::Fault::Overflow, "timestamp out of range".into())); }
    if ms > i32::MAX as f64 { return Err(Error::Fault(crate::errors::Fault::Overflow, "timeout is too large".into())); }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
    let mut streams: [Option<OwnedFd>; 3] = [child.stdin.take().map(Into::into), child.stdout.take().map(Into::into), child.stderr.take().map(Into::into)];
    if input.is_empty() { streams[0] = None; }
    let mut output: [Option<Vec<u8>>; 2] = [None, None];
    let expired = |[stdout, stderr]: [Option<Vec<u8>>; 2]| timeout_error(argv, timeout, stdout, stderr);
    while streams.iter().any(Option::is_some) {
        let mut fds = std::array::from_fn::<_, 3, _>(|i| libc::pollfd {
            fd: streams[i].as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: if i == 0 { libc::POLLOUT } else { libc::POLLIN }, revents: 0,
        });
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err(expired(output)); }
        let ms = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 3, ms) };
        if Instant::now() >= deadline { return Err(expired(output)); }
        if ready < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(Error::from_io(&e, None));
        }
        for (i, fd) in fds.iter().enumerate().filter(|(_, fd)| fd.revents != 0) {
            if i == 0 {
                let n = unsafe { libc::write(fd.fd, input.as_ptr().cast(), input.len().min(libc::PIPE_BUF)) };
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted { continue; }
                    if e.kind() != std::io::ErrorKind::BrokenPipe { return Err(Error::from_io(&e, None)); }
                    streams[i] = None;
                } else {
                    input = &input[n as usize..];
                    if input.is_empty() { streams[i] = None; }
                }
            } else {
                let mut buf = [0; 32768];
                let n = unsafe { libc::read(fd.fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted { continue; }
                    return Err(Error::from_io(&e, None));
                }
                output[i-1].get_or_insert_with(Vec::new).extend_from_slice(&buf[..n as usize]);
                if n == 0 { streams[i] = None; }
            }
        }
    }
    if !wait_until(child, Some(deadline)) { return Err(expired([None, None])); }
    let [stdout, stderr] = output;
    Ok((decode_text(stdout.as_deref().unwrap_or_default())?, decode_text(stderr.as_deref().unwrap_or_default())?))
}

/// Exit status of a child process: exit code, or negative signal number if signaled.
pub fn returncode(child: &mut Child) -> i32 {
    match child.wait() {
        Ok(status) => status.code().unwrap_or_else(|| -status.signal().unwrap_or(0)),
        Err(e) if e.raw_os_error()==Some(libc::ECHILD) => 0,
        Err(_) => -1,
    }
}

fn wait_until(child: &mut Child, deadline: Option<Instant>) -> bool {
    // Wait until the child exits or `deadline` passes.
    let Some(deadline) = deadline else {
        return child.wait().map(|_|true).unwrap_or_else(|e|e.raw_os_error()==Some(libc::ECHILD));
    };
    let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) } as i32;
    loop {
        let finished = child.try_wait().map(|s|s.is_some()).unwrap_or_else(|e|e.raw_os_error()==Some(libc::ECHILD));
        if finished {
            if descriptor >= 0 {
                unsafe { libc::close(descriptor) };
            }
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            if descriptor >= 0 {
                unsafe { libc::close(descriptor) };
            }
            return false;
        }
        if descriptor >= 0 {
            let mut poll = libc::pollfd { fd: descriptor, events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut poll, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        } else {
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
    }
}

/// Bounded I/O capture for an untrusted child process (such as a guest over SSH): only
/// the first `limit` bytes of stdout and of stderr are kept, the rest is read and dropped,
/// within the same deadline. `child` has piped outputs; returns `(stdout, stderr)` as
/// text. On timeout it kills the process and returns `Error::Timeout` with what was kept
/// (prevents a guest's `~/.bashrc` from streaming unbounded output into the node daemon).
pub fn capture(child: &mut Child, argv: &[String], input: Option<Vec<u8>>, timeout: Option<f64>, limit: usize) -> Result<(String, String)> {
    use std::sync::{Arc, Mutex};
    type Stream = Arc<Mutex<Option<Box<dyn Read + Send>>>>;
    let streams: [Stream; 2] = [
        Arc::new(Mutex::new(child.stdout.take().map(|s| Box::new(s) as _))),
        Arc::new(Mutex::new(child.stderr.take().map(|s| Box::new(s) as _))),
    ];
    let mut workers = Vec::new();
    for stream in streams.iter().cloned() {
        let (done, receiver) = mpsc::channel();
        workers.push(receiver);
        std::thread::Builder::new().spawn(move || {
            let mut out = Vec::new();
            let mut chunk = [0; 65536];
            loop {
                let mut guard = stream.lock().unwrap();
                let Some(input) = guard.as_mut() else { return };
                let mut size = 0;
                while size < chunk.len() {
                    match input.read(&mut chunk[size..]) {
                        Ok(0) => break,
                        Ok(n) => size += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    }
                }
                out.extend_from_slice(&chunk[..size.min(limit.saturating_sub(out.len()))]);
                if size < chunk.len() { break; }
            }
            let _ = done.send(out);
        }).map_err(|_| Error::Fault(crate::errors::Fault::Runtime, "can't start new thread".into()))?;
    }
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let (done, receiver) = mpsc::channel();
        workers.push(receiver);
        std::thread::Builder::new().spawn(move || {
            let _ = stdin.write_all(&data);
            drop(stdin);
            let _ = done.send(Vec::new());
        }).map_err(|_| Error::Fault(crate::errors::Fault::Runtime, "can't start new thread".into()))?;
    }
    if timeout.is_some_and(|s| !s.is_finite() || s >= (1u64 << 63) as f64 / 1e9) {
        return Err(Error::Fault(crate::errors::Fault::Overflow, "timeout is out of range".into()));
    }
    let deadline = timeout.map(|s| Instant::now() + Duration::from_secs_f64(s.max(0.0)));
    let mut kept = Vec::new();
    for worker in &workers {
        let result = match deadline {
            None => Some(worker.recv().unwrap_or_default()),
            Some(d) => match worker.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(data) => Some(data),
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(Vec::new()),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            },
        };
        kept.push(result);
    }
    let expired = kept.iter().any(Option::is_none) || !wait_until(child, deadline);
    if expired {
        let _ = child.kill();
        let _ = child.wait();
        for (data, worker) in kept.iter_mut().zip(&workers) {
            if data.is_none() { *data = worker.recv_timeout(Duration::from_secs(5)).ok(); }
        }
    }
    for (data, worker) in kept.iter_mut().zip(&workers) {
        if data.is_none() { *data = worker.try_recv().ok(); }
    }
    let kept: Vec<_> = kept.into_iter().map(Option::unwrap_or_default).collect();
    for stream in streams { stream.lock().unwrap().take(); }
    let stdout = String::from_utf8_lossy(&kept[0]).into_owned();
    let stderr = String::from_utf8_lossy(&kept[1]).into_owned();
    if expired {
        return Err(timeout_error(argv, timeout.unwrap_or(0.0), Some(stdout.into_bytes()), Some(stderr.into_bytes())));
    }
    Ok((stdout, stderr))
}

/// Read the file as UTF-8 text.
pub fn read_text(path: &Path) -> Result<String> {
    let normalized = lexical_path(path);
    let path = normalized.as_path();
    check_path(path, "")?;
    let bytes=read_bytes(path)?.ok_or_else(||Error::Fault(crate::errors::Fault::WouldBlock, "Read returned None.".into()))?;
    decode_text(&bytes)
}

pub(crate) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    check_path(path, "")?;
    let mut file = File::open(path).map_err(|e| Error::from_io(&e, Some(path)))?;
    let result = (|| {
        if file.metadata().is_ok_and(|m| m.is_dir()) {
            return Err(Error::from_errno(libc::EISDIR, Some(path)));
        }
        let mut bytes = Vec::new();
        if let Err(e) = file.read_to_end(&mut bytes) {
            if e.kind() != std::io::ErrorKind::WouldBlock { return Err(Error::from_io(&e,None)); }
            if bytes.is_empty() { return Ok(None); }
        }
        Ok(Some(bytes))
    })();
    close_file(file).and(result)
}

pub(crate) fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_text(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|error| {
            Error::Invalid(format!("Invalid JSON in {}: {error}", path.display()))
        }),
        Err(error) if error.errno() == Some(libc::ENOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Create `path` and any missing parent directories, ignoring an existing directory.
pub fn mkdir_p(path: &Path) -> Result<()> {
    mkdir_mode(path, 0o777)
}

pub(crate) fn mkdir_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let normalized = lexical_path(path);
    let path = normalized.as_path();
    check_path(path, "mkdir")?;
    let mkdir = || match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound && path.is_dir() => Ok(()),
        Err(e) => Err(e),
    };
    match mkdir() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && path != Path::new(".") && path.parent().is_some() => {
            mkdir_p(path.parent().unwrap())?;
            mkdir().map_err(|e| Error::from_io(&e, Some(path)))
        }
        result => result.map_err(|e| Error::from_io(&e, Some(path))),
    }
}

pub(crate) fn mkdir_one(path: &Path) -> Result<()> {
    check_path(path, "mkdir")?;
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound && path.is_dir() => Ok(()),
        Err(e) => Err(Error::from_io(&e, Some(path))),
    }
}

/// What ``with locked(path):`` holds: the open lock file, unlocked when dropped.
pub struct Locked {
    lock: multiplet_kernel::fs::Locked,
}

impl Locked {
    /// The context manager closes the lock file even when its body raised.
    pub fn scope<T>(self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let result = body();
        self.lock.finish().map_err(|e| Error::from_io(&std::io::Error::from_raw_os_error(e.errno.unwrap_or(libc::EIO)), None)).and(result)
    }
}

/// An exclusive flock on ``path`` (made, with its directory).
pub fn locked(path: &Path) -> Result<Locked> {
    let normalized = lexical_path(path);
    let path = normalized.as_path();
    if let Some(parent) = path.parent() {
        mkdir_p(parent)?;
    }
    check_path(path, "")?;
    let file = OpenOptions::new().append(true).create(true).mode(0o666).open(path).map_err(|e| Error::from_io(&e, Some(path)))?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(Locked { lock: multiplet_kernel::fs::Locked::held(file) });
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return close_file(file).and(Err(Error::from_io(&error, None)));
        }
    }
}

pub(crate) fn write_buffered(out: &mut File, text: &str) -> Result<()> {
    out.write_all(text.as_bytes()).map_err(|error| Error::from_io(&error, None))
}

pub(crate) fn tail(text: &str, count: usize) -> &str {
    text.char_indices().rev().nth(count).map_or(text, |(i, ch)| &text[i + ch.len_utf8()..])
}

pub(crate) fn close_file(file: File) -> Result<()> {
    use std::os::fd::IntoRawFd;
    if unsafe { libc::close(file.into_raw_fd()) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
}

pub(crate) fn fsync_directory(path: &Path) -> Result<()> {
    let directory = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path).map_err(|e| Error::from_io(&e, Some(path)))?;
    let synced = directory.sync_all().map_err(|e| Error::from_io(&e, None));
    close_file(directory).and(synced)
}

pub fn resolve(path: &Path) -> Result<PathBuf> {
    check_path(path, "lstat")?;
    Ok(crate::exports::paths::realpath(path))
}

/// Join `parent` and `child` and normalize the resulting path lexically.
pub(crate) fn path_join(parent: &Path, child: &Path) -> PathBuf {
    lexical_path(&parent.join(child))
}
