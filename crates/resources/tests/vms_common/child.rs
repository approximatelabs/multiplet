use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::Child;
use std::time::{Duration, Instant};

pub fn readable(fd: i32, deadline: Instant) {
    let mut pollfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        let ms = deadline.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0;
        let n = unsafe { libc::poll(&mut pollfd, 1, ms.ceil() as i32) };
        if n > 0 { return; }
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
        panic!("helper did not become ready before deadline");
    }
}

pub fn wait_ready(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let output = child.stdout.as_mut().unwrap();
    let mut text = Vec::new();
    while !text.windows(6).any(|s| s == b"ready\n") {
        readable(output.as_raw_fd(), deadline);
        let mut buf = [0; 256];
        let n = output.read(&mut buf).unwrap();
        assert!(n != 0, "helper ended before it was ready");
        text.extend_from_slice(&buf[..n]);
    }
}

pub fn wait_exit(child: &mut Child, seconds: u64) -> std::process::ExitStatus {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open,child.id(),0) } as i32;
    assert!(fd >= 0);
    let handle = unsafe { fs::File::from_raw_fd(fd) };
    readable(handle.as_raw_fd(), Instant::now() + Duration::from_secs(seconds));
    child.wait().unwrap()
}
