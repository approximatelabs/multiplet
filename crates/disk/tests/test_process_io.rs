use multiplet_disk::errors::Error;
use multiplet_disk::system::{run, RunOptions};
use std::io::{Seek, Write};
use std::os::fd::AsRawFd;

#[test]
fn run_captures_output_respects_limits_and_enforces_timeouts() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(tmp.path()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c"blocked".as_ptr(), 0o600) }, 0);

    let mut stdin = tempfile::tempfile().unwrap();
    stdin.write_all(b"inherited").unwrap();
    let saved = unsafe { libc::dup(0) };

    let reset_stdin = |stdin: &mut std::fs::File| {
        stdin.rewind().unwrap();
        assert_eq!(unsafe { libc::dup2(stdin.as_raw_fd(), 0) }, 0);
    };

    reset_stdin(&mut stdin);
    assert_eq!(
        run(&["/bin/sh".into(), "-c".into(), "cat".into()], &RunOptions::timeout(10.0)).unwrap(),
        "inherited"
    );

    reset_stdin(&mut stdin);
    assert_eq!(
        run(
            &["/bin/sh".into(), "-c".into(), "printf 'a\\r\\nb\\r'".into()],
            &RunOptions { timeout: 10.0, limit: Some(8), ..Default::default() }
        )
        .unwrap(),
        "a\r\nb\r"
    );

    // Invalid UTF-8 stdout fails decoding.
    assert!(run(&["/bin/sh".into(), "-c".into(), "printf '\\377'".into()], &RunOptions::timeout(10.0)).is_err());

    // Bounded timeout captures partial output up to the limit and kills the child.
    let err = run(
        &["/bin/sh".into(), "-c".into(), "printf 'abc'; read x <blocked".into()],
        &RunOptions { timeout: 0.2, limit: Some(2), ..Default::default() },
    )
    .unwrap_err();
    match err {
        Error::Timeout { stdout, .. } => assert_eq!(stdout.as_deref(), Some(b"ab".as_slice())),
        other => panic!("expected Timeout, got {other:?}"),
    }

    // Works even when SIGCHLD is ignored by the caller.
    let old = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    let res = run(&["/bin/false".into()], &RunOptions::timeout(2.0));
    unsafe { libc::signal(libc::SIGCHLD, old) };
    assert!(res.is_ok());

    unsafe {
        libc::dup2(saved, 0);
        libc::close(saved);
    }
    std::env::set_current_dir(cwd).unwrap();
}
