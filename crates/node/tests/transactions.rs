//! A change the node records under its writer lock is one transaction: when it fails part
//! way, nothing of it remains. Two real multi-statement transitions of a stop request are
//! made to fail between their statements (a trigger refusing the later statement): the
//! intent log's append and its head, and the control snapshot and its event.
#[path = "support/state.rs"]
mod state;
use serde_json::json;
use state::{serial, TestNode};

fn count(db: &rusqlite::Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// A stop of a running fleet that fails at the statement `refuse` (a trigger) refuses:
/// what each table holds before and after.
fn failed_stop(refuse: &str) -> ([i64; 3], [i64; 3]) {
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    node.run(&id);
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    let state = || [
        count(&db, "SELECT count(*) FROM intents"),
        count(&db, "SELECT coalesce(sum(json_extract(intent,'$.seq')),0) FROM fleets"),
        count(&db, "SELECT coalesce(sum(sequence),0) FROM control_outbox"),
    ];
    db.execute_batch(refuse).unwrap();
    let before = state();
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    let (status, v) = node.post(&format!("/fleets/{id}/operations"), &body);
    assert!(status >= 500, "the stop was refused: {v}");
    (before, state())
}

#[test]
fn an_intent_whose_head_cannot_be_written_leaves_no_intent() {
    let _turn = serial();
    let (before, after) = failed_stop("CREATE TRIGGER refuse BEFORE UPDATE OF intent ON fleets BEGIN SELECT RAISE(ABORT, 'refused'); END;");
    assert_eq!(after, before, "intents, heads, outbox");
}

#[test]
fn a_control_snapshot_whose_event_cannot_be_written_leaves_no_snapshot_and_no_intent() {
    let _turn = serial();
    let (before, after) = failed_stop("CREATE TRIGGER refuse BEFORE INSERT ON events WHEN NEW.kind='control.changed' BEGIN SELECT RAISE(ABORT, 'refused'); END;");
    assert_eq!(after, before, "intents, heads, outbox");
}

/// A stop's completion is one transaction: the operation done, the fleets row, the cleared
/// gate's intent and head, the control snapshot and its event, operation.completed and
/// fleet.stopped. Refused at its last statement, none of it remains.
#[test]
fn a_stops_completion_whose_last_event_cannot_be_written_leaves_nothing() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    node.run(&id);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{id}/operations"), &body).0, 202);
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON events WHEN NEW.kind='fleet.stopped' BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
    let state = || [
        count(&db, "SELECT count(*) FROM intents"),
        count(&db, "SELECT coalesce(sum(json_extract(intent,'$.seq')),0) FROM fleets"),
        count(&db, "SELECT coalesce(sum(sequence),0) FROM control_outbox"),
        count(&db, "SELECT count(*) FROM operations WHERE kind='stop' AND status='done'"),
        count(&db, "SELECT count(*) FROM fleets WHERE observed='stopped'"),
        count(&db, "SELECT count(*) FROM events WHERE kind IN ('operation.completed','control.changed')"),
    ];
    let before = state();
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    let _ = controller.tick();
    // The turn's earlier commit (the cleanup-pending gate set before the host's stop: an
    // intent, its head, a snapshot and its event) stays; nothing of the completion does.
    let gate = [1, 1, 1, 0, 0, 1];
    let expected: Vec<i64> = before.iter().zip(gate).map(|(b, g)| b + g).collect();
    assert_eq!(state().to_vec(), expected, "intents, heads, outbox, stop done, row stopped, events");
    assert_eq!(count(&db, "SELECT count(*) FROM events WHERE kind='operation.completed' AND body LIKE '%\"stop\"%'"), 0);
    assert_eq!(count(&db, "SELECT count(*) FROM operations WHERE kind='stop'"), 1, "the stop was queued and claimed");
    db.execute_batch("DROP TRIGGER refuse;").unwrap();
    node.tick();
    let after = state();
    assert!(after[3] == 1 && after[4] == 1 && after[5] > before[5], "the stop completes once allowed: {after:?}");
}

/// A request records and publishes; the fleet's folder (its history and views, derived from
/// the journal) follows on the reconciler's next pass, not inside the request.
#[test]
fn a_request_commits_and_publishes_and_the_next_pass_projects_its_folder() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let id = node.create_fleet(1, 1);
    let work = node.root.join("projects").join(&id);
    assert!(node.root.join("fleet-control").join(&id).join("execution-authority.json").is_file(), "published with the request");
    assert!(!work.join("current.json").exists(), "projected inside the request");
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    controller.pass().unwrap();
    for file in ["current.json", "launch.json", "history/projection.json"] {
        assert!(work.join(file).is_file(), "{file} after the pass");
    }
}
