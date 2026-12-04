//! The reclaimer on a temporary directory: real cgroup and proc files, records and
//! ledgers, a VMM answering the Firecracker API on a unix socket per VM, a fleet run
//! taking messages on its control socket, and the one boundary a test cannot cross
//! (stopping and booting a real VM) scripted.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use driver::memreclaim::errors::{Error, Result};
use driver::memreclaim::*;
use serde_json::{json, Map, Value};

pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct Tmp(tempfile::TempDir);

impl Tmp {
    pub fn new() -> Self {
        // Short: unix socket paths are limited to 108 bytes.
        Self(tempfile::Builder::new().prefix("mr").tempdir_in("/tmp").unwrap())
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn str(&self) -> String {
        self.path().to_string_lossy().into_owned()
    }
}

pub fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

pub fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

pub fn read_json(path: &Path) -> Value {
    json(&std::fs::read_to_string(path).unwrap())
}

pub fn dict(text: &str) -> Map<String, Value> {
    match json(text) {
        Value::Object(d) => d,
        other => panic!("not an object: {other:?}"),
    }
}

/// Helper trait for mutating test view structs in a fluent chain.
pub trait With: Sized {
    fn with(mut self, change: impl FnOnce(&mut Self)) -> Self {
        change(&mut self);
        self
    }
}
impl With for VMView {}
impl With for HostView {}

/// A balloon move a VMM was asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct Balloon(pub String, pub i64);

pub fn balloon(vm: &str, mib: i64) -> Balloon {
    Balloon(vm.to_string(), mib)
}

/// A guest's VMM: answers the Firecracker API on ``socket`` until the test ends.
#[derive(Clone)]
pub struct Guest {
    /// Each request as ``"METHOD path body"``.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// What GET /balloon/statistics answers (status, body).
    pub stats: Arc<Mutex<(u16, Value)>>,
    /// What PATCH /balloon answers.
    pub patch_status: Arc<Mutex<u16>>,
    /// Runs before a GET is answered (a guest that grows meanwhile).
    pub on_get: Arc<Mutex<Option<Box<dyn Fn() + Send>>>>,
}

pub fn guest(socket: &Path) -> Guest {
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let guest = Guest {
        requests: Arc::default(),
        stats: Arc::new(Mutex::new((200, json!({"target_mib": 0, "actual_mib": 0})))),
        patch_status: Arc::new(Mutex::new(204)),
        on_get: Arc::default(),
    };
    let served = guest.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let served = served.clone();
            std::thread::spawn(move || served.answer(stream));
        }
    });
    guest
}

impl Guest {
    fn answer(&self, stream: UnixStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                break;
            }
            if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body = String::from_utf8(body).unwrap();
        lock(&self.requests).push(format!("{method} {path} {body}").trim_end().to_string());
        let (status, answer) = if method == "GET" {
            if let Some(grow) = lock(&self.on_get).as_ref() {
                grow();
            }
            let (status, stats) = lock(&self.stats).clone();
            (status, stats.to_string())
        } else {
            (*lock(&self.patch_status), String::new())
        };
        let mut stream = stream;
        let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{answer}", answer.len());
    }

    /// The balloon sizes PATCHed, in order.
    pub fn patched(&self) -> Vec<i64> {
        lock(&self.requests)
            .iter()
            .filter_map(|r| r.strip_prefix("PATCH /balloon "))
            .map(|body| json(body)["amount_mib"].as_i64().unwrap())
            .collect()
    }
}

/// A message a fleet's run took: (target, text).
pub type Message = (String, String);

/// A fleet's run: takes events on ``work``'s control socket and answers each.
pub fn run(work: &Path) -> Arc<Mutex<Vec<Message>>> {
    let socket = work.join(kernel::affordance_control::SOCKET);
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let taken: Arc<Mutex<Vec<Message>>> = Arc::default();
    let record = taken.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let event = json(line.trim_end());
                let text = event["payload"]["text"].as_str().unwrap_or("").to_string();
                lock(&record).push((event["target"].as_str().unwrap_or("").to_string(), text));
                let _ = writeln!(writer, "{}", json!({"type": "result", "id": event["id"], "value": null}));
                line.clear();
            }
        }
    });
    taken
}

type Hook<T> = Mutex<Option<Box<dyn Fn() -> Result<T> + Send + Sync>>>;

/// The VM boundary: VMM sockets are real; stopping and booting a VM is scripted.
#[derive(Default)]
pub struct TestVmm {
    pub stop: Hook<resources::vms::records::StopReport>,
    /// Called with the balloon the VM boots with.
    pub start: Mutex<Option<Box<dyn Fn(i64) -> Result<()> + Send + Sync>>>,
    pub ready: Hook<()>,
}

pub fn stopped(vm: &str) -> resources::vms::records::StopReport {
    serde_json::from_value(json!({
        "vm": vm, "identity": {"pid": 2, "start_ticks": "1"}, "sync_confirmed": true, "stop_mode": "sync", "at": 1.0
    }))
    .unwrap()
}

impl Vmm for TestVmm {
    fn connect(&self, sock: &Path, _timeout: f64) -> Result<VmmSocket> {
        UnixStream::connect(sock).map(VmmSocket::Unix).map_err(|error| Error::io(&error, Some(sock)))
    }
    fn stop(&self, _work: &Path, vm_id: &str, _address: &resources::vms::Address) -> Result<resources::vms::records::StopReport> {
        lock(&self.stop).as_ref().map_or_else(|| Ok(stopped(vm_id)), |stop| stop())
    }
    fn start(&self, _: &str, _: &Path, _: &resources::vms::VmSpec, _: &resources::vms::Address, _: &Config, _: &Path, balloon_mib: i64, _: Option<&meter::authority::Permission>) -> Result<()> {
        lock(&self.start).as_ref().map_or(Ok(()), |start| start(balloon_mib))
    }
    fn ready(&self, _: &Path, _: &resources::vms::VmSpec, _: &resources::vms::Address, _: f64) -> Result<()> {
        lock(&self.ready).as_ref().map_or(Ok(()), |ready| ready())
    }
    fn settle_cpu(&self, _: &str, _: &resources::vms::VmSpec) -> Result<()> {
        Ok(())
    }
}

/// A reclaimer's environment in ``root``: no cgroup filesystem, no meminfo.
pub fn env(root: &Path, vmm: Arc<TestVmm>) -> Env {
    Env { vmm, paths: Paths::under(&root.join("cgroup"), root.join("meminfo")) }
}

/// Mark the fleet at ``work`` running for ``vm`` in the node's execution meter.
pub fn running(work: &Path, uid: &str, vm: &str) {
    let shape = meter::execution_meter::VmShape { id: vm.into(), vcpu: None, cpu_quota: None, memory_mib: 256 };
    let permission: meter::authority::Permission =
        serde_json::from_value(json!({"uid": uid, "workspace": work})).unwrap();
    meter::execution_meter::Meter::new().ensure(work, &shape, &permission).unwrap();
}

/// Publish the fleet's execution authority (running, these VMs) and give each VM the
/// permission it was started under.
pub fn authorize(work: &Path, uid: &str, vms: &[String], sequence: i64) {
    let snapshot = json!({
        "version": 1, "mode": "managed", "uid": uid, "workspace": work, "generation": 1, "epoch": 1,
        "sequence": sequence, "requested": "running", "effective": "running", "constraints": [],
        "layout_digest": "a".repeat(64), "vms": vms, "bindings": {},
    });
    nodecore::authority::publish(&driver::memreclaim::runtime::peers::Node, &snapshot.to_string()).unwrap();
    let permission = serde_json::from_value::<nodecore::control::Snapshot>(snapshot).unwrap().permission();
    for vm in vms {
        vm_record(&work, vm, None, Some(json!({"permission": permission})));
    }
}

/// Ask the node for ``mib`` of host memory, as a waiting start does.
pub fn demand(host_root: &Path, mib: i64) {
    resources::ledger::Ledger::new(host_root).unwrap().demand("waiting", mib, 600.0, None).unwrap();
}

/// Place fleets in the node's resource ledger.
pub fn place(host_root: &Path, allocations: Value) {
    resources::ledger::Ledger::new(host_root).unwrap().replace(allocations.as_object().unwrap()).unwrap();
}

/// The identity of a process that runs now (this test).
pub fn me() -> kernel::process::Identity {
    kernel::process::Identity::of(std::process::id().into()).unwrap()
}

pub fn refs(views: Vec<VMView>) -> Vec<ViewRef> {
    views.into_iter().map(ViewRef::new).collect()
}

pub fn kinds(actions: &[Action]) -> Vec<String> {
    actions.iter().map(|a| a.kind.as_str().to_owned()).collect()
}

/// ``[(a.kind, a.target_mib) for a in actions]``.
pub fn kind_targets(actions: &[Action]) -> Vec<(String, i64)> {
    actions.iter().map(|a| (a.kind.as_str().to_owned(), a.target_mib)).collect()
}

/// ``[(a.kind, a.vm.vm_id, a.target_mib) for a in actions]``.
pub fn kind_vm_targets(actions: &[Action]) -> Vec<(String, String, i64)> {
    actions.iter().map(|a| (a.kind.as_str().to_owned(), a.vm.get().vm_id.clone(), a.target_mib)).collect()
}

pub fn num(record: &Map<String, Value>, key: &str) -> f64 {
    record.get(key).and_then(Value::as_f64).unwrap_or_else(|| panic!("no number {key} in {record:?}"))
}

pub fn text(record: &Map<String, Value>, key: &str) -> String {
    record.get(key).and_then(Value::as_str).unwrap_or_else(|| panic!("no text {key} in {record:?}")).to_string()
}

/// A reclaimer on a temporary node, as a pass sees it: the test's own host and views,
/// its ``now``. Every VM gets a fleet directory, a VMM socket, a plan and an address; the
/// fleet runs and takes messages.
pub struct Rig {
    pub tmp: Tmp,
    pub vmm: Arc<TestVmm>,
    pub now: f64,
    pub host: HostView,
    pub views: Vec<ViewRef>,
    pub reclaimer: Reclaimer,
    pub guests: BTreeMap<String, Guest>,
    pub messages: BTreeMap<PathBuf, Arc<Mutex<Vec<Message>>>>,
    sequence: i64,
}

pub fn rig(s: &Settings, host: HostView) -> Rig {
    let tmp = Tmp::new();
    let vmm = Arc::new(TestVmm::default());
    let config = json!({"hostRoot": tmp.str(), "memoryReclaim": s});
    use_platform(config.as_object().unwrap());
    let reclaimer = Reclaimer::new(rec(config), env(tmp.path(), vmm.clone())).unwrap();
    Rig { tmp, vmm, now: 1000.0, host, views: Vec::new(), reclaimer, guests: BTreeMap::new(), messages: BTreeMap::new(), sequence: 0 }
}

impl Rig {
    pub fn work(&self) -> PathBuf {
        self.tmp.path().join("projects/f")
    }

    pub fn set_views(&mut self, views: &[ViewRef]) {
        for view in views {
            let mut v = view.get();
            let work = v.work.get_or_insert_with(|| self.tmp.path().join("projects/f")).clone();
            if !self.messages.contains_key(&work) {
                self.messages.insert(work.clone(), run(&work));
            }
            if !self.guests.contains_key(&v.vm_id) {
                running(&work, &v.uid, &v.vm_id);
                let socket = self.tmp.path().join("vmm").join(format!("{}.sock", v.vm_id));
                self.guests.insert(v.vm_id.clone(), guest(&socket));
                v.socket = Some(socket);
            }
            if v.plan.is_none() {
                v.plan = Some(serde_json::from_value(json!({"id": v.vm_id, "image": "worker", "memoryMiB": v.guarantee_mib, "memoryLimitMiB": v.limit_mib})).unwrap());
            }
            if v.address.is_none() {
                v.address = Some(serde_json::from_value(json!({"ip": "10.128.1.2", "gateway": "10.128.1.1", "mac": "m", "tap": "t"})).unwrap());
            }
        }
        let mut by_work: BTreeMap<PathBuf, (String, Vec<String>)> = BTreeMap::new();
        for view in views {
            let v = view.get();
            by_work.entry(v.work.clone().unwrap()).or_insert_with(|| (v.uid.clone(), Vec::new())).1.push(v.vm_id.clone());
        }
        self.sequence += 1;
        for (work, (uid, vms)) in by_work {
            authorize(&work, &uid, &vms, self.sequence);
        }
        self.views = views.to_vec();
    }

    pub fn set_host(&mut self, host: HostView) {
        self.host = host;
    }

    pub fn advance(&mut self, seconds: f64) {
        self.now += seconds;
    }

    /// One pass; a restart it started has ended when it returns.
    pub fn pass(&mut self) -> Vec<Action> {
        let actions = self.reclaimer.pass(self.now, self.host.clone(), self.views.clone()).unwrap();
        self.reclaimer.finish();
        actions
    }

    /// A pass, then ``seconds`` later.
    pub fn step(&mut self, seconds: f64) {
        self.pass();
        self.advance(seconds);
    }

    /// Every balloon move the VMMs were asked for, by VM.
    pub fn balloons(&self) -> Vec<Balloon> {
        self.guests.iter().flat_map(|(vm, g)| g.patched().into_iter().map(|mib| balloon(vm, mib))).collect()
    }

    /// The fleet's ledger records of ``kind``.
    pub fn records(&self, kind: &str) -> Vec<Map<String, Value>> {
        let mut found: Vec<_> = self.messages.keys()
            .flat_map(|work| ledger_tail(work, 1000).unwrap())
            .filter(|r| r.get("kind").and_then(Value::as_str) == Some(kind))
            .collect();
        found.sort_by(|a, b| a["at"].as_f64().partial_cmp(&b["at"].as_f64()).unwrap());
        found
    }

    /// Every message the fleets' runs took.
    pub fn messages(&self) -> Vec<Message> {
        self.messages.values().flat_map(|m| lock(m).clone()).collect()
    }

    /// The VM's memory.json as the pass saved it.
    pub fn saved(&self, vm: &str) -> VmState {
        serde_json::from_value(read_json(&self.work().join("vms").join(vm).join("memory.json"))).unwrap()
    }

    pub fn state_json(&self) -> Map<String, Value> {
        match read_json(&self.tmp.path().join("memreclaim/state.json")) {
            Value::Object(d) => d,
            other => panic!("state.json is {other:?}"),
        }
    }
}

/// This thread reads the config a platform config would import (what it refuses is returned).
pub fn use_platform(config: &Map<String, Value>) -> Vec<String> {
    let (snapshot, refused) = multiplet_config::from_platform(&Value::Object(config.clone()));
    multiplet_config::set_thread(snapshot);
    refused
}

/// The reclaimer's settings under the config a platform config would import: its
/// knobs (memoryReclaim, hostReserveMiB) are config store keys now.
pub fn platform_settings(config: &Map<String, Value>) -> Result<Settings> {
    if let Some(problem) = use_platform(config).first() {
        return Err(Error::value(problem.clone()));
    }
    driver::memreclaim::settings()
}

/// Return a copy of `Settings` with one platform key replaced.
pub trait Override {
    fn with_key(&self, key: &str, value: impl Into<Value>) -> Settings;
}
impl Override for Settings {
    fn with_key(&self, key: &str, value: impl Into<Value>) -> Settings {
        let mut s = serde_json::to_value(self).unwrap();
        s[key] = value.into();
        serde_json::from_value(s).unwrap()
    }
}

pub use driver::memreclaim::state::VmState;

/// A VM's reclaim state from its memory.json text.
pub fn state(text: &str) -> VmState {
    serde_json::from_str(text).expect("a VM state")
}

/// A ledger record (or platform config) from a JSON object.
pub fn rec(value: Value) -> driver::memreclaim::ledger::Record {
    match value {
        Value::Object(record) => record,
        other => panic!("not an object: {other}"),
    }
}

/// VM `vm`'s record: its monitor and its boot, each when given.
pub fn vm_record(work: &Path, vm: &str, process: Option<Value>, incarnation: Option<Value>) {
    resources::vms::record::update(work, vm, |held| {
        if let Some(process) = process {
            held.process = serde_json::from_value(process).unwrap();
        }
        if let Some(incarnation) = incarnation {
            held.incarnation = Some(serde_json::from_value(incarnation).unwrap());
        }
        Ok(())
    })
    .unwrap();
}

/// A booted VM's incarnation with its monitor's socket and its group.
pub fn booted(socket: &Path, cgroup: &Path) -> Value {
    json!({"cgroup": cgroup, "resourceContract": 1, "at": 1.0, "socket": socket,
        "jail": {"id": "j", "uid": 1, "chroot": "/c", "netns": "/n"},
        "address": {"ip": "10.1.0.2", "gateway": "10.1.0.1", "mac": "06:00:00:00:00:01", "tap": "t0"},
        "console_offset": 0, "disk_model": "clone", "readiness": "ssh", "boot_nonce": "n1",
        "launch_seconds_cumulative": {}, "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0},
        "memory_events_at_start": {}})
}
