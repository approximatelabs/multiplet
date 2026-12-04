//! What a health observation tells the execution meter and asks of the fleet's authority,
//! a feed a crash left empty, and a signal bound to its incarnation. The completed-receipt
//! rule of dispatch is in tests/test_execution_authority_dispatch.rs.

mod common;

use common::group_a::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use common::*;
use driver::doc::Value;
use driver::system::{self, atomic_json, RealKernel};
use std::collections::BTreeSet;

fn kind_set(observation: &Value) -> BTreeSet<String> { kinds(observation).into_iter().collect() }

fn set(items: &[&str]) -> BTreeSet<String> { items.iter().map(|s| s.to_string()).collect() }

/// "The meter counted until the stop's own stages ran, 21 h after the harness and VMs had
/// exited. A health observation now stops counting what has exited, with no stop at all."
#[test]
fn test_usage_stops_when_the_harness_and_a_vm_exit_not_when_a_stop_reaches_them() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/tiny");
    let machines = json(r#"[{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}, {"id": "b", "cpuQuota": 1, "memoryMiB": 2048}]"#);
    vm_state(&work, "b", Some(&driver::doc::dumps(&own_identity())), None); // b runs; a and the harness exited
    let body = dict(vec![("vms", machines), ("agents", json(r#"[{"id": "x", "vm": "a"}]"#))]);
    let permission = authorize(&work, "u", &["a", "b"]);
    let started = meter::execution_meter::Update { spec: Some(driver::driver::typed(&body).unwrap()), running: Some(true),
        permission: Some(driver::driver::typed(&permission).unwrap()), ready: true, ..Default::default() };
    meter::execution_meter::Meter::new().update(&work, started).unwrap();
    assert_eq!(metered(&work, "u"), (strings(&["a", "b"]), true));
    let request = dict(vec![("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("u")), ("spec", dict(vec![("spec", body)]))]);
    let exited = set(&["vm-process-exited", "harness-process-exited"]);
    assert_eq!(kind_set(&observe(&world, &request)), exited);
    // What exited is no longer counted: VM a, and the agents with their harness.
    assert_eq!(metered(&work, "u"), (strings(&["b"]), false));
    assert_eq!(kind_set(&observe(&world, &request)), exited); // nothing more has exited
    assert_eq!(metered(&work, "u"), (strings(&["b"]), false));
    // A meter that cannot be told (its fleet's authority unreadable) never fails the
    // observation: the next one retries.
    write(&snapshot_file(&work), "{");
    assert_eq!(kind_set(&observe(&world, &request)), exited);
}

fn strings(items: &[&str]) -> Vec<String> { items.iter().map(|s| s.to_string()).collect() }

/// After a crash or unfsynced reboot, `agents/observed.json` and `vms/<id>/memory.json`
/// can come back empty or truncated; observation must tolerate them and still report the
/// dead harness and VM so recovery proceeds.
#[test]
fn test_a_feed_a_crash_left_empty_still_reports_the_dead_harness() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/tiny");
    mkdirs(&work.join("agents"));
    mkdirs(&work.join("vms/a"));
    // preemptible: observe reads its memory.json
    let spec = json(r#"{"spec": {"vms": [{"id": "a", "cpuQuota": 1, "memoryMiB": 2048, "memoryLimitMiB": 4096}], "agents": []}}"#);
    for cut in ["", "{\"at\": 17938"] {
        // Both files their writers replace without fsync: the feed and memreclaim's sample.
        write(&work.join("agents/observed.json"), cut);
        write(&work.join("vms/a/memory.json"), cut);
        let issues = kind_set(&observe(&world, &dict(vec![("workspace", Value::String(s(&work))), ("spec", spec.clone())])));
        assert!(issues.contains("harness-process-exited"), "{cut:?}");
        assert!(issues.contains("vm-process-exited"), "{cut:?}");
    }
}

/// The real child is signalled only with MULTIPLET_SANDBOX=1; without it the test ends
/// after the same sequence over the fake kernel (`FakeKernel`: a made-up /proc that
/// records what would have been sent).
#[test]
fn test_process_signal_is_bound_to_incarnation() {
    let kernel = FakeKernel::new(sleeper());
    let identity = sleeper_identity();
    let mut wrong = identity.as_dict().unwrap().clone();
    wrong.set("start_ticks", serde_json::json!("wrong"));
    assert!(!system::signal_owned(&kernel, &Value::Object(wrong), libc::SIGKILL).unwrap());
    assert_eq!((kernel.sent(), kernel.left()), (vec![], vec![500])); // child.poll() is None
    assert!(system::signal_owned(&kernel, &identity, libc::SIGKILL).unwrap());
    assert_eq!((kernel.sent(), kernel.left()), (vec![(500, libc::SIGKILL)], vec![]));

    if !sandbox() {
        return;
    }
    let mut child = std::process::Command::new("sleep").arg("30").stdin(std::process::Stdio::null()).spawn().unwrap();
    let identity = system::pid_identity(child.id() as i64).unwrap();
    let mut wrong = identity.as_dict().unwrap().clone();
    wrong.set("start_ticks", serde_json::json!("wrong"));
    let refused = system::signal_owned(&RealKernel, &Value::Object(wrong), libc::SIGKILL);
    let still_runs = child.try_wait().unwrap().is_none();
    let sent = system::signal_owned(&RealKernel, &identity, libc::SIGKILL);
    // Ensure the child process is terminated even if signal_owned did not kill it.
    if child.try_wait().unwrap().is_none() && !matches!(sent, Ok(true)) {
        let _ = child.kill();
    }
    let _ = child.wait();
    assert!(!refused.unwrap());
    assert!(still_runs);
    assert!(sent.unwrap());
}

/// When execution authority is revoked at the fleet lifetime and the host guard stops
/// the VMs and harness before the controller records the end, health observation treats
/// the revoked stop as the fleet ending rather than raising `incident.runtime_failure`.
/// A death while execution is still authorized remains an incident.
#[test]
fn test_the_host_stopping_a_revoked_fleet_is_its_end_not_a_runtime_failure() {
    let world = World::new();
    observer(&world.rec);
    let rec = &world.rec;
    let work = world.root().join("projects/tiny");
    mkdirs(&work);
    let spec = json(r#"{"spec": {"vms": [{"id": "vm-0", "cpuQuota": 1, "memoryMiB": 256}], "agents": []}}"#);
    let request = dict(vec![("workspace", Value::String(s(&work))), ("spec", spec)]);
    rec.returns("wall_clock", Value::float(1_762_300_000.5));
    // The fleet's authority with a deadline: passed at the observation's clock, or not yet.
    let deadline = |at: f64| {
        authorize(&work, "u", &["vm-0"]);
        let mut snapshot = read_json(&snapshot_file(&work));
        snapshot.as_object_mut().unwrap().insert("budget".into(), serde_json::json!({"deadline": at}));
        write(&snapshot_file(&work), &snapshot.to_string());
    };
    // No VM or harness process runs: all of them exited, at the end of the allowance.
    deadline(1_762_300_000.0);
    let observed = observe(&world, &request);
    assert_eq!(*at(&observed, &["revoked"]), serde_json::json!("authorization_exhausted"));
    assert!(kind_set(&observed).contains("harness-process-exited")); // the facts stay
    // Still authorized: the same exits are a real failure.
    deadline(1_762_300_001.0);
    let observed = observe(&world, &request);
    assert!(!observed.contains("revoked").unwrap());
    assert!(!observed.item("healthy").unwrap().truthy());
    // "unknown is not revoked: a real failure must still be reported"
    write(&snapshot_file(&work), "{");
    let observed = observe(&world, &request);
    assert!(!observed.contains("revoked").unwrap());
    assert!(kind_set(&observed).contains("harness-process-exited"));
    // Asked only about exits: a healthy observation reports nothing revoked.
    deadline(1_762_300_000.0);
    rec.forget("wall_clock");
    let own = serde_json::from_value(own_identity()).unwrap();
    resources::harness_record::update(&work, |held| held.process = Some(own)).unwrap();
    atomic_json(&work.join("agents/observed.json"), &dict(vec![("at", Value::float(now())), ("agents", Value::list())])).unwrap();
    let healthy = observe(&world, &dict(vec![("workspace", Value::String(s(&work))), ("spec", json(r#"{"spec": {"vms": [], "agents": []}}"#))]));
    assert_eq!(*at(&healthy, &["healthy"]), Value::Bool(true));
    assert!(!healthy.contains("revoked").unwrap());
}
