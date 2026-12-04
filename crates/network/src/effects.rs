//! Running the host's tools and starting processes: plain functions, no seam.

use crate::error::{Error, Result};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Options of a host command. None means the caller did not pass that option.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunOpts {
    pub timeout: Option<f64>,
    pub input: Option<String>,
    pub check: Option<bool>,
}

impl RunOpts {
    pub fn new() -> RunOpts {
        RunOpts::default()
    }
    pub fn timeout(mut self, seconds: f64) -> RunOpts {
        self.timeout = Some(seconds);
        self
    }
    pub fn timeout_seconds(mut self, seconds: i32) -> RunOpts {
        self.timeout = Some(f64::from(seconds));
        self
    }
    pub fn input(mut self, text: impl Into<String>) -> RunOpts {
        self.input = Some(text.into());
        self
    }
    pub fn check(mut self, check: bool) -> RunOpts {
        self.check = Some(check);
        self
    }
    /// `check`, true unless set.
    pub fn checked(&self) -> bool {
        self.check.unwrap_or(true)
    }
    /// `timeout`, 60 s unless set.
    pub fn seconds(&self) -> f64 {
        self.timeout.unwrap_or(60.0)
    }
}

/// Teardown progress: a stage name and integer counters.
pub type Progress<'a> = &'a (dyn Fn(&str, &[(&str, i64)]) -> Result<()> + Sync);

/// `argv` started in the cgroup `group` through the cgroup launcher program (it enters the
/// group and then executes the rest); with no group, `argv` as it is.
pub fn in_group(launcher: &Path, group: Option<&OsStr>, argv: Vec<OsString>) -> Vec<OsString> {
    match group {
        None => argv,
        Some(group) => [launcher.as_os_str().to_owned(), group.to_owned()].into_iter().chain(argv).collect(),
    }
}

/// An exclusive flock on the file (created with its directory), held until the file is
/// closed (`files::close_file`) or dropped.
pub fn lock(path: &Path) -> Result<std::fs::File> {
    let path = crate::files::lexical_path(path);
    if let Some(parent) = path.parent() {
        crate::files::mkdir_parents(parent)?;
    }
    let file = open_append(&path)?;
    if let Err(e) = crate::files::retry_eintr(|| file.lock()) {
        return crate::error::finish(Err(Error::from_io(&e, None)), crate::files::close_file(file));
    }
    Ok(file)
}

fn control_command_error(message: std::ffi::OsString) -> Error {
    Error::control(message.to_string_lossy())
}

fn tail_chars(text: &str, count: usize) -> &str {
    let total = text.chars().count();
    if total <= count {
        return text;
    }
    let skip = total - count;
    let index = text.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(text.len());
    &text[index..]
}

// Mark inherited descriptors close-on-exec. Keeping the descriptors open until
// exec also preserves std's child-to-parent spawn error channel.
fn validate_args<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Result<()> {
    if args.iter().any(|s| s.as_ref().as_encoded_bytes().contains(&0)) {
        return Err(Error::Value("embedded null byte".into()));
    }
    Ok(())
}

fn close_fds(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    let maxfd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(256, i32::MAX as _) as i32;
    unsafe {
        command.pre_exec(move || {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
                // Older Linux kernels lack CLOSE_RANGE_CLOEXEC. Preserve the
                // spawn error pipe while marking every open descriptor.
                for fd in 3..maxfd {
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                        && std::io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                }
            }
            Ok(())
        });
    }
}

fn wait_status(result: std::io::Result<std::process::ExitStatus>) -> std::io::Result<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt;
    match result {
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Ok(std::process::ExitStatus::from_raw(0)),
        other => other,
    }
}

fn poll_child(child: &mut std::process::Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    child.try_wait().transpose().map(wait_status).transpose()
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

/// The tool's stdout. When `check` is set and it exits non-zero, a control error:
/// `"<argv0> failed (<code>): <stderr[-1500:]> <stdout[-500:]>"`. The child is killed when
/// the timeout expires; a timeout is not a control error.
pub fn run(argv: &[String], opts: &RunOpts) -> Result<String> {
    run_os(&argv.iter().map(OsString::from).collect::<Vec<_>>(), opts)
}

pub fn run_os(argv: &[OsString], opts: &RunOpts) -> Result<String> {
    validate_args(argv)?;
    let program = argv.first().ok_or_else(|| Error::Index("command argv is empty".into()))?;
    let mut command = Command::new(program);
    command.args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.stdin(if opts.input.is_some() { Stdio::piped() } else { Stdio::inherit() });
    prepare_exec(&mut command, argv, &std::env::vars_os().collect::<Vec<_>>(), false)?;
    reap_children();
    let mut child = command.spawn().map_err(|e| Error::from_io(&e, Some(Path::new(program))))?;
    let (status, stdout, stderr) = match communicate(&mut child, argv, opts) {
        Ok(done) => done,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    let stdout = crate::files::decode_text(&stdout)?;
    let stderr = crate::files::decode_text(&stderr)?;
    let code = exit_code(status);
    if opts.checked() && code != 0 {
        let mut message = program.clone();
        message.push(format!(" failed ({}): {} {}", code, tail_chars(&stderr, 1500), tail_chars(&stdout, 500)));
        return Err(control_command_error(message));
    }
    Ok(stdout)
}

fn timeout_error(argv: &[OsString], opts: &RunOpts, out: Vec<u8>, err: Vec<u8>) -> Error {
    let seconds = opts.seconds();
    Error::Timeout {
        message: format!(
            "Command '{}' timed out after {} seconds",
            format!("[{}]", argv.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>().join(", ")),
            seconds
        ),
        output: (!out.is_empty()).then_some(out),
        stderr: (!err.is_empty()).then_some(err),
    }
}
/// Multiplex the child's stdout and stderr. A child exiting does not deliver
/// EOF while any descendant still holds a writer.
fn communicate(
    child: &mut std::process::Child,
    argv: &[OsString],
    opts: &RunOpts,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    use std::os::fd::AsRawFd;
    let start = Instant::now();
    let mut input = opts.input.as_deref().unwrap_or("").as_bytes();
    let mut stdin = child.stdin.take().filter(|_| !input.is_empty());
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let failed = |e: std::io::Error| Error::from_io(&e, None);
    while stdin.is_some() || stdout.is_some() || stderr.is_some() {
        let remaining = opts.seconds() - start.elapsed().as_secs_f64();
        if remaining <= 0.0 {
            return Err(timeout_error(argv, opts, out, err));
        }
        let descriptor = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut fds = [
            descriptor(stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd), libc::POLLOUT),
            descriptor(stdout.as_ref().map_or(-1, AsRawFd::as_raw_fd), libc::POLLIN),
            descriptor(stderr.as_ref().map_or(-1, AsRawFd::as_raw_fd), libc::POLLIN),
        ];
        let timeout = (1000.0 * remaining).ceil() as i32;
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(failed(e));
        }
        if start.elapsed().as_secs_f64() > opts.seconds() {
            return Err(timeout_error(argv, opts, out, err));
        }
        if fds[0].revents != 0 {
            let n = input.len().min(libc::PIPE_BUF);
            match stdin.as_mut().unwrap().write(&input[..n]) {
                Ok(n) => input = &input[n..],
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => input = &[],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
                Err(e) => return Err(failed(e)),
            }
            if input.is_empty() {
                stdin.take();
            }
        }
        if fds[1].revents != 0 {
            read_chunk(&mut stdout, &mut out)?;
        }
        if fds[2].revents != 0 {
            read_chunk(&mut stderr, &mut err)?;
        }
    }
    // Poll waitpid(WNOHANG) with exponential backoff until the timeout.
    let mut delay = 0.0005_f64;
    loop {
        if let Some(status) = poll_child(child).map_err(failed)? {
            return Ok((status, out, err));
        }
        let remaining = opts.seconds() - start.elapsed().as_secs_f64();
        if remaining <= 0.0 {
            return Err(timeout_error(argv, opts, out, err));
        }
        delay = (delay * 2.0).min(0.05).min(remaining);
        std::thread::sleep(Duration::from_secs_f64(delay));
    }
}

fn read_chunk<R: Read>(stream: &mut Option<R>, data: &mut Vec<u8>) -> Result<()> {
    let mut buffer = [0; 32768];
    match stream.as_mut().unwrap().read(&mut buffer) {
        Ok(0) => { stream.take(); }
        Ok(n) => data.extend_from_slice(&buffer[..n]),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
        Err(e) => return Err(Error::from_io(&e, None)),
    }
    Ok(())
}

/// Exit code of a short probe. Stdout and stderr are discarded.
pub fn probe(argv: &[String]) -> Result<i32> {
    validate_args(argv)?;
    let program = argv.first().ok_or_else(|| Error::Index("command argv is empty".into()))?;
    reap_children();
    let mut command = Command::new(program);
    prepare_exec(&mut command, argv, &std::env::vars_os().collect::<Vec<_>>(), false)?;
    let child = command
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|e| Error::from_io(&e, Some(Path::new(program))))?;
    wait_status(child.wait_with_output().map(|o| o.status)).map(exit_code).map_err(|e| Error::from_io(&e, None))
}

/// Normalize a DNS name while leaving numeric IPv6 socket addresses intact.
pub fn idna_host(host: &str) -> Result<String> {
    if host.split('%').next().is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
        && !host.contains('\0')
    {
        return Ok(host.to_owned());
    }
    idna::domain_to_ascii_cow(host.as_bytes(), idna::AsciiDenyList::URL)
        .map(|name| name.into_owned())
        .map_err(|_| Error::UnicodeEncode(format!("Invalid hostname {host:?}")))
}

pub fn getaddrinfo(host: Option<&str>, port: Option<i64>, stream: bool) -> Result<Vec<String>> {
    resolve(host, port, stream, libc::AF_UNSPEC)
}

fn resolve(host: Option<&str>, port: Option<i64>, stream: bool, family: i32) -> Result<Vec<String>> {
    use std::ffi::{CStr, CString};
    let host = host
        .map(idna_host)
        .transpose()?
        .map(CString::new)
        .transpose()
        .map_err(|_| Error::Value("Hostname contains NUL".into()))?;
    let service = port.map(|p| CString::new(p.to_string()).unwrap());
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = family;
    hints.ai_socktype = if stream { libc::SOCK_STREAM } else { 0 };
    let mut first = std::ptr::null_mut();
    let rc = unsafe {
        libc::getaddrinfo(
            host.as_ref().map_or(std::ptr::null(), |h| h.as_ptr()),
            service.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            &hints,
            &mut first,
        )
    };
    if rc != 0 {
        if rc == libc::EAI_SYSTEM {
            return Err(Error::from_io(&std::io::Error::last_os_error(), None));
        }
        let text = unsafe { CStr::from_ptr(libc::gai_strerror(rc)) }.to_string_lossy();
        return Err(Error::Gai(format!("[Errno {rc}] {text}")));
    }
    let mut result = Vec::new();
    let mut cursor = first;
    while let Some(info) = unsafe { cursor.as_ref() } {
        // The numeric host only. An IPv6 zone is absent from the address string.
        match info.ai_family {
            libc::AF_INET => {
                let addr = unsafe { &*info.ai_addr.cast::<libc::sockaddr_in>() };
                result.push(std::net::Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()).to_string());
            }
            libc::AF_INET6 => {
                let addr = unsafe { &*info.ai_addr.cast::<libc::sockaddr_in6>() };
                let mut numeric = [0 as libc::c_char; 64];
                // Drop the zone so the address string is the numeric host only.
                let mut addr = *addr;
                addr.sin6_scope_id = 0;
                let rc = unsafe {
                    libc::getnameinfo(
                        (&addr as *const libc::sockaddr_in6).cast(),
                        info.ai_addrlen,
                        numeric.as_mut_ptr(),
                        numeric.len() as _,
                        std::ptr::null_mut(),
                        0,
                        libc::NI_NUMERICHOST,
                    )
                };
                if rc != 0 {
                    unsafe {
                        libc::freeaddrinfo(first);
                    }
                    return Err(Error::Gai(format!(
                        "[Errno {rc}] {}",
                        unsafe { CStr::from_ptr(libc::gai_strerror(rc)) }.to_string_lossy()
                    )));
                }
                result.push(
                    unsafe { CStr::from_ptr(numeric.as_ptr()) }
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            _ => (),
        }
        cursor = info.ai_next;
    }
    unsafe { libc::freeaddrinfo(first) };
    Ok(result)
}

pub fn getpwnam(name: &str) -> Option<(u32, u32)> {
    let name = std::ffi::CString::new(name).ok()?;
    passwd_lookup(|buffer| {
        let mut record: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // All pointers, including the caller-owned scratch buffer, live for the call.
        let rc = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &mut record,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if rc != 0 {
            Err(rc)
        } else {
            Ok((!found.is_null()).then_some((record.pw_uid, record.pw_gid)))
        }
    })
}

pub fn getpwuid(uid: u32) -> Option<(u32, u32)> {
    passwd_lookup(|buffer| {
        let mut record: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // The passwd record and scratch buffer stay live through the lookup.
        let rc = unsafe {
            libc::getpwuid_r(uid, &mut record, buffer.as_mut_ptr().cast(), buffer.len(), &mut found)
        };
        if rc != 0 {
            Err(rc)
        } else {
            Ok((!found.is_null()).then_some((record.pw_uid, record.pw_gid)))
        }
    })
}

fn passwd_lookup(
    mut lookup: impl FnMut(&mut [u8]) -> std::result::Result<Option<(u32, u32)>, i32>,
) -> Option<(u32, u32)> {
    let suggested = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buffer = vec![0; usize::try_from(suggested).ok().filter(|&n| n > 0).unwrap_or(1024)];
    loop {
        match lookup(&mut buffer) {
            Ok(record) => return record,
            Err(libc::ERANGE) => buffer.resize(buffer.len().checked_mul(2)?, 0),
            Err(_) => return None,
        }
    }
}

// Running handles dropped by callers are kept until the next command reaps them. This never
// waits for a live proxy.
static ACTIVE: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

fn reap_children() {
    ACTIVE.lock().unwrap().retain_mut(|child| matches!(child.try_wait(), Ok(None)));
}

/// A started process.
pub struct Child(Option<std::process::Child>);

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if matches!(child.try_wait(), Ok(None)) {
                ACTIVE.lock().unwrap().push(child);
            }
        }
    }
}

impl Child {
    pub fn pid(&self) -> i64 {
        self.0.as_ref().unwrap().id() as i64
    }
    /// The exit code once the process has exited.
    pub fn poll(&mut self) -> Option<i32> {
        match self.0.as_mut().unwrap().try_wait() {
            Ok(status) => status.map(exit_code),
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Some(0),
            Err(_) => None,
        }
    }
}

pub fn open_log(path: &Path) -> Result<std::fs::File> {
    open_append(path)
}

fn open_append(path: &Path) -> Result<std::fs::File> {
    let file = std::fs::OpenOptions::new().append(true).create(true).open(path).map_err(|e| Error::from_io(&e, Some(path)))?;
    use std::os::fd::AsRawFd;
    let file = crate::files::checked_file(file, path)?;
    // Seek to EOF on open even with O_APPEND. Pipes may reject positioning
    // with ESPIPE and still accept writes.
    if unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_END) } < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESPIPE) {
            return crate::error::finish(Err(Error::from_io(&error, None)), crate::files::close_file(file));
        }
    }
    Ok(file)
}

/// Own the NUL-terminated byte strings and their pointer table for execve.
struct ExecStrings {
    _storage: Vec<std::ffi::CString>,
    pointers: Vec<*const libc::c_char>,
}
// Pointers refer to immutable, owned CString allocations. Moving the table
// into the pre_exec callback preserves their addresses.
unsafe impl Send for ExecStrings {}
unsafe impl Sync for ExecStrings {}
impl ExecStrings {
    fn new(strings: impl IntoIterator<Item = OsString>) -> Result<Self> {
        use std::os::unix::ffi::OsStringExt;
        let storage = strings
            .into_iter()
            .map(|s| std::ffi::CString::new(s.into_vec()).map_err(|_| Error::Value("embedded null byte".into())))
            .collect::<Result<Vec<_>>>()?;
        let pointers = storage.iter().map(|s| s.as_ptr()).chain([std::ptr::null()]).collect();
        Ok(Self {
            _storage: storage,
            pointers,
        })
    }
    fn raw(&self) -> *const *const libc::c_char {
        self.pointers.as_ptr()
    }
}

fn prepare_exec<S: AsRef<std::ffi::OsStr>>(
    command: &mut Command,
    argv: &[S],
    env: &[(OsString, OsString)],
    session: bool,
) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let program = argv[0].as_ref();
    let arguments = ExecStrings::new(argv.iter().map(|s| s.as_ref().to_owned()))?;
    if env.iter().any(|(key, _)| key.as_encoded_bytes().contains(&b'=')) {
        return Err(Error::Value("illegal environment variable name".into()));
    }
    let environment = ExecStrings::new(env.iter().map(|(k, v)| {
        let mut pair = k.clone();
        pair.push("=");
        pair.push(v);
        pair
    }))?;
    let path = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_os_str())
        .unwrap_or(std::ffi::OsStr::new("/bin:/usr/bin"));
    let executables = if program.as_encoded_bytes().contains(&b'/') {
        vec![PathBuf::from(program)]
    } else {
        std::env::split_paths(path).map(|p| p.join(program)).collect()
    };
    let executables = executables
        .iter()
        .map(|p| {
            std::ffi::CString::new(p.as_os_str().as_encoded_bytes())
                .map_err(|_| Error::Value("embedded null byte".into()))
        })
        .collect::<Result<Vec<_>>>()?;
    close_fds(command);
    // Command sorts its environment. Pass the caller's order to execve.
    // Prepare all string and pointer storage before the fork.
    unsafe {
        command.pre_exec(move || {
            if session && libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            let mut first = None;
            let mut last = libc::ENOENT;
            for executable in &executables {
                libc::execve(executable.as_ptr(), arguments.raw(), environment.raw());
                last = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
                if last != libc::ENOENT && last != libc::ENOTDIR {
                    first.get_or_insert(last);
                }
            }
            Err(std::io::Error::from_raw_os_error(first.unwrap_or(last)))
        });
    }
    Ok(())
}

/// This process's environment, passed on to a process it starts.
pub fn environ() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

/// Start `argv` with stdin closed, both outputs appended to `log`, in a new session, with
/// exactly the environment `env`.
pub fn spawn<S: AsRef<OsStr>>(argv: &[S], env: &[(OsString, OsString)], log: &std::fs::File) -> Result<Child> {
    let program = argv.first().ok_or_else(|| Error::Index("command argv is empty".into()))?;
    validate_args(argv)?;
    let program = program.as_ref();
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    // Point the child's stdout and stderr at the same open log without reserving
    // two descriptors in the parent. If that log is already stdin, keep it
    // while stdin is set to null.
    let saved = if log.as_raw_fd() == 0 { Some(log.try_clone().map_err(|e| Error::from_io(&e, None))?) } else { None };
    let fd = saved.as_ref().unwrap_or(log).as_raw_fd();
    let mut command = Command::new(program);
    command.args(&argv[1..]).stdin(Stdio::null()).env_clear();
    unsafe {
        command.pre_exec(move || {
            for target in [1, 2] {
                let rc = if fd == target { libc::fcntl(target, libc::F_SETFD, 0) } else { libc::dup2(fd, target) };
                if rc < 0 { return Err(std::io::Error::last_os_error()); }
            }
            Ok(())
        });
    }
    prepare_exec(&mut command, argv, env, true)?;
    reap_children();
    let child = command.spawn().map_err(|e| Error::from_io(&e, Some(Path::new(program))))?;
    Ok(Child(Some(child)))
}

/// Probe a TCP binding with the same address reuse option as the listener.
pub fn bind_probe(address: std::net::SocketAddrV4) -> Result<()> {
    use socket2::{Domain, SockAddr, Socket, Type};
    let bind = || -> std::io::Result<()> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        socket.set_reuse_address(true)?;
        socket.bind(&SockAddr::from(address))
    };
    bind().map_err(|e| Error::from_io(&e, None))
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pipe_read_error_and_closed_input() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(libc::EIO))
            }
        }
        let err = read_chunk(&mut Some(Broken), &mut Vec::new()).unwrap_err();
        assert!(matches!(err.underlying(), crate::Error::Os { .. } | crate::Error::Gai(_)));
        let out = run(&crate::sv!["sh", "-c", "exec 0<&-; printf done"], &RunOpts::new().input("a".repeat(1048576))).unwrap();
        assert_eq!(out, "done");
    }

    #[test]
    fn nss_retries_large_account_records() {
        let ids = passwd_lookup(|buf| if buf.len() <= 65536 { Err(libc::ERANGE) } else { Ok(Some((901, 902))) });
        assert_eq!(ids, Some((901, 902)));
    }

    #[test]
    fn a_lock_on_a_directory_is_an_os_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(lock(dir.path()).unwrap_err().underlying(), crate::Error::Os { .. } | crate::Error::Gai(_)));
    }

    #[test]
    fn in_group_prefixes_the_launcher_and_the_group() {
        let argv = vec![OsString::from("prog"), OsString::from("-x")];
        assert_eq!(in_group(Path::new("/l"), None, argv.clone()), argv);
        assert_eq!(in_group(Path::new("/l"), Some(OsStr::new("g")), argv), ["/l", "g", "prog", "-x"].map(OsString::from));
    }
}
