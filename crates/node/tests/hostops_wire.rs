//! The host operation contract (`hostbase::hostops`) against the requests the node sends
//! today: every request a real node state sends its host service through a fleet's life
//! (capabilities, start, observe, messages, stop, storage, ...), and the requests of the
//! calls such a flow does not reach, read into the typed request and written back give
//! the same bytes.
#[path = "support/state.rs"]
mod state;
use hostbase::hostops::Request;
use serde_json::{json, Value};
use state::{serial, TestNode};

/// The request as the typed contract reads and writes it: the same bytes as the driver
/// protocol encodes them (sorted keys), which is what the host digests and stores.
fn assert_pinned(request: &Value) {
    let typed: Request = serde_json::from_value(request.clone())
        .unwrap_or_else(|e| panic!("the contract refuses {request}: {e}"));
    let written = serde_json::to_value(&typed).unwrap();
    assert_eq!(driver::doc::encode(&written).unwrap(), driver::doc::encode(request).unwrap());
}

#[test]
fn every_request_of_a_fleets_life_reads_and_writes_the_same_bytes() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.create_fleet(1, 2);
    node.run(&fleet);
    let message = |id: &str, args: Value| node.post(&format!("/fleets/{fleet}/operations"), &json!({"op": "message", "request_id": id, "args": args}));
    let (status, reply) = message("0190cccc-0000-7000-8000-000000000001", json!({"text": "hello"}));
    assert_eq!(status, 202, "{reply}");
    let (status, reply) = message("0190cccc-0000-7000-8000-000000000002", json!({"text": "again", "targets": ["a-0001"]}));
    assert_eq!(status, 202, "{reply}");
    node.tick();
    let stop = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000003"});
    assert_eq!(node.post(&format!("/fleets/{fleet}/operations"), &stop).0, 202);
    for _ in 0..3 {
        node.tick();
    }
    let requests = node.requests.lock().unwrap().clone();
    let mut seen: Vec<&str> = requests.iter().filter_map(|r| r["operation"].as_str()).collect();
    seen.sort();
    seen.dedup();
    for operation in ["capabilities", "start", "observe", "stop"] {
        assert!(seen.contains(&operation), "no {operation} request in {seen:?}");
    }
    assert!(seen.contains(&"message") || seen.contains(&"messages"), "no message request in {seen:?}");
    for request in &requests {
        assert_pinned(request);
    }
}

/// Each lifecycle request the host received is what its operations row stood for under
/// the rule the node always used: protocol, identity, kind and current policy, then the
/// row's frozen context (its policy included), then its payload.
#[test]
fn a_lifecycle_request_is_its_operations_row() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.create_fleet(2, 1);
    node.run(&fleet);
    let stop = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000004"});
    assert_eq!(node.post(&format!("/fleets/{fleet}/operations"), &stop).0, 202);
    for _ in 0..3 {
        node.tick();
    }
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    let mut compared = 0;
    for request in node.requests.lock().unwrap().iter() {
        let Some(id) = request["operation_id"].as_str() else { continue };
        let row: Option<(String, Option<String>, String, String)> = db.query_row("SELECT kind,fleet,context,payload FROM operations WHERE id=?", [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ok();
        let Some((kind, fleet, context, payload)) = row else { continue };
        // The row's frozen context whole: a row names its revision for the fleet document.
        let store = nodecore::storage::Store::open(node.root.clone()).unwrap();
        let context = store.connect(|db| Ok(controller::orchestration::operations::resolved(db, fleet.as_deref(), &context).unwrap())).unwrap();
        let mut legacy = serde_json::Map::new();
        legacy.insert("protocol".into(), json!(hostbase::hostops::PROTOCOL));
        legacy.insert("operation_id".into(), json!(id));
        legacy.insert("operation".into(), json!(kind));
        legacy.insert("policy".into(), serde_json::to_value(hostbase::hostops::POLICY).unwrap());
        let Value::Object(context) = serde_json::from_str(&context).unwrap() else { panic!("context of {id}") };
        legacy.extend(context);
        legacy.insert("payload".into(), serde_json::from_str(&payload).unwrap());
        assert_eq!(driver::doc::encode(request).unwrap(), driver::doc::encode(&Value::Object(legacy)).unwrap(), "operation {id}");
        compared += 1;
    }
    assert!(compared >= 2, "start and stop compared: {compared}");
}
