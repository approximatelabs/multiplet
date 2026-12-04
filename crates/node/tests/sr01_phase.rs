//! SR-01 for the fleet phase: the controller's own transitions through a host (a fake
//! host driver, over the host socket) leave no phase stored anywhere. Deleting
//! every derived cache (the L1 heads, the console summaries, the usage fold) and opening
//! the node again gives the same public output, byte for byte, at every step.
//! Beside the plain cycle: a runtime-incompatible start, a capacity rejection, a verified
//! host retirement, a maintenance drain, and a stop or maintenance withdrawn before cleanup.
use driver::doc::Value;
use driver::doc::DocExt as _;
use nodecore::{authority, Result};
use std::path::{Path, PathBuf};

#[path = "../../nodecore/tests/support/fake_host.rs"]
mod fake_host;

struct Host;
impl authority::Host for Host {
    fn time(&self) -> Result<f64> {
        Ok(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64())
    }
    fn request_pause(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    fn meter_view(&self, work: &Path, _: bool) -> Result<Option<authority::UsageView>> {
        Ok(multiplet_meter::execution_meter::Meter::new().view(work, Default::default()).unwrap())
    }
}

/// The execution meter the host keeps: told of each start (ready) and stop.
fn update_meter(work: &Path, spec: Option<&Value>, running: bool, permission: &Value) -> Result<()> {
    let mut fields = serde_json::json!({"running": running, "permission": permission});
    if let Some(spec) = spec {
        fields["spec"] = spec.clone();
    }
    if running {
        fields["ready"] = true.into();
    }
    let update = multiplet_meter::execution_meter::Update::from_json(fields).unwrap();
    multiplet_meter::execution_meter::Meter::new().update(work, update).unwrap();
    Ok(())
}

/// One-shot host answers: the next request for an operation gets that driver error code and
/// message.
type Faults = std::sync::Arc<std::sync::Mutex<Vec<(&'static str, &'static str, String)>>>;

/// A fault whose message names its code.
fn simulated(operation: &'static str, code: &'static str) -> (&'static str, &'static str, String) {
    (operation, code, format!("simulated {code}"))
}

/// The host: the fake host driver behind the node's host socket.
fn serve(control: PathBuf, socket: PathBuf, faults: Faults) {
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (control, faults) = (control.clone(), faults.clone());
            let _ = nodecore::host_socket::serve_connection(client.unwrap(), &control.clone(), |_| unreachable!(), move |request| {
                let operation = request.item("operation")?.str();
                if operation == "capabilities" {
                    return Ok(fake_host::advertised(&["start", "stop", "reconcile", "recover", "message", "messages", "observe", "cold_stop", "setup_internet", "build", "connection_logging", "network_isolation"]));
                }
                let mut faults = faults.lock().unwrap();
                if let Some(i) = faults.iter().position(|(op, _, _)| *op == operation) {
                    let (_, code, message) = faults.remove(i);
                    return Ok(serde_json::json!({"error" : message, "code" : code}));
                }
                drop(faults);
                fake_host::call_with(request, &Host, Some(update_meter))
            });
        }
    });
}

struct Node {
    _dir: tempfile::TempDir,
    control: PathBuf,
    faults: Faults,
    seen: Vec<String>,
}
impl Node {
    fn new() -> Self {
        // Hermetic: the store lives under the build directory, whose filesystem may be past
        // the 85% admission watermark (starts would wait "for disk space"). Only a full disk
        // holds a start here.
        multiplet_config::set_thread(multiplet_config::config_with(serde_json::json!({"storage.admission_watermark_pct": 100.0})));
        let dir = tempfile::tempdir_in(std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)).unwrap();
        let control = dir.path().join("control");
        let host = dir.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        let platform = dir.path().join("platform.json");
        std::fs::write(&platform, serde_json::json!({"hostRoot": host, "controlRoot": control, "capacity": {"cpu": 8, "memoryMiB": 16384, "vms": 8}}).to_string()).unwrap();
        let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
        store.set("backend", &serde_json::json!({"kind" : "command", "platform" : platform.as_path()})).unwrap();
        store.set("capacity", &driver::doc::loads(r#"{"cpu": 8, "memoryMiB": 16384, "vms": 8}"#).unwrap()).unwrap();
        let faults = Faults::default();
        serve(control.clone(), host.join("control.sock"), faults.clone());
        let mut n = Node { _dir: dir, control, faults, seen: vec![] };
        let manifest = driver::doc::loads(r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"tiny","labels":{}},
            "spec":{"command":"Report the distribution.","state":"running","lifetime":{"seconds":3600},"priority":0,"images":{"worker":{"base":"golden"}},"vms":[{"id":"vm-0","image":"worker","vcpu":1,"memoryMiB":512}],"agents":[{"id":"a-0","vm":"vm-0"}]}}"#).unwrap();
        n.command("hold", serde_json::json!({"enabled" : false}));
        n.command("submit", serde_json::json!({"manifest" : manifest}));
        n
    }
    fn controller(&self) -> controller::Controller<node::env::NodeEnv> {
        node::env::controller(node::env::NodeEnv::open(&self.control).unwrap())
    }
    /// Runs a command, then checks the phase is rebuilt from the logs (``check``).
    fn command(&mut self, action: &str, payload: Value) -> Value {
        let answer = self.controller().command(action, Some(&payload), Some("local"))
            .unwrap_or_else(|e| panic!("{action}: {}: {}", e.error.class, e.error));
        self.check();
        answer
    }
    /// Ticks until the fleet's phase is ``phase`` (at most ten ticks).
    fn tick_until(&mut self, phase: &str) {
        for _ in 0..10 {
            if self.phase() == phase {
                return;
            }
            self.command("tick", Value::dict());
        }
        assert_eq!(self.phase(), phase, "{:?}", self.seen);
    }
    /// The public words: every fleet's lifecycle (state, phase, stop) as list/status read it.
    fn output(&self) -> String {
        let c = self.controller();
        let mut out = vec![];
        for fleet in c.views().unwrap().list().unwrap() {
            let lifecycle = serde_json::to_value(c.lifecycle(&fleet, None).unwrap()).unwrap();
            out.push(driver::doc::dumps(&Value::Array(vec![fleet.name.into(), fleet.phase.as_str().into(), lifecycle])));
        }
        out.join("\n")
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.control.join("control.sqlite")).unwrap()
    }
    /// Delete every derived cache, leaving the logs (intents, operations, effects).
    fn wipe(&self) {
        self.db().execute_batch("DELETE FROM intent_heads; UPDATE fleets SET intent=NULL; DELETE FROM fleet_console_specs;").unwrap();
        let _ = std::fs::remove_file(self.control.join("projections/usage-fold.json"));
    }
    /// The same output after the caches are deleted; the phase is recorded in ``seen``.
    fn check(&mut self) {
        let before = self.output();
        self.wipe();
        assert_eq!(self.output(), before, "the output after deleting the caches");
        if self.count("SELECT count(*) FROM fleets") > 0 {
            let phase = self.phase();
            self.seen.push(phase);
        }
    }
    fn phase(&self) -> String {
        self.controller().fleet("tiny").unwrap().phase.as_str().to_owned()
    }
    fn count(&self, query: &str) -> i64 {
        self.db().query_row(query, [], |r| r.get(0)).unwrap()
    }
    /// Every change seen is a path of legal single moves (one tick may build, admit and
    /// start): the legal fleet lifecycle phase transitions, admission first.
    fn legal(&self) {
        let legal = [("building", "queued"), ("building", "stopped"), ("queued", "starting"), ("queued", "stopped"),
                     ("starting", "running"), ("starting", "queued"), ("starting", "stopping"), ("starting", "stopped"),
                     ("running", "stopping"), ("running", "stopped"), ("stopping", "stopped"), ("stopping", "running"),
                     ("stopped", "queued"), ("stopped", "building")];
        let reachable = |from: &str, to: &str| {
            let mut frontier = vec![from.to_string()];
            let mut visited = std::collections::BTreeSet::new();
            while let Some(p) = frontier.pop() {
                for (a, b) in legal {
                    if a == p && visited.insert(b) {
                        frontier.push(b.to_string());
                    }
                }
            }
            visited.contains(to)
        };
        assert_eq!(self.seen.first().map(String::as_str), Some("building"));
        for pair in self.seen.windows(2).filter(|p| p[0] != p[1]) {
            assert!(reachable(&pair[0], &pair[1]), "{:?}", self.seen);
        }
    }
}

#[test]
fn the_phase_is_rebuilt_from_the_logs_at_every_step() {
    let mut n = Node::new();
    n.tick_until("running");
    n.command("stop", serde_json::json!({"name" : "tiny", "reason" : "requested"}));
    n.tick_until("stopped");
    let repeated = n.command("stop", serde_json::json!({"name" : "tiny", "reason" : "operator"}));
    assert_eq!(repeated.item("control").unwrap().item("stop_reason").unwrap(), &serde_json::Value::from("requested"));
    let work = n.controller().workspace(repeated.item("workspace").unwrap().as_str().unwrap());
    let stopped_at = repeated.item("control").unwrap().item("stopped_at").unwrap().number();
    assert_eq!(multiplet_meter::authority::stopped_since(&work).unwrap(), stopped_at);
    let authority = authority::path(&work).unwrap();
    let mut old: serde_json::Value = serde_json::from_slice(&std::fs::read(&authority).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("stopped_at");
    std::fs::write(authority, old.to_string()).unwrap();
    n.db().execute("UPDATE control_outbox SET body=json_remove(body,'$.stopped_at') WHERE scope='tiny'", []).unwrap();
    n.command("tick", Value::dict());
    assert_eq!(multiplet_meter::authority::stopped_since(&work).unwrap(), stopped_at);
    n.command("resume", serde_json::json!({"name" : "tiny"}));
    assert!(matches!(n.phase().as_str(), "queued" | "starting"), "{:?}", n.seen);
    n.tick_until("running");
    n.legal();
    assert!(n.seen.iter().any(|p| p == "stopping"), "the stop is seen draining: {:?}", n.seen);
}

#[test]
fn a_runtime_incompatible_start_stays_stopped() {
    let mut n = Node::new();
    n.tick_until("running");
    n.command("stop", serde_json::json!({"name" : "tiny", "reason" : "requested"}));
    n.tick_until("stopped");
    // resumed from its files, the host cannot run them on this runtime
    n.faults.lock().unwrap().push(simulated("start", "not_resumable"));
    n.command("resume", serde_json::json!({"name" : "tiny"}));
    n.tick_until("stopped");
    let stops = n.count("SELECT count(*) FROM operations WHERE kind='stop'");
    // the next ticks supersede the failed start: still stopped, and no stop is issued
    for _ in 0..3 {
        n.command("tick", Value::dict());
        assert_eq!(n.phase(), "stopped", "{:?}", n.seen);
    }
    // the host holds nothing of the start, and its supersession keeps that
    assert_eq!(n.count("SELECT count(*) FROM fleets WHERE observed='stopped' AND job IS NULL"), 1);
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='stop'"), stops);
    assert_eq!(n.count("SELECT count(*) FROM fleets WHERE json_type(intent,'$.constraints.\"runtime-incompatible\"') IS NOT NULL"), 1);
    n.legal();
}

#[test]
fn a_capacity_rejected_start_queues_again_and_starts() {
    let mut n = Node::new();
    n.faults.lock().unwrap().push(simulated("start", "capacity"));
    n.tick_until("running");
    // refused: the backend released what it held first, and the start says why
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='start' AND json_type(result,'$.capacity') IS NOT NULL"), 1);
    assert!(n.seen.iter().any(|p| p == "queued"), "{:?}", n.seen);
    n.legal();
}

#[test]
fn a_maintenance_drain_stops_and_returns() {
    let mut n = Node::new();
    n.tick_until("running");
    n.command("maintenance", Value::dict());
    n.tick_until("stopped");
    n.command("maintenance-clear", Value::dict());
    n.tick_until("running");
    assert!(n.seen.iter().any(|p| p == "stopping"), "{:?}", n.seen);
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='start' AND status='done'"), 2);
    n.legal();
}

#[test]
fn a_stop_or_maintenance_withdrawn_before_cleanup_leaves_it_running() {
    let mut n = Node::new();
    n.tick_until("running");
    let starts = n.count("SELECT count(*) FROM operations WHERE kind='start'");
    n.command("stop", serde_json::json!({"name" : "tiny", "reason" : "requested"}));
    n.command("resume", serde_json::json!({"name" : "tiny"}));
    assert_eq!(n.phase(), "running", "{:?}", n.seen);
    n.command("maintenance", Value::dict());
    n.command("maintenance-clear", Value::dict());
    assert_eq!(n.phase(), "running", "{:?}", n.seen);
    for _ in 0..3 {
        n.command("tick", Value::dict());
        assert_eq!(n.phase(), "running", "{:?}", n.seen);
    }
    // nothing stopped it and nothing started it again
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='stop'"), 0);
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='start'"), starts);
    n.legal();
}

#[test]
fn a_start_not_up_within_the_start_timeout_stops_the_fleet() {
    let mut n = Node::new();
    n.faults.lock().unwrap().extend(std::iter::repeat_n(simulated("start", "unavailable"), 20));
    n.tick_until("starting");
    // the start began longer ago than controller.start_timeout_s (1800 s)
    n.db().execute("UPDATE operations SET created=created-1801 WHERE kind='start'", []).unwrap();
    n.command("tick", Value::dict());
    assert_eq!(n.count("SELECT count(*) FROM fleets WHERE json_extract(intent,'$.requested')='stopped' AND json_extract(intent,'$.stop_reason')='start_failed'"), 1);
    // The stop was decided under the writer lock and published in the same pass, as a
    // stop for a spent lifetime is: the host is not left acting on the old snapshot.
    assert_eq!(n.count("SELECT count(*) FROM control_outbox WHERE published_sequence<sequence"), 0, "the stop's snapshot waits for a later pass");
    n.faults.lock().unwrap().clear();
    n.tick_until("stopped");
    n.legal();
}

#[test]
fn a_start_whose_wireguard_tunnels_all_stay_silent_fails_once_and_is_not_retried() {
    // The provider does not answer the node's key: each retry would send it to a new set of
    // servers. The start fails at its first attempt; a new start by the user is the retry.
    let mut n = Node::new();
    let silent = network::wireguard::no_handshake(5.0, 20);
    n.faults.lock().unwrap().extend(std::iter::repeat_n(("start", "provider_failure", silent.clone()), 20));
    n.tick_until("stopped");
    // The event the fleet's log shows: one failed attempt, for good (critical), class setup.
    let failures = |n: &Node| n.count("SELECT count(*) FROM events WHERE kind='incident.operation_failed' AND json_extract(body,'$.kind')='start'");
    assert_eq!(failures(&n), 1);
    assert_eq!(n.count("SELECT count(*) FROM events WHERE kind='incident.operation_failed' AND json_extract(body,'$.class')='setup' \
                        AND json_extract(body,'$.attempts')=1 AND json_extract(body,'$.severity')='critical'"), 1);
    let start = |n: &Node| -> (i64, String) {
        n.db().query_row("SELECT attempts,error FROM operations WHERE kind='start'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };
    assert_eq!(start(&n), (1, format!("driver error: {silent}")));
    assert_eq!(n.count("SELECT count(*) FROM fleets WHERE json_extract(intent,'$.stop_reason')='start_failed'"), 1);
    for _ in 0..10 { // a retry, if there were one, is due at once
        n.db().execute("UPDATE operations SET updated=updated-100 WHERE kind='start'", []).unwrap();
        n.command("tick", Value::dict());
        assert_eq!(n.phase(), "stopped", "{:?}", n.seen);
    }
    assert_eq!((start(&n).0, failures(&n)), (1, 1), "one attempt");
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='start'"), 1);
    assert_eq!(n.faults.lock().unwrap().len(), 19, "the host was asked to start once: one set of tunnels tried");
    n.legal();
}

#[test]
fn a_stop_that_keeps_failing_fails_after_its_attempts_until_it_is_retried() {
    let mut n = Node::new();
    n.tick_until("running");
    n.faults.lock().unwrap().extend(std::iter::repeat_n(simulated("stop", "disk on fire"), 20));
    n.command("stop", serde_json::json!({"name" : "tiny", "reason" : "requested"}));
    for _ in 0..10 { // each retry is due at once
        n.db().execute("UPDATE operations SET updated=updated-100 WHERE kind='stop'", []).unwrap();
        n.command("tick", Value::dict());
    }
    assert_eq!(n.count("SELECT count(*) FROM operations WHERE kind='stop' AND status='failed' AND attempts=6"), 1);
    assert_eq!(n.phase(), "stopping");
    n.faults.lock().unwrap().clear();
    let stop: String = n.db().query_row("SELECT id FROM operations WHERE kind='stop'", [], |r| r.get(0)).unwrap();
    n.command("retry", serde_json::json!({"operation" : stop}));
    n.tick_until("stopped");
    n.legal();
}
