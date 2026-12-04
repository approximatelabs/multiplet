mod common;

use common::group_a::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use common::*;
use driver::errors::Result;
use driver::doc::Value;
use driver::system::{self, Kernel, RealKernel};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const SIGKILL: i32 = libc::SIGKILL;

fn getpid() -> i64 { std::process::id() as i64 }

/// `sleeper`: spawns `sleep 30`, optionally leading a new
/// session. Only the sandbox variants start one.
fn real_sleeper(new_session: bool) -> Child {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("sleep");
    command.arg("30").stdin(Stdio::null());
    if new_session {
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    command.spawn().expect("sleep")
}

/// Kills and reaps the child process on drop.
struct Cleanup(Child);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits up to 10 seconds for the child process to exit.
fn wait(child: &mut Child) -> i32 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return system::returncode(status);
        }
        assert!(std::time::Instant::now() < deadline, "the child did not exit");
        std::thread::yield_now();
    }
}

// ---- PID guards

#[test]
fn test_valid_pid() {
    let invalid = vec![Value::int(0), Value::int(1), Value::int(-1), Value::int(-2), Value::int(getpid() as i128), Value::Bool(true), serde_json::json!("5"), Value::float(5.0), Value::Null];
    for pid in &invalid {
        assert!(!system::valid_pid(&RealKernel, pid), "{}", pid.repr());
    }
    let child = Idle::new();
    assert!(system::valid_pid(&RealKernel, &Value::int(child.pid() as i128)));

}

/// A record naming init (PID 1) must never be considered alive.
#[test]
fn test_alive_needs_a_start_time_and_a_real_pid() {
    let init = system::pid_identity(1).map(|identity| identity.item("start_ticks").unwrap().clone()).unwrap_or(Value::Null);
    let records = vec![
        json(r#"{"pid": 1}"#),
        json(r#"{"pid": 0}"#),
        json(r#"{"pid": -1}"#),
        dict(vec![("pid", Value::int(getpid() as i128))]),
        json(r#"{"pid": "1", "start_ticks": "1"}"#),
        dict(vec![("pid", Value::int(1)), ("start_ticks", init)]),
        Value::Null,
        Value::list(),
        serde_json::json!("1"),
    ];
    for record in &records {
        assert!(!system::alive(&RealKernel, record), "{}", record.repr());
    }
    assert!(system::alive(&RealKernel, &system::pid_identity(getpid()).unwrap())); // observing ourselves is fine
    let mut previous_boot = sleeper_identity().as_dict().unwrap().clone();
    previous_boot.set("boot_id", "boot-0".into());
    let kernel = FakeKernel::new(sleeper());
    assert!(system::alive(&kernel, &sleeper_identity()));
    assert!(!system::alive(&kernel, &Value::Object(previous_boot)));

}

#[test]
fn test_signal_owned_refuses_init_zero_negative_own_and_partial_records() {
    let mine = system::pid_identity(getpid());
    assert!(mine.is_some());
    let records = vec![
        json(r#"{"pid": 0, "start_ticks": "1"}"#),
        json(r#"{"pid": 1, "start_ticks": "1"}"#),
        json(r#"{"pid": -1, "start_ticks": "1"}"#),
        json(r#"{"pid": 1}"#),
        dict(vec![("pid", Value::int(getpid() as i128))]),
        mine.unwrap(),
        json(r#"{"pid": true, "start_ticks": "1"}"#),
        serde_json::json!("1"),
        Value::int(1),
    ];
    for record in &records {
        let error = system::signal_owned(&Sends, record, SIGKILL).expect_err(&record.repr());
        assert!(error.is_control(), "{}: {}", record.repr(), error.repr());
    }
    // No start time: never provably ours, so never alive and never signalled.
    assert!(!system::signal_owned(&Sends, &json(r#"{"pid": 4242}"#), SIGKILL).unwrap());
    assert!(!system::signal_owned(&Sends, &Value::Null, SIGKILL).unwrap());


}

/// The real child is signalled only with MULTIPLET_SANDBOX=1; without it the test ends
/// after the same sequence over the fake kernel.
#[test]
fn test_a_reused_pid_is_never_signalled() {
    let identity = sleeper_identity();
    let mut reused = identity.as_dict().unwrap().clone();
    reused.set("start_ticks", serde_json::json!("776")); // an earlier incarnation
    let reused = Value::Object(reused);
    // Signal-guard sequence on one process.
    let kernel = FakeKernel::new(sleeper());
    assert!(!system::signal_owned(&kernel, &reused, SIGKILL).unwrap());
    assert_eq!((kernel.sent(), kernel.left()), (vec![], vec![500])); // child.poll() is None
    assert!(system::signal_owned(&kernel, &identity, SIGKILL).unwrap());
    assert_eq!((kernel.sent(), kernel.left()), (vec![(500, SIGKILL)], vec![])); // -SIGKILL
    assert!(!system::signal_owned(&kernel, &identity, SIGKILL).unwrap()); // gone (zombie reaped)
    assert_eq!(kernel.sent(), vec![(500, SIGKILL)]);
    if !sandbox() {
        return;
    }
    let mut child = Cleanup(real_sleeper(false));
    let identity = system::pid_identity(child.0.id() as i64).unwrap();
    let ticks = identity.item("start_ticks").unwrap().str().parse::<i128>().unwrap();
    let mut reused = identity.as_dict().unwrap().clone();
    reused.set("start_ticks", Value::String((ticks - 1).to_string())); // an earlier incarnation
    assert!(!system::signal_owned(&RealKernel, &Value::Object(reused), SIGKILL).unwrap());
    assert!(child.0.try_wait().unwrap().is_none());
    assert!(system::signal_owned(&RealKernel, &identity, SIGKILL).unwrap());
    assert_eq!(wait(&mut child.0), -SIGKILL);
    assert!(!system::signal_owned(&RealKernel, &identity, SIGKILL).unwrap()); // gone (zombie reaped)
}

/// The real child is signalled only with MULTIPLET_SANDBOX=1.
#[test]
fn test_signal_member_checks_membership_and_refuses_init() {
    let mut child = Idle::new();
    let own = system::cgroup_of(&RealKernel, getpid()).unwrap().unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));
    for pid in [0, 1, -1, getpid()] {
        let error = system::signal_member(&Sends, &Value::int(pid as i128), &own, SIGKILL).expect_err("refused");
        assert!(error.is_control(), "{pid}: {}", error.repr());
    }
    assert!(!system::signal_member(&Sends, &Value::int(child.pid() as i128), Path::new("/sys/fs/cgroup/not-its-group"), SIGKILL).unwrap());
    assert!(child.poll().is_none());

    let kernel = FakeKernel::new(sleeper()).cgroup(500, GROUP);
    let pid = serde_json::json!(500);
    assert!(!system::signal_member(&kernel, &pid, Path::new("/sys/fs/cgroup/elsewhere"), SIGKILL).unwrap());
    assert!(kernel.sent().is_empty());
    assert!(system::signal_member(&kernel, &pid, Path::new("/sys/fs/cgroup/multiplet.slice/g"), SIGKILL).unwrap());
    assert_eq!(kernel.sent(), [(500, SIGKILL)]);

    if !sandbox() {
        return;
    }
    let mut child = Cleanup(real_sleeper(false));
    let pid = child.0.id() as i64;
    assert!(system::signal_member(&RealKernel, &Value::int(pid as i128), &system::cgroup_of(&RealKernel, pid).unwrap().unwrap(), SIGKILL).unwrap());
    assert_eq!(wait(&mut child.0), -SIGKILL);
}

// ---- Group guards

/// The real session leader is signalled only with MULTIPLET_SANDBOX=1.
#[test]
fn test_child_group_refuses_own_group_reaped_and_non_leaders() {
    use std::os::unix::process::CommandExt;
    let mut joined = Idle::new(); // in our own process group
    let group = |kernel: &dyn Kernel, pid: i64, returncode: Option<i32>| system::signal_child_group(kernel, &Value::int(pid as i128), returncode, SIGKILL);
    let error = group(&Sends, joined.pid(), None).expect_err("not a group leader");
    assert!(error.is_control(), "{}", error.repr());
    for pgid in [0, 1, -1, RealKernel.getpgrp()] {
        let error = group(&Sends, pgid, None).expect_err("refused");
        assert!(error.is_control(), "{pgid}: {}", error.repr());
    }
    // A child that led its own group, reaped: its PID may be reused.
    let mut done = Command::new("true").process_group(0).spawn().unwrap();
    let code = system::returncode(done.wait().unwrap());
    let error = group(&Sends, done.id() as i64, Some(code)).expect_err("reaped");
    assert!(error.is_control(), "{}", error.repr());
    assert!(joined.poll().is_none());

    let kernel = FakeKernel::new(sleeper());
    assert!(group(&kernel, 500, Some(0)).is_err());
    assert!(kernel.groups().is_empty());
    assert!(group(&kernel, 500, None).unwrap());
    assert_eq!(kernel.groups(), [(500, SIGKILL)]);

    if !sandbox() {
        return;
    }
    let mut leader = Cleanup(real_sleeper(true));
    assert!(group(&RealKernel, leader.0.id() as i64, None).unwrap());
    assert_eq!(wait(&mut leader.0), -SIGKILL);
    assert!(joined.poll().is_none());
}

#[test]
fn test_kill_own_session_refuses_unless_leader() {
    // "the test runner leads its session": then only the fake kernel below can show it.
    if RealKernel.getsid() != getpid() {
        let error = system::kill_own_session(&Sends).expect_err("not the leader");
        assert!(error.is_control(), "{}", error.repr());
    }
    let kernel = FakeKernel::new(session()).ids(100, 100, 7);
    assert!(system::kill_own_session(&kernel).is_err());
    assert!(kernel.sent().is_empty());
}

/// Child-process kernel wrapper that aborts if `killpg` is ever invoked.
struct NoKillpg;
impl Kernel for NoKillpg {
    fn killpg(&self, _pgid: i64, _signum: i32) -> Result<()> {
        eprintln!("killpg called");
        std::process::exit(1)
    }
}

const SESSION_CHILD: &str = "MULTIPLET_TEST_KILL_OWN_SESSION";

/// "archive_job's overrun: its pool workers, never killpg of its own group."
///
/// The real variant (MULTIPLET_SANDBOX=1 only) runs this test binary again as the leader
/// of a new session; that process starts a `sleep`, kills its own session and reports how
/// the sleep ended.
#[test]
fn test_kill_own_session_kills_members_one_by_one() {
    if std::env::var(SESSION_CHILD).is_ok() {
        // The child: it leads its session (the parent below made it so).
        let mut worker = real_sleeper(false);
        println!("\n{SESSION_CHILD} pid {}", worker.id());
        system::kill_own_session(&NoKillpg).unwrap();
        println!("\n{SESSION_CHILD} status {}", system::returncode(worker.wait().unwrap()));
        return;
    }
    // The session of process 100: its worker and an orphan that left its group are killed
    // one by one through their descriptors; a zombie, another session's process and the
    // leader itself are not; killpg is never called.
    let kernel = FakeKernel::new(session()).extra(&["self", "sys"]);
    system::kill_own_session(&kernel).unwrap();
    assert_eq!(kernel.sent(), vec![(200, SIGKILL), (201, SIGKILL)]);
    assert_eq!(kernel.groups(), vec![]);

    if !sandbox() {
        return;
    }
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "test_kill_own_session_kills_members_one_by_one", "--nocapture", "--test-threads=1"]).env(SESSION_CHILD, "1").stdin(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let out = command.output().unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let status = stdout.lines().find_map(|line| line.strip_prefix(&format!("{SESSION_CHILD} status "))).expect("the child's report");
    assert_eq!(status, (-SIGKILL).to_string());
}

// ---- No unguarded signals

/// Every name by which Rust code could send a signal: libc's functions, the raw system
/// call numbers, and the two sends of `system::Kernel`.
const SIGNAL_CALLS: &[&str] = &[
    "kill", "killpg", "pidfd_send_signal", "pidfd_send", "tkill", "tgkill", "pthread_kill", "pthread_sigqueue", "sigqueue", "rt_sigqueueinfo", "rt_tgsigqueueinfo",
    "SYS_kill", "SYS_tkill", "SYS_tgkill", "SYS_pidfd_send_signal", "SYS_rt_sigqueueinfo", "SYS_rt_tgsigqueueinfo",
];
const KILL_COMMANDS: &[&str] = &["kill", "pkill", "killall", "/bin/kill", "/usr/bin/kill"];
/// The calls whose first argument is a program or a shell command line.
const COMMAND_CALLS: &[&str] = &["new", "arg", "run", "sh", "shell", "system", "popen", "spawn"];

#[derive(Debug, PartialEq)]
enum Token {
    Name(String),
    Text(String),
    Mark(char),
}

/// Rust source as names, string literals and punctuation, with their lines; comments,
/// character literals and lifetimes are dropped.
fn tokens(source: &str) -> Vec<(usize, Token)> {
    let chars: Vec<char> = source.chars().collect();
    let (mut out, mut i, mut line) = (Vec::new(), 0, 1);
    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            let mut depth = 1;
            i += 2;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 1;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 1;
                } else if chars[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
        } else if c == '"' || (matches!(c, 'r' | 'b') && raw_or_byte_string(&chars, i).is_some()) {
            let (start, hashes, raw) = if c == '"' { (i + 1, 0, false) } else { raw_or_byte_string(&chars, i).unwrap() };
            let (begun, mut text) = (line, String::new());
            i = start;
            loop {
                match chars.get(i) {
                    None => break,
                    Some('\\') if !raw => {
                        let next = *chars.get(i + 1).unwrap_or(&' ');
                        line += usize::from(next == '\n');
                        text.push(next);
                        i += 2;
                    }
                    Some('"') if (1..=hashes).all(|k| chars.get(i + k) == Some(&'#')) => {
                        i += 1 + hashes;
                        break;
                    }
                    Some(other) => {
                        if *other == '\n' {
                            line += 1;
                        }
                        text.push(*other);
                        i += 1;
                    }
                }
            }
            out.push((begun, Token::Text(text)));
        } else if c == '\'' {
            // A character literal ('x', '\n', '\'') or a lifetime ('a).
            if chars.get(i + 1) == Some(&'\\') {
                i += 3;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if chars.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push((line, Token::Name(chars[start..i].iter().collect())));
        } else {
            if !c.is_whitespace() {
                out.push((line, Token::Mark(c)));
            }
            i += 1;
        }
    }
    out
}

/// Where the text of `r"..."`, `r#"..."#`, `b"..."` or `br#"..."#` at `i` starts: (index,
/// hashes, raw); None when `i` begins a name.
fn raw_or_byte_string(chars: &[char], i: usize) -> Option<(usize, usize, bool)> {
    if i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_') {
        return None;
    }
    let mut at = i;
    if chars.get(at) == Some(&'b') {
        at += 1;
    }
    let raw = chars.get(at) == Some(&'r');
    if raw {
        at += 1;
    }
    let mut hashes = 0;
    while raw && chars.get(at) == Some(&'#') {
        hashes += 1;
        at += 1;
    }
    if chars.get(at) == Some(&'"') { Some((at + 1, hashes, raw)) } else { None }
}

/// Match any way source code could send a signal outside the guarded `system` helpers:
/// a signal function or system call number by any path (`libc::kill`, `use
/// libc::kill`, an `extern` declaration, `SYS_tgkill`, ...), a send through the `Kernel`
/// trait (`.killpg(`, `.pidfd_send(`), or a kill/pkill/killall command line (first in an
/// argument list, the program of a `Command`, or a shell line handed to one).
/// Calling `.kill()` on an owned child handle (`child.kill()`) is allowed.
fn signal_offences(source: &str) -> Vec<(usize, String)> {
    signal_offences_in(source, false)
}

fn signal_offences_in(source: &str, harness: bool) -> Vec<(usize, String)> {
    let tokens = tokens(source);
    let mut found = Vec::new();
    for (index, (line, token)) in tokens.iter().enumerate() {
        let before = |back: usize| index.checked_sub(back).map(|at| &tokens[at].1);
        match token {
            Token::Name(name) if SIGNAL_CALLS.contains(&name.as_str()) => {
                // kill after a dot is a method of a child we hold; every other name is
                // never one (killpg and pidfd_send are the Kernel trait's sends).
                if name == "kill" && before(1) == Some(&Token::Mark('.')) {
                    continue;
                }
                if name == "kill" {
                    let next = |n| tokens.get(index+n).map(|(_,t)| t);
                    let definition = matches!(before(1), Some(Token::Name(n)) if n=="fn");
                    if definition && next(1)==Some(&Token::Mark('(')) && next(2)==Some(&Token::Mark('&'))
                        && matches!(next(3), Some(Token::Name(n)) if n=="self" || n=="mut") {
                        continue;
                    }
                    // This module defines the harness's guarded kill(host, identity).
                    if harness && ((definition && next(1)==Some(&Token::Mark('<'))) ||
                        (before(1)!=Some(&Token::Mark(':')) && next(1)==Some(&Token::Mark('(')) &&
                            matches!(next(2),Some(Token::Name(n)) if n=="host"))) { continue; }
                }
                found.push((*line, format!("{name} (a signal call)")));
            }
            Token::Text(text) => {
                let first = text.split_whitespace().next().unwrap_or("");
                if !KILL_COMMANDS.contains(&first) {
                    continue;
                }
                let called = match (before(1), before(2)) {
                    (Some(Token::Mark('(')), Some(Token::Name(name))) => Some(name.as_str()),
                    _ => None,
                };
                // expected["kill"] indexes a map. ["kill", ...] in an argv
                // expression names a program.
                let after_expr = match before(2) {
                    Some(Token::Name(word)) => !matches!(word.as_str(), "return" | "break" | "in" | "match" | "if" | "while" | "yield"),
                    Some(Token::Mark(']' | ')')) => true,
                    _ => false,
                };
                let subscript = after_expr && matches!(tokens.get(index+1), Some((_,Token::Mark(']'))));
                if text == first && before(1) == Some(&Token::Mark('[')) && !subscript {
                    found.push((*line, format!("{first:?} command")));
                } else if called.map_or(false, |name| COMMAND_CALLS.contains(&name)) {
                    // A host shell command line (a guest's own commands, sent over SSH, are its business).
                    found.push((*line, format!("{first:?} shell command")));
                }
            }
            _ => {}
        }
    }
    found
}

fn sources() -> Vec<PathBuf> {
    fn walk(directory: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().map_or(false, |e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for package in ["controller", "disk", "driver", "harness", "hostmisc",
                    "meter", "network", "node", "nodecore", "resources"] {
        walk(&crates.join(package).join("src"), &mut out);
    }
    out.sort();
    out
}

/// Every signal goes through the guarded `system` modules: nothing else in the node's
/// code may call `kill(2)` in any form. A build that adds one fails here.
///
/// Node modules call the guards in their system modules. Other node code may not
/// name a signal call, send through `Kernel`, or run a kill command.
#[test]
fn signal_syscalls_are_confined_to_guarded_modules() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let guards = root.join("hostbase/src/system.rs");
    let mut offenders = Vec::new();
    let mut scanned = 0;
    for path in sources() {
        let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
        // These modules implement the guarded signal primitives.
        if ["hostbase/src/system.rs","resources/src/vms/system.rs","disk/src/exports/system.rs",
            "harness/src/system.rs"].contains(&relative) { continue; }
        scanned += 1;
        let source = std::fs::read_to_string(&path).unwrap();
        for (line, what) in signal_offences_in(&source, relative == "harness/src/harness.rs") {
            let text = source.lines().nth(line - 1).unwrap().trim();
            // Allow the owned child kill implementation in Forked::kill.
            if relative == "resources/src/host.rs" && what == "kill (a signal call)" {
                let preceding: Vec<_> = source.lines().take(line-1).collect();
                let owner = preceding.iter().rev().find(|l| l.starts_with("impl "));
                let method = preceding.iter().rev().find(|l| l.starts_with("    pub fn "));
                if owner.is_some_and(|l| l.trim() == "impl Forked {")
                    && method.is_some_and(|l| l.trim() == "pub fn kill(&mut self) -> Result<()> {")
                    && preceding.last().is_some_and(|l| l.trim() == "self.kill_with(|pid| {")
                    && text == "if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }"
                    && source.contains("if self.poll().is_none() {\n            match signal(self.pid) {") {
                    continue;
                }
            }
            offenders.push(format!("{relative}:{line} {what}"));
        }
    }
    assert!(offenders.is_empty(), "{offenders:?}");
    assert!(scanned >= 5, "the crate's sources were not found");
    // The scan does see the one file that signals.
    let found = signal_offences(&std::fs::read_to_string(&guards).unwrap());
    for name in ["SYS_pidfd_send_signal", "killpg", "pidfd_send"] {
        assert!(found.iter().any(|(_, what)| what.starts_with(&format!("{name} "))), "{name} not seen in src/system.rs");
    }
}

#[test]
fn test_the_scan_catches_every_form() {
    for source in [
        "unsafe { libc::kill(5, 9) };",
        "unsafe { libc::killpg(5, 9) };",
        "use libc::kill;\nfn f() { unsafe { kill(5, 9) }; }",
        "unsafe { libc::syscall(libc::SYS_pidfd_send_signal, 3, 9, 0, 0) };",
        "unsafe { libc::pthread_kill(thread, 9) };",
        "unsafe { libc::syscall(libc::SYS_tgkill, 1, 1, 9) };",
        "unsafe { libc::syscall(libc::SYS_kill, 5, 9) };",
        "unsafe { libc::sigqueue(5, 9, value) };",
        "extern \"C\" { fn kill(pid: i32, sig: i32) -> i32; }",
        "let send = libc::kill as unsafe extern \"C\" fn(i32, i32) -> i32;",
        "nix::sys::signal::kill(pid, Signal::SIGKILL)",
        "Command::new(\"kill\").args([\"-9\", \"5\"]).status()",
        "os.run(&[\"kill\".to_string(), \"-9\".to_string(), \"5\".to_string()], 5.0)",
        "os.run(&vec![\"pkill\".into(), \"firecracker\".into()], 5.0)",
        "return [\"kill\"];",
        "Command::new(\"sh\").arg(\"-c\").arg(\"kill -9 5\").status()",
        "Command::new(\"/usr/bin/kill\")",
        "kernel.killpg(5, 9)",
        "kernel.pidfd_send(descriptor, 9)",
        "system::RealKernel.pidfd_send(3, 9)",
    ] {
        assert!(!signal_offences(source).is_empty(), "{source}");
    }
    for fine in [
        "p.kill()",
        "let _ = child.kill();",
        "process.terminate()",
        "let x = \"kill\";",
        "let names = [\"killed\", \"ok\"];",
        "assert_eq!(result, expected[\"kill\"]);",
        "run(&[\"ip\", \"link\"])",
        "guest(\"kill -0 5 && echo ok\")",
        "vms.stop(&work, id, address, Some(\"kill\"), None)?;",
        "// libc::kill(5, 9): only a comment\n/* libc::killpg(1, 9) */",
        "/// then 2 s to kill) finish before that VM stops.",
        "os.signal_owned(identity, libc::SIGKILL)?",
        "let killed = health.detect(&incarnation, &events, running, &fired)?;",
        "let c = 'k'; let s: &'static str = \"skill\";",
    ] {
        assert_eq!(signal_offences(fine), vec![], "{fine}");
    }
}

/// "The jailed VMM (PID 1 of its own namespace) is stopped by signal_owned on its
/// start-time identity; a stuck jailer by signal_child_group (our own child)."
///
/// Verify VM and host driver teardown both signal only through guarded helpers:
/// VM teardown lives in `resources::vms`, and the host driver's own teardown (the
/// egress proxy and the connection logger, `Host::terminate`) signals via
/// `signal_owned` on start-time identity, backed by system.rs's guard.
#[test]
fn test_vm_teardown_signals_only_through_the_guards() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lifecycle = std::fs::read_to_string(root.join("../resources/src/vms/lifecycle.rs")).unwrap();
    let jail = std::fs::read_to_string(root.join("../resources/src/vms/jail.rs")).unwrap();
    assert!(lifecycle.contains("identity.signal(libc::SIGKILL)"));
    assert!(jail.contains("system::signal_child_group(process.pid(), process.returncode(), libc::SIGKILL)"));
    assert!(signal_offences(&jail).is_empty());
    let host = std::fs::read_to_string(root.join("src/host.rs")).unwrap();
    let terminate = &host[host.find("fn terminate(").expect("Host::terminate")..];
    let terminate = &terminate[..terminate.find("\n    }\n").unwrap()];
    assert!(terminate.contains("os.signal_owned(identity, signum)"), "{terminate}");
    let driver = std::fs::read_to_string(root.join("src/driver.rs")).unwrap();
    assert!(driver.contains("fn signal_owned(&self, identity: &kernel::process::Identity, signum: i32) -> Result<bool> { Ok(identity.signal(signum)?) }"));
    assert_eq!(signal_offences(&host), vec![]);
    assert_eq!(signal_offences(&driver), vec![]);
}
