//! A prepared base's stale `setup.rc` cannot complete a new native build.

use driver::driver::{run_setup, SETUP_DEADLINE_S};
use std::cell::{Cell, RefCell};

#[test]
fn test_old_success_is_removed_before_new_script_launch() {
    let rc: RefCell<Option<&str>> = RefCell::new(Some("0"));
    let polls = Cell::new(0);
    let ssh = |command: &str, _timeout: i64| -> driver::Result<String> {
        if command.contains("setsid") {
            if command.contains("rm -f /var/tmp/multiplet-setup/setup.rc") {
                *rc.borrow_mut() = None;
            }
            return Ok(String::new());
        }
        if command.starts_with("cat ") {
            polls.set(polls.get() + 1);
            if rc.borrow().is_none() {
                *rc.borrow_mut() = Some("7");
                return Ok("RUNNING".to_owned());
            }
            return Ok(rc.borrow().unwrap().to_owned());
        }
        Ok("new setup actually failed".to_owned())
    };
    // Run with default deadline and poll interval against the real monotonic clock.
    let clock = || {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
    };
    let (code, log) = run_setup(&ssh, "exit 7", &|| Ok(true), SETUP_DEADLINE_S as f64, multiplet_config::Config::default().driver.setup_poll_s, &clock, &|_| ()).unwrap();
    assert_eq!(code, 7);
    assert_eq!(polls.get(), 2);
    assert_eq!(log, "new setup actually failed");
}

/// The exact commands the build VM is sent (launch, polls, log read), and the exact error
/// when the script outlives its deadline (its log's last 40 lines, carriage returns too).
#[test]
fn test_the_commands_sent_and_the_deadline_error_are_pinned() {
    let sent = RefCell::new(Vec::<(String, i64)>::new());
    let answers = RefCell::new(vec!["RUNNING", "\n0\n"].into_iter());
    let ssh = |command: &str, timeout: i64| -> driver::Result<String> {
        sent.borrow_mut().push((command.to_owned(), timeout));
        if command.starts_with("cat ") {
            return Ok(answers.borrow_mut().next().unwrap().to_owned());
        }
        Ok("built\r\n".to_owned())
    };
    let now = Cell::new(0.0);
    let clock = || { now.set(now.get() + 1.0); now.get() };
    let (code, log) = run_setup(&ssh, "apt-get install -y 'x' \"$Y\"\nexit 0", &|| Ok(true), 100.0, 2.5, &clock, &|_| ()).unwrap();
    assert_eq!((code, log), (0, "built\r\n".to_owned()));
    assert_eq!(sent.into_inner(), vec![
        ("set -e\nmkdir -p /var/tmp/multiplet-setup\nsudo -n rm -f /var/tmp/multiplet-setup/setup.rc /var/tmp/multiplet-setup/setup.log\ncat > /var/tmp/multiplet-setup/setup.sh <<'MULTIPLET_SETUP_SCRIPT'\napt-get install -y 'x' \"$Y\"\nexit 0\nMULTIPLET_SETUP_SCRIPT\nsudo -n setsid bash -c 'bash -e /var/tmp/multiplet-setup/setup.sh > /var/tmp/multiplet-setup/setup.log 2>&1; echo $? > /var/tmp/multiplet-setup/setup.rc' < /dev/null > /dev/null 2>&1 &\n".to_owned(), 60),
        ("cat /var/tmp/multiplet-setup/setup.rc 2>/dev/null || echo RUNNING".to_owned(), 30),
        ("cat /var/tmp/multiplet-setup/setup.rc 2>/dev/null || echo RUNNING".to_owned(), 30),
        ("tail -c 8000000 /var/tmp/multiplet-setup/setup.log".to_owned(), 120),
    ]);
    let long: String = (0..50).map(|i| format!("line {i}\r")).collect::<String>() + "  last\n";
    let ssh = |command: &str, _: i64| -> driver::Result<String> {
        Ok(if command.starts_with("cat ") { "RUNNING".to_owned() } else if command.starts_with("tail ") { long.clone() } else { String::new() })
    };
    let now = Cell::new(0.0);
    let clock = || { now.set(now.get() + 1.0); now.get() };
    let error = run_setup(&ssh, "sleep 9", &|| Ok(true), 3.0, 1.0, &clock, &|_| ()).unwrap_err();
    let tail: Vec<String> = (10..50).map(|i| format!("line {i}")).collect();
    assert_eq!(error.to_string(), format!("setup.sh still running after 3 s; last output:\n{}\n  last", tail[1..].join("\n")));
}

#[test]
fn setup_ignores_launch_output_and_returns_the_transcript_unchanged() {
    let ssh = |command: &str, _| Ok(if command.starts_with("cat ") { "0".to_owned() } else { "raw transcript".to_owned() });
    let (rc, log) = run_setup(&ssh, "", &|| Ok(true), 0.5, 0., &|| 0., &|_| ()).unwrap();
    assert_eq!(rc, 0);
    assert_eq!(log, "raw transcript");
}
