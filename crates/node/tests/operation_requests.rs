//! What a fleet's operations send the host service and what the controller answers about
//! them, pinned: the host compares an operation's plan digest when it is asked again, and
//! a node of the next release finishes operations the previous one queued, so the requests
//! for build, start and stop and the `operations` answer stay byte for byte what they were
//! however the operation row stores its inputs. Ids, the state directory and times differ
//! from run to run and are replaced (`normalized`); everything else is compared exactly
//! with `fixtures/operation_requests.txt`.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};

const FIXTURE: &str = include_str!("fixtures/operation_requests.txt");

/// `text` with the state directory, each 32-digit hex id (in order of appearance) and
/// each time replaced.
fn normalized(text: &str, root: &str, ids: &mut Vec<String>) -> String {
    let text = text.replace(root, "<root>");
    let times = regex::Regex::new(r#""(created|updated|at)":[0-9.e+-]+"#).unwrap();
    let text = times.replace_all(&text, "\"$1\":0").into_owned();
    // A build fleet is named for its operation id, and a receipt's input digest covers the ids: the
    // digests are compared below, request against row.
    let derived = regex::Regex::new(r#"(\\?"name\\?":\\?")b[0-9a-f]{15}|(input_digest\\?":\\?")[0-9a-f]{64}"#).unwrap();
    let text = derived.replace_all(&text, "${1}${2}<derived>").into_owned();
    let hex = regex::Regex::new(r"\b[0-9a-f]{32}\b").unwrap();
    hex.replace_all(&text, |m: &regex::Captures| {
        let id = m[0].to_owned();
        let n = ids.iter().position(|i| *i == id).unwrap_or_else(|| {
            ids.push(id);
            ids.len() - 1
        });
        format!("<id{n}>")
    }).into_owned()
}

#[test]
fn the_requests_a_fleets_operations_send_and_the_operations_answer_are_unchanged() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    node.run(&id);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{id}/operations"), &body).0, 202);
    node.tick();
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    let answer = controller.command("operations", Some(&json!({"name": id})), Some("local")).unwrap();
    let answer: Value = serde_json::from_str(&driver::doc::encode(&answer).unwrap()).unwrap();

    let root = node.root.parent().unwrap().to_str().unwrap().to_owned();
    let mut ids = vec![];
    let mut lines = vec![];
    let stops: Vec<Value> = node.requests.lock().unwrap().iter().filter(|r| r["operation"] == "stop").cloned().collect();
    assert!(!stops.is_empty());
    for request in &stops {
        // A stop this release queues names its reason in its payload as text: the field a
        // host service of the previous release reads as the stop's cause
        // (`payload.find("reason")` as text, else "stopped"), as this release's does.
        assert_eq!(request["payload"]["reason"], "requested", "{request}");
        let payload = hostbase::hostops::Lifecycle::of("stop", request["payload"].clone()).unwrap();
        assert!(matches!(payload, hostbase::hostops::Lifecycle::Stop(ref p) if p.reason.as_deref() == Some("requested") && p.rest.is_empty()), "{payload:?}");
    }
    for request in node.requests.lock().unwrap().iter().filter(|r| r.get("operation_id").is_some()) {
        lines.push(format!("host {} {}", request["operation"].as_str().unwrap(), normalized(&request.to_string(), &root, &mut ids)));
    }
    for row in answer.as_array().unwrap() {
        // The answer's row is the request the host received: the same plan digest.
        let host = node.requests.lock().unwrap().iter().find(|r| r["operation_id"] == row["id"]).cloned().unwrap();
        let op = hostbase::hostops::Operation::from_row(row["id"].as_str().unwrap(), row["kind"].as_str().unwrap(),
            row["context"].as_str().unwrap(), row["payload"].as_str().unwrap()).unwrap();
        assert_eq!(nodecore::control::plan_digest(&serde_json::to_value(&op).unwrap()).unwrap(), nodecore::control::plan_digest(&host).unwrap(), "{row}");
        lines.push(format!("answer {} {}", row["kind"].as_str().unwrap(), normalized(&row.to_string(), &root, &mut ids)));
    }
    let got = lines.join("\n") + "\n";
    if got != FIXTURE {
        let out = std::env::temp_dir().join("operation_requests.txt");
        std::fs::write(&out, &got).unwrap();
        panic!("the requests or the answer changed; this run's are in {}", out.display());
    }
}

/// The fleet's operation rows as stored: (id, context).
fn stored(node: &TestNode, fleet: &str) -> Vec<(String, String)> {
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    let mut rows = db.prepare("SELECT id, context FROM operations WHERE fleet=? ORDER BY created, id").unwrap();
    rows.query_map([fleet], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

fn answer(node: &TestNode, fleet: &str) -> Value {
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    let answer = controller.command("operations", Some(&json!({"name": fleet})), Some("local")).unwrap();
    serde_json::from_str(&driver::doc::encode(&answer).unwrap()).unwrap()
}

#[test]
fn an_operation_row_names_its_revision_and_a_row_carrying_the_copy_is_answered_the_same() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    node.run(&id);
    let rows = stored(&node, &id);
    assert!(!rows.is_empty());
    for (op, context) in &rows {
        assert!(!context.contains("\"spec\""), "operation {op} carries the fleet document: {context}");
    }
    // Rows frozen by the previous release carry the document: answered exactly as these.
    let before = answer(&node, &id);
    let store = nodecore::storage::Store::open(node.root.clone()).unwrap();
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    for (op, context) in &rows {
        let copied = store.connect(|db| Ok(controller::orchestration::operations::resolved(db, Some(&id), context).unwrap())).unwrap();
        assert!(copied.contains("\"spec\""));
        db.execute("UPDATE operations SET context=? WHERE id=?", [&copied, op]).unwrap();
    }
    assert_eq!(answer(&node, &id), before);
}

#[test]
fn an_operations_whole_life_journals_its_inputs_once_and_then_only_what_changed() {
    let _turn = serial();
    let node = TestNode::with_platform(json!({"capacity": {"cpu": 128, "memoryMiB": 131072, "vms": 128}})).with_fleet_host();
    let id = node.create_fleet(1, 64);
    node.run(&id);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{id}/operations"), &body).0, 202);
    node.tick();
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    let document: i64 = db.query_row("SELECT length(spec) FROM revisions WHERE fleet=?", [&id], |r| r.get(0)).unwrap();
    let mut journaled = db.prepare("SELECT o.kind, count(*), sum(length(p.record)), max(length(p.record)) FROM operations o
        JOIN project_changes p ON p.stream='operations' AND json_extract(p.record,'$.id')=o.id WHERE o.fleet=? GROUP BY o.id").unwrap();
    let lives: Vec<(String, i64, i64, i64)> = journaled.query_map([&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap).collect();
    assert!(lives.iter().any(|l| l.0 == "stop"), "{lives:?}");
    for (kind, changes, bytes, largest) in &lives {
        println!("{kind}: {changes} journal rows, {bytes} bytes (the fleet document is {document} bytes)");
        assert!(*changes >= 2, "{kind}: queued and changed");
        assert!(*bytes < 4000 && *largest < 2500, "{kind} journaled {bytes} bytes in {changes} rows");
    }
}
