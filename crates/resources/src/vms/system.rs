//! Process and file effects the VM lifecycle needs.
//! Durable JSON, locks, and clocks live in the kernel crate.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::vms::errors::{Error, Result};

fn universal(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Hard link. The last component of `source` is followed, matching `linkat(AT_SYMLINK_FOLLOW)`.
pub fn link(source: &Path, target: &Path) -> Result<()> {
    let (source, target) = (multiplet_kernel::fs::normalize(source), multiplet_kernel::fs::normalize(target));
    let src = std::ffi::CString::new(source.as_os_str().as_encoded_bytes()).map_err(|_| Error::invalid("embedded null byte in path"))?;
    let dst = std::ffi::CString::new(target.as_os_str().as_encoded_bytes()).map_err(|_| Error::invalid("embedded null byte in path"))?;
    if unsafe { libc::linkat(libc::AT_FDCWD, src.as_ptr(), libc::AT_FDCWD, dst.as_ptr(), libc::AT_SYMLINK_FOLLOW) } < 0 {
        return Err(Error::os(&std::io::Error::last_os_error(), Some(&source)));
    }
    Ok(())
}

fn refuse(what: &str, pid: i64) -> Error {
    Error::control(format!(
        "refusing to signal {what} {pid}: not one process this node started (pid 0, 1, negative, our own, or no start-time identity)"
    ))
}

fn fits_pid(pid: i64) -> Result<libc::pid_t> {
    libc::pid_t::try_from(pid).map_err(|_| Error::invalid(format!("pid {pid} does not fit")))
}

/// Signal the process group of a child this process started in its own session.
/// Refuses group 0, 1, a negative value, our own group, a reaped child, and a non-leader.
pub fn signal_child_group(pid: i64, returncode: Option<i32>, signum: i32) -> Result<bool> {
    let own_group = unsafe { libc::getpgrp() } as i64;
    let own_session = unsafe { libc::getsid(0) } as i64;
    if returncode.is_some() || pid <= 1 || pid == i64::from(std::process::id()) || pid == own_group || pid == own_session {
        return Err(refuse("process group", pid));
    }
    let native = fits_pid(pid)?;
    let leader = unsafe { libc::getpgid(native) };
    if leader < 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(Error::os(&error, None)) };
    }
    if i64::from(leader) != pid {
        return Err(refuse("process group", pid));
    }
    if unsafe { libc::killpg(native, signum) } != 0 {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(Error::os(&error, None)) };
    }
    Ok(true)
}

/// `n` random bytes as lowercase hex.
pub fn random_hex(n: usize) -> Result<String> {
    let mut bytes = vec![0u8; n];
    File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes)).map_err(|e| Error::os(&e, Some(Path::new("/dev/urandom"))))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn cpulist(values: &[i64]) -> String {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    sorted.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

pub fn validate_argv(argv: &[String]) -> Result<()> {
    if argv.iter().any(|arg| arg.contains('\0')) {
        Err(Error::invalid("embedded null byte"))
    } else {
        Ok(())
    }
}

/// Clipped exponential backoff shared by capture and the jail handoff.
pub fn wait_delay(previous: f64, remaining: f64) -> f64 {
    (previous * 2.0).min(0.05).min(remaining.max(0.0))
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

fn popen_status(result: std::io::Result<Option<std::process::ExitStatus>>) -> Result<Option<i32>> {
    match result {
        Ok(status) => Ok(status.map(exit_code)),
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Ok(Some(0)),
        Err(e) => Err(Error::os(&e, None)),
    }
}

fn kill_child(child: &mut Child) -> Result<()> {
    if popen_status(child.try_wait())?.is_none() {
        match child.kill() {
            Err(e) if e.raw_os_error() != Some(libc::ESRCH) => return Err(Error::os(&e, None)),
            _ => {}
        }
    }
    Ok(())
}

pub fn wait_child(child: &mut Child, timeout: Option<f64>) -> Result<Option<i32>> {
    let Some(limit) = timeout else { return popen_status(child.wait().map(Some)) };
    let start = Instant::now();
    let mut delay = 0.0005;
    loop {
        if let Some(status) = popen_status(child.try_wait())? {
            return Ok(Some(status));
        }
        let remaining = limit - start.elapsed().as_secs_f64();
        if remaining <= 0.0 {
            return Ok(None);
        }
        delay = wait_delay(delay, remaining);
        std::thread::sleep(Duration::from_secs_f64(delay));
    }
}

fn drain(mut stream: impl Read, limit: Option<usize>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let room = limit.map(|l| l.saturating_sub(out.len())).unwrap_or(n).min(n);
        out.extend_from_slice(&chunk[..room]);
    }
    out
}

fn seconds_text(seconds: f64) -> String {
    if seconds.is_finite() && seconds.fract() == 0.0 && seconds.abs() < 1e15 {
        format!("{}", seconds as i64)
    } else {
        let text = format!("{seconds}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn tail_chars(text: &str, n: usize) -> &str {
    let count = text.chars().count();
    if count <= n {
        return text;
    }
    let start = text.char_indices().nth(count - n).map(|(i, _)| i).unwrap_or(0);
    &text[start..]
}

fn text_of(bytes: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::invalid("command output is not utf-8"))?;
    Ok(universal(text))
}

/// `communicate` for a peer the node does not trust. At most `limit` bytes of each stream are kept.
/// On timeout the child is killed and the error names the command and a short tail of what arrived.
pub fn capture(mut child: Child, argv: &[String], input: Option<Vec<u8>>, timeout: Option<f64>, limit: Option<usize>) -> Result<(i32, String, String)> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin = child.stdin.take();
    let mut workers = Vec::new();
    for stream in [stdout.map(|s| Box::new(s) as Box<dyn Read + Send>), stderr.map(|s| Box::new(s) as Box<dyn Read + Send>)] {
        let (tx, rx) = mpsc::channel();
        if let Some(stream) = stream {
            std::thread::Builder::new().spawn(move || { let _ = tx.send(drain(stream, limit)); }).map_err(|e| Error::other(e.to_string()))?;
        } else {
            tx.send(Vec::new()).ok();
        }
        workers.push(rx);
    }
    if let (Some(mut stdin), Some(input)) = (stdin, input) {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            let _ = stdin.write_all(&input);
            drop(stdin);
            let _ = tx.send(Vec::new());
        }).map_err(|e| Error::other(e.to_string()))?;
        workers.push(rx);
    }
    let begun = Instant::now();
    let left = |begun: Instant| timeout.map(|t| Duration::from_secs_f64((t - begun.elapsed().as_secs_f64()).max(0.0)));
    let mut kept: Vec<Option<Vec<u8>>> = workers.iter().map(|rx| match left(begun) {
        Some(wait) => rx.recv_timeout(wait).ok(),
        None => rx.recv().ok(),
    }).collect();
    for (slot, rx) in kept.iter_mut().zip(&workers) {
        if slot.is_none() {
            *slot = rx.try_recv().ok();
        }
    }
    let code = if kept.iter().all(Option::is_some) {
        wait_child(&mut child, left(begun).map(|d| d.as_secs_f64()))?
    } else {
        None
    };
    if code.is_none() {
        kill_child(&mut child)?;
        wait_child(&mut child, None)?;
        for (slot, rx) in kept.iter_mut().zip(&workers) {
            if slot.is_none() {
                *slot = rx.recv_timeout(Duration::from_secs(5)).ok();
            }
        }
        let program = argv.first().map(String::as_str).unwrap_or("command");
        let err = String::from_utf8_lossy(kept.get(1).and_then(Option::as_deref).unwrap_or_default());
        let out = String::from_utf8_lossy(kept.first().and_then(Option::as_deref).unwrap_or_default());
        let seconds = seconds_text(timeout.unwrap_or(0.0));
        return Err(crate::vms::timed_out(format!(
            "{program} timed out after {seconds}s: {} {}",
            tail_chars(&err, 400),
            tail_chars(&out, 200)
        )));
    }
    Ok((code.unwrap_or(-1), text_of(kept.first().and_then(Option::as_deref).unwrap_or_default())?, text_of(kept.get(1).and_then(Option::as_deref).unwrap_or_default())?))
}

fn abandoned() -> &'static std::sync::Mutex<Vec<Child>> {
    static CHILDREN: std::sync::Mutex<Vec<Child>> = std::sync::Mutex::new(Vec::new());
    &CHILDREN
}

pub fn abandon(mut child: Child) {
    if let Ok(None) = child.try_wait() {
        abandoned().lock().unwrap().push(child);
    }
}

/// Close every descriptor above 2 across exec, and restore SIGPIPE and SIGXFSZ.
/// `close_range` is preferred. A lowered `RLIMIT_NOFILE` does not close descriptors already open above it.
pub fn close_fds(command: &mut Command) {
    abandoned().lock().unwrap().retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) == 0 {
                return Ok(());
            }
            close_fds_fallback()
        });
    }
}

unsafe fn close_fds_fallback() -> std::io::Result<()> {
    let dir = libc::open(c"/proc/self/fd".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
    if dir >= 0 {
        let _directory = File::from_raw_fd(dir);
        let mut data = [0u8; 4096];
        loop {
            let n = libc::syscall(libc::SYS_getdents64, dir, data.as_mut_ptr(), data.len());
            if n == 0 {
                return Ok(());
            }
            if n < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let mut offset = 0;
            while offset < n as usize {
                let record = data.as_ptr().add(offset).cast::<libc::dirent64>();
                let length = std::ptr::addr_of!((*record).d_reclen).read_unaligned();
                let name = std::ffi::CStr::from_ptr(std::ptr::addr_of!((*record).d_name).cast());
                if let Some(fd) = name.to_str().ok().and_then(|s| s.parse::<i32>().ok()) {
                    if fd >= 3 && libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                offset += usize::from(length);
            }
        }
    }
    let max = libc::sysconf(libc::_SC_OPEN_MAX);
    if max < 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in 3..max as i32 {
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn tool_output(child: &mut Child, argv: &[String], timeout: f64) -> Result<(i32, String, String)> {
    let mut output = [Vec::new(), Vec::new()];
    let mut fds = [child.stdout.as_ref().unwrap().as_raw_fd(), child.stderr.as_ref().unwrap().as_raw_fd()]
        .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let begun = Instant::now();
    let program = argv.first().map(String::as_str).unwrap_or("command");
    loop {
        let left = timeout - begun.elapsed().as_secs_f64();
        if fds.iter().all(|p| p.fd == -1) {
            let status = wait_child(child, Some(left))?.ok_or_else(|| {
                crate::vms::timed_out(format!("{program} timed out after {}s", seconds_text(timeout)))
            })?;
            return Ok((status, text_of(&output[0])?, text_of(&output[1])?));
        }
        if left <= 0.0 {
            let err = String::from_utf8_lossy(&output[1]);
            let out = String::from_utf8_lossy(&output[0]);
            return Err(crate::vms::timed_out(format!(
                "{program} timed out after {}s: {} {}",
                seconds_text(timeout),
                tail_chars(&err, 400),
                tail_chars(&out, 200)
            )));
        }
        let count = unsafe { libc::poll(fds.as_mut_ptr(), 2, (left * 1000.0).ceil() as i32) };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Error::os(&error, None));
        }
        if timeout - begun.elapsed().as_secs_f64() <= 0.0 {
            continue;
        }
        for (i, poll) in fds.iter_mut().enumerate() {
            if poll.revents == 0 {
                continue;
            }
            let mut buf = [0u8; 32768];
            let n = unsafe { libc::read(poll.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::os(&error, None));
            }
            if n == 0 {
                poll.fd = -1;
                if i == 0 { child.stdout.take(); } else { child.stderr.take(); }
            } else {
                output[i].extend_from_slice(&buf[..n as usize]);
            }
        }
    }
}

pub fn run_status(argv: &[String], timeout: f64, devnull_stdin: bool) -> Result<(i32, String, String)> {
    let program = argv.first().ok_or_else(|| Error::invalid("missing program"))?;
    validate_argv(argv)?;
    let mut command = Command::new(program);
    command.args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.stdin(if devnull_stdin { Stdio::null() } else { Stdio::inherit() });
    close_fds(&mut command);
    let mut child = command.spawn().map_err(|e| Error::os(&e, Some(Path::new(program))))?;
    let result = tool_output(&mut child, argv, timeout);
    if result.is_err() {
        kill_child(&mut child)?;
        wait_child(&mut child, None)?;
    }
    result
}

pub fn run(argv: &[String], timeout: f64) -> Result<String> {
    run_checked(argv, timeout, true)
}

pub fn run_checked(argv: &[String], timeout: f64, check: bool) -> Result<String> {
    let (code, stdout, stderr) = run_status(argv, timeout, false)?;
    if check && code != 0 {
        return Err(Error::control(format!(
            "{} failed ({code}): {} {}",
            argv.first().map(String::as_str).unwrap_or("command"),
            tail_chars(&stderr, 1500),
            tail_chars(&stdout, 500)
        )));
    }
    Ok(stdout)
}

pub fn waitpid_nohang(pid: i64) -> Result<()> {
    if pid <= 1 || pid == i64::from(std::process::id()) {
        return Err(refuse("record", pid));
    }
    let pid = fits_pid(pid)?;
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } >= 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => break,
            _ => return Err(Error::os(&error, None)),
        }
    }
    Ok(())
}

#[test]
fn child_group_refuses_own_group_reaped_and_non_leaders() {
    use std::os::unix::process::CommandExt;
    let mut joined = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
    let mut command = Command::new("cat");
    command.stdin(Stdio::piped());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        });
    }
    let mut leader = command.spawn().unwrap();
    let leader_pid = i64::from(leader.id());
    let done = Command::new("true").spawn().unwrap();
    let reaped = i64::from(done.id());
    let code = done.wait_with_output().unwrap().status.code();
    for (pid, code) in [
        (i64::from(joined.id()), None),
        (0, None),
        (1, None),
        (-1, None),
        (unsafe { libc::getpgrp() } as i64, None),
        (reaped, code),
    ] {
        let error = signal_child_group(pid, code, libc::SIGKILL).unwrap_err();
        assert_eq!(error.kind, crate::vms::errors::Kind::Control, "{error}");
        assert!(error.message.contains("refusing to signal"), "{error}");
    }
    assert!(joined.try_wait().unwrap().is_none());
    assert!(signal_child_group(leader_pid, None, libc::SIGKILL).unwrap());
    assert_eq!(wait_child(&mut leader, Some(2.)).unwrap(), Some(-9));
    assert!(joined.try_wait().unwrap().is_none());
    drop(joined.stdin.take());
    joined.wait().unwrap();
}

#[test]
fn externally_reaped_child_wait_returns_some() {
    for timeout in [None, Some(2.)] {
        let mut child = Command::new("/bin/false").spawn().unwrap();
        let pid = child.id() as i32;
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        assert_eq!(wait_child(&mut child, timeout).unwrap(), Some(0));
    }
}

/// Lexical cleanup: drop `.`, apply `..`, keep the path absolute when it was.
pub fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// `path` is `base` or a descendant, compared lexically after [`normalize`].
pub fn is_relative_to(path: &Path, base: &Path) -> bool {
    let path = normalize(path);
    let base = normalize(base);
    path.starts_with(&base)
}

/// Resolve symlinks as far as the path exists; the missing tail stays lexical.
/// A symlink loop is an invalid path. This is the check that an NFS cgroup
/// cannot be pointed outside the delegated tree.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| Error::os(&e, None))?.join(path)
    };
    enum Step {
        Component(std::ffi::OsString),
        EndLink(PathBuf),
    }
    let components = |p: &Path| {
        p.components().rev().map(|c| Step::Component(c.as_os_str().to_owned())).collect::<Vec<_>>()
    };
    let mut pending = components(&absolute);
    let mut done = PathBuf::from("/");
    let mut active = std::collections::HashSet::new();
    while let Some(step) = pending.pop() {
        let name = match step {
            Step::EndLink(link) => {
                active.remove(&link);
                continue;
            }
            Step::Component(name) => name,
        };
        if name == "/" {
            done = PathBuf::from("/");
            continue;
        }
        if name == "." {
            continue;
        }
        if name == ".." {
            done.pop();
            continue;
        }
        done.push(&name);
        if done.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(Error::invalid("embedded null byte in path"));
        }
        if let Ok(target) = std::fs::read_link(&done) {
            if !active.insert(done.clone()) {
                return Err(Error::invalid(format!("{} is a symlink loop", done.display())));
            }
            pending.push(Step::EndLink(done.clone()));
            done.pop();
            pending.extend(components(&target));
        }
    }
    Ok(done)
}

#[test]
fn fallback_closes_descriptor_above_the_lowered_limit() {
    use std::os::unix::process::CommandExt;
    let file = File::open("/dev/null").unwrap();
    let source = file.as_raw_fd();
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "test -e /proc/self/fd/4096 && echo open || echo closed"]);
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(source, 4096) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let limits = libc::rlimit { rlim_cur: 1024, rlim_max: 1024 };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limits) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            close_fds_fallback()
        });
    }
    let output = command.output().unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "closed\n");
}
