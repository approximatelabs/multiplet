//! A requested stop wins over an in-flight recovery without a second boot, as the host
//! driver sees it.

mod common;

use common::*;
use driver::driver::explicit_stop_requested;
use driver::doc::Value;

/// A stop is asked by the published authority's `effective` state alone.
#[test]
fn test_new_intent_overrides_unconfigured_stop_without_removing_it() {
    let world = World::new();
    let work = world.root().join("projects/f");
    let unconfigured = work.join("runtime").join("stop-intent.json");
    write(&unconfigured, r#"{"generation": 1, "mode": "fast"}"#);
    assert!(!explicit_stop_requested(&work).unwrap());
    publish_authority(&work, "u", &[], "running");
    assert!(!explicit_stop_requested(&work).unwrap());
    assert!(unconfigured.exists());
    publish_authority(&work, "u", &[], "stopped");
    assert!(explicit_stop_requested(&work).unwrap());
}

#[test]
fn test_launch_vms_does_not_start_when_stop_intent_is_present() {
    let world = World::new();
    let rec = &world.rec;
    let root = world.root();
    let work = root.join("projects").join("tiny");
    mkdirs(&work.join("runtime"));
    publish_authority(&work, "uid", &[], "stopped");
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&root.join("host")))), ("readiness", serde_json::json!("ssh"))]));
    let plan = json(r#"{"vms": [{"id": "vm1", "image": "base"}]}"#);
    let addresses = driver::driver::typed(&json(r#"{"vm1": {"ip": "10.0.0.2"}}"#)).unwrap();
    // vms.readiness_mode is real ("ssh", from the configuration).
    group_b::launch_real(rec);
    for name in ["network.taps", "vms.start", "vms.prepare_disk"] {
        rec.returns(name, Value::Null);
    }
    let error = host.launch_vms("uid", &work, &driver::driver::typed(&plan).unwrap(), &addresses, &group_b::no_stage, None, None, None).unwrap_err();
    assert!(error.is_preempted(), "{}", error.repr());
    assert_eq!(rec.count("vms.start"), 0);
    assert_eq!(rec.count("vms.prepare_disk"), 0);
    assert_eq!(rec.count("network.taps"), 0);
}
