use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Command, Stdio},
};

fn echo(tty: &File) -> bool {
    let mut mode = std::mem::MaybeUninit::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(tty.as_raw_fd(), mode.as_mut_ptr()) },
        0
    );
    unsafe { mode.assume_init().c_lflag & libc::ECHO != 0 }
}

fn ready(fd: i32, ms: i32) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, ms) > 0 }
}

#[test]
fn password_prompt_disables_and_restores_tty_echo() {
    let prompt = "Token (not echoed): ";
    for (controlling, action, want_code) in [
        (false, "line", 2),
        (false, "eof", 1),
        (true, "eof", 1),
        (true, "interrupt", 130),
        (true, "line", 2),
    ] {
        let (mut master, mut slave) = (0, 0);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let mut master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        let root = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_multiplet"));
        command
            .args(["login", "https://example.test", "--no-verify"])
            .env("MULTIPLET_CONFIG_DIR", root.path())
            .stdin(slave.try_clone().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || controlling && libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut seen = vec![0; prompt.len()];
        if controlling {
            assert!(ready(master.as_raw_fd(), 5000));
            master.read_exact(&mut seen).unwrap();
        } else {
            let err = child.stderr.as_mut().unwrap();
            assert!(ready(err.as_raw_fd(), 5000));
            err.read_exact(&mut seen).unwrap();
        }
        assert_eq!(seen, prompt.as_bytes());
        assert!(!echo(&slave), "echo must be disabled during prompt");
        match action {
            "interrupt" => assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0),
            "eof" => master.write_all(b"\x04").unwrap(),
            _ => master.write_all(b"\n").unwrap(),
        }
        let done = child.wait_with_output().unwrap();
        assert!(echo(&slave), "echo must be restored after prompt");
        let code = done
            .status
            .code()
            .unwrap_or_else(|| 128 + done.status.signal().unwrap());
        assert_eq!(code, want_code);
        assert!(done.stdout.is_empty());
    }
}
