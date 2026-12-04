//! Operations overtaken by a newer intent on a real node store, the lifecycle answered by the
//! real driver (its job worker: `Host::execute` and the receipt it stamps on every result, a
//! superseded one too: "managed driver returned no causal effect receipt" was only ever the
//! answer to a controller test's fake host). A resume while a stop is held does not move the
//! authority epoch (the stop's `cleanup-pending` constraint keeps the fleet stopped until the
//! stop completes), so the host performs that stop and the resume starts the fleet after it;
//! a stop while a start is held revokes the start, recorded superseded once. Each completed
//! stop records `fleet.stopped` once. A stop the host finds superseded because the workspace's
//! authority is ahead of the store (a restored store) ends its job like any completion: the
//! ordinary pass queues the stop again, and the fleet says the store needs reconciliation.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::sync::{Arc, Mutex};

/// What the real driver answers for `request` as its job worker writes it (`dispatch::work`:
/// `Host::execute`, then the stamped receipt), when it answers without performing anything
/// (superseded, refused); None when it would go on to perform it (the test host does).
fn real_driver(platform: &Value, root: &std::path::Path, request: &Value) -> Option<Value> {
    let rec = driver::seam::Recorder::new();
    rec.returns("storage_health.status", json!({"ready": true}));
    rec.on("os.time", |_| Ok(json!(1000.0)));
    // Past the authority checks the driver would perform the operation: not here.
    rec.otherwise(|_| Err(driver::errors::Error::new("NotFaked", "performed by the test host")));
    let host = driver::host::Host::new(platform.clone(), driver::seam::Deps::recorded(&rec)).unwrap();
    let job = root.join("jobs").join(request["operation_id"].as_str().unwrap());
    std::fs::create_dir_all(&job).unwrap();
    driver::dispatch::work(&host, &job, request).unwrap();
    let result: Value = serde_json::from_slice(&std::fs::read(job.join("result.json")).unwrap()).unwrap();
    std::fs::remove_dir_all(&job).unwrap();
    let performs = result["error"].as_str().is_some_and(|e| e.contains("performed by the test host"));
    (!performs).then_some(result)
}

struct Node {
    node: TestNode,
    trace: Arc<Mutex<Vec<String>>>,
    mark: Mutex<(i64, String)>,
}

/// Posts `op` to the node at `root`, as a client does: the trace line.
fn post(root: &std::path::Path, fleet: &str, op: &str, n: u8) -> String {
    let node = TestNode::open(root);
    if op == "tick" {
        let ticked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| node.tick()));
        return format!("a tick (publishing the newer epoch): {}", if ticked.is_ok() { "ok" } else { "failed" });
    }
    if op == "delete" {
        let (status, v, _) = node.send("DELETE", &format!("/fleets/{fleet}"), "", None);
        return format!("delete -> {status} {}", v["error"]["message"]);
    }
    let body = json!({"op": op, "args": {}, "request_id": format!("0190cccc-0000-7000-8000-0000000000{n:02x}")});
    let (status, v) = node.post(&format!("/fleets/{fleet}/operations"), &body);
    format!("{op} -> {status} {}", v["error"]["message"])
}

/// A node whose host, on the first `during.0` request it receives, first lets the clients
/// post `during.1` (a newer intent arriving while the job waits for the lifecycle lock).
fn node(fleet: &'static str, during: Option<(&'static str, &'static [(&'static str, u8)])>) -> Node {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let seen = trace.clone();
    let platform: Arc<Mutex<Option<(Value, std::path::PathBuf, std::path::PathBuf)>>> = Arc::default();
    let known = platform.clone();
    let fired = std::sync::atomic::AtomicBool::new(false);
    let node = TestNode::new().with_fleet_host_answering(move |request| {
        let operation = request["operation"].as_str().unwrap_or_default();
        if !matches!(operation, "start" | "stop" | "reconcile" | "recover") {
            return None;
        }
        let (platform, jobs, root) = known.lock().unwrap().clone().unwrap();
        if let Some((kind, posts)) = during {
            if kind == operation && seen.lock().unwrap().iter().any(|l| l == "armed") && !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                for (op, n) in posts {
                    let line = match *op {
                        // The host fails this attempt: the operation retries.
                        "fail" => {
                            seen.lock().unwrap().push(format!("host {operation}: fails once"));
                            return Some(Err(driver::errors::Error::new("HostUnavailable", "the host failed once")));
                        }
                        // The workspace's authority one epoch ahead of the store (a store
                        // restored from a backup, or its last commit lost).
                        "ahead" => {
                            let db = rusqlite::Connection::open(root.join("control.sqlite")).unwrap();
                            let body: String = db.query_row("SELECT body FROM control_outbox WHERE scope=?", [fleet], |r| r.get(0)).unwrap();
                            let mut body: Value = serde_json::from_str(&body).unwrap();
                            body["epoch"] = json!(body["epoch"].as_i64().unwrap() + 1);
                            body["sequence"] = json!(body["sequence"].as_i64().unwrap() + 1);
                            nodecore::authority::publish(&nodecore::authority::NodeHost, &body.to_string()).unwrap();
                            format!("the workspace's authority moves to epoch {}", body["epoch"])
                        }
                        _ => post(&root, fleet, op, *n),
                    };
                    seen.lock().unwrap().push(format!("  while the host holds the {kind}: {line}"));
                }
            }
        }
        let answer = real_driver(&platform, &jobs, request);
        let epoch = &request["permission"]["epoch"];
        let published = nodecore::authority::read(std::path::Path::new(request["workspace"].as_str().unwrap())).unwrap().map(|p| format!("{} {}", p.epoch, p.effective.as_str())).unwrap_or_default();
        let epoch = format!("{epoch} (published {published})");
        let said = match &answer {
            Some(a) => format!("{} {} error {} receipt {}", a["status"], a["disposition"], a["error"], a.get("execution_receipt").is_some()),
            None => "performed".into(),
        };
        seen.lock().unwrap().push(format!("host {operation} epoch {epoch}: {said}"));
        answer.map(Ok)
    });
    let file: Value = serde_json::from_slice(&std::fs::read(node.root.join("../platform.json")).unwrap()).unwrap();
    *platform.lock().unwrap() = Some((file, node.host.join("test-jobs"), node.root.clone()));
    Node { node, trace, mark: Default::default() }
}

impl Node {
    fn op(&self, fleet: &str, op: &str, n: u8) {
        let line = post(&self.node.root, fleet, op, n);
        self.trace.lock().unwrap().push(line);
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.node.root.join("control.sqlite")).unwrap()
    }
    fn rows(&self, sql: &str) -> Vec<String> {
        let db = self.db();
        let mut stmt = db.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect()
    }
    /// Ticks until nothing is left to do, making each retry due at once.
    fn settle(&self) {
        for _ in 0..12 {
            self.db().execute("UPDATE operations SET updated=updated-3600 WHERE status='retry'", []).unwrap();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.node.tick()));
        }
    }
    fn report(&self, fleet: &str) -> String {
        let mut out = std::mem::take(&mut *self.trace.lock().unwrap());
        let mark = self.mark.lock().unwrap().clone();
        out.extend(self.rows(&format!("SELECT 'operation '||kind||' '||status||' attempts '||attempts||' '||coalesce(error,'') FROM operations WHERE kind!='message' AND rowid>{} ORDER BY rowid", mark.1)));
        out.extend(self.rows(&format!("SELECT 'event '||kind||' '||body FROM events WHERE kind NOT IN ('spec.changed','control.changed','fleet.stage') AND seq>{} ORDER BY seq", mark.0)));
        let (_, f) = self.node.get(&format!("/fleets/{fleet}"));
        out.push(format!("fleet phase {} desired {} job {}", f["phase"], f["desired_state"], f["job"]));
        out.extend(self.rows("SELECT 'fleet row '||coalesce(job,'-')||' observed '||observed||' error '||coalesce(error,'-') FROM fleets"));
        let work = self.node.root.join("projects").join(fleet);
        if let Some(p) = nodecore::authority::read(&work).unwrap() {
            let keys: Vec<&str> = p.constraints.iter().map(|c| c.key.as_str()).collect();
            out.push(format!("published epoch {} effective {} constraints {keys:?}", p.epoch, p.effective.as_str()));
        }
        out.retain(|l| l != "armed");
        let text = out.join("\n");
        regex::Regex::new("[0-9a-f]{32}").unwrap().replace_all(&text, "ID").into_owned()
    }
}

const FLEET: &str = "0190aaaa-0000-7000-8000-000000000001";

#[test]
fn overtaken_operations_answer_and_record_as_pinned() {
    let _turn = serial();
    let mut all = vec![];
    type Steps = &'static [(&'static str, u8)];
    let scenarios: [(&str, Steps, Option<(&'static str, Steps)>, Steps); 8] = [
        ("a stop and a resume before the next tick", &[], None, &[("stop", 1), ("resume", 2)]),
        ("the workspace authority ahead of the store while the host holds the stop", &[], Some(("stop", &[("ahead", 0)])), &[("stop", 1)]),
        ("a resume while the host retries the stop", &[], Some(("stop", &[("fail", 0)])), &[("stop", 1), ("tick", 0), ("resume", 2)]),
        ("a resume while the host holds the stop", &[], Some(("stop", &[("resume", 2), ("tick", 0)])), &[("stop", 1)]),
        ("a stop while the host holds the start", &[("stop", 1), ("tick", 0)], Some(("start", &[("stop", 3), ("tick", 0)])), &[("resume", 2)]),
        ("a resume and a stop while the host holds the stop", &[], Some(("stop", &[("resume", 2), ("tick", 0), ("stop", 3), ("tick", 0)])), &[("stop", 1)]),
        ("a delete after a resume waited for the stop", &[], Some(("stop", &[("resume", 2), ("tick", 0)])), &[("stop", 1), ("tick", 0), ("delete", 4)]),
        ("a stop after a resume that waited for the stop", &[], Some(("stop", &[("resume", 2), ("tick", 0)])), &[("stop", 1), ("tick", 0), ("stop", 3)]),
    ];
    for (name, setup, during, steps) in scenarios {
        let n = node(FLEET, during);
        assert_eq!(n.node.create_fleet(1, 1), FLEET);
        n.node.run(FLEET);
        for (op, i) in setup.iter().chain([("arm", 0)].iter()).chain(steps) {
            match *op {
                "tick" => n.node.tick(),
                "arm" => {
                    *n.mark.lock().unwrap() = (n.rows("SELECT CAST(coalesce(max(seq),0) AS TEXT) FROM events")[0].parse().unwrap(), n.rows("SELECT CAST(coalesce(max(rowid),0) AS TEXT) FROM operations")[0].clone());
                    n.trace.lock().unwrap().clear(); n.trace.lock().unwrap().push("armed".into()) }
                _ => n.op(FLEET, op, *i),
            }
        }
        n.settle();
        all.push(format!("== {name}\n{}", n.report(FLEET)));
    }
    let got = all.join("\n");
    assert!(got == PINNED, "{got}");
}

/// Expected transcript: a stop resumed while the host held it records the reason
/// it was asked with since its operation row holds it.
const PINNED: &str = r#"== a stop and a resume before the next tick
stop -> 202 null
resume -> 202 null
fleet phase "running" desired null job null
fleet row - observed live error -
published epoch 3 effective running constraints []
== the workspace authority ahead of the store while the host holds the stop
stop -> 202 null
  while the host holds the stop: the workspace's authority moves to epoch 3
host stop epoch 2 (published 3 stopped): "stopped" "superseded" error null receipt true
operation stop superseded attempts 1 
operation stop pending attempts 0 
event operation.cancelled_by_stop {"error":"stop intent won before the receipt","operation":"ID"}
fleet phase "stopping" desired null job null
fleet row stop observed live error authority publication requires reconciliation: 0190aaaa-0000-7000-8000-000000000001: control store is behind host authority; reconcile restored state before execution
published epoch 3 effective stopped constraints ["cleanup-pending"]
== a resume while the host retries the stop
stop -> 202 null
host stop: fails once
resume -> 202 null
host stop epoch 2 (published 2 stopped): performed
host start epoch 3 (published 3 running): performed
operation stop done attempts 2 
operation start done attempts 1 
event incident.operation_failed {"attempts":1,"class":"error","error":"driver error: the host failed once","kind":"stop","operation":"ID","severity":"error"}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
event operation.completed {"kind":"start","operation":"ID"}
event fleet.converged {"generation":1}
fleet phase "running" desired null job null
fleet row - observed live error -
published epoch 3 effective running constraints []
== a resume while the host holds the stop
stop -> 202 null
  while the host holds the stop: resume -> 202 null
  while the host holds the stop: a tick (publishing the newer epoch): ok
host stop epoch 2 (published 2 stopped): performed
host start epoch 3 (published 3 running): performed
operation stop done attempts 1 
operation start done attempts 1 
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
event operation.completed {"kind":"start","operation":"ID"}
event fleet.converged {"generation":1}
fleet phase "running" desired null job null
fleet row - observed live error -
published epoch 3 effective running constraints []
== a stop while the host holds the start
resume -> 202 null
  while the host holds the start: stop -> 202 null
host stop epoch 4 (published 4 stopped): performed
  while the host holds the start: a tick (publishing the newer epoch): ok
host start epoch 3 (published 4 stopped): null null error "execution permission was revoked" receipt true
operation start superseded attempts 1 
operation stop done attempts 1 
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
event operation.cancelled_by_stop {"error":"execution permission was revoked","operation":"ID"}
fleet phase "stopped" desired null job null
fleet row - observed stopped error -
published epoch 4 effective stopped constraints []
== a resume and a stop while the host holds the stop
stop -> 202 null
  while the host holds the stop: resume -> 202 null
  while the host holds the stop: a tick (publishing the newer epoch): ok
  while the host holds the stop: stop -> 202 null
  while the host holds the stop: a tick (publishing the newer epoch): ok
host stop epoch 2 (published 2 stopped): performed
operation stop done attempts 1 
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
fleet phase "stopped" desired null job null
fleet row - observed stopped error -
published epoch 2 effective stopped constraints []
== a delete after a resume waited for the stop
stop -> 202 null
  while the host holds the stop: resume -> 202 null
  while the host holds the stop: a tick (publishing the newer epoch): ok
host stop epoch 2 (published 2 stopped): performed
host start epoch 3 (published 3 running): performed
delete -> 409 "stop it first"
operation stop done attempts 1 
operation start done attempts 1 
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
event operation.completed {"kind":"start","operation":"ID"}
event fleet.converged {"generation":1}
fleet phase "running" desired null job null
fleet row - observed live error -
published epoch 3 effective running constraints []
== a stop after a resume that waited for the stop
stop -> 202 null
  while the host holds the stop: resume -> 202 null
  while the host holds the stop: a tick (publishing the newer epoch): ok
host stop epoch 2 (published 2 stopped): performed
host start epoch 3 (published 3 running): performed
stop -> 202 null
host stop epoch 4 (published 4 stopped): performed
operation stop done attempts 1 
operation start done attempts 1 
operation stop done attempts 1 
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
event operation.completed {"kind":"start","operation":"ID"}
event fleet.converged {"generation":1}
event operation.completed {"kind":"stop","operation":"ID"}
event fleet.stopped {"reason":"requested"}
fleet phase "stopped" desired null job null
fleet row - observed stopped error -
published epoch 4 effective stopped constraints []"#;
