//! Process, file and record helpers the modules share: bounded children, durable JSON,
//! process identities and signals by PID descriptor.

use crate::exports::errors::{Error, Result};
use crate::exports::paths;
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Child exit status: non-negative exit code, or `-signal` if terminated by a signal.
pub fn returncode(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

/// Treat an already-reaped child (`ECHILD`) as a successful exit.
pub(crate) fn poll_child(child: &mut std::process::Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    match child.try_wait() {
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Ok(Some(std::process::ExitStatus::from_raw(0))),
        result => result,
    }
}
fn wait_child(child: &mut std::process::Child) -> std::io::Result<std::process::ExitStatus> {
    match child.wait() {
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Ok(std::process::ExitStatus::from_raw(0)),
        result => result,
    }
}

/// Wait for `child` and both its streams until `timeout` seconds from now.
/// Returns `None` when the deadline passes (leaving the child running for the caller to decide).
pub fn communicate(child: &mut std::process::Child, timeout: impl Into<Option<f64>>) -> Result<Option<(String, String, i32)>> {
    let mut output = [None, None];
    communicate_into(child, timeout.into(), &mut output)
}

fn communicate_into(child: &mut std::process::Child, timeout: Option<f64>, output: &mut [Option<Vec<u8>>; 2]) -> Result<Option<(String, String, i32)>> {
    let start = Instant::now();
    let remaining = || timeout.map(|seconds| seconds - start.elapsed().as_secs_f64());
    while child.stdout.is_some() || child.stderr.is_some() {
        let left = remaining();
        if left.is_some_and(|n| n <= 0.0) { return Ok(None); }
        let millis = match left {
            None => -1,
            Some(n) if n.is_infinite() => return Err(Error::Fault(crate::exports::errors::Fault::Overflow, "cannot convert float infinity to integer".into())),
            Some(n) if n.is_nan() => return Err(Error::Invalid("cannot convert float NaN to integer".into())),
            Some(n) if (n * 1000.0).ceil() * 1_000_000.0 >= 2f64.powi(63) =>
                return Err(Error::Fault(crate::exports::errors::Fault::Overflow, "timestamp out of range".into())),
            Some(n) if (n * 1000.0).ceil() > f64::from(i32::MAX) => return Err(Error::Fault(crate::exports::errors::Fault::Overflow, "timeout is too large".into())),
            Some(n) => (n * 1000.0).ceil() as i32,
        };
        let mut pipes = [child.stdout.as_ref().map(AsRawFd::as_raw_fd), child.stderr.as_ref().map(AsRawFd::as_raw_fd)]
            .map(|fd| libc::pollfd { fd: fd.unwrap_or(-1), events: libc::POLLIN, revents: 0 });
        let ready = unsafe { libc::poll(pipes.as_mut_ptr(), 2, millis) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(Error::last_os(None));
        }
        if remaining().is_some_and(|left| left < 0.0) { return Ok(None); }
        for (i, pipe) in pipes.iter().enumerate().filter(|(_, p)| p.revents != 0) {
            let mut buf = [0u8; 32768];
            let n = unsafe { libc::read(pipe.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
                return Err(Error::last_os(None));
            }
            output[i].get_or_insert_with(Vec::new).extend_from_slice(&buf[..n as usize]);
            if n == 0 {
                if i == 0 { child.stdout.take(); } else { child.stderr.take(); }
            }
        }
    }
    let mut delay: f64 = 0.0005;
    let status = loop {
        let Some(left) = remaining() else { break wait_child(child).map_err(|e| Error::from_io(&e, None))? };
        if let Some(status) = poll_child(child).map_err(|e| Error::from_io(&e, None))? { break status; }
        if left <= 0.0 { *output = [None, None]; return Ok(None); }
        delay = (2.0 * delay).min(0.05).min(left);
        std::thread::sleep(Duration::from_secs_f64(delay));
    };
    Ok(Some((decode_text(output[0].as_deref().unwrap_or_default())?, decode_text(output[1].as_deref().unwrap_or_default())?, returncode(status))))
}

pub(crate) fn validate_argv<T: AsRef<std::ffi::OsStr>>(args: &[T]) -> Result<()> {
    if args.iter().any(|s| s.as_ref().as_encoded_bytes().contains(&0)) {
        return Err(Error::Invalid("embedded null byte".into()));
    }
    Ok(())
}

/// Mark file descriptors >= 3 close-on-exec, including handles opened by other libraries.
pub(crate) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(program);
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.max(3);
    unsafe {
        let mut mask = std::mem::zeroed();
        let mask_error = libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
        cmd.pre_exec(move || {
            if mask_error != 0 { return Err(std::io::Error::from_raw_os_error(mask_error)); }
            let error = libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
            if error != 0 { return Err(std::io::Error::from_raw_os_error(error)); }
            for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR { return Err(std::io::Error::last_os_error()); }
            }
            // CLOEXEC leaves the standard library's exec-error pipe intact until exec.
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) != 0 {
                for fd in 3..limit.min(i64::from(i32::MAX)) as i32 {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
    cmd
}

/// Install the actual `exec` as the last child setup hook. `execvp` would fall back to
/// `/bin/sh` for a plain-text executable; try `execv`/`execve` on each `PATH` candidate instead.
pub(crate) fn exec_command(cmd: &mut Command, inherit: bool) -> std::io::Result<&mut Command> {
    use std::ffi::{CString, OsStr};
    use std::os::unix::{ffi::OsStrExt, process::CommandExt};
    let program = cmd.get_program();
    let overrides: Vec<_> = cmd.get_envs().filter_map(|(k,v)| v.map(|v| (k,v))).collect();
    let env_path = if inherit { std::env::var_os("PATH") } else {
        overrides.iter().find(|(k,_)| *k == OsStr::new("PATH")).map(|(_,v)| v.to_os_string())
    };
    let path = env_path.as_deref().unwrap_or(OsStr::new("/bin:/usr/bin"));
    let candidates = if program.as_bytes().contains(&b'/') { vec![PathBuf::from(program)] }
        else { std::env::split_paths(path).map(|dir| dir.join(program)).collect() };
    let candidates = candidates.iter().map(|p| CString::new(p.as_os_str().as_bytes())).collect::<std::result::Result<Vec<_>, _>>()?;
    let args = std::iter::once(program).chain(cmd.get_args()).map(|a| CString::new(a.as_bytes())).collect::<std::result::Result<Vec<_>, _>>()?;
    let environ = overrides.into_iter().map(|(key, val)| { let mut field = key.to_os_string(); field.push("="); field.push(val); CString::new(field.as_bytes()) }).collect::<std::result::Result<Vec<_>, _>>()?;
    // Prepare the terminated arrays before fork. Their CString allocations stay
    // alive in the closure and are never mutated in the child.
    let pointers = |items: &[CString]| items.iter().map(|v| v.as_ptr() as usize).chain(std::iter::once(0)).collect::<Vec<_>>();
    let argv = pointers(&args);
    let envp = pointers(&environ);
    unsafe {
        cmd.pre_exec(move || {
            let _owners = (&args, &environ);
            let mut first = None;
            let mut last = libc::ENOENT;
            for file in &candidates {
                if inherit { libc::execv(file.as_ptr(), argv.as_ptr().cast()); }
                else { libc::execve(file.as_ptr(), argv.as_ptr().cast(), envp.as_ptr().cast()); }
                last = std::io::Error::last_os_error().raw_os_error().unwrap();
                if !matches!(last, libc::ENOENT | libc::ENOTDIR) { first.get_or_insert(last); }
            }
            Err(std::io::Error::from_raw_os_error(first.unwrap_or(last)))
        });
    }
    Ok(cmd)
}

/// Reap previously released child handles on subsequent spawns.
static ACTIVE: Mutex<Vec<std::process::Child>> = Mutex::new(Vec::new());

pub(crate) fn collect_children() {
    ACTIVE.lock().unwrap().retain_mut(|c| matches!(c.try_wait(), Ok(None)));
}

pub(crate) fn release_child(mut child: std::process::Child) {
    if matches!(child.try_wait(), Ok(None)) {
        ACTIVE.lock().unwrap().push(child);
    }
}

pub(crate) fn kill_child(child: &mut std::process::Child) -> Result<()> {
    if poll_child(child).map_err(|e| Error::from_io(&e, None))?.is_none() {
        match child.kill() {
            Err(e) if e.raw_os_error() != Some(libc::ESRCH) => return Err(Error::from_io(&e, None)),
            _ => {}
        }
    }
    Ok(())
}

/// Run a tool and return its stdout. A non-zero exit when `check` is set returns
/// `ControlError("<tool> failed (<status>): <stderr's end> <stdout's end>")`; a tool
/// that cannot be started returns `IoError`, and one past its deadline is killed
/// with `Error::Timeout`.
pub(crate) fn run(argv: &[std::ffi::OsString], timeout: i64, check: bool) -> Result<String> {
    validate_argv(argv)?;
    collect_children();
    let mut cmd = command(&argv[0]);
    let mut child = exec_command(cmd
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped()), true).and_then(Command::spawn)
        .map_err(|e| Error::from_io(&e, Some(Path::new(&argv[0]))))?;
    let mut partial = [None, None];
    match communicate_into(&mut child, Some(timeout as f64), &mut partial) {
        Err(error) => {
            kill_child(&mut child)?;
            wait_child(&mut child).map_err(|e| Error::from_io(&e, None))?;
            Err(error)
        }
        Ok(None) => {
            kill_child(&mut child)?;
            wait_child(&mut child).map_err(|e| Error::from_io(&e, None))?;
            let [stdout, stderr] = partial;
            Err(Error::Timeout {
                message: format!("Command {argv:?} timed out after {timeout} seconds"),
                stdout, stderr,
            })
        }
        Ok(Some((out, err, code))) => {
            if check && code != 0 {
                return Err(Error::control(format!(
                    "{} failed ({}): {} {}",
                    crate::exports::text::fsdecode(&argv[0]),
                    code,
                    paths::tail(&err, 1500),
                    paths::tail(&out, 500)
                )));
            }
            Ok(out)
        }
    }
}

/// Create `path` (mode `0700`) and any missing ancestor directories (default mode).
pub(crate) fn private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let create = || std::fs::DirBuilder::new().mode(0o700).create(path);
    let result = match create() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
            create()
        }
        other => other,
    };
    match result { Err(_) if path.is_dir() => Ok(()), other => other }
}

fn io_at(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::from_io(&e, Some(path))
}

/// Reject directories and bad descriptors, then probe seekability.
/// A failed `fstat` is advisory except for `EBADF`.
pub(crate) fn file_stream(file: &std::fs::File, path: &Path, text_output: bool) -> Result<()> {
    let fd = file.as_raw_fd();
    match crate::exports::exportfs::fstat(fd) {
        Ok(info) if info.st_mode & libc::S_IFMT == libc::S_IFDIR => {
            return Err(Error::from_errno(libc::EISDIR, Some(path)));
        }
        Err(e) if e.errno() == Some(libc::EBADF) => return Err(e),
        _ => {}
    }
    let seekable = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) } >= 0;
    if text_output && seekable && unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) } < 0 {
        return Err(Error::last_os(None));
    }
    Ok(())
}

/// Read `path` as UTF-8 text.
pub fn read_text(path: &Path) -> Result<String> {
    let path = &paths::path(path);
    crate::exports::paths::check_path(path, "")?;
    let mut file = std::fs::File::open(path).map_err(io_at(path))?;
    let read = (|| {
        file_stream(&file, path, false)?;
        let mut data = Vec::new();
        match file.read_to_end(&mut data) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if data.is_empty() { return Err(Error::Fault(crate::exports::errors::Fault::WouldBlock, "Read returned None.".into())); }
            }
            Err(e) => return Err(Error::from_io(&e, None)),
            Ok(_) => {}
        }
        decode_text(&data)
    })();
    crate::exports::errors::finally(read, close_fd(file.into_raw_fd()))
}

pub fn decode_text(data: &[u8]) -> Result<String> {
    std::str::from_utf8(data)
        .map(|text| text.replace("\r\n", "\n").replace('\r', "\n"))
        .map_err(|error| Error::Fault(crate::exports::errors::Fault::Utf8, error.to_string()))
}

pub(crate) fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_text(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::Fault(crate::exports::errors::Fault::InvalidJson, e.to_string())),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Write `value` as UTF-8 text to `path`, creating or truncating it.
pub fn write(path: &Path, value: &str) -> Result<()> {
    let path = &paths::path(path);
    paths::check_path(path,"")?;
    let mut out = std::fs::File::create(path).map_err(io_at(path))?;
    file_stream(&out,path,true)?;
    let written = out.write_all(value.as_bytes()).map_err(buffered_write_error);
    crate::exports::errors::finally(written, close_fd(out.into_raw_fd()))
}

pub(crate) fn buffered_write_error(error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Error::os(libc::EAGAIN, "write could not complete without blocking")
    } else {
        Error::from_io(&error, None)
    }
}

/// Write and sync a private staging file before replacing the destination.
pub fn atomic_write(
    path: &Path,
    bytes: &[u8],
    mut sync: impl FnMut(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::fs::{self, OpenOptions, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    // Keep the normal umask so root-owned projections remain controller-readable.
    let (mut file, stage) = tempfile::Builder::new()
        .prefix(".multiplet-")
        .suffix(".tmp")
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(parent)?
        .into_parts();
    let written = file.write_all(bytes).and_then(|()| sync(&file));
    let closed = if unsafe { libc::close(file.into_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    };
    if let Err(error) = closed.and(written) {
        stage.close()?;
        return Err(error);
    }
    if let Err(error) = stage.persist(path) {
        error.path.close()?;
        return Err(error.error);
    }
    let directory = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(parent)?;
    let synced = sync(&directory);
    close_fd(directory.into_raw_fd()).map_err(|error| {
        std::io::Error::from_raw_os_error(error.errno().unwrap_or(libc::EIO))
    }).and(synced)
}

pub fn atomic_json_with_sync(
    path: &Path,
    value: &impl serde::Serialize,
    sync: impl FnMut(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes, sync)
}

/// Normalize redundant separators and dot components without resolving links.
pub fn lexical_path(path: &Path) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    let root = if bytes.starts_with(b"//") && !bytes.starts_with(b"///") {
        "//"
    } else if path.is_absolute() {
        "/"
    } else {
        ""
    };
    let mut path = std::path::PathBuf::from(root);
    for part in bytes.split(|&byte| byte == b'/').filter(|part| !part.is_empty() && *part != b".") {
        path.push(std::ffi::OsStr::from_bytes(part));
    }
    if path.as_os_str().is_empty() {
        path.push(".");
    }
    path
}

pub fn atomic_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    atomic_json_with_sync(path, value, std::fs::File::sync_all).map_err(io_at(path))
}

/// Run a bounded batch and collect its results in input order. An error cancels
/// pending jobs. Calls already in progress finish before the function returns.
pub fn map_batch<T, U, E>(
    items: &[T],
    workers: usize,
    task: impl Fn(&T) -> std::result::Result<U, E> + Sync,
    shutdown: impl FnOnce(),
) -> std::result::Result<Vec<U>, E>
where
    T: Sync,
    U: Send,
    E: From<std::io::Error> + Send,
{
    use std::sync::{mpsc, Mutex};

    let (jobs, replies): (Vec<_>, Vec<_>) = items.iter().map(|item| {
        let (send, reply) = mpsc::channel();
        ((item, send), reply)
    }).unzip();
    let pending = Mutex::new(jobs.into_iter());
    std::thread::scope(|scope| {
        let result: std::result::Result<Vec<U>, E> = (|| {
            for _ in 0..items.len().min(workers.max(1)) {
                std::thread::Builder::new().spawn_scoped(scope, || loop {
                    let job = pending.lock().unwrap().next();
                    let Some((item, reply)) = job else { break };
                    let _ = reply.send(task(item));
                })?;
            }
            replies.into_iter().map(|reply| {
                reply.recv().map_err(std::io::Error::other)?
            }).collect()
        })();
        if result.is_err() {
            pending.lock().unwrap().by_ref().for_each(drop);
        }
        shutdown();
        result
    })
}

pub(crate) fn retry_eintr<T: Copy + PartialOrd + From<i8>>(mut call: impl FnMut() -> T) -> T {
    loop {
        let result = call();
        if result >= T::from(0) || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return result;
        }
    }
}

pub(crate) fn close_fd(fd: i32) -> Result<()> {
    if unsafe { libc::close(fd) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
}

pub(crate) fn random_bytes(buf: &mut [u8]) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let rest = &mut buf[filled..];
        let count = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if count < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(Error::last_os(None));
        }
        if count == 0 { return Err(Error::from_errno(libc::EIO, None)); }
        filled += count as usize;
    }
    Ok(())
}

pub fn read_identity(path: &Path) -> Result<Option<Identity>> {
    Ok(read_record::<Value>(path)?.as_ref().and_then(Identity::from_record))
}

use multiplet_kernel::process::{valid_pid, Identity};

/// Build a `ControlError` refusing to signal an unowned or unsafe target.
pub fn refuse_signal(what: &str, target: &str) -> Error {
    Error::control(format!(
        "refusing to signal {what} {target}: not one process this node started (pid 0, 1, negative, our own, or no start-time identity)"
    ))
}

/// The cgroup v2 directory of ``pid`` under /sys/fs/cgroup, or
/// None.
pub fn cgroup_of(pid: i64) -> Result<Option<PathBuf>> {
    cgroup_file(&PathBuf::from(format!("/proc/{pid}/cgroup")))
}

pub fn cgroup_file(path: &Path) -> Result<Option<PathBuf>> {
    let text = match read_text(path) { Ok(s) => s, Err(e) if e.is_os() => return Ok(None), Err(e) => return Err(e) };
    let line = text.lines().find(|line| line.starts_with("0::"));
    Ok(line.map(|line| PathBuf::from(crate::exports::paths::path_str(&format!("/sys/fs/cgroup{}", line[3..].trim())))))
}

pub(crate) fn pid_overflow() -> Error {
    Error::Fault(crate::exports::errors::Fault::Overflow, "process id does not fit in a C int".into())
}

pub(crate) fn c_pid(pid: i64) -> Result<libc::pid_t> {
    pid.try_into().map_err(|_| pid_overflow())
}

/// Signal ``pid`` only while it is a member
/// of the cgroup ``group``: opened by PID descriptor first, so a PID reused after the
/// group listed it is caught by the membership check and never signalled. False when it
/// is gone or not a member. Refuses (ControlError) pid 0, 1, a negative one and our own.
pub fn signal_member(pid: i64, group: &Path, signum: i32) -> Result<bool> {
    if !valid_pid(pid) {
        return Err(refuse_signal("pid", &pid.to_string()));
    }
    let gone = |error: Error| if error.errno() == Some(libc::ESRCH) { Ok(false) } else { Err(error) };
    let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, c_pid(pid)?, 0) } as i32;
    if descriptor < 0 {
        return gone(Error::last_os(None));
    }
    let outcome = (|| {
        if cgroup_of(pid)?.as_deref() != Some(paths::path(group).as_path()) {
            return Ok(false);
        }
        if unsafe { libc::syscall(libc::SYS_pidfd_send_signal, descriptor, signum, std::ptr::null::<libc::siginfo_t>(), 0) } < 0 {
            return gone(Error::last_os(None));
        }
        Ok(true)
    })();
    crate::exports::errors::finally(outcome, close_fd(descriptor))
}

/// The fleet's NFS server address, on its gateway
/// device: the group gateways are 10.<slot>.<1..254>.1, so 10.<slot>.0.1 is never one of
/// them.
pub fn nfs_address(slot: u32) -> String {
    format!("10.{slot}.0.1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};

    #[test]
    fn failed_stage_sync_leaves_the_previous_file_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        fs::write(&path, b"before").unwrap();
        let error = atomic_write(&path, b"after", |_| Err(std::io::Error::from_raw_os_error(libc::EIO)))
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert_eq!(fs::read(&path).unwrap(), b"before");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        atomic_write(&path, b"after", File::sync_all).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"after");
    }
}
