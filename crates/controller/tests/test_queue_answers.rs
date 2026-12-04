//! The answers of the node-wide queue commands (hold, run-next, maintenance and its
//! clearing), pinned byte for byte: the control plane of the previous release reads them.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::{request, Controller};
use quiet::Quiet as Node;
use serde_json::json;
use std::path::Path;

/// A node with a fleet that is to run (`queued`) and one that is stopped.
fn node(dir: &Path) -> Controller<Node> {
    let store = store::node(dir);
    store
        .connect(|db| {
            quiet::fleet(db.connection(), dir, "queued", "running", "stopped", &json!({"spec": {}}));
            quiet::fleet(db.connection(), dir, "idle", "stopped", "stopped", &json!({"spec": {}}));
            Ok(())
        })
        .unwrap();
    Controller::new(store, Node)
}

/// An answer as the control plane receives it.
fn text<T: serde::Serialize>(answer: controller::Result<T>) -> String {
    serde_json::to_string(&answer.unwrap()).unwrap()
}

fn events(c: &Controller<Node>, kind: &str) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare("SELECT body FROM events WHERE kind=?1 ORDER BY seq").unwrap();
        Ok(rows.query_map([kind], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

#[test]
fn hold_answers_the_queue_hold_and_refuses_a_non_boolean() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    assert_eq!(text(c.cmd_hold(request(&json!({"enabled": true})).unwrap())), r#"{"queue_hold":true}"#);
    assert_eq!(text(c.cmd_hold(request(&json!({"enabled": false})).unwrap())), r#"{"queue_hold":false}"#);
    assert_eq!(events(&c, "queue.hold"), [r#"{"enabled":true}"#, r#"{"enabled":false}"#]);
    let refused = request::<controller::HoldRequest>(&json!({"enabled": "yes"})).err().unwrap();
    assert_eq!(refused.text, "hold.enabled must be boolean");
    assert!(refused.is_control());
    assert!(request::<controller::HoldRequest>(&json!({})).is_err());
}

#[test]
fn run_next_answers_the_name_and_refuses_a_stopped_fleet() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    assert_eq!(text(c.cmd_run_next(request(&json!({"name": "queued"})).unwrap())), r#"{"run_next":"queued"}"#);
    assert_eq!(c.connect(|db| ::store::settings::get::<String>(db, "run_next").map_err(Into::into)).unwrap().as_deref(), Some("queued"));
    assert_eq!(text(c.cmd_run_next(request(&json!({})).unwrap())), r#"{"run_next":null}"#);
    let refused = c.cmd_run_next(request(&json!({"name": "idle"})).unwrap()).err().unwrap();
    assert!(refused.text.starts_with("run-next requires a fleet that is to run"), "{}", refused.text);
}

#[test]
fn maintenance_answers_the_fleets_asked_to_stop_and_clearing_answers_the_hold() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    assert_eq!(text(c.cmd_maintenance()), r#"{"queue_hold":true,"stop_requested":["queued"],"ready":false,"failed":{}}"#);
    assert_eq!(text(c.cmd_maintenance_clear()), r#"{"maintenance":false,"queue_hold":false,"failed":{}}"#);
    c.cmd_hold(request(&json!({"enabled": true})).unwrap()).unwrap();
    assert_eq!(text(c.cmd_maintenance_clear()), r#"{"maintenance":false,"queue_hold":true,"failed":{}}"#);
    assert_eq!(events(&c, "maintenance.requested"), ["{}"]);
}
