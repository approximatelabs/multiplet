//! Standard output, standard error and standard input as the commands use them.
use crate::*;
use std::io::{BufRead, IsTerminal, Read, Write};

/// Write `data` to standard error (`err`) or output. On a terminal, unless `raw`, text that
/// could drive the terminal is escaped (`printable`).
pub fn write(err: bool, data: &[u8], raw: bool) -> Result<()> {
    let tty = if err {
        std::io::stderr().is_terminal()
    } else {
        std::io::stdout().is_terminal()
    };
    let escaped;
    let data = if tty && !raw {
        escaped = data.utf8_chunks().fold(Vec::new(), |mut out, chunk| {
            out.extend(printable(chunk.valid()).bytes());
            out.extend_from_slice(chunk.invalid());
            out
        });
        &escaped
    } else {
        data
    };
    if err {
        std::io::stderr().lock().write_all(data)?
    } else {
        let mut out = std::io::stdout().lock();
        out.write_all(data)?;
        out.flush()?
    }
    Ok(())
}
/// A line (or all) of standard input as bytes; on a terminal, a line read without echo.
pub fn input(prompt: &str, line: bool) -> Result<Vec<u8>> {
    let mut input = Vec::new();
    if std::io::stdin().is_terminal() {
        return password(prompt).map(String::into_bytes);
    }
    if line {
        std::io::stdin().lock().read_until(b'\n', &mut input)?;
    } else {
        std::io::stdin().lock().read_to_end(&mut input)?;
    }
    Ok(input)
}
// Agent-controlled log lines, replies and names must not drive the terminal.
pub fn printable(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c as u32 {
            0..=8 | 11..=31 | 127..=159 | 0x61c | 0x200e..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            _ => out.push(c),
        }
    }
    out
}
fn password(prompt: &str) -> Result<String> {
    use std::os::{
        fd::{AsFd, AsRawFd},
        unix::fs::OpenOptionsExt,
    };
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty");
    let (input, mut stream): (std::fs::File, Box<dyn Write>) = match tty {
        Ok(tty) => (tty.try_clone()?, Box::new(tty)),
        Err(_) => (
            std::io::stdin().as_fd().try_clone_to_owned()?.into(),
            Box::new(std::io::stderr()),
        ),
    };
    let fd = input.as_raw_fd();
    let mut orig = std::mem::MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(fd, orig.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let orig = unsafe { orig.assume_init() };
    // Keep the interrupt pending until echo is restored. The tty and the
    // pending-signal descriptor can both wake the prompt without polling.
    let mut sigset = unsafe { std::mem::zeroed() };
    let mut old_mask = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut sigset);
        libc::sigaddset(&mut sigset, libc::SIGINT);
    }
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &sigset, &mut old_mask) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc).into());
    }
    struct SignalMask(libc::sigset_t);
    impl Drop for SignalMask {
        fn drop(&mut self) {
            unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut());
            }
        }
    }
    let _mask = SignalMask(old_mask);
    let signal_fd = unsafe { libc::signalfd(-1, &sigset, libc::SFD_CLOEXEC) };
    if signal_fd == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    use std::os::fd::{FromRawFd, OwnedFd};
    let signal_fd = unsafe { OwnedFd::from_raw_fd(signal_fd) };
    let mut mode = orig;
    mode.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &mode) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let read = (|| -> Result<String> {
        stream.write_all(prompt.as_bytes())?;
        stream.flush()?;
        let mut fds = [fd, signal_fd.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        loop {
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } >= 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
        if fds[1].revents != 0 {
            return Err(Error::new("SignalInterrupt", ""));
        }
        let mut line = String::new();
        if std::io::BufReader::new(&input).read_line(&mut line)? == 0 {
            return Err(Error::new("UnexpectedEof", ""));
        }
        if line.ends_with('\n') {
            line.pop();
        }
        Ok(line)
    })();
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &orig) } != 0 {
        let error = std::io::Error::last_os_error();
        let errno = error.raw_os_error().unwrap_or(0);
        let message = error.to_string();
        let reason = message.split(" (os error ").next().unwrap_or(&message);
        return Err(Error::new(
            "termios.error",
            format!("({errno}, {reason:?})"),
        ));
    }
    stream.flush()?;
    let line = read?;
    stream.write_all(b"\n")?;
    Ok(line)
}
pub fn line(err: bool, text: impl AsRef<str>) -> Result<()> {
    let tty = if err { std::io::stderr().is_terminal() } else { std::io::stdout().is_terminal() };
    let escaped;
    let text = if tty { escaped = printable(text.as_ref()); &escaped } else { text.as_ref() };
    if err {
        writeln!(std::io::stderr().lock(), "{text}")?;
    } else {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{text}")?;
        out.flush()?;
    }
    Ok(())
}
pub fn progress(text: &str) -> Result<()> {
    line(true, &format!("multiplet: {text}"))
}
