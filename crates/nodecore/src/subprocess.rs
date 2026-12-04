//! Child processes with bounded I/O and explicit descriptor inheritance.
//! Read both output pipes while writing stdin. A descendant may keep a pipe
//! open after the child exits, so the same deadline covers all three.
use kernel::{Error, Kind, Result};
use std::{
    ffi::{CString, OsStr, OsString},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
}

pub(crate) fn spawn(
    argv: &[OsString],
    streams: [Stdio; 3],
    slot: Option<RawFd>,
    new_session: bool,
) -> Result<Child> {
    let program = argv
        .first()
        .ok_or_else(|| Error::invalid("an empty command"))?;
    let cstr = |s: &OsStr| {
        CString::new(s.as_bytes())
            .map_err(|_| Error::invalid("a command argument holds a NUL byte"))
    };
    let args = argv.iter().map(|s| cstr(s)).collect::<Result<Vec<_>>>()?;
    let pointers = args
        .iter()
        .map(|s| s.as_ptr() as usize)
        .chain([0])
        .collect::<Vec<_>>();
    let search = if program.as_bytes().contains(&b'/') {
        vec![PathBuf::from(program)]
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into()))
            .map(|d| d.join(program))
            .collect()
    };
    let paths = search
        .iter()
        .map(|p| cstr(p.as_os_str()))
        .collect::<Result<Vec<_>>>()?;
    let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) } as RawFd;
    let [input, output, errors] = streams;
    let mut command = Command::new(program);
    command
        .args(&argv[1..])
        .stdin(input)
        .stdout(output)
        .stderr(errors);
    // Only async-signal-safe calls between fork and exec. CLOEXEC keeps Rust's
    // exec-error pipe usable if exec fails. Use execv so a malformed executable
    // cannot fall back to a shell, and restore default child signal dispositions.
    unsafe {
        command.pre_exec(move || {
            let _keep_args = &args;
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                for fd in 3..max_fd {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            if let Some(fd) = slot {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if new_session && libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut first = None;
            let mut last = libc::ENOENT;
            for path in &paths {
                libc::execv(path.as_ptr(), pointers.as_ptr().cast());
                last = std::io::Error::last_os_error().raw_os_error().unwrap();
                if !matches!(last, libc::ENOENT | libc::ENOTDIR) {
                    first.get_or_insert(last);
                }
            }
            Err(std::io::Error::from_raw_os_error(first.unwrap_or(last)))
        });
    }
    command
        .spawn()
        .map_err(|e| Error::os(&e, Some(Path::new(program))))
}

pub(crate) fn capture(argv: &[OsString]) -> Result<Child> {
    spawn(
        argv,
        [Stdio::inherit(), Stdio::piped(), Stdio::piped()],
        None,
        false,
    )
}

fn expired(argv: &[OsString], timeout: Option<Duration>) -> Error {
    Error::new(
        Kind::Timeout,
        format!(
            "{argv:?} timed out after {} seconds",
            timeout.unwrap_or_default().as_secs_f64()
        ),
    )
}

fn millis(remaining: Option<Duration>) -> i32 {
    remaining.map_or(-1, |d| d.as_millis().max(1).min(i32::MAX as u128) as i32)
}

fn communicate(
    child: &mut Child,
    argv: &[OsString],
    mut input: &[u8],
    timeout: Option<Duration>,
) -> Result<Output> {
    let start = Instant::now();
    let remaining = || timeout.map(|d| d.saturating_sub(start.elapsed()));
    let mut stdout = Vec::new();
    if input.is_empty() {
        child.stdin.take();
    }
    let io = |e: std::io::Error| Error::os(&e, None);
    while child.stdin.is_some() || child.stdout.is_some() {
        let left = remaining();
        if left.is_some_and(|t| t.is_zero()) {
            return Err(expired(argv, timeout));
        }
        let pollfd = |fd: Option<RawFd>, events| libc::pollfd {
            fd: fd.unwrap_or(-1),
            events,
            revents: 0,
        };
        let mut fds = [
            pollfd(child.stdin.as_ref().map(AsRawFd::as_raw_fd), libc::POLLOUT),
            pollfd(child.stdout.as_ref().map(AsRawFd::as_raw_fd), libc::POLLIN),
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, millis(left)) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(io(e));
        }
        if remaining().is_some_and(|t| t.is_zero()) {
            return Err(expired(argv, timeout));
        }
        if fds[0].revents != 0 {
            let end = input.len().min(libc::PIPE_BUF);
            match child.stdin.as_mut().unwrap().write(&input[..end]) {
                Ok(n) => input = &input[n..],
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => input = &[],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
                Err(e) => return Err(io(e)),
            }
            if input.is_empty() {
                child.stdin.take();
            }
        }
        if fds[1].revents != 0 {
            let mut buf = [0u8; 32768];
            let count = match child.stdout.as_mut().unwrap().read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => r.map_err(io)?,
            };
            stdout.extend_from_slice(&buf[..count]);
            if count == 0 {
                child.stdout.take();
            }
        }
    }
    let code = match remaining() {
        None => crate::vm_exec::returncode(child.wait().map_err(io)?),
        Some(left) => crate::vm_exec::wait_bounded(child, left.as_secs_f64())?
            .ok_or_else(|| expired(argv, timeout))?,
    };
    Ok(Output { code, stdout })
}
pub(crate) fn run(
    argv: &[OsString],
    input: &[u8],
    timeout: Option<Duration>,
    slot: Option<RawFd>,
) -> Result<Output> {
    let mut child = spawn(
        argv,
        [Stdio::piped(), Stdio::piped(), Stdio::null()],
        slot,
        false,
    )?;
    let result = communicate(&mut child, argv, input, timeout);
    if result.is_err() {
        let killed = child.kill();
        child.stdin.take();
        child.stdout.take();
        let waited = child.wait();
        if let Err(e) = killed {
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(Error::os(&e, None));
            }
        }
        waited.map_err(|e| Error::os(&e, None))?;
    }
    result
}
