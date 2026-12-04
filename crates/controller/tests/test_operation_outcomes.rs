//! What a peformed operation's outcome stores, pinned byte for byte: the host's answer (a
//! receipt, a superseded receipt, a gate refusal, a preemption, no capacity, a failure),
//! the operation's row, the fleet's row, the events and the answer.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use ::controller::effects::*;
use ::controller::{Controller, Error};
use hostbase::hostops::{Operation, OperationResult};
use serde_json::{json, Value};
use std::path::Path;

/// A node whose host answers every operation with `answer` (a test may change it between passes).
struct Host {
    answer: std::cell::Cell<&'static str>,
}
impl ColdStore for Host {
    fn storage(&self, a: StorageAction, w: &Path, k: &str) -> kernel::Result<StorageAnswer> {
        quiet::Quiet.storage(a, w, k)
    }
}
impl Backend for Host {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(vec!["cold_stop".into()])
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        Ok(serde_json::from_value(json!({"capabilities": ["cold_stop"]})).unwrap())
    }
    fn observe(&self, _: &hostbase::hostops::Observe) -> controller::Result<Value> {
        unreachable!("no fleet is observed here")
    }
}
impl OperationDriver for Host {
    fn call(&self, request: &Operation) -> Result<OperationResult, DriverError> {
        let status = if matches!(request.operation, hostbase::hostops::Lifecycle::Stop(_)) { "stopped" } else { "running" };
        let refused = |class: &str| Err(Error::other(class, format!("{class} said the host")).into());
        match self.answer.get() {
            "receipt" => Ok(serde_json::from_value(json!({"status": status, "operation_id": "op"})).unwrap()),
            // The host ran it and returns the node's receipt of the effect.
            "executed" => {
                let request = serde_json::to_value(request).unwrap();
                let receipt = nodecore::authority::receipt(&nodecore::authority::NodeHost, &request, &Default::default()).unwrap();
                Ok(serde_json::from_value(json!({"status": status, "operation_id": "op", "execution_receipt": receipt})).unwrap())
            }
            // A stop the host ran and whose machines it saw retired.
            "retired" => {
                let request = serde_json::to_value(request).unwrap();
                let receipt = nodecore::authority::receipt(&nodecore::authority::NodeHost, &request, &Default::default()).unwrap();
                Ok(serde_json::from_value(json!({"status": status, "operation_id": "op", "retirement_verified": true, "execution_receipt": receipt})).unwrap())
            }
            // A run the host found overtaken: nothing done, its result stamped with a receipt as
            // the host's job worker stamps every result (`driver::dispatch::work`).
            "superseded" => {
                let answer = json!({"status": status, "operation_id": "op", "disposition": "superseded"});
                let request = serde_json::to_value(request).unwrap();
                let receipt = nodecore::authority::receipt(&nodecore::authority::NodeHost, &request, answer.as_object().unwrap()).unwrap();
                let mut answer = answer;
                answer["execution_receipt"] = serde_json::to_value(receipt).unwrap();
                Ok(serde_json::from_value(answer).unwrap())
            }
            "gate" => Err(Error::other("GateRefused", "the gate is shut").with_attr("cause", json!({"gate": "authority"})).into()),
            class => refused(class),
        }
    }
}

impl FleetBuilds<nodecore::storage::Database> for Host {
    fn digests(&self) -> controller::Result<Value> {
        unreachable!("no image is built here")
    }
    fn seeds_of(&self, _: &Value) -> controller::Result<Seeds> {
        unreachable!("no image is built here")
    }
    fn enqueue_fleet(&self, _: &nodecore::storage::Database, _: &str, _: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        unreachable!("no image is built here")
    }
    fn resolve_tags(&self, _: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        unreachable!("no image is built here")
    }
    fn requeue(&self, _: &nodecore::storage::Database, _: &str, _: Option<&str>, _: f64) -> controller::Result<bool> {
        unreachable!("no image is built here")
    }
    fn build_tick(&self, _: f64) -> controller::Result<()> {
        unreachable!("no image is built here")
    }
}

/// Fleet `f` (running, live) with operation `op` of `kind`, queued.
fn node(dir: &Path, answer: &'static str, kind: &str, attempts: i64) -> Controller<Host> {
    let store = store::node(dir);
    store
        .connect(|db| {
            let spec = json!({"spec": {"vms": [{"id": "a"}], "agents": [{"id": "ag", "vm": "a"}]}});
            quiet::fleet(db.connection(), dir, "f", "running", "live", &spec);
            let sql = db.connection();
            sql.execute("INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',1,?1,0)", [spec.to_string()]).unwrap();
            sql.execute(
                "INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,attempts,context,created,updated) VALUES('op','x','f',?1,?3,'queued',?2,?4,0,0)",
                rusqlite::params![kind, attempts, payload(kind).to_string(), json!({"workspace": dir.join("projects").join("f"), "fleet_uid": "u-f", "spec": spec, "policy": {}, "generation": 1}).to_string()],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    let c = Controller::new(store, Host { answer: answer.into() });
    // A stop is queued for a fleet whose stop was asked (as the stop verb records it).
    if kind == "stop" {
        assert_eq!(user_stop(&c), "stop asked");
    }
    c
}

fn rows(c: &Controller<Host>, sql: &str) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare(sql).unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

fn outcome(answer: &'static str, kind: &str, attempts: i64) -> String {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), answer, kind, attempts);
    let mut out = vec![match c.perform("op") {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }];
    for sql in [
        "SELECT 'operation '||status||' '||attempts||' '||coalesce(request_key,'-')||' '||coalesce(result,'-')||' '||coalesce(error,'-') FROM operations",
        "SELECT 'fleet '||observed||' '||coalesce(job,'-')||' '||coalesce(error,'-')||' '||coalesce(status_note,'-') FROM fleets",
        "SELECT 'event '||kind||' '||body FROM events WHERE kind NOT IN ('spec.changed','control.changed') ORDER BY seq",
    ] {
        out.extend(rows(&c, sql));
    }
    let text = out.join("\n").replace(&dir.path().display().to_string(), "DIR");
    // A receipt binds the request, whose workspace is the temporary directory.
    let text = regex::Regex::new(r#""input_digest":"[0-9a-f]{64}""#).unwrap().replace_all(&text, r#""input_digest":"DIGEST""#).into_owned();
    regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&text, "NOW").into_owned()
}

fn scenarios() -> Vec<(&'static str, String)> {
    let mut out = vec![];
    for kind in ["stop", "start"] {
        for answer in ["receipt", "superseded", "gate", "StopPreempted", "PermissionStale", "Capacity", "Deferred", "BurstHeld", "Runtime"] {
            out.push((format!("{kind} {answer}"), outcome(answer, kind, 0)));
        }
    }
    out.push(("stop Runtime, attempts spent".into(), outcome("Runtime", "stop", 9)));
    out.push(("a message without execution authority".into(), outcome("receipt", "message", 0)));
    out.into_iter().map(|(k, v)| (&*Box::leak(k.into_boxed_str()), v)).collect()
}

/// Recorded on the code before the bodies were typed.
const PINS: &[(&str, &str)] = &[
    ("stop receipt", r#"{"status":"stopped","operation_id":"op"}
operation done 1 - {"operation_id":"op","status":"stopped"} -
fleet stopped - - -
event operation.completed {"kind":"stop","operation":"op"}
event fleet.stopped {"reason":"requested"}"#),
    ("stop superseded", r#"{"cancelled_by_stop":true}
operation superseded 1 - {"cancelled_by_stop":true,"disposition":"superseded","receipt":{"disposition":"superseded","execution_receipt":{"action":"stop","at":NOW,"effect":{"disposition":"superseded","operation_id":"op","status":"stopped"},"input_digest":"DIGEST","operation_id":"op","permission":null,"uid":"u-f","version":1},"operation_id":"op","status":"stopped"}} -
fleet live - - -
event operation.cancelled_by_stop {"error":"stop intent won before the receipt","operation":"op"}"#),
    ("stop gate", r#"{"cancelled_by_stop":true,"gate_refused":{"gate":"authority"},"error":"the gate is shut"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"the gate is shut","gate_refused":{"gate":"authority"}} -
fleet live stop stop refused by the host: the gate is shut waiting
event operation.gate_refused {"cause":{"gate":"authority"},"error":"the gate is shut","operation":"op"}"#),
    ("stop StopPreempted", r#"{"cancelled_by_stop":true,"error":"StopPreempted said the host"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"StopPreempted said the host"} -
fleet live stop - -
event operation.cancelled_by_stop {"error":"StopPreempted said the host","operation":"op"}"#),
    ("stop PermissionStale", r#"{"cancelled_by_stop":true,"error":"PermissionStale said the host"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"PermissionStale said the host"} -
fleet live stop - -
event operation.cancelled_by_stop {"error":"PermissionStale said the host","operation":"op"}"#),
    ("stop Capacity", r#"Capacity Capacity said the host
operation superseded 1 - {"capacity":"Capacity said the host"} -
fleet live stop - -
event fleet.capacity_wait {"detail":"Capacity said the host","kind":"stop","operation":"op"}"#),
    ("stop Deferred", r#"Deferred Deferred said the host
operation superseded 1 - {"capacity":"Deferred said the host"} -
fleet live stop - -
event fleet.capacity_wait {"detail":"Deferred said the host","kind":"stop","operation":"op"}"#),
    ("stop BurstHeld", r#"BurstHeld BurstHeld said the host
operation superseded 1 - {"capacity":"BurstHeld said the host"} -
fleet live stop - -
event fleet.capacity_wait {"detail":"BurstHeld said the host","kind":"stop","operation":"op"}"#),
    ("stop Runtime", r#"ProviderFailure Runtime said the host
operation retry 1 - - Runtime said the host
fleet live stop - -
event incident.operation_failed {"attempts":1,"class":"error","error":"Runtime said the host","kind":"stop","operation":"op","severity":"error"}"#),
    ("start receipt", r#"{"status":"running","operation_id":"op"}
operation done 1 - {"operation_id":"op","status":"running"} -
fleet live - - -
event operation.completed {"kind":"start","operation":"op"}
event fleet.stage {"previous":"submitted","since_previous_s":0.0,"since_submitted_s":0.0,"stage":"booted"}"#),
    ("start superseded", r#"{"cancelled_by_stop":true}
operation superseded 1 - {"cancelled_by_stop":true,"disposition":"superseded","receipt":{"disposition":"superseded","execution_receipt":{"action":"start","at":NOW,"effect":{"disposition":"superseded","operation_id":"op","status":"running"},"input_digest":"DIGEST","operation_id":"op","permission":null,"uid":"u-f","version":1},"operation_id":"op","status":"running"}} -
fleet live - - -
event operation.cancelled_by_stop {"error":"stop intent won before the receipt","operation":"op"}"#),
    ("start gate", r#"{"cancelled_by_stop":true,"gate_refused":{"gate":"authority"},"error":"the gate is shut"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"the gate is shut","gate_refused":{"gate":"authority"}} -
fleet stopped - - -
event operation.gate_refused {"cause":{"gate":"authority"},"error":"the gate is shut","operation":"op"}"#),
    ("start StopPreempted", r#"{"cancelled_by_stop":true,"error":"StopPreempted said the host"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"StopPreempted said the host"} -
fleet live - - -
event operation.cancelled_by_stop {"error":"StopPreempted said the host","operation":"op"}"#),
    ("start PermissionStale", r#"{"cancelled_by_stop":true,"error":"PermissionStale said the host"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"PermissionStale said the host"} -
fleet live - - -
event operation.cancelled_by_stop {"error":"PermissionStale said the host","operation":"op"}"#),
    ("start Capacity", r#"Capacity Capacity said the host
operation superseded 1 - {"capacity":"Capacity said the host"} -
fleet stopped - - -
event fleet.capacity_wait {"detail":"Capacity said the host","kind":"start","operation":"op"}"#),
    ("start Deferred", r#"Deferred Deferred said the host
operation superseded 1 - {"capacity":"Deferred said the host"} -
fleet live - - -
event fleet.capacity_wait {"detail":"Deferred said the host","kind":"start","operation":"op"}"#),
    ("start BurstHeld", r#"BurstHeld BurstHeld said the host
operation superseded 1 - {"capacity":"BurstHeld said the host"} -
fleet live - - -
event fleet.capacity_wait {"detail":"BurstHeld said the host","kind":"start","operation":"op"}"#),
    ("start Runtime", r#"ProviderFailure Runtime said the host
operation retry 1 - - Runtime said the host
fleet live - - -
event incident.operation_failed {"attempts":1,"class":"error","error":"Runtime said the host","kind":"start","operation":"op","severity":"error"}"#),
    ("stop Runtime, attempts spent", r#"ProviderFailure Runtime said the host
operation failed 10 - - Runtime said the host
fleet live stop - -
event incident.operation_failed {"attempts":10,"class":"error","error":"Runtime said the host","kind":"stop","operation":"op","severity":"critical"}"#),
    ("a message without execution authority", r#"{"cancelled_by_stop":true,"gate_refused":"authority_unavailable","error":"execution authority is unavailable"}
operation superseded 1 - {"cancelled_by_stop":true,"error":"execution authority is unavailable","gate_refused":"authority_unavailable"} -
fleet live - message refused by the host: execution authority is unavailable waiting
event operation.gate_refused {"cause":"authority_unavailable","error":"execution authority is unavailable","operation":"op"}"#),
];

#[test]
fn operation_outcomes_answer_and_store_as_pinned() {
    let got = scenarios();
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    assert_eq!(got.len(), PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(PINS) {
        assert_eq!(name, pinned);
        assert_eq!(out, want, "{name}");
    }
}

/// What the operation of `kind` asks. A stop's `{}` has no reason: a stop the previous release queued.
fn payload(kind: &str) -> Value {
    match kind {
        "message" => json!({"targets": ["ag"], "text": "t"}),
        _ => json!({}),
    }
}

/// A pass's lifetime step over fleet `f` (`lifetime`, `active_seconds` used, funded at its
/// submission with `funded` seconds, a start queued `started` seconds ago): the answer, then what it stored.
fn lifetime(lifetime: Value, active: f64, funded: Option<i64>, started: Option<f64>) -> String {
    lifetime_on("receipt", false, lifetime, active, funded, started)
}

/// [`lifetime`] on a host answering `answer`, the fleet `starting` (not up, its start job on) or running.
fn lifetime_on(answer: &'static str, starting: bool, lifetime: Value, active: f64, funded: Option<i64>, started: Option<f64>) -> String {
    let (_dir, c) = lifetime_fleet(answer, starting, lifetime, active, funded, started);
    let answer = pass(&c);
    stored(&c, vec![answer])
}

/// The node of [`lifetime_on`], before its pass.
fn lifetime_fleet(answer: &'static str, starting: bool, lifetime: Value, active: f64, funded: Option<i64>, started: Option<f64>) -> (tempfile::TempDir, Controller<Host>) {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), answer, "start", 0);
    let spec = json!({"spec": {"vms": [{"id": "a"}], "agents": [{"id": "ag", "vm": "a"}], "lifetime": lifetime}});
    c.connect(|db| {
        let sql = db.connection();
        sql.execute("UPDATE revisions SET spec=?1", [spec.to_string()]).unwrap();
        // Running or starting, its images were prepared (build_images) before its start.
        sql.execute("UPDATE fleets SET active_seconds=?1, observed=?2, job=?3, prepared=1", rusqlite::params![active, if starting { "stopped" } else { "live" }, starting.then_some("start")]).unwrap();
        // A real fleet uid (a UUID): its run storage is keyed by it.
        let uid = "8d2c6f1e-3b4a-4c5d-9e6f-7a8b9c0d1e2f";
        sql.execute("UPDATE fleets SET uid=?1", [uid]).unwrap();
        sql.execute("UPDATE operations SET context=json_set(context,'$.fleet_uid',?1)", [uid]).unwrap();
        match started {
            Some(ago) => sql.execute("UPDATE operations SET created=?1, status='running'", [kernel::clock::wall_time() - ago]).unwrap(),
            None => sql.execute("DELETE FROM operations", []).unwrap(),
        };
        if let Some(seconds) = funded {
            sql.execute("UPDATE fleets SET intent=json_set(intent,'$.ceiling_s',?1)", [seconds]).unwrap();
        }
        Ok(())
    })
    .unwrap();
    (dir, c)
}

/// A pass's lifetime step over fleet `f`: whether its time is spent, or the error.
fn pass(c: &Controller<Host>) -> String {
    match c.lifetime_and_stop(c.fleet("f").unwrap(), &[]) {
        Ok(spent) => spent.to_string(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

/// `out`, then the operations and the events the node stored.
fn stored(c: &Controller<Host>, mut out: Vec<String>) -> String {
    for sql in [
        "SELECT 'operation '||kind||' '||status||' '||payload FROM operations ORDER BY rowid",
        "SELECT 'event '||kind||' '||body FROM events WHERE kind NOT IN ('spec.changed','control.changed') ORDER BY seq",
    ] {
        out.extend(rows(c, sql));
    }
    let text = regex::Regex::new("[0-9a-f]{32}").unwrap().replace_all(&out.join("\n"), "ID").into_owned();
    regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&text, "NOW").into_owned()
}

/// Recorded on the code before the bodies were typed.
const LIFETIME_PINS: &[(&str, &str)] = &[
    ("a finite fleet whose lifetime is spent", r#"true
operation stop retry {"reason":"lifetime","strategy":"cold"}
event lifetime.exhausted {}
event incident.operation_failed {"attempts":1,"class":"error","error":"managed driver returned no causal effect receipt","kind":"stop","operation":"ID","severity":"error"}"#),
    ("a finite fleet with time left", r#"false"#),
    ("a start that took too long", r#"false
operation start running {}"#),
    ("a finite fleet whose lifetime is spent, its stop executed", r#"true
operation stop done {"reason":"lifetime","strategy":"cold"}
event lifetime.exhausted {}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"lifetime"}"#),
    ("a starting fleet whose start took too long", r#"false
operation start running {}
event fleet.stopped {"reason":"start_failed"}"#),
    ("a funded fleet whose funding is spent", r#"true
operation stop done {"reason":"authorization_exhausted","strategy":null}
event funding.authorization_exhausted {"funded_seconds":10.0,"resumable":true}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"authorization_exhausted"}"#),
];

#[test]
fn lifetime_steps_answer_and_store_as_pinned() {
    let got = [
        ("a finite fleet whose lifetime is spent", lifetime(json!({"seconds": 10, "finish": "cold"}), 100.0, None, None)),
        ("a finite fleet with time left", lifetime(json!({"seconds": 1000}), 100.0, None, None)),
        ("a start that took too long", lifetime(json!({"seconds": 1000}), 0.0, None, Some(1e6))),
        ("a finite fleet whose lifetime is spent, its stop executed", lifetime_on("executed", false, json!({"seconds": 10, "finish": "cold"}), 100.0, None, None)),
        ("a starting fleet whose start took too long", lifetime_on("receipt", true, json!({"seconds": 1000}), 0.0, None, Some(1e6))),
        ("a funded fleet whose funding is spent", lifetime_on("executed", false, json!({"mode": "manual"}), 100.0, Some(10), None)),
    ];
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    assert_eq!(got.len(), LIFETIME_PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(LIFETIME_PINS) {
        assert_eq!(name, pinned);
        assert_eq!(out, want, "{name}");
    }
}

#[test]
fn capabilities_answer_as_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), "receipt", "stop", 0);
    assert_eq!(
        serde_json::to_string(&c.capabilities().unwrap()).unwrap(),
        r#"{"apiVersion":"fleet/v1alpha1","backend":"test","capabilities":["cold_stop"],"limitations":["single admin","one controller writer","64 MiB compressed input bundle","cold stop only unless driver advertises hot_stop"]}"#
    );
}

/// The authority reconcile of fleet `f`, held stopped by the host's safety latch, on a host
/// that retires it: the answer, the stop it queued and what it stored.
#[test]
fn an_authority_reconcile_queues_its_stop_as_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), "retired", "start", 0);
    c.connect(|db| {
        let sql = db.connection();
        sql.execute("DELETE FROM operations", []).unwrap();
        let latch = json!({"t": "constraint_set", "key": "host-stop", "owner": "host", "cause": "authorization_exhausted", "scope": "fleet",
                           "latched": true, "reason": null, "created_at": 30, "request_id": null});
        sql.execute("UPDATE fleets SET intent=json_set(intent,'$.constraints.host-stop',json(?1),'$.effective','stopped')", [latch.to_string()]).unwrap();
        sql.execute("UPDATE fleets SET observed='stopped'", []).unwrap();
        // The latch's writer stages the fleet's authority snapshot with it.
        c.stage_control(db, "f", None)
    })
    .unwrap();
    let answer = match c.cmd_authority_reconcile(controller::request(&json!({"name": "f"})).unwrap()) {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    };
    let mut out = vec![answer];
    for sql in [
        "SELECT 'operation '||kind||' '||status||' '||payload FROM operations ORDER BY rowid",
        "SELECT 'event '||kind||' '||body FROM events WHERE kind NOT IN ('spec.changed','control.changed') ORDER BY seq",
    ] {
        out.extend(rows(&c, sql));
    }
    let text = regex::Regex::new("[0-9a-f]{32}").unwrap().replace_all(&out.join("\n"), "ID").into_owned();
    let got = regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&text, "NOW").into_owned();
    // Recorded on the code before the stop payload was typed (the meter here has no usage
    // history, so the latch stays); since a stop's completion records fleet.stopped, its
    // retirement stop records it too, with the cause of the host's latch its row was queued with.
    assert_eq!(got, r#"Conflict restore and reconcile exact usage history before clearing host safety
operation stop done {"reason":"authorization_exhausted","strategy":"cold"}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"authorization_exhausted"}"#);
}

/// A user's stop of fleet `f`, as the stop verb asks it.
fn user_stop(c: &Controller<Host>) -> String {
    match ::controller::request(&json!({"name": "f", "reason": "requested"})).and_then(|r| c.cmd_stop(r)) {
        Ok(_) => "stop asked".into(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

/// Every way a fleet stops, through to the passes after its stop completed: what each step
/// answered, then the operations and the events.
fn stops() -> Vec<(&'static str, String)> {
    let finite = || json!({"seconds": 10, "finish": "cold"});
    let mut got = vec![];
    let (_d, c) = lifetime_fleet("executed", false, json!({"seconds": 1000}), 0.0, None, None);
    let steps = vec![user_stop(&c), pass(&c), pass(&c)];
    got.push(("a user's stop", stored(&c, steps)));
    let (_d, c) = lifetime_fleet("executed", false, finite(), 100.0, None, None);
    let steps = vec![pass(&c), pass(&c), pass(&c)];
    got.push(("a lifetime stop", stored(&c, steps)));
    let (_d, c) = lifetime_fleet("executed", true, json!({"seconds": 1000}), 0.0, None, Some(1e6));
    let steps = vec![pass(&c), perform(&c, "op"), pass(&c), pass(&c)];
    got.push(("a start that timed out", stored(&c, steps)));
    let (_d, c) = lifetime_fleet("executed", false, json!({"mode": "manual"}), 100.0, Some(10), None);
    let steps = vec![pass(&c), pass(&c), pass(&c)];
    got.push(("a funding stop", stored(&c, steps)));
    // The lifetime's stop still runs on the host when the user stops the fleet.
    let (_d, c) = lifetime_fleet("Pending", false, finite(), 100.0, None, None);
    let mut steps = vec![pass(&c)];
    c.effects.answer.set("executed");
    steps.extend([user_stop(&c), pass(&c), pass(&c)]);
    got.push(("a user's stop while the lifetime's stop runs", stored(&c, steps)));
    // The host runs the stop as a job: still running at the first pass, done at the next.
    let (_d, c) = lifetime_fleet("Pending", false, finite(), 100.0, None, None);
    let mut steps = vec![pass(&c)];
    c.effects.answer.set("executed");
    steps.extend([pass(&c), pass(&c)]);
    got.push(("a stop completed on a later pass", stored(&c, steps)));
    // Its owner resumes while the host still runs the stop: the stop records why it was asked.
    let (_d, c) = lifetime_fleet("Pending", false, json!({"seconds": 1000}), 0.0, None, None);
    let mut steps = vec![user_stop(&c), pass(&c)];
    steps.push(match ::controller::request(&json!({"name": "f"})).and_then(|r| c.cmd_resume(r)) {
        Ok(_) => "resume asked".into(),
        Err(e) => format!("{} {}", e.class, e.text),
    });
    c.effects.answer.set("executed");
    steps.extend([pass(&c), pass(&c)]);
    got.push(("a user's stop resumed while the host runs it", stored(&c, steps)));
    // A stop the previous release queued (its row has no reason), polled by this release's passes.
    let (_d, c) = lifetime_fleet("Pending", false, finite(), 100.0, None, None);
    let mut steps = vec![pass(&c)];
    c.connect(|db| Ok(db.connection().execute(r#"UPDATE operations SET payload='{"strategy":"cold"}',fingerprint='x' WHERE kind='stop'"#, []).unwrap())).unwrap();
    c.effects.answer.set("executed");
    steps.extend([pass(&c), pass(&c)]);
    got.push(("a lifetime stop the previous release queued", stored(&c, steps)));
    got
}

/// Recorded on the code where a stop's completion records `fleet.stopped`. Since the stop's
/// row holds its reason, a funding stop records the funding brake's cause.
const STOP_PINS: &[(&str, &str)] = &[
    ("a user's stop", r#"stop asked
false
false
operation stop done {"reason":"requested","strategy":null}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}"#),
    ("a lifetime stop", r#"true
true
true
operation stop done {"reason":"lifetime","strategy":"cold"}
event lifetime.exhausted {}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"lifetime"}"#),
    ("a start that timed out", r#"false
{"cancelled_by_stop":true}
false
false
operation start superseded {}
event fleet.stopped {"reason":"start_failed"}
event operation.cancelled_by_stop {"error":"stop intent won before the receipt","operation":"op"}"#),
    ("a funding stop", r#"true
true
true
operation stop done {"reason":"authorization_exhausted","strategy":null}
event funding.authorization_exhausted {"funded_seconds":10.0,"resumable":true}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"authorization_exhausted"}"#),
    ("a user's stop while the lifetime's stop runs", r#"Pending Pending said the host
stop asked
true
true
operation stop done {"reason":"lifetime","strategy":"cold"}
event lifetime.exhausted {}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"lifetime"}"#),
    ("a stop completed on a later pass", r#"Pending Pending said the host
true
true
operation stop done {"reason":"lifetime","strategy":"cold"}
event lifetime.exhausted {}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"lifetime"}"#),
    ("a user's stop resumed while the host runs it", r#"stop asked
Pending Pending said the host
resume asked
false
false
operation stop done {"reason":"requested","strategy":null}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}"#),
    ("a lifetime stop the previous release queued", r#"Pending Pending said the host
true
true
operation stop done {"strategy":"cold"}
event lifetime.exhausted {}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"lifetime"}"#),
];

#[test]
fn every_stop_records_fleet_stopped_once() {
    let got = stops();
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    for (name, out) in &got {
        assert_eq!(out.matches("event fleet.stopped ").count(), 1, "{name}: {out}");
    }
    assert_eq!(got.len(), STOP_PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(STOP_PINS) {
        assert_eq!(name, pinned);
        assert_eq!(out, want, "{name}");
    }
}

/// The node's operation runner on operation `id`: its answer, or the error.
fn perform(c: &Controller<Host>, id: &str) -> String {
    match c.perform(id) {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}
