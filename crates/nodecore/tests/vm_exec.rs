use nodecore::control::{Permission, Snapshot};
use nodecore::vm_exec::{self, Attempt, Bounds, NodeExecutor, Outcome, Run};
use nodecore::{authority, image_validation::NativeWorker};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    collections::VecDeque,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

type Result<T> = kernel::Result<T>;

fn bounds() -> Bounds {
    Bounds { execution_tail_bytes: 32, executions_kept_whole: 2 }
}

fn ran(exit: i64, output: &str) -> Attempt {
    Attempt::Ran(Run { exit, output: output.as_bytes().to_vec(), ..Default::default() })
}

fn capture(text: &str) -> Run {
    let o: Outcome = serde_json::from_str(text).unwrap();
    Run { exit: o.exit, output: o.output.into_bytes(), ..Default::default() }
}

const PNG: &str = r#"{"output":"@@view_image OK png 8 8 104 \niVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAFElEQVR4nGNkYPjPgA0wYRUdtBIAy0MBD1YkjLoAAAAASUVORK5CYII=\n","exit":0,"timed_out":false,"truncated":false}"#;
const SHORT_SCANLINE: &str = r#"{"output":"@@view_image OK png 640 360 360 \niVBORw0KGgoAAAANSUhEUgAAAoAAAAFoCAIAAABIUN0GAAAA1UlEQVR4nO3BgQAAAADDoPlTX+EAVQEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADwGf84AAHhIQNtAAAAAElFTkSuQmCC\n","exit":0,"timed_out":false,"truncated":false}"#;

/// The node's image validation worker.
fn validate(v: Outcome, slots: &Path) -> Result<Outcome> {
    let worker = nodecore::image_validation::NativeWorker { executable: env!("CARGO_BIN_EXE_image_validation_worker").into() };
    worker.validate_result(v, slots)
}

/// The host's clock as the executor reads it: each read takes the next time; the last stays.
/// Every command is admitted.
struct Clock(Arc<Mutex<VecDeque<f64>>>);
impl authority::Host for Clock {
    fn time(&self) -> nodecore::Result<f64> {
        let mut times = self.0.lock().unwrap();
        Ok(if times.len() > 1 { times.pop_front().unwrap() } else { times.front().copied().unwrap_or(0.) })
    }
    fn check(&self, _: &Path, _: &str, _: Option<&Permission>, _: &authority::Scope) -> nodecore::Result<Option<Snapshot>> {
        Ok(None)
    }
    fn request_pause(&self, _: &Path) -> nodecore::Result<()> {
        Ok(())
    }
    fn meter_view(&self, _: &Path, _: bool) -> nodecore::Result<Option<authority::UsageView>> {
        Ok(None)
    }
}

/// An `ssh` first on PATH: it appends the remote command to `ssh.log` beside the binding's
/// key and runs the `guest` script there with it.
fn stub_ssh() {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        fs::write(&ssh, "#!/bin/sh\nwhile [ \"$1\" != -i ]; do shift; done\ndir=$(dirname \"$2\")\nshift 4\n\
                         printf '%s\\0' \"$1\" >> \"$dir/ssh.log\"\nexec \"$dir/guest\" \"$1\"\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(&path));
        std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
        dir
    });
}

struct Node {
    temp: tempfile::TempDir,
    runtime: PathBuf,
    times: Arc<Mutex<VecDeque<f64>>>,
    host: NodeExecutor,
    task: Cell<u64>,
}

impl Node {
    fn new() -> Self {
        stub_ssh();
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("projects/f/runtime");
        fs::create_dir_all(&runtime).unwrap();
        let times = Arc::new(Mutex::new(VecDeque::new()));
        let host = NodeExecutor {
            authority: Box::new(Clock(times.clone())),
            image_worker: NativeWorker { executable: env!("CARGO_BIN_EXE_image_validation_worker").into() },
        };
        let n = Self { temp, runtime, times, host, task: Cell::new(0) };
        n.bind("");
        n.guest("printf ok");
        n
    }
    /// Bind agent `worker` (with these extra binding fields).
    fn bind(&self, extra: &str) {
        let key = self.temp.path().join("key");
        fs::write(self.runtime.join("bindings.json"),
                  format!(r#"{{"worker":{{"target":"agent@192.0.2.1","key":"{}","known_hosts":"/test/known_hosts"{extra}}}}}"#, key.display())).unwrap();
    }
    /// What the guest does with a command (`$1` is the remote command line; the command is on stdin).
    fn guest(&self, script: &str) {
        let guest = self.temp.path().join("guest");
        fs::write(&guest, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&guest, fs::Permissions::from_mode(0o700)).unwrap();
    }
    /// The guest answers with this outcome's output and exit status.
    fn respond(&self, outcome: &str) {
        let o: Outcome = serde_json::from_str(outcome).unwrap();
        let path = self.temp.path().join("response");
        fs::write(&path, o.output).unwrap();
        self.guest(&format!("cat '{}'; exit {}", path.display(), o.exit));
    }
    /// The remote commands ssh was started with.
    fn runs(&self) -> Vec<String> {
        let log = fs::read_to_string(self.temp.path().join("ssh.log")).unwrap_or_default();
        log.split_terminator('\0').map(String::from).collect()
    }
    fn configure(&self) {
        fs::write(self.window(), r#"{"not_before":10,"not_after":20}"#).unwrap();
    }
    fn time(&self, t: f64) {
        *self.times.lock().unwrap() = vec![t].into();
    }
    fn window(&self) -> PathBuf {
        self.runtime.join("command-window.json")
    }
    fn send(&self, call: &Value) -> Result<Outcome> {
        let mut out = vec![];
        vm_exec::main(&self.host, &self.runtime.join("bindings.json"), &mut call.to_string().as_bytes(), &mut out, &bounds())?;
        Ok(serde_json::from_slice(&out).unwrap())
    }
    fn call(&self, task: Option<u64>, command: &str) -> Result<Outcome> {
        self.task.set(self.task.get() + 1);
        self.send(&json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "worker"}, "call": task.unwrap_or(self.task.get()), "args": {"cmd": command}}))
    }
}

/// The seconds a remote command line gives the guest command.
fn allowed(remote: &str) -> f64 {
    remote.rsplit(" multiplet-exec ").next().unwrap().split(' ').next().unwrap().parse().unwrap()
}

#[test]
fn test_absent_window_uses_the_60_second_ssh_limit() {
    let n = Node::new();
    assert_eq!(n.call(None, "cat /shared/TASK.txt").unwrap().exit, 0);
    let r = n.runs();
    let guest_command = &r[0];
    assert!(guest_command.contains(r#"timeout -k 2 -s TERM "$1" bash -s"#));
    assert!(guest_command.ends_with("' multiplet-exec 60 16777217"));
    assert_eq!(allowed(&r[0]), 60.);
}

#[test]
fn test_closed_window_never_starts_ssh_or_view_image_script() {
    let n = Node::new();
    n.configure();
    for t in [9., 20., 21.] {
        for cmd in ["cat /shared/TASK.txt", "python3 -c 'print(open(\"image.png\",\"rb\").read())'"] {
            n.time(t);
            assert!(n.call(None, cmd).unwrap().command_window_closed);
            assert!(n.runs().is_empty());
        }
    }
}

#[test]
fn test_start_is_inclusive_and_foreground_remote_and_host_limits_shrink() {
    let n = Node::new();
    n.configure();
    for (t, expected) in [(10., 10.), (19.5, 0.5)] {
        n.time(t);
        n.call(None, "cat").unwrap();
        let rows = n.runs();
        let cmd = rows.last().unwrap();
        assert_eq!(allowed(cmd), expected);
        assert!(cmd.ends_with(&format!("' multiplet-exec {expected} 16777217")));
    }
}

#[test]
fn test_connection_retry_rechecks_deadline() {
    let n = Node::new();
    n.configure();
    *n.times.lock().unwrap() = vec![19., 19., 20.].into();
    n.respond(r#"{"exit":255,"output":"Connection refused"}"#);
    assert!(n.call(None, "cat").unwrap().command_window_closed);
    assert_eq!(n.runs().len(), 1);
}

#[test]
fn test_invalid_or_unreadable_window_fails_closed() {
    let n = Node::new();
    for s in ["null", "[]", "{}", r#"{"not_before":10}"#, r#"{"not_before":10,"not_after":20,"typo":1}"#,
              r#"{"not_before":false,"not_after":20}"#, r#"{"not_before":20,"not_after":20}"#,
              r#"{"not_before":-1,"not_after":20}"#, r#"{"not_before":10,"not_after":Infinity}"#,
              r#"{"not_before":NaN,"not_after":20}"#, "not json"] {
        fs::write(n.window(), s).unwrap();
        assert!(n.call(None, "cat").is_err(), "{s}");
        assert!(n.runs().is_empty());
    }
    n.configure();
    fs::set_permissions(n.window(), fs::Permissions::from_mode(0)).unwrap();
    assert!(vm_exec::command_window(&n.runtime, 60., 15.).is_err());
}

#[test]
fn test_a_command_waits_for_its_booting_vm_before_trying_ssh() {
    let n = Node::new();
    let vm = n.runtime.parent().unwrap().join("vms/vm-0");
    fs::create_dir_all(&vm).unwrap();
    let work = n.runtime.parent().unwrap().to_path_buf();
    let boot: resources::vms::records::Incarnation = serde_json::from_value(serde_json::json!({
        "permission": null, "cgroup": "", "resourceContract": 1, "at": 1.0, "socket": "/s",
        "jail": {"id": "j", "uid": 1, "chroot": "/c", "netns": "/n"},
        "address": {"ip": "192.0.2.1", "gateway": "192.0.2.254", "mac": "06:00:00:00:00:01", "tap": "t0"},
        "console_offset": 0, "disk_model": "clone", "readiness": "ssh", "boot_nonce": "n1",
        "launch_seconds_cumulative": {}, "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0}, "memory_events_at_start": {},
    })).unwrap();
    resources::vms::record::update(&work, "vm-0", |held| Ok(held.incarnation = Some(boot))).unwrap();
    n.bind(r#","vm_id":"vm-0""#);
    let this = hostbase::system::process_identity(std::process::id().into()).unwrap();
    let this: resources::vms::PidIdentity = serde_json::from_value(serde_json::to_value(this).unwrap()).unwrap();
    let gone: resources::vms::PidIdentity = serde_json::from_value(json!({"pid": 2, "start_ticks": "1"})).unwrap();
    // A VM whose process runs is waited for until it is ready (marked so here after 1.5s); one
    // whose process is gone, with no launch starting it, is not waited for.
    let wait = std::time::Duration::from_millis(1500);
    for (process, waits) in [(this, true), (gone, false)] {
        resources::vms::record::update(&work, "vm-0", |held| { held.ready = None; Ok(held.process = Some(process)) }).unwrap();
        let _ = fs::remove_file(n.temp.path().join("ssh.log"));
        let started = std::time::Instant::now();
        let outcome = std::thread::scope(|s| {
            if waits {
                s.spawn(|| {
                    std::thread::sleep(wait);
                    let ready = resources::vms::record::Ready { boot: "n1".into(), document: Default::default() };
                    resources::vms::record::update(&work, "vm-0", |held| Ok(held.ready = Some(ready))).unwrap();
                });
            }
            n.call(None, "cat").unwrap()
        });
        assert_eq!((outcome.exit, n.runs().len()), (0, 1));
        assert_eq!(started.elapsed() >= wait, waits);
    }
}

#[test]
fn test_dangling_symlink_cannot_silently_disable_window() {
    let n = Node::new();
    std::os::unix::fs::symlink("missing", n.window()).unwrap();
    assert!(n.call(None, "x").is_err());
    assert!(n.runs().is_empty());
}

#[test]
fn test_fifo_is_rejected_without_blocking_on_read() {
    use std::os::unix::ffi::OsStrExt;
    let n = Node::new();
    let path = std::ffi::CString::new(n.window().as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    assert!(n.call(None, "x").is_err());
    assert!(n.runs().is_empty());
}

#[test]
fn test_denied_result_is_stable_on_replay() {
    let n = Node::new();
    n.configure();
    n.time(9.);
    let first = n.call(Some(1), "cat").unwrap();
    n.time(15.);
    assert_eq!(n.call(Some(1), "cat").unwrap(), first);
    assert!(n.runs().is_empty());
}

#[test]
fn test_replay_reuses_result_and_uncertain_execution_is_not_repeated() {
    let root = tempfile::tempdir().unwrap();
    let count = Cell::new(0);
    let args = json!({"cmd": "touch file"});
    let run = |agent: &str| {
        let execute = || {
            count.set(count.get() + 1);
            Ok(ran(0, "created"))
        };
        vm_exec::recorded_execution(root.path(), agent, 12, &args, execute, None, 0., &bounds()).unwrap().outcome().unwrap()
    };
    let first = run("a");
    assert_eq!(run("a"), first);
    assert_eq!(count.get(), 1);
    fs::remove_file(root.path().join(vm_exec::execution_key("a", 12)).join("result.json")).unwrap();
    assert!(run("a").uncertain);
    assert_eq!(count.get(), 1);
    run("clone");
    assert_eq!(count.get(), 2);
}

#[test]
fn test_an_output_cannot_pass_for_a_runtime_blob_reference() {
    let tail = format!("blob:{}:200:200", "a".repeat(64));
    let r = vm_exec::run_limited(&["printf".into(), format!("\\0{tail}")], "", 5., 1 << 20, true, None).unwrap();
    assert_eq!(r.output, format!("\u{fffd}{tail}").into_bytes());
    let r = vm_exec::run_limited(&["printf".into(), "a\\0b".into()], "", 5., 100, true, None).unwrap();
    assert_eq!(r.output, b"a\0b");
}

#[test]
fn test_timeout_and_output_are_bounded() {
    let r = vm_exec::run_limited(&["yes".into(), "x".repeat(10000)], "", 0.1, 100, true, None).unwrap();
    assert!(r.timed_out && r.truncated);
    assert!(r.seconds < 1.);
}

#[test]
fn test_real_command_transport_is_bounded_by_remaining_window() {
    let n = Node::new();
    n.configure();
    n.time(19.75);
    n.guest("echo started; exec tail -f /dev/null");
    let started = std::time::Instant::now();
    let r = n.call(None, "cat").unwrap();
    assert!(r.timed_out);
    assert!(started.elapsed().as_secs_f64() < 2.);
    assert!(r.output.contains("started"));
}

#[test]
fn background_sleep_returns_promptly_and_keeps_its_pid() {
    let n = Node::new();
    n.guest(r#"exec sh -c "$1""#);
    n.configure();
    n.time(18.);
    let started = std::time::Instant::now();
    let result = n.call(None, "sleep 40 & echo $!").unwrap();
    let pid: libc::pid_t = result.output.lines().next().unwrap().parse().unwrap();
    assert!(pid > 0);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert_eq!(result.exit, 0);
    assert!(started.elapsed().as_secs_f64() < 1.);
}

#[test]
fn late_background_output_is_detached_without_killing_the_job() {
    let n = Node::new();
    n.guest(r#"exec sh -c "$1""#);
    let done = n.runtime.join("done");
    let gate = n.runtime.join("release");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut release = fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();
    n.configure();
    n.time(18.);
    let started = std::time::Instant::now();
    let command = format!("echo hi; (read -r < '{}'; echo late && touch '{}') &", gate.display(), done.display());
    let result = n.call(None, &command).unwrap();
    let elapsed = started.elapsed();
    release.write_all(b"go\n").unwrap();
    assert_eq!((result.output.as_str(), result.exit), ("hi\n", 0));
    assert!(elapsed.as_secs_f64() < 1.);
    let started = std::time::Instant::now();
    while !done.exists() && started.elapsed().as_secs_f64() < 1. {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(done.exists(), "a write after the shell exited killed the job");
}

#[test]
fn captures_foreground_stdout_and_stderr_and_preserves_exit_status() {
    let n = Node::new();
    n.guest(r#"exec sh -c "$1""#);
    let result = n.call(None, "printf begin; head -c 1048576 /dev/zero; printf end >&2; exit 7").unwrap();
    let mut expected = b"begin".to_vec();
    expected.resize(expected.len() + (1 << 20), 0);
    expected.extend_from_slice(b"end");
    assert_eq!(result.output.as_bytes(), expected);
    assert_eq!(result.exit, 7);
    assert!(!result.truncated);
}

#[test]
fn guest_foreground_timeout_preserves_partial_output() {
    let n = Node::new();
    n.guest(r#"exec sh -c "$1""#);
    n.configure();
    n.time(19.5);
    let started = std::time::Instant::now();
    let result = n.call(None, "echo started; sleep 40").unwrap();
    assert!(started.elapsed().as_secs_f64() < 2.);
    assert_eq!(result.exit, 124);
    assert!(result.timed_out);
    assert!(result.output.starts_with("started\n"));
}

#[test]
fn test_only_the_newest_long_outputs_of_an_agent_keep_every_byte() {
    let root = tempfile::tempdir().unwrap();
    let run = |agent: &str, task: u64, out: &str| {
        let execute = || Ok(Attempt::Ran(Run { exit: 0, seconds: 0.1, output: out.as_bytes().to_vec(), ..Default::default() }));
        vm_exec::recorded_execution(root.path(), agent, task, &json!({"cmd": "x"}), execute, None, 0., &bounds()).unwrap();
    };
    let read = |agent: &str, task: u64| -> Outcome {
        serde_json::from_slice(&fs::read(root.path().join(vm_exec::execution_key(agent, task)).join("result.json")).unwrap()).unwrap()
    };
    let long: Vec<String> = (0..4).map(|n| format!("{}END{n}", char::from(b'A' + n).to_string().repeat(100))).collect();
    for (n, s) in long.iter().enumerate() {
        run("a", n as u64, s);
    }
    run("a", 10, "short");
    run("b", 0, &long[0]);
    for n in [2, 3] {
        let r = read("a", n as u64);
        assert_eq!(r.output, long[n]);
        assert!(!r.truncated);
    }
    for n in [0, 1] {
        let r = read("a", n as u64);
        assert!(r.truncated);
        assert!(r.output.ends_with(&long[n][long[n].len() - 32..]));
        assert!(r.output.contains(&format!("the first {} bytes of this output were dropped", long[n].len() - 32)));
        assert_eq!(r.exit, 0);
    }
    assert_eq!(read("a", 10).output, "short");
    assert_eq!(read("b", 0).output, long[0]);
    let again = vm_exec::recorded_execution(root.path(), "a", 0, &json!({}), || panic!("ran again"), None, 0., &bounds()).unwrap();
    assert!(again.outcome().unwrap().truncated);
    assert_eq!(fs::read_dir(root.path().join(vm_exec::KEPT)).unwrap().count(), 2);
}

#[test]
fn test_the_execution_key_is_the_digest_existing_nodes_have() {
    use sha2::{Digest, Sha256};
    assert_eq!(vm_exec::execution_key("agent-0", 7), format!("{:x}", Sha256::digest(br#"["agent-0",7]"#)));
    assert_eq!(vm_exec::execution_key("é", 1), format!("{:x}", Sha256::digest(br#"["\u00e9",1]"#)));
}

#[test]
fn test_durable_capture_validation_and_replay_never_repeat_ssh() {
    let d = tempfile::tempdir().unwrap();
    let ledger = d.path().join("executions");
    let args = json!({"result_kind": "view_image_v1"});
    let attempts = Cell::new(0);
    let run = |validate: &mut dyn FnMut(Outcome) -> Result<Outcome>| {
        let execute = || {
            attempts.set(attempts.get() + 1);
            Ok(Attempt::Ran(capture(PNG)))
        };
        vm_exec::recorded_execution(&ledger, "a", 1, &args, execute, Some(validate), 0., &bounds()).and_then(|r| r.outcome())
    };
    let e = run(&mut |_| Err(kernel::Error::other("crash during decode"))).unwrap_err();
    assert_eq!(e.to_string(), "crash during decode");
    assert_eq!(attempts.get(), 1);
    let v = run(&mut |v| validate(v, &d.path().join("slots"))).unwrap();
    assert_eq!(v.image_validation.as_ref().unwrap()["status"], "ok");
    assert_eq!(attempts.get(), 1);
    assert_eq!(run(&mut |_| panic!("revalidated")).unwrap(), v);
    assert_eq!(attempts.get(), 1);
    let record = ledger.join(vm_exec::execution_key("a", 1));
    fs::remove_file(record.join("capture.json")).unwrap();
    fs::remove_file(record.join("result.json")).unwrap();
    assert!(run(&mut |_| panic!("revalidated")).unwrap().uncertain);
    assert_eq!(attempts.get(), 1);
}

#[test]
fn test_vm_exec_uses_explicit_intent_and_durable_node_boundary() {
    let n = Node::new();
    n.respond(SHORT_SCANLINE);
    let call = |task: u64, intent: bool| {
        let mut args = json!({"cmd": "uninterpreted command"});
        if intent {
            args["result_kind"] = "view_image_v1".into();
        }
        n.send(&json!({"client": {"id": "00000000-0000-0000-0000-000000000000", "name": "worker"}, "call": task, "args": args})).unwrap()
    };
    let plain = call(1, false);
    assert_eq!(plain.output, String::from_utf8(capture(SHORT_SCANLINE).output).unwrap());
    assert!(plain.image_validation.is_none());
    for _ in 0..2 {
        let v = call(2, true);
        assert!(v.output.starts_with("@@view_image ERR "));
        assert!(!v.output.contains("@@view_image OK "));
        assert_eq!(v.image_validation.unwrap()["status"], "error");
    }
    assert_eq!(n.runs().len(), 2);
    assert!(n.temp.path().join("image-validation/0.lock").exists());
    assert!(!n.runtime.parent().unwrap().join("image-validation").exists());
}

#[test]
fn test_a_recorded_output_is_answered_the_same_on_replay() {
    let raw = [vec![b'a'; 65535], "😀".as_bytes().to_vec(), vec![0, 255], b"\"\\".to_vec()].concat();
    let calls = Cell::new(0);
    let execute = || {
        calls.set(calls.get() + 1);
        Ok(Attempt::Ran(Run { exit: 0, seconds: 1.5, output: raw.clone(), ..Default::default() }))
    };
    let temp = tempfile::tempdir().unwrap();
    let b = Bounds { execution_tail_bytes: 16000, executions_kept_whole: 2 };
    let mut answers = vec![];
    for _ in 0..2 {
        let mut out = vec![];
        vm_exec::recorded_execution(temp.path(), "a", 7, &json!({"cmd": "x"}), execute, None, 0., &b)
            .unwrap().emit(&mut out).unwrap();
        answers.push(out);
    }
    assert_eq!(calls.get(), 1);
    assert_eq!(answers[0], answers[1]);
    assert!(answers[0].ends_with(b"\n"));
    let outcome: Outcome = serde_json::from_slice(&answers[0]).unwrap();
    assert_eq!(outcome.output, String::from_utf8_lossy(&raw));
}

#[test]
fn test_command_output_and_wait_are_bounded() {
    let run = |script: &str, timeout, limit| {
        vm_exec::run_limited(&["sh".into(), "-c".into(), script.into()], "", timeout, limit, true, None).unwrap()
    };
    let output = run("head -c 2000000 /dev/zero | tr '\\0' x", 3.0, 1024);
    assert_eq!(output.output.len(), 1024);
    assert!(output.truncated);
    assert_eq!(output.exit, 0);
    let partial = run("printf 'partial\n'; kill -STOP $$", 0.2, 1 << 20);
    assert!(partial.timed_out);
    assert!(String::from_utf8_lossy(&partial.output).contains("partial"));
    assert!(partial.seconds < 2.0);
}
