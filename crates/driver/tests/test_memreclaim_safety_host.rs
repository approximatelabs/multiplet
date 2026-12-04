//! Host memory-reclaim safety tests: tier-3 preemption marker, recovery balloon,
//! and bursting VMs booted during a start under memory pressure.
//!
//! Not here: the observe() tests of that file (another file of this crate), and the
//! reclaimer's own (HostOps, Reclaimer, decide, the ledger), which belong to the
//! memreclaim crate.
//!
//! Default test fixtures stub Host.disk_admit, vms.settle_cpu,
//! authority._check, and execution_meter.update.

mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::doc::Value;
use std::sync::{Arc, Mutex};

/// A recovery start after a failed restart boots a bursting VM pre-inflated to its burst.
#[test]
fn test_recovery_boots_a_bursting_vm_pre_inflated() {
    let world = World::new();
    let work = world.root().join("projects/f");
    write(&work.join("runtime/phase.json"), r#"{"phase": "running"}"#);
    // ... and the recovery start boots the VM with the balloon at the burst.
    let vm = json(r#"{"id": "vm-0", "image": "worker", "memoryMiB": 512, "memoryLimitMiB": 1024, "resourceContract": 1, "memoryGrantMiB": 256}"#);
    // host.config = {"hostRoot": tmp}: reclaim disabled, no pressure path
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&world.root())))]));
    assert_eq!(host.boot_balloon(&driver::driver::typed(&vm).unwrap()).unwrap(), 768);
}

// ---- Boot under pressure: VMs of a starting or resuming fleet are not reclaimed
// until its phase is running, so a bursting VM boots pre-inflated while the host is pressed.

#[test]
fn test_host_start_passes_the_balloon_and_clears_a_recovered_marker() {
    let world = World::new();
    let rec = &world.rec;
    let work = world.root().join("projects/f");
    mkdirs(&work.join("shared"));
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    host.set_permission(serde_json::from_value(authorize(&work, "uid", &[])).unwrap());
    let machines = json(
        r#"[{"id": "vm-0", "memoryMiB": 256, "memoryLimitMiB": 1024, "image": "worker", "resourceContract": 1, "memoryGrantMiB": 256},
            {"id": "vm-1", "image": "worker", "memoryMiB": 256, "resourceContract": 1, "memoryGrantMiB": 256}]"#,
    );
    resources::vms::record::update(&work, "vm-0", |held| Ok(held.preempting_until = Some(0.0))).unwrap(); // a preemption a restart left
    let started: Arc<Mutex<Vec<(String, Value)>>> = Default::default();
    let request = dict(vec![
        ("operation_id", serde_json::json!("start")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("uid")),
        ("spec", dict(vec![("spec", dict(vec![("vms", machines.clone()), ("agents", Value::list())]))])),
    ]);
    group_b::start_patches(rec, &host.root, &machines, &json(r#"{"vm-0": {}, "vm-1": {}}"#));
    for name in ["network.taps", "vms.prepare_disk", "vms.ready", "harness.start"] {
        rec.returns(name, Value::Null);
    }
    let log = started.clone();
    rec.on("vms.start", move |call| {
        log.lock().unwrap().push((call.get("vm").item("id")?.str(), call.get("balloon_mib")));
        Ok(Value::Null)
    });
    assert_eq!(serde_json::to_string(&host.start(&operation_as("start", &request), None).unwrap()).unwrap(), r#"{"status":"running"}"#);
    let mut started = started.lock().unwrap().clone();
    started.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(started, vec![("vm-0".to_string(), Value::int(768)), ("vm-1".to_string(), Value::int(0))]);
    assert_eq!(resources::vms::record::read(&work, "vm-0").unwrap().preempting_until, None);
}
