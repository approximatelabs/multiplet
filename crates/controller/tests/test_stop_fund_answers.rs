//! The stop and fund commands pinned byte for byte: their answers to the control plane,
//! their refusals and the intents they record.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::{request, Controller};
use quiet::Quiet as Node;
use serde_json::{json, Value};
use std::path::Path;

/// A node with a running cloud-funded manual fleet `f` funded to 100 seconds, of which it
/// used 40.
fn node(dir: &Path) -> Controller<Node> {
    let store = store::node(dir);
    store
        .connect(|db| {
            let spec = json!({"spec": {"lifetime": {"mode": "manual"}}});
            quiet::fleet(db.connection(), dir, "f", "running", "live", &spec);
            db.connection().execute("UPDATE fleets SET active_seconds=40", []).unwrap();
            db.connection().execute("UPDATE fleets SET intent=json_set(intent,'$.ceiling_s',100.0)", []).unwrap();
            Ok(())
        })
        .unwrap();
    Controller::new(store, Node)
}

fn intents(c: &Controller<Node>) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare("SELECT scope||' '||body FROM intents ORDER BY seq").unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

fn head(c: &Controller<Node>) -> String {
    c.connect(|db| Ok(db.connection().query_row("SELECT intent FROM fleets WHERE uid='u-f'", [], |r| r.get(0)).unwrap())).unwrap()
}

fn fund(c: &Controller<Node>, payload: Value) -> String {
    match request(&payload).and_then(|r| c.cmd_fund(r)) {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

#[test]
fn fund_answers_the_ceiling_and_what_remains_and_records_it() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    assert_eq!(fund(&c, json!({"name": "f", "ceiling_seconds": 150})), r#"{"ceiling_seconds":150,"remaining_seconds":110.0}"#);
    assert_eq!(fund(&c, json!({"name": "f", "ceiling_seconds": 100000000000000000000000000000u128})), r#"{"ceiling_seconds":100000000000000000000000000000,"remaining_seconds":1e+29}"#);
    assert_eq!(intents(&c), [r#"fleet:u-f [{"t":"fund","ceiling_s":150.0}]"#, r#"fleet:u-f [{"t":"fund","ceiling_s":1e+29}]"#]);
    assert_eq!(head(&c), r#"{"name":"","generation":0,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":null,"ceiling_s":1e+29,"constraints":{},"effective":"running","flips":0,"epoch_seq":0,"seq":2,"epoch":1}"#);
}

#[test]
fn fund_refuses_what_is_not_a_positive_integer_and_a_lower_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let positive = "ControlError ceiling_seconds must be a positive integer";
    for ceiling in [json!(0), json!(-5), json!(1.5), json!(10.0), json!("20"), json!(true), json!(null)] {
        assert_eq!(fund(&c, json!({"name": "f", "ceiling_seconds": ceiling})), positive, "{ceiling}");
    }
    let huge: Value = serde_json::from_str(&format!("1{}", "0".repeat(400))).unwrap();
    assert_eq!(fund(&c, json!({"name": "f", "ceiling_seconds": huge})), "Overflow int too large to convert to float");
    assert!(request(&json!({"name": "f"})).and_then(|r| c.cmd_fund(r)).is_err());
    assert!(request(&json!({"ceiling_seconds": 5})).and_then(|r| c.cmd_fund(r)).is_err());
    assert_eq!(fund(&c, json!({"name": 5, "ceiling_seconds": 5})), "ControlError a fleet name is text");
    assert_eq!(fund(&c, json!({"name": "f", "ceiling_seconds": 50})), "Conflict funding ceiling cannot decrease");
    assert_eq!(fund(&c, json!({"name": "nope", "ceiling_seconds": 50})), "ControlError unknown fleet nope");
    assert!(intents(&c).is_empty());
}

#[test]
fn fund_refuses_a_fleet_that_is_not_cloud_funded() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    c.connect(|db| {
        db.connection().execute("UPDATE fleets SET intent=json_set(intent,'$.ceiling_s',json('null'))", []).unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(fund(&c, json!({"name": "f", "ceiling_seconds": 150})), "ControlError funding renewal requires a cloud-funded manual fleet");
}

fn stop(c: &Controller<Node>, payload: Value) -> String {
    match request(&payload).and_then(|r| c.cmd_stop(r)) {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

#[test]
fn stop_records_the_reason_and_refuses_an_unknown_one() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let reasons = "ControlError stop reason must be one of requested, operator, lifetime, credits, build_failed, start_failed, placement_failed, recovery_failed, disk_full, runtime_incompatible";
    for reason in [json!("bogus"), json!(3), json!(null)] {
        assert_eq!(stop(&c, json!({"name": "f", "reason": reason})), reasons, "{reason}");
    }
    assert!(request(&json!({"name": "f", "reason": ["x"]})).and_then(|r| c.cmd_stop(r)).is_err());
    assert_eq!(stop(&c, json!({"name": 3})), "ControlError a fleet name is text");
    assert!(intents(&c).is_empty());
    let answer: Value = serde_json::from_str(&stop(&c, json!({"name": "f"}))).unwrap();
    assert_eq!(answer["name"], "f");
    assert_eq!(intents(&c), [r#"fleet:u-f [{"t":"stop","reason":"requested"}]"#]);
    stop(&c, json!({"name": "f", "reason": "operator"}));
    assert_eq!(intents(&c), [r#"fleet:u-f [{"t":"stop","reason":"requested"}]"#]);
}
