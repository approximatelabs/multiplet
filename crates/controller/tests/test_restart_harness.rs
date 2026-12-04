//! The restart-harness command pinned byte for byte: its answer, the reconcile it queues
//! and the event it records, and its refusals.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::{request, Controller};
use quiet::Quiet;
use serde_json::{json, Value};

fn restart(c: &Controller<Quiet>, payload: Value) -> String {
    match request(&payload).and_then(|r| c.cmd_restart_harness(r)) {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

fn written(c: &Controller<Quiet>) -> Vec<String> {
    c.connect(|db| {
        let sql = "SELECT 'op '||kind||' '||payload||' '||coalesce(request_key,'-') FROM operations UNION ALL SELECT 'event '||kind||' '||body FROM events";
        let mut rows = db.connection().prepare(sql).unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

#[test]
fn restart_harness_queues_a_reconcile_of_a_running_fleet_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::node(dir.path());
    store
        .connect(|db| {
            quiet::fleet(db.connection(), dir.path(), "f", "running", "live", &json!({"spec": {}}));
            quiet::fleet(db.connection(), dir.path(), "idle", "stopped", "stopped", &json!({"spec": {}}));
            Ok(())
        })
        .unwrap();
    let c = Controller::new(store, Quiet);
    assert_eq!(restart(&c, json!({"name": "idle"})), "Conflict restart-harness requires a running fleet");
    assert_eq!(restart(&c, json!({"name": "nope"})), "ControlError unknown fleet nope");
    assert_eq!(restart(&c, json!({})), "ControlError a fleet name is text");
    let answer = restart(&c, json!({"name": "f", "requestKey": "k-1"}));
    let op: Value = serde_json::from_str(&answer).unwrap();
    let op = op["operation"].as_str().unwrap().to_owned();
    assert_eq!(answer.replace(&op, "OP"), r#"{"operation":"OP","status":"queued"}"#);
    assert_eq!(written(&c).join("\n").replace(&op, "OP"), "op reconcile {\"restart\":\"harness\"} k-1\nevent harness.restart_requested {\"operation\":\"OP\"}");
    assert_eq!(restart(&c, json!({"name": "f", "requestKey": "k-2"})), "Conflict fleet has an unfinished operation; retry after it completes");
}
