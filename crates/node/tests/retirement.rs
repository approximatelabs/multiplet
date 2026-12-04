//! A stopped fleet's execution evidence on a real node: retired (nothing can launch it
//! again without a new request) only when no start can still launch a VM, with the stop
//! that proved it; a resume and a start that fails take the old proof away.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn stop(node: &TestNode, fleet: &str, n: u8) {
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": format!("0190cccc-0000-7000-8000-0000000000{n:02x}")});
    let (status, v) = node.post(&format!("/fleets/{fleet}/operations"), &body);
    assert!(status == 200 || status == 202, "{v}");
}

fn fleet(node: &TestNode, id: &str) -> Value {
    let (status, v) = node.get(&format!("/fleets/{id}"));
    assert_eq!(status, 200, "{v}");
    v
}

#[test]
fn a_fleet_stopped_before_its_first_start_is_retired_with_an_exact_zero_counter() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    stop(&node, &id, 1);
    node.tick();
    let f = fleet(&node, &id);
    assert_eq!(f["phase"], "stopped", "{f}");
    let (execution, usage) = (&f["execution"], &f["usage"]);
    assert_eq!((&execution["retired"], &execution["restart_requires_request"]), (&json!(true), &json!(true)), "{f}");
    assert_eq!((&execution["effective_state"], &execution["requested_state"]), (&json!("stopped"), &json!("stopped")), "{f}");
    assert_eq!((&usage["quality"], &usage["sequence"], &usage["active_seconds"]), (&json!("exact"), &json!(0), &json!(0.0)), "{f}");
}

#[test]
fn a_start_the_host_refused_before_anything_launched_is_retired() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host_refusing(&["start"]);
    let id = node.create_fleet(1, 1);
    node.tick();
    stop(&node, &id, 1);
    node.tick();
    let f = fleet(&node, &id);
    assert_eq!((&f["phase"], &f["execution"]["retired"], &f["usage"]["active_seconds"]), (&json!("stopped"), &json!(true), &json!(0.0)), "{f}");
}

#[test]
fn a_start_in_flight_is_not_retirement() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    stop(&node, &id, 1);
    node.tick();
    // A start queued after the stop and not yet performed could still launch a VM.
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    controller.enqueue(&id, "start", &json!({}), None, None, None).unwrap();
    let f = fleet(&node, &id);
    assert_eq!((&f["phase"], &f["execution"]["retired"]), (&json!("stopped"), &json!(false)), "{f}");
}

#[test]
fn a_stop_the_host_found_superseded_does_not_retire_what_runs() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host_answering(|request| {
        (request["operation"] == "stop").then(|| {
            let mut answer = state::effect(request, "running");
            answer["disposition"] = json!("superseded");
            answer["retirement_verified"] = json!(false);
            Ok(answer)
        })
    });
    let id = node.create_fleet(1, 1);
    node.run(&id);
    stop(&node, &id, 1);
    node.tick();
    let f = fleet(&node, &id);
    assert_eq!(f["execution"]["retired"], false, "{f}");
    assert!(f["execution"]["retirement_receipt"].is_null(), "{f}");
}

#[test]
fn a_stop_proves_retirement_until_a_resume_and_a_failed_start_take_it_away() {
    let _turn = serial();
    let refuse = Arc::new(AtomicBool::new(false));
    let refusing = refuse.clone();
    let node = TestNode::new().with_fleet_host_answering(move |request| {
        (request["operation"] == "start" && refusing.load(Ordering::SeqCst))
            .then(|| Err(driver::errors::Error::new("HostRefused", "the host refused start")))
    });
    let id = node.create_fleet(1, 1);
    node.run(&id);
    stop(&node, &id, 1);
    node.tick();
    let stopped = fleet(&node, &id);
    let execution = &stopped["execution"];
    assert_eq!((&stopped["phase"], &execution["retired"]), (&json!("stopped"), &json!(true)), "{stopped}");
    assert!(execution["retirement_receipt"].is_string(), "the stop that proved it: {stopped}");
    let epoch = execution["control_epoch"].as_u64().unwrap();

    refuse.store(true, Ordering::SeqCst);
    let resume = json!({"op": "resume", "args": {}, "request_id": "0190cccc-0000-7000-8000-000000000002"});
    let (status, v) = node.post(&format!("/fleets/{id}/operations"), &resume);
    assert!(status == 200 || status == 202, "{v}");
    node.tick();
    node.tick();
    let after = fleet(&node, &id);
    let execution = &after["execution"];
    assert!(execution["control_epoch"].as_u64().unwrap() > epoch, "{after}");
    assert_eq!(execution["retired"], false, "{after}");
    assert!(execution["retirement_receipt"].is_null(), "{after}");
}

/// A fleet resumes only while its run is on its node. Once the host has released its files
/// (the record written by the record's own functions, where the host writes it), the fleet
/// reports that it cannot be resumed and why, and a resume is refused: its saved run is a
/// dataset a new fleet mounts.
#[test]
fn a_fleet_whose_run_has_left_the_node_is_not_resumed() {
    use nodecore::run_storage::{self, Kind, Outcome};
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    node.run(&id);
    stop(&node, &id, 1);
    node.tick();
    let before = fleet(&node, &id);
    assert_eq!((&before["phase"], &before["resumable"]), (&json!("stopped"), &json!(true)), "{before}");

    let work = node.root.join("projects").join(&id);
    let record = run_storage::Fleet::new(node.root.parent().unwrap(), &work, &id);
    record.update(|r| r.stopped(1.0)).unwrap();
    let save = record.update(|r| r.begin(Kind::Archive, 1.0, false)).unwrap().expect("a save is due");
    record.update(|r| r.finish(&save, Outcome::Saved { archive: 1, verified: true, release_at: 500.0, unsaved: vec![] }, 2.0)).unwrap();
    let release = record.update(|r| r.begin(Kind::Release, 600.0, false)).unwrap().expect("a release is due");
    assert!(record.update(|r| r.checkpoint(&release, 1)).unwrap());

    // The release has committed: already not resumable.
    let committed = fleet(&node, &id);
    assert_eq!((&committed["resumable"], &committed["not_resumable"]["reason"]), (&json!(false), &json!("run_archived")), "{committed}");
    record.update(|r| r.finish(&release, Outcome::Done, 610.0)).unwrap();
    assert!(record.read().unwrap().local.released());

    let released = fleet(&node, &id);
    assert_eq!((&released["phase"], &released["resumable"], &released["not_resumable"]["reason"]), (&json!("stopped"), &json!(false), &json!("run_archived")), "{released}");
    let resume = json!({"op": "resume", "args": {}, "request_id": "0190cccc-0000-7000-8000-000000000003"});
    let (status, answer) = node.post(&format!("/fleets/{id}/operations"), &resume);
    assert_eq!((status, &answer["error"]["code"], &answer["error"]["details"]["reason"]), (409, &json!("not_resumable"), &json!("run_archived")), "{answer}");
    node.tick();
    let after = fleet(&node, &id);
    assert_eq!(after["phase"], "stopped", "{after}");
    assert!(record.read().unwrap().job.is_none(), "no restore was scheduled: {:?}", record.read().unwrap().job);
}

/// A resume accepted just before the fleet's release commits finds its run gone when it
/// would start: the fleet is stopped with a reason and says it cannot be resumed. It is
/// not left waiting for a folder that will not come back.
#[test]
fn a_resume_overtaken_by_the_release_of_its_run_ends_stopped_with_a_reason() {
    use nodecore::run_storage::{self, Kind, Outcome};
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    node.run(&id);
    stop(&node, &id, 1);
    node.tick();
    let record = run_storage::Fleet::new(node.root.parent().unwrap(), &node.root.join("projects").join(&id), &id);
    record.update(|r| r.stopped(1.0)).unwrap();
    let save = record.update(|r| r.begin(Kind::Archive, 1.0, false)).unwrap().expect("a save is due");
    record.update(|r| r.finish(&save, Outcome::Saved { archive: 1, verified: true, release_at: 500.0, unsaved: vec![] }, 2.0)).unwrap();
    let release = record.update(|r| r.begin(Kind::Release, 600.0, false)).unwrap().expect("a release is due");

    // The release has begun and not committed: the resume is accepted.
    let resume = json!({"op": "resume", "args": {}, "request_id": "0190cccc-0000-7000-8000-000000000004"});
    let (status, answer) = node.post(&format!("/fleets/{id}/operations"), &resume);
    assert!(status == 200 || status == 202, "{answer}");
    // Then the release commits and finishes before the fleet's start asks for its folder.
    assert!(record.update(|r| r.checkpoint(&release, 1)).unwrap());
    record.update(|r| r.finish(&release, Outcome::Done, 610.0)).unwrap();
    for _ in 0..4 {
        node.tick();
    }
    let after = fleet(&node, &id);
    assert_eq!((&after["phase"], &after["stop"]["reason"]), (&json!("stopped"), &json!("start_failed")), "{after}");
    assert_eq!((&after["resumable"], &after["not_resumable"]["reason"]), (&json!(false), &json!("run_archived")), "{after}");
}
