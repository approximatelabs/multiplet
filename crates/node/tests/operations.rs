//! Fleet operations and their request ids on a real node state: a request is applied once and
//! replayed; a stop left half done by a dead process (its row still `applying`) is applied
//! again, adopted or repaired, and its stop signal restored; a build attempt is paid by the
//! request that enqueued it, also across a lost reply; creates that name a missing secret or
//! an unavailable model record nothing; forgetting a fleet checks its query and body.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use sha2::Digest;
use state::{fleet_file, serial, TestNode};

fn rid(i: u8) -> String {
    format!("018f1234-1234-7000-8000-0000000001{i:02x}")
}

/// The digest the node keeps of a request body (sorted keys, compact).
fn digest(body: &Value) -> String {
    format!("{:x}", sha2::Sha256::digest(kernel::json::canonical_text(body).unwrap().as_bytes()))
}

impl TestNode {
    fn db(&self) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(self.root.join("control.sqlite")).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(30)).unwrap();
        db
    }
    /// The first column of the first row, as text (None when there is no row or it is null).
    fn one(&self, sql: &str, args: &[&str]) -> Option<String> {
        self.db().query_row(sql, rusqlite::params_from_iter(args), |r| r.get::<_, Option<String>>(0)).ok().flatten()
    }
    fn exec(&self, sql: &str, args: &[&str]) {
        self.db().execute(sql, rusqlite::params_from_iter(args)).unwrap();
    }
    fn request_status(&self, id: &str) -> Option<String> {
        self.one("SELECT status FROM node_requests WHERE request_id=?", &[id])
    }
    fn operation(&self, fleet: &str, body: &Value) -> (u16, Value) {
        self.post(&format!("/fleets/{fleet}/operations"), body)
    }
    fn workspace(&self, fleet: &str) -> std::path::PathBuf {
        self.root.join(self.one("SELECT workspace FROM fleets WHERE name=?", &[fleet]).unwrap())
    }
    /// The stop signal the host reads: the published authority projection's effective state.
    fn signal(&self, fleet: &str) -> Option<String> {
        let projection = nodecore::authority::read(&self.workspace(fleet)).unwrap();
        projection.map(|p| p.effective.as_str().to_owned())
    }
    fn running_fleet(&self, n: u8) -> String {
        let fleet = self.create_fleet(n, 1);
        self.run(&fleet);
        fleet
    }
}

#[test]
fn a_stop_with_the_removed_mode_is_refused_before_anything_is_recorded() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.running_fleet(1);
    let (status, v) = node.operation(&fleet, &json!({"op": "stop", "args": {"mode": null}, "request_id": rid(1)}));
    assert_eq!((status, v["error"]["message"].as_str()), (400, Some("stop args.mode was removed")), "{v}");
    assert_eq!(node.signal(&fleet).as_deref(), Some("running"));
    assert_eq!(node.db().query_row("SELECT count(*) FROM node_requests WHERE kind='stop'", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn an_interrupted_stop_is_applied_again_or_adopted_and_its_signal_restored() {
    let _turn = serial();
    // The stop's commit never landed (the row was claimed by a body with the removed mode):
    // the stop is applied, once.
    let node = TestNode::new().with_fleet_host();
    let fleet = node.running_fleet(1);
    let id = rid(2);
    let old = json!({"args": {"mode": "immediate", "reason": "requested"}, "op": "stop", "request_id": id});
    node.exec("INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,created,updated) VALUES(?,?,'stop',?,'applying',1000,1000)",
              &[&id, &fleet, &digest(&old)]);
    let (status, v) = node.operation(&fleet, &json!({"args": {"reason": "requested"}, "op": "stop", "request_id": id}));
    assert_eq!((status, v["operation_id"].as_str()), (202, Some(id.as_str())), "{v}");
    assert_eq!(node.signal(&fleet).as_deref(), Some("stopped"));
    assert_eq!(node.request_status(&id).as_deref(), Some("recorded"));
    let view = node.get(&format!("/fleets/{fleet}")).1;
    assert_eq!(view["control"]["requested"], "stopped", "{view}");

    // The stop committed and the process died before its row and signal were written: the
    // resend adopts it without another stop, and the signal is published again.
    let node = TestNode::new().with_fleet_host();
    let fleet = node.running_fleet(1);
    assert_eq!(node.operation(&fleet, &json!({"args": {}, "op": "stop", "request_id": rid(3)})).0, 202);
    std::fs::remove_file(nodecore::authority::path(&node.workspace(&fleet)).unwrap()).unwrap();
    assert_eq!(node.signal(&fleet), None);
    let generation = node.get(&format!("/fleets/{fleet}")).1["generation"].clone();
    let body = json!({"args": {}, "op": "stop", "request_id": id});
    node.exec("INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,created,updated) VALUES(?,?,'stop',?,'applying',1000,1000)",
              &[&id, &fleet, &digest(&body)]);
    let (status, v) = node.operation(&fleet, &body);
    assert_eq!((status, v["operation_id"].as_str()), (202, Some(id.as_str())), "{v}");
    assert_eq!(node.signal(&fleet).as_deref(), Some("stopped"));
    assert_eq!(node.request_status(&id).as_deref(), Some("recorded"));
    assert_eq!(node.get(&format!("/fleets/{fleet}")).1["generation"], generation);
}

#[test]
fn a_stop_accepted_before_a_crash_is_repaired_by_reading_it_and_replayed() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.running_fleet(1);
    let id = rid(4);
    let body = json!({"args": {}, "op": "stop", "request_id": id});
    let (status, accepted) = node.operation(&fleet, &body);
    assert_eq!(status, 202, "{accepted}");
    // As a crash after the commit leaves it: the request row still applying (its acceptance
    // anchored in the commit), the signal never published.
    node.exec("UPDATE node_requests SET status='applying', target=json_set(target, '$._accepted', json('true')) WHERE request_id=?", &[&id]);
    std::fs::remove_file(nodecore::authority::path(&node.workspace(&fleet)).unwrap()).unwrap();

    let (status, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
    assert_eq!(status, 200, "{op}");
    assert_eq!(op["acknowledgment"]["accepted"], true, "{op}");
    assert_eq!(op["acknowledgment"]["recorded"], true, "{op}");
    assert_eq!(node.request_status(&id).as_deref(), Some("recorded"));
    assert_eq!(node.signal(&fleet).as_deref(), Some("stopped"));
    node.tick();
    let (_, op) = node.get(&format!("/fleets/{fleet}/operations/{id}"));
    assert_eq!(op["acknowledgment"]["enforced"], true, "{op}");

    let (status, replay) = node.operation(&fleet, &body);
    assert_eq!(status, 202);
    assert_eq!(replay["operation_id"], id);
    assert_eq!(replay["control_epoch"], accepted["control_epoch"]);
}

#[test]
fn an_operation_interrupted_without_an_acceptance_anchor_is_an_unknown_outcome() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.running_fleet(1);
    let id = rid(5);
    let body = json!({"request_id": id, "op": "extend", "args": {"seconds": 10}});
    node.exec("INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,created,updated) VALUES(?,?,'extend',?,'applying',1000,1000)",
              &[&id, &fleet, &digest(&body)]);
    let lifetime = node.get(&format!("/fleets/{fleet}")).1["lifetime_s"].clone();
    let (status, v) = node.operation(&fleet, &body);
    assert_eq!((status, v["error"]["code"].as_str()), (503, Some("outcome_unknown")), "{v}");
    assert_eq!(v["error"]["details"]["reconciliation_required"], true);
    assert_eq!(node.request_status(&id).as_deref(), Some("applying"));
    assert_eq!(node.get(&format!("/fleets/{fleet}")).1["lifetime_s"], lifetime);
}

#[test]
fn duplicates_sent_together_apply_once_and_a_stored_fingerprint_keeps_its_number_type() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let fleet = node.running_fleet(1);
    // The same extend sent eight times at once: one answer, one change.
    let body = json!({"request_id": rid(6), "op": "extend", "args": {"seconds": 10}});
    let before = node.get(&format!("/fleets/{fleet}")).1["generation"].as_i64().unwrap();
    let answers: Vec<(u16, Value)> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8).map(|_| s.spawn(|| node.operation(&fleet, &body))).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for answer in &answers {
        assert_eq!(answer.0, 202, "{}", answer.1);
        assert_eq!(answer.1["operation_id"], body["request_id"]);
    }
    assert_eq!(node.get(&format!("/fleets/{fleet}")).1["generation"].as_i64().unwrap(), before + 1);

    // A request recorded with a fractional number replays for the same number, and is another
    // request for the integer.
    let id = rid(7);
    let float = json!({"request_id": id, "op": "extend", "args": {"seconds": 9.0}});
    node.exec("INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,response,created,updated) VALUES(?,?,'extend',?,'done','{\"replayed\":true}',1,1)",
              &[&id, &fleet, &digest(&float)]);
    assert_eq!(node.operation(&fleet, &float), (202, json!({"replayed": true})));
    let (status, v) = node.operation(&fleet, &json!({"request_id": id, "op": "extend", "args": {"seconds": 9}}));
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("conflict")), "{v}");
}

#[test]
fn a_build_attempt_is_paid_by_the_request_that_enqueued_it_also_after_a_lost_reply() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let script = b"#!/bin/sh\necho attributed\n";
    let sha = format!("{:x}", sha2::Sha256::digest(script));
    let (status, _, _) = node::api::handle(&node.root, "PUT", &format!("/node/v1/assets/{sha}"), "", script, "application/octet-stream").unwrap();
    assert_eq!(status, 200);
    for (request, seconds) in [(rid(6), 0), (rid(7), 15301)] {
        let (status, _) = node.post("/builds", &json!({"request_id":request, "base":"golden", "setup_sha256":sha, "funded_seconds":seconds}));
        assert_eq!(status, 400);
    }
    assert!(node.one("SELECT tag FROM builds", &[]).is_none());
    let id = rid(8);
    let body = json!({"request_id": id, "base": "golden", "setup_sha256": sha, "funded_seconds": 50});
    let (status, reply) = node.post("/builds", &body);
    assert_eq!(status, 202, "{reply}");
    assert_eq!((reply["enqueued"].as_bool(), reply["status"].as_str()), (Some(true), Some("queued")), "{reply}");
    assert_eq!(reply["submitted_by"], format!("request:{id}"));
    let grant = || -> Value {
        serde_json::from_str(&node.one("SELECT value FROM settings WHERE key LIKE 'build-authorization:%'", &[]).unwrap()).unwrap()
    };
    assert_eq!((grant()["request_id"].as_str(), grant()["seconds"].as_i64()), (Some(id.as_str()), Some(50)));
    // The setting's bytes, as the release before this one wrote them.
    let setting = node.one("SELECT value FROM settings WHERE key LIKE 'build-authorization:%'", &[]).unwrap();
    assert_eq!(setting.replace(&id, "ID"), r#"{"seconds":50,"request_id":"ID"}"#);
    assert_eq!(node.one("SELECT submitted_by FROM builds", &[]), Some(format!("request:{id}")));

    // The reply was lost after the commit: the row still applying with the attempt the commit
    // anchored to it. Another request for the same build with other funding finds it queued
    // and does not take over its payment.
    let tag = reply["tag"].as_str().unwrap();
    let anchored = json!({"tag": tag, "phase": "queued", "enqueued": true, "submitted_by": format!("request:{id}")}).to_string();
    node.exec("UPDATE node_requests SET status='applying', response=?, target=? WHERE request_id=?",
              &[&anchored, &json!({"_accepted": true, "tag": tag, "enqueued": true}).to_string(), &id]);
    let (status, second) = node.post("/builds", &json!({"request_id": rid(9), "base": "golden", "setup_sha256": sha, "funded_seconds": 100}));
    assert_eq!(status, 202, "{second}");
    assert_eq!(second["enqueued"], false);
    assert_eq!(second["submitted_by"], format!("request:{id}"));
    assert_eq!(grant()["seconds"], 50);
    // The first request's resend gets its own answer: it enqueued the build.
    let (status, again) = node.post("/builds", &body);
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["enqueued"], true);
    assert_eq!(again["submitted_by"], format!("request:{id}"));
    assert_eq!(node.request_status(&id).as_deref(), Some("done"));
}

#[test]
fn a_create_naming_a_missing_secret_records_nothing() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let mut spec = fleet_file(1);
    spec["spec"]["model"]["key"] = json!({"secret": "api-key"});
    let fleet = "018f1234-1234-7000-8000-123456789abc";
    let (status, v) = node.post("/fleets", &json!({"request_id": rid(10), "fleet_id": fleet, "lifetime_s": 600, "spec": spec}));
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("secrets this node was not given: api-key"), "{v}");
    assert_eq!(node.one("SELECT name FROM fleets", &[]), None);
    assert_eq!(node.get(&format!("/fleets/{fleet}")).0, 404);
}

#[test]
fn forgetting_a_fleet_checks_its_query_and_dataset_versions() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let fleet = node.create_fleet(1, 1);
    let path = format!("/node/v1/fleets/{fleet}");
    let send = |query: &str, body: &[u8]| {
        let (status, _, data) = node::api::handle(&node.root, "DELETE", &path, query, body, "application/json").unwrap();
        (status, serde_json::from_slice::<Value>(&data).unwrap())
    };
    for (query, body, message) in [
        ("dry_run=1&ack=1", &b""[..], "use dry_run=1 or ack=1"),
        ("dry_run=0", b"", "use dry_run=1 or ack=1"),
        ("dry_run=1", br#"{"versions": ["bad"]}"#, "versions must be a list of dataset digests"),
        ("dry_run=1", br#"{"versions": [], "other": 1}"#, "versions must be a list of dataset digests"),
    ] {
        let (status, v) = send(query, body);
        assert_eq!((status, v["error"]["message"].as_str()), (400, Some(message)), "{query}: {v}");
    }
    let (status, v) = send("ack=1", b"");
    assert_ne!(status, 400, "{v}");
}

#[test]
fn the_ceiling_is_the_funding_else_a_finite_lifetime() {
    for (spec, limit, want) in [
        (json!({"lifetime": {"seconds": 600}}), Value::Null, json!(600)),
        (json!({"lifetime": {"seconds": 600}}), json!(500), json!(500)),
        (json!({"lifetime": {"mode": "manual"}}), Value::Null, Value::Null),
    ] {
        let lifetime: nodecore::control::Lifetime = serde_json::from_value(spec["lifetime"].clone()).unwrap();
        assert_eq!(nodecore::control::ceiling(&lifetime, limit.as_f64()).map(|c| c as i64), want.as_i64());
    }
}

#[test]
fn a_create_naming_an_unavailable_model_records_nothing() {
    let _turn = serial();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let node = TestNode::with_platform(json!({"models": {"down": {"url": format!("http://127.0.0.1:{closed}/v1")}}}))
        .with_host_advertising(json!({"models": [{"name": "down"}]}));
    let mut spec = fleet_file(1);
    spec["spec"]["model"] = json!("down");
    let fleet = "018f1234-1234-7000-8000-123456789abd";
    let (status, v) = node.post("/fleets", &json!({"request_id": rid(11), "fleet_id": fleet, "lifetime_s": 600, "spec": spec}));
    assert_eq!((status, v["error"]["code"].as_str()), (422, Some("model_unavailable")), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().starts_with("model down is not available on this node"), "{v}");
    assert_eq!(node.one("SELECT name FROM fleets", &[]), None);
}
