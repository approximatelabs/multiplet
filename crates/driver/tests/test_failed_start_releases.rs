//! A start that cannot continue the fleet on this node's runtime (not even from its
//! files) stops what it launched so the fleet holds no live VMs or capacity.

mod common;

use common::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use driver::errors::Error;
use driver::host::Host;
use driver::doc::Value;
use std::path::PathBuf;
use std::sync::Arc;

struct Fixture {
    world: World,
    work: PathBuf,
    host: Host,
    request: Value,
}

/// A fleet of one agent without a VM, its execution authorized.
fn fixture() -> Fixture {
    let world = World::new();
    let root = world.root();
    let work = root.join("control/projects/f");
    mkdirs(&work.join("runtime"));
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&root.join("host")))), ("controlRoot", Value::String(s(&root.join("control"))))]));
    let request = dict(vec![
        ("operation", serde_json::json!("start")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("u")),
        ("operation_id", serde_json::json!("op")),
        ("spec", fleet_document(&json(r#"{"agents": [{"id": "a0", "vm": null}]}"#))),
        ("payload", json(r#"{"resume": true}"#)),
        ("permission", authorize(&work, "u", &[])),
    ]);
    Fixture { world, work, host, request }
}

#[test]
fn test_a_start_that_cannot_continue_is_stopped_and_released_before_the_error_returns() {
    let f = fixture();
    let rec = &f.world.rec;
    // The fleet's disk is admitted (its project held to the admitted limits).
    let admitted = f.world.quotas.admit("u", &f.work, f.request.item("spec").unwrap().item("spec").unwrap(), &[]).unwrap();
    let project: i64 = admitted.project.to_string().parse().unwrap();
    let held = f.world.xfs.limit_of(project);
    rec.raises("Host.start", Error::not_resumable("harness continuation failed"));
    // The stop runs with the disk headroom granted already.
    let (xfs, at_stop) = (f.world.xfs.clone(), Arc::new(std::sync::Mutex::new(None)));
    let seen = at_stop.clone();
    rec.on("Host.stop", move |_| {
        *seen.lock().unwrap() = Some(xfs.limit_of(project));
        Ok(stop_answer())
    });
    let error = f.host.execute(&operation(&f.request)).unwrap_err();
    assert_eq!(error.kind(), kernel::Kind::NotResumable, "{}", error.repr());
    let stops = rec.calls_of("Host.stop");
    assert_eq!(stops.len(), 1);
    let stop = stops[0].item("request").unwrap();
    assert_eq!(
        (stop.item("fleet_uid").unwrap(), stop.item("workspace").unwrap(), stop.item("payload").unwrap()),
        (&serde_json::json!("u"), &Value::String(s(&f.work)), &serde_json::json!({"strategy" : "cold"}))
    );
    // "stopped and released before the error returns": headroom past the held limits for
    // the stop, and the reservation ended once it finished.
    let at_stop = at_stop.lock().unwrap().expect("the stop ran");
    assert!(at_stop.0 > held.0 && at_stop.1 > held.1, "{at_stop:?} after {held:?}");
    assert_eq!(f.world.quotas.registry().unwrap().fleets["u"].state, multiplet_disk::disk_quota::State::Stopped);
}

#[test]
fn test_any_other_start_failure_keeps_its_vms_for_the_retry() {
    let f = fixture();
    let rec = &f.world.rec;
    rec.raises("Host.start", Error::control("transient"));
    rec.returns("Host.stop", stop_answer());
    let error = f.host.execute(&operation(&f.request)).unwrap_err();
    assert!(error.is_control(), "{}", error.repr());
    assert_eq!(rec.count("Host.stop"), 0);
}

// ---- StoredSpecsAreNotHeldToNewBounds: "A bound on fleet files (multiplet_spec.bounds)
// applies to new input (create, resize, clone), never to the stored spec of an existing
// fleet: one stored before the bound, or over a bound made tighter since, can still be
// stopped."

#[test]
fn test_a_stored_spec_over_a_bound_is_stopped_and_new_input_over_it_is_refused() {
    // The default max_command_bytes.
    let top = 32768;
    let mut stored = json(
        r#"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "f"},
            "spec": {"command": "work", "images": {}, "model": {"profile": "default"}, "vms": [],
                     "agents": [{"id": "agent-0000", "vm": null}],
                     "volumes": {"shared": {"mount": "/shared", "readOnly": false, "scope": "fleet", "archive": true}}}}"#,
    );
    let command = "x".repeat(top + 1);
    stored.item_mut("spec").unwrap().as_dict_mut().unwrap().set("command", Value::String(command.clone())); // as stored before the bound
    let world = World::new();
    let rec = &world.rec;
    // New input over the bound is refused; the stored spec is checked without its bounds.
    let refused = spec::fleet::normalize(&stored, true).unwrap_err();
    assert!(refused.to_string().contains("max_command_bytes"), "{refused}");
    let root = world.root();
    let work = root.join("control/projects/f");
    mkdirs(&work.join("runtime"));
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&root.join("host")))), ("controlRoot", Value::String(s(&root.join("control"))))]));
    let request = dict(vec![
        ("operation", serde_json::json!("stop")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("u")),
        ("operation_id", serde_json::json!("op")),
        ("spec", stored.clone()),
        ("payload", json(r#"{"strategy": "cold"}"#)),
    ]);
    rec.returns("Host.stop", stop_answer());
    assert_eq!(serde_json::to_value(host.execute(&operation(&request)).unwrap()).unwrap(), stop_answer());
    let stops = rec.calls_of("Host.stop");
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0].item("request").unwrap().item("spec").unwrap().item("spec").unwrap().item("command").unwrap(), &Value::String(command));
}
