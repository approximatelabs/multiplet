//! The message commands pinned byte for byte: the command answer the control plane
//! reads, the message operation's stored payload, the batch intake's request rows and
//! the outbox the agents read.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::{request, Controller};
use serde_json::{json, Value};
use std::path::Path;

const SPEC: &str = r#"{"spec": {"vms": [{"id": "a"}], "agents": [{"id": "zed", "vm": "a"}, {"id": "amy", "vm": "a"}]}}"#;

fn node<B>(dir: &Path, backend: B) -> Controller<B> {
    let store = store::node(dir);
    store
        .connect(|db| {
            quiet::fleet(db.connection(), dir, "f", "running", "live", &serde_json::from_str(SPEC).unwrap());
            Ok(())
        })
        .unwrap();
    Controller::new(store, backend)
}

fn message(c: &Controller<quiet::Messaging>, payload: Value) -> String {
    let answer = serde_json::to_value(c.cmd_message(request(&payload).unwrap()).unwrap()).unwrap();
    let op = answer["operation"].as_str().unwrap().to_owned();
    serde_json::to_string(&answer).unwrap().replace(&op, "OP")
}

fn operations(c: &Controller<impl Sized>) -> Vec<(String, String, Option<String>)> {
    c.connect(|db| {
        let mut rows = db.connection().prepare("SELECT kind,payload,request_key FROM operations ORDER BY created,rowid").unwrap();
        Ok(rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

#[test]
fn a_message_answers_its_operation_and_stores_its_targets_and_text() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), quiet::Messaging);
    assert_eq!(message(&c, json!({"name": "f", "text": "hi"})), r#"{"operation":"OP","delivery":"pending","request_id":"OP","targets":["amy","zed"]}"#);
    assert_eq!(
        message(&c, json!({"name": "f", "text": "yo", "targets": ["zed"], "replyId": "r-1", "requestKey": "k-1"})),
        r#"{"operation":"OP","delivery":"pending","request_id":"r-1","targets":["zed"]}"#
    );
    assert_eq!(
        message(&c, json!({"name": "f", "text": "again", "targets": ["zed", "amy", "zed"], "requestKey": "k-2"})),
        r#"{"operation":"OP","delivery":"pending","request_id":"k-2","targets":["amy","zed"]}"#
    );
    assert_eq!(
        operations(&c),
        [
            ("message".into(), r#"{"targets":["amy","zed"],"text":"hi"}"#.into(), None),
            ("message".into(), r#"{"request_id":"r-1","targets":["zed"],"text":"yo"}"#.into(), Some("k-1".into())),
            ("message".into(), r#"{"request_id":"k-2","targets":["amy","zed"],"text":"again"}"#.into(), Some("k-2".into())),
        ]
    );
}

#[test]
fn a_message_refuses_bad_targets_empty_text_and_a_backend_without_messaging() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), quiet::Messaging);
    let refused = |payload: Value| {
        let e = request(&payload).and_then(|r| c.cmd_message(r)).err().unwrap();
        format!("{} {} {}", e.class, e.is_control(), e.text)
    };
    let targets = "ControlError true message targets must be nonempty and refer to active agent identities";
    assert_eq!(refused(json!({"name": "f", "text": "hi", "targets": []})), targets);
    assert_eq!(refused(json!({"name": "f", "text": "hi", "targets": ["bob"]})), targets);
    assert_eq!(refused(json!({"name": "f", "text": "hi", "targets": "amy"})), targets);
    assert_eq!(refused(json!({"name": "f", "text": ""})), "ControlError true message text must be nonempty");
    assert_eq!(refused(json!({"name": "f", "text": 3})), "ControlError true message text must be nonempty");
    assert_eq!(refused(json!({"name": "f"})), "ControlError true message text must be nonempty");
    assert_eq!(refused(json!({"name": 3, "text": "hi"})), "ControlError true a fleet name is text");
    assert!(operations(&c).is_empty());
    let dir = tempfile::tempdir().unwrap();
    let quiet = node(dir.path(), quiet::Quiet);
    let e = quiet.cmd_message(request(&json!({"name": "f", "text": "hi"})).unwrap()).err().unwrap();
    assert_eq!(format!("{} {} {}", e.class, e.is_control(), e.text), "Unsupported true backend has no external messaging support");
}

fn requests(c: &Controller<impl Sized>) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db
            .connection()
            .prepare("SELECT json_array(request_id,fleet,kind,body_sha256,status,response,target) FROM node_requests ORDER BY request_id")
            .unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

#[test]
fn a_batch_of_messages_records_each_request_with_its_operation() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), quiet::Messaging);
    let items = [
        json!({"request_id": "m-1", "name": "f", "text": "hi", "digest": "d1"}),
        json!({"request_id": "m-2", "name": "f", "text": "yo", "targets": ["zed"], "reply_id": "r-2", "digest": "d2"}),
        json!({"request_id": "m-3", "name": "f", "text": "no", "targets": ["bob"], "digest": "d3"}),
    ];
    let items = items.map(|v| serde_json::from_value(v).unwrap());
    let accepted = c.accept_messages(&items).unwrap();
    let ops: Vec<String> = accepted.iter().take(2).map(|a| a.as_ref().unwrap().as_ref().unwrap().1.clone()).collect();
    let shown: Vec<String> = accepted
        .iter()
        .map(|a| match a {
            None => "none".into(),
            Some(Ok((response, op))) => format!("{} {}", serde_json::to_string(response).unwrap(), ops.iter().position(|o| op == o).unwrap()),
            Some(Err(e)) => format!("{}: {}", e.class, e.text),
        })
        .collect();
    assert_eq!(
        shown,
        [
            r#"{"operation_id":"m-1","status":"pending","control_epoch":1} 0"#,
            r#"{"operation_id":"m-2","status":"pending","control_epoch":1} 1"#,
            "ControlError: message targets must be nonempty and refer to active agent identities",
        ]
    );
    let rows = requests(&c).join("\n").replace(&ops[0], "OP0").replace(&ops[1], "OP1");
    assert_eq!(
        rows,
        [
            r#"["m-1","f","message","d1","recorded","{\"control_epoch\":1,\"operation_id\":\"m-1\",\"status\":\"pending\"}","{\"_accepted\":true,\"control_epoch\":1,\"control_sequence\":0,\"generation\":1,\"operation\":\"OP0\"}"]"#,
            r#"["m-2","f","message","d2","recorded","{\"control_epoch\":1,\"operation_id\":\"m-2\",\"status\":\"pending\"}","{\"_accepted\":true,\"control_epoch\":1,\"control_sequence\":0,\"generation\":1,\"operation\":\"OP1\"}"]"#,
        ]
        .join("\n")
    );
    assert_eq!(
        operations(&c),
        [
            ("message".into(), r#"{"request_id":"m-1","targets":["amy","zed"],"text":"hi"}"#.into(), Some("m-1".into())),
            ("message".into(), r#"{"request_id":"r-2","targets":["zed"],"text":"yo"}"#.into(), Some("m-2".into())),
        ]
    );
    // A name that is not text fails the whole batch, which records nothing.
    assert!(serde_json::from_value::<controller::MessageItem>(json!({"request_id": "m-4", "name": ["f"], "text": "no", "digest": "d4"})).is_err());
    assert_eq!(requests(&c).len(), 2);
    // A request this node already knows is the caller's to replay.
    assert!(c.accept_messages(&items[..1]).unwrap()[0].is_none());
    // Queued messages reach the fleet's outbox as requests the agents answer.
    c.record_request(&ops.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
    // Requests reach the log in operation-id order; each line from its request id on:
    let log = std::fs::read_to_string(dir.path().join("projects/f/outbox/log.jsonl")).unwrap();
    let mut lines: Vec<&str> = log.lines().map(|l| &l[l.find("\"request_id\"").unwrap()..]).collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            r#""request_id":"m-1","agent":"operator","kind":"request","reply_to":null,"text":"hi","data":{"targets":["amy","zed"]},"files":[]}"#,
            r#""request_id":"r-2","agent":"operator","kind":"request","reply_to":null,"text":"yo","data":{"targets":["zed"]},"files":[]}"#,
        ]
    );
    // Recording them again changes nothing.
    c.record_request(&ops.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
    assert_eq!(std::fs::read_to_string(dir.path().join("projects/f/outbox/log.jsonl")).unwrap(), log);
}

/// A message that failed waits for an explicit retry. The pass that delivers messages
/// leaves it alone: it touches neither the fleet's outbox nor the fleet's row (on one node
/// two messages that failed weeks earlier had each pass take their fleets' outbox locks and
/// write their fleets' rows again).
#[test]
fn a_failed_message_is_left_alone_by_the_delivery_pass() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), quiet::Messaging);
    message(&c, json!({"name": "f", "text": "hi"}));
    let outbox = dir.path().join("projects/f/outbox");
    let row = |c: &Controller<quiet::Messaging>| -> (Option<String>, f64) {
        c.connect(|db| Ok(db.connection().query_row("SELECT error,updated FROM fleets WHERE name='f'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap())).unwrap()
    };
    c.connect(|db| {
        db.connection().execute("UPDATE operations SET status='failed',attempts=3,error='driver error: no such agent'", []).unwrap();
        db.connection().execute("UPDATE fleets SET error=NULL,status_note=NULL", []).unwrap();
        Ok(())
    })
    .unwrap();
    let before = row(&c);
    c.step_interventions(&[]).unwrap();
    assert!(!outbox.exists(), "the failed message's request is not recorded again");
    assert_eq!(row(&c), before, "and its fleet's row is not written");
    // One that is to be tried again is worked as before: its request is recorded.
    c.connect(|db| Ok(db.connection().execute("UPDATE operations SET status='retry'", []).unwrap())).unwrap();
    c.step_interventions(&[]).unwrap();
    assert!(outbox.is_dir(), "a message waiting for its retry is still worked");
}

/// A pending or retrying message (e.g. a lifetime warning) on a fleet that has stopped is
/// cancelled instead of retrying forever against a dead control socket.
#[test]
fn a_pending_or_retrying_message_is_cancelled_when_fleet_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), quiet::Messaging);
    message(&c, json!({"name": "f", "text": "warning: 60s left"}));
    c.connect(|db| {
        db.connection().execute("UPDATE operations SET status='retry',attempts=2,error='driver error: control socket: no answer in time'", []).unwrap();
        db.connection().execute("UPDATE fleets SET observed='stopped',intent=json_object('requested','stopped','effective','stopped','epoch',2,'constraints',json_object()),error='message attempt 2 failed',status_note='message attempt 2 failed'", []).unwrap();
        Ok(())
    })
    .unwrap();
    c.step_interventions(&[]).unwrap();
    let (status, error): (String, Option<String>) = c
        .connect(|db| Ok(db.connection().query_row("SELECT status,error FROM operations WHERE kind='message'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()))
        .unwrap();
    assert_eq!(status, "superseded");
    assert_eq!(error, None);
}
