//! Helpers for system and observer test suites (`test_system`, `test_signal_guards`,
//! and observation tests).
//!
//! * `Proc`/`FakeKernel`: a `driver::system::Kernel` over a fixture `/proc` tree and
//!   recorded process state used by the native observer tests.
//! * `Sends`: fails the test if any signal syscall is reached.
//! * `Idle`: a child process that ends without any signal (its stdin is closed).
//! * `observer` connects observe to the nodecore utilization and memory-failure stores,
//!   and supplies the other dependency responses used by the observation fixtures.
#![allow(dead_code, unused_imports)]

use super::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use driver::system::{self, Kernel};
use std::collections::VecDeque;
use std::os::fd::RawFd;
use std::sync::Mutex;

/// MULTIPLET_SANDBOX=1: tests may start and signal real processes inside an isolated
/// unprivileged test sandbox.
pub fn sandbox() -> bool { std::env::var("MULTIPLET_SANDBOX").map_or(false, |v| v == "1") }

/// `0o777 & ~umask` of this process, read without changing it.
pub fn umask() -> u32 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("Umask:")).expect("Umask in /proc/self/status");
    u32::from_str_radix(line.split_whitespace().nth(1).unwrap(), 8).unwrap()
}

pub fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// A value of a pasted JSON object.
pub fn at<'a>(value: &'a Value, path: &[&str]) -> &'a Value {
    let mut current = value;
    for key in path {
        current = current.item(key).unwrap_or_else(|_| panic!("no {key:?} in {}", current.repr()));
    }
    current
}

/// Record a call result as `{"ok": value}` or `{"error": class, "text": ..., "repr": ...}`.
pub fn attempt(result: Result<Value>) -> Value {
    match result {
        Ok(value) => dict(vec![("ok", value)]),
        Err(error) => dict(vec![("error", Value::String(error.class.clone())), ("text", Value::String(error.to_string())), ("repr", Value::String(error.repr()))]),
    }
}

/// `expected` with the temporary directory's placeholder replaced.
pub fn located(expected: &Value, placeholder: &str, directory: &Path) -> Value { json(&doc::dumps(expected).replace(placeholder, &s(directory))) }

// ------------------------------------------------------------------ processes

/// A child that waits on its standard input and ends when it is closed: a real other
/// process that no test has to signal.
pub struct Idle(pub std::process::Child);

impl Idle {
    pub fn new() -> Idle {
        use std::process::{Command, Stdio};
        Idle(Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("cat"))
    }
    pub fn pid(&self) -> i64 { self.0.id() as i64 }
    /// Return the child's exit status if it has already exited.
    pub fn poll(&mut self) -> Option<i32> { self.0.try_wait().unwrap().map(system::returncode) }
}

impl Drop for Idle {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

/// Kernel wrapper that panics if any signal syscall is reached.
/// Everything else uses the real kernel (reads of /proc, PID descriptors).
pub struct Sends;

impl Kernel for Sends {
    fn pidfd_send(&self, _descriptor: RawFd, _signum: i32) -> Result<()> { panic!("pidfd_send_signal") }
    fn killpg(&self, _pgid: i64, _signum: i32) -> Result<()> { panic!("killpg") }
}

/// One process of the fake /proc.
#[derive(Clone, Debug)]
pub struct Proc {
    pub comm: &'static str,
    pub state: &'static str,
    pub pgrp: i64,
    pub session: i64,
    pub start: &'static str,
}

pub fn process(comm: &'static str, state: &'static str, pgrp: i64, session: i64, start: &'static str) -> Proc { Proc { comm, state, pgrp, session, start } }

#[derive(Default)]
pub struct KernelState {
    /// pid -> process, in the order /proc lists them.
    pub procs: Vec<(i64, Proc)>,
    /// name -> the text of /proc/<name>/stat (None: unreadable).
    pub raw: Vec<(String, Option<String>)>,
    pub cgroups: Vec<(i64, String)>,
    pub extra: Vec<String>,
    /// Processes that appear after the next sends.
    pub forks: VecDeque<Vec<(i64, Proc)>>,
    pub sent: Vec<(i64, i32)>,
    pub closed: Vec<RawFd>,
    pub slept: Vec<f64>,
    pub groups: Vec<(i64, i32)>,
}

/// Fake `/proc` view where `pidfd_send(SIGKILL)` removes processes.
/// PID descriptors are `1000 + pid`.
pub struct FakeKernel {
    pub pid: i64,
    pub pgrp: i64,
    pub sid: i64,
    pub boot: Option<String>,
    pub state: Mutex<KernelState>,
}

impl FakeKernel {
    pub fn new(procs: Vec<(i64, Proc)>) -> FakeKernel {
        FakeKernel { pid: 100, pgrp: 100, sid: 100, boot: Some("boot-1\n".into()), state: Mutex::new(KernelState { procs, ..Default::default() }) }
    }
    pub fn ids(mut self, pid: i64, pgrp: i64, sid: i64) -> FakeKernel {
        (self.pid, self.pgrp, self.sid) = (pid, pgrp, sid);
        self
    }
    pub fn raw(self, name: &str, text: Option<&str>) -> FakeKernel {
        self.state.lock().unwrap().raw.push((name.to_string(), text.map(str::to_string)));
        self
    }
    pub fn cgroup(self, pid: i64, text: &str) -> FakeKernel {
        self.state.lock().unwrap().cgroups.push((pid, text.to_string()));
        self
    }
    pub fn extra(self, names: &[&str]) -> FakeKernel {
        self.state.lock().unwrap().extra = names.iter().map(|n| n.to_string()).collect();
        self
    }
    pub fn forks(self, forks: Vec<Vec<(i64, Proc)>>) -> FakeKernel {
        self.state.lock().unwrap().forks = forks.into();
        self
    }
    pub fn sent(&self) -> Vec<(i64, i32)> { self.state.lock().unwrap().sent.clone() }
    pub fn groups(&self) -> Vec<(i64, i32)> { self.state.lock().unwrap().groups.clone() }
    pub fn left(&self) -> Vec<i64> {
        let mut pids: Vec<i64> = self.state.lock().unwrap().procs.iter().map(|(pid, _)| *pid).collect();
        pids.sort();
        pids
    }
    /// Snapshot the recorded fake kernel trace (signals, closes, sleeps, groups, live pids).
    pub fn record(&self) -> Vec<(&'static str, Value)> {
        let state = self.state.lock().unwrap();
        let pairs = |items: &Vec<(i64, i32)>| Value::Array(items.iter().map(|(a, b)| list(vec![Value::int(*a as i128), Value::int(*b as i128)])).collect());
        let mut left: Vec<i64> = state.procs.iter().map(|(pid, _)| *pid).collect();
        left.sort();
        vec![
            ("sent", pairs(&state.sent)),
            ("closed", Value::Array(state.closed.iter().map(|fd| Value::int(*fd as i128)).collect())),
            ("slept", Value::Array(state.slept.iter().map(|s| Value::float(*s)).collect())),
            ("groups", pairs(&state.groups)),
            ("left", Value::Array(left.into_iter().map(|pid| Value::int(pid as i128)).collect())),
        ]
    }
    /// Record both the call outcome and kernel trace.
    pub fn outcome(&self, result: Result<Value>) -> Value {
        let mut out = attempt(result);
        for (key, value) in self.record() {
            out.as_dict_mut().unwrap().set(key, value);
        }
        out
    }
}

fn no_such_process() -> Error { Error::os(libc::ESRCH, None) }

impl Kernel for FakeKernel {
    fn getpid(&self) -> i64 { self.pid }
    fn getpgrp(&self) -> i64 { self.pgrp }
    fn getsid(&self) -> i64 { self.sid }
    fn getpgid(&self, pid: i64) -> Result<i64> {
        let state = self.state.lock().unwrap();
        state.procs.iter().find(|(p, _)| *p == pid).map(|(_, process)| process.pgrp).ok_or_else(no_such_process)
    }
    fn proc_stat(&self, name: &str) -> Result<String> {
        let state = self.state.lock().unwrap();
        if let Some((_, text)) = state.raw.iter().find(|(n, _)| n == name) {
            return text.clone().ok_or_else(|| Error::os(libc::EACCES, None));
        }
        let found = name.parse::<i64>().ok().filter(|_| doc::isdigit(name)).and_then(|pid| state.procs.iter().find(|(p, _)| *p == pid));
        match found {
            Some((_, p)) => Ok(format!("{name} ({}) {} 1 {} {} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 {} 1000 10\n", p.comm, p.state, p.pgrp, p.session, p.start)),
            None => Err(Error::os(libc::ENOENT, None)),
        }
    }
    fn boot_id(&self) -> Result<String> { self.boot.clone().ok_or_else(|| Error::os(libc::ENOENT, None)) }
    fn proc_cgroup(&self, pid: i64) -> Result<String> {
        let state = self.state.lock().unwrap();
        state.cgroups.iter().find(|(p, _)| *p == pid).map(|(_, text)| text.clone()).ok_or_else(|| Error::os(libc::ENOENT, None))
    }
    fn proc_entries(&self) -> Result<Vec<String>> {
        let state = self.state.lock().unwrap();
        let mut names: Vec<String> = state.procs.iter().map(|(pid, _)| pid.to_string()).collect();
        for (name, _) in &state.raw {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names.extend(state.extra.iter().cloned());
        Ok(names)
    }
    fn pidfd_open(&self, pid: i64) -> Result<RawFd> {
        let state = self.state.lock().unwrap();
        if !state.procs.iter().any(|(p, _)| *p == pid) {
            return Err(no_such_process());
        }
        Ok(1000 + pid as RawFd)
    }
    fn pidfd_send(&self, descriptor: RawFd, signum: i32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let pid = descriptor as i64 - 1000;
        if !state.procs.iter().any(|(p, _)| *p == pid) {
            return Err(no_such_process());
        }
        state.sent.push((pid, signum));
        if signum == libc::SIGKILL {
            state.procs.retain(|(p, _)| *p != pid);
        }
        if let Some(born) = state.forks.pop_front() {
            state.procs.extend(born);
        }
        Ok(())
    }
    fn close(&self, descriptor: RawFd) -> Result<()> { self.state.lock().unwrap().closed.push(descriptor); Ok(()) }
    fn killpg(&self, pgid: i64, signum: i32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.groups.push((pgid, signum));
        if !state.procs.iter().any(|(_, p)| p.pgrp == pgid) {
            return Err(no_such_process());
        }
        Ok(())
    }
    fn sleep(&self, seconds: f64) { self.state.lock().unwrap().slept.push(seconds) }
}

// ------------------------------------------------------------------ observe

/// vms.CG, where no test replaces it.
pub const CG: &str = driver::driver::CG;

/// One observation of the fleet `request` names, with the VM pool at `cg`: `request` is
/// read as an observe request, with no fleet id (`""`) and the reclaimer ledger's tail
/// (cursor -1) where it names none.
pub fn observe_at(world: &World, cg: &Path, request: &Value) -> Value {
    let mut request = request.clone();
    let fields = request.as_object_mut().unwrap();
    fields.entry("fleet_uid").or_insert(Value::from(""));
    fields.entry("memory_after_seq").or_insert(Value::from(-1));
    let request: driver::hostops::Observe = serde_json::from_value(request).unwrap();
    let observation = driver::observe::observe(&world.deps(), cg, &request, None).unwrap_or_else(|e| panic!("observe raised {}", e.repr()));
    serde_json::to_value(observation).unwrap()
}

/// Run `observe` at the default cgroup root.
pub fn observe(world: &World, request: &Value) -> Value { observe_at(world, Path::new(CG), request) }

/// Extract the `kind` string from each issue in `observation["issues"]`.
pub fn kinds(observation: &Value) -> Vec<String> { observation.item("issues").unwrap().iter().unwrap().iter().map(|i| i.item("kind").unwrap().str()).collect() }

pub use nodecore::utilization::{CURRENT as UTILIZATION_CURRENT, PREVIOUS as UTILIZATION_PREVIOUS, folder as utilization_folder};
pub const SAMPLE_INTERVAL_S: f64 = nodecore::utilization::SAMPLE_INTERVAL_S as f64;

/// Parse JSON lines from a file, returning an empty vector if the file does not exist.
pub fn json_lines(path: &Path) -> Vec<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.lines().map(json).collect(),
        Err(_) => Vec::new(),
    }
}

fn memory_error(error: driver::memreclaim::errors::Error) -> Error {
    Error::new(&error.class, error.text)
}

fn memory_row(record: driver::memreclaim::ledger::Record) -> Result<Value> {
    Ok(serde_json::Value::Object(record))
}

pub fn ledger_append(work: &Path, record: &Value) -> Result<Value> {
    let record = record.clone();
    let record = match record.clone() {
        serde_json::Value::Object(record) => record,
        _ => panic!("a ledger record is an object"),
    };
    memory_row(driver::memreclaim::ledger::ledger_append(work, record).map_err(memory_error)?)
}

/// The fleet event ledger an observation records memory failures and agent stops in
/// (memreclaim's), its calls kept in the record.
pub fn observer(rec: &Arc<Recorder>) {
    rec.on("ledger.append", |c| {
        ledger_append(&c.path("work"), &c.get("entry"))?;
        Ok(Value::Null)
    });
}

// ------------------------------------------------------------------ fixture process worlds

pub const GROUP: &str = "0::/multiplet.slice/g\n";

/// `SLEEPER`: one other process, pid 500, leading its own group and session.
pub fn sleeper() -> Vec<(i64, Proc)> { vec![(500, process("sleep", "S", 500, 500, "777"))] }

/// `ME`: the identity of the sleeper.
pub fn sleeper_identity() -> Value { json(r#"{"pid": 500, "start_ticks": "777", "boot_id": "boot-1"}"#) }

/// `SESSION`: this process (100) leads a session with a worker, an orphan in its own
/// group and a zombie; 300 is of another session.
pub fn session() -> Vec<(i64, Proc)> {
    vec![
        (100, process("leader", "S", 100, 100, "10")),
        (200, process("worker", "S", 100, 100, "20")),
        (201, process("orphan", "S", 201, 100, "21")),
        (300, process("other", "S", 300, 7, "30")),
        (400, process("dead", "Z", 100, 100, "40")),
    ]
}

/// `CHILD`: a child (500) leading its own session with a grandchild and a process in its
/// own group; 300 is of another session.
pub fn child_session() -> Vec<(i64, Proc)> {
    vec![
        (100, process("me", "S", 100, 100, "10")),
        (500, process("child", "S", 500, 500, "50")),
        (501, process("grandchild", "S", 500, 500, "51")),
        (502, process("own-group", "S", 502, 500, "52")),
        (300, process("other", "S", 300, 7, "30")),
    ]
}

// ------------------------------------------------------------------ forked children

/// A forked child of this process (no exec: it holds a copy of every descriptor this
/// process had), which waits until it is released (one byte on a pipe; no signal). After
/// the fork the child makes only raw system calls.
pub struct Forked {
    pub pid: libc::pid_t,
    release: RawFd,
}

/// What a forked child does before it waits.
pub enum Task<'a> {
    /// Nothing.
    Wait,
    /// Acquire a non-blocking exclusive POSIX record lock on the file.
    Lock(&'a Path),
}

impl Forked {
    /// Fork; the child does `task`, says it is ready, and waits. Panics if the child could
    /// not do its task.
    pub fn new(task: Task<'_>) -> Forked {
        use std::os::unix::ffi::OsStrExt;
        let path = match &task {
            Task::Lock(path) => Some(std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap()),
            Task::Wait => None,
        };
        let (mut ready, mut release) = ([0 as RawFd; 2], [0 as RawFd; 2]);
        unsafe {
            assert_eq!(libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC), 0);
            assert_eq!(libc::pipe2(release.as_mut_ptr(), libc::O_CLOEXEC), 0);
            let pid = libc::fork();
            assert!(pid >= 0, "fork");
            if pid == 0 {
                let mut answer = [b'y'];
                if let Some(path) = &path {
                    if !try_record_lock(path) {
                        answer = [b'n'];
                    }
                }
                libc::write(ready[1], answer.as_ptr() as *const libc::c_void, 1);
                let mut byte = [0u8];
                libc::read(release[0], byte.as_mut_ptr() as *mut libc::c_void, 1);
                libc::_exit(0);
            }
            libc::close(ready[1]);
            libc::close(release[0]);
            let mut answer = [0u8];
            assert_eq!(libc::read(ready[0], answer.as_mut_ptr() as *mut libc::c_void, 1), 1);
            libc::close(ready[0]);
            let child = Forked { pid, release: release[1] };
            assert_eq!(answer[0], b'y', "the forked child could not take the lock");
            child
        }
    }
}

impl Drop for Forked {
    fn drop(&mut self) {
        unsafe {
            libc::write(self.release, [1u8].as_ptr() as *const libc::c_void, 1);
            libc::close(self.release);
            let mut status = 0;
            libc::waitpid(self.pid, &mut status, 0);
        }
    }
}

/// Open `path` read-write and attempt a non-blocking exclusive `F_SETLK` record lock
/// (which stays held while the child process lives). Uses only async-signal-safe syscalls.
unsafe fn try_record_lock(path: &std::ffi::CStr) -> bool {
    let fd = libc::open(path.as_ptr(), libc::O_RDWR);
    if fd < 0 {
        return false;
    }
    let mut lock: libc::flock = std::mem::zeroed();
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    libc::fcntl(fd, libc::F_SETLK, &lock) == 0
}

/// Forked child probe that checks whether another process can acquire the record lock
/// on `path` (exit code 0 if acquired).
pub fn another_process_can_lock(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    unsafe {
        let pid = libc::fork();
        assert!(pid >= 0, "fork");
        if pid == 0 {
            libc::_exit(if try_record_lock(&path) { 0 } else { 1 });
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        assert!(libc::WIFEXITED(status));
        libc::WEXITSTATUS(status) == 0
    }
}

/// Replace wall-clock timestamps in a JSON value with `"<time>"`.
pub fn timeless(value: &Value) -> Value {
    match value {
        Value::Object(d) => {
            let mut out = JsonMap::new();
            for (key, item) in d.iter() {
                let clock = matches!(key.as_str(), "at" | "until" | "last_at") && item.is_float();
                out.set(key, if clock { serde_json::json!("<time>") } else { timeless(item) });
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(timeless).collect()),
        other => other.clone(),
    }
}

/// Strict JSON equality preserving integer vs float types (`1` != `1.0`).
pub fn assert_same(got: &Value, want: &Value) {
    assert_eq!(doc::encode(got).unwrap(), doc::encode(want).unwrap());
}

/// Current Unix epoch time in seconds.
pub fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }

/// This test process's own start-time identity.
pub fn own_identity() -> Value { system::pid_identity(std::process::id() as i64).expect("our own identity") }

/// Fleet specs used by the observation tests.
pub mod specs {
    pub const SPEC_UTILIZATION_TWO: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "util-test"}, "spec": {"agents": [{"id": "a-vm-0", "vm": "vm-0"}, {"id": "a-vm-1", "vm": "vm-1"}], "command": "test", "images": {"worker": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"cpuQuota": 0.5, "id": "vm-0", "image": "worker", "memoryMiB": 1024, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 2}, {"id": "vm-1", "image": "worker", "memoryMiB": 1024, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1}]}}"####;
    pub const SPEC_UTILIZATION_BURST: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "util-test"}, "spec": {"agents": [{"id": "a-vm-0", "vm": "vm-0"}], "command": "test", "images": {"worker": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"id": "vm-0", "image": "worker", "memoryLimitMiB": 2048, "memoryMiB": 1024, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1}]}}"####;
    pub const SPEC_MEMRECLAIM_BURST: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "burst-test"}, "spec": {"agents": [{"id": "a", "vm": "vm-0"}], "command": "test", "images": {"worker": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"id": "vm-0", "image": "worker", "memoryLimitMiB": 2048, "memoryMiB": 1024, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1}]}}"####;
    pub const SPEC_MEMRECLAIM_PLAIN: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "burst-test"}, "spec": {"agents": [{"id": "a", "vm": "vm-0"}], "command": "test", "images": {"worker": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"id": "vm-0", "image": "worker", "memoryMiB": 512, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1}]}}"####;
    pub const SPEC_SAFETY: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "b"}, "spec": {"agents": [{"id": "a", "vm": "vm-0"}], "command": "t", "images": {"worker": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"id": "vm-0", "image": "worker", "memoryLimitMiB": 1024, "memoryMiB": 512, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1}]}}"####;
    pub const SPEC_EGRESS_PROXY: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "p"}, "spec": {"agents": [{"id": "a", "vm": "vm-0"}], "command": "t", "images": {"w": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"id": "vm-0", "image": "w", "memoryMiB": 512, "network": {"capture": "proxy", "captureContent": false, "internet": true}, "vcpu": 1}]}}"####;
    pub const SPEC_EGRESS_CONNECTIONS: &str = r####"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "p"}, "spec": {"agents": [{"id": "a", "vm": "vm-0"}], "command": "t", "images": {"w": {"base": "golden"}}, "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running", "vms": [{"id": "vm-0", "image": "w", "memoryMiB": 512, "network": {"capture": "connections", "captureContent": false, "internet": true}, "vcpu": 1}]}}"####;
}
