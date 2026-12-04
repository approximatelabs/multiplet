//! `Host::start` launch pipeline stage ordering tests (disk preparation, tap setup, readiness).
//!
//! This crate interacts with VM management through the `Vms` seam.
//!
//! Default test fixtures stub Host.disk_admit, vms.settle_cpu,
//! authority._check, and execution_meter.update.

mod common;

use common::group_b::check;
use driver::doc::DocExt as _;
use common::*;
use driver::errors::Error;
use driver::doc::Value;
use driver::seam::Event;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

fn machines() -> Value { list((0..3).map(|n| dict(vec![("id", Value::String(format!("vm-{n}"))), ("image", serde_json::json!("worker")), ("memoryMiB", Value::int(512))])).collect()) }

fn request(work: &std::path::Path) -> Value {
    dict(vec![
        ("operation_id", serde_json::json!("start")),
        ("workspace", Value::String(s(work))),
        ("fleet_uid", serde_json::json!("uid")),
        ("spec", dict(vec![("spec", dict(vec![("vms", machines()), ("agents", Value::list())]))])),
    ])
}

#[test]
fn test_boot_and_probe_overlap_later_taps_and_clones_with_the_harness_alongside() {
    let world = World::new();
    let rec = &world.rec;
    let work = world.root().join("projects/f");
    mkdirs(&work.join("shared"));
    let mut host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    host.set_permission(serde_json::from_value(authorize(&work, "uid", &[])).unwrap());
    let addresses = dict(vec![("vm-0", json(r#"{"tap": "vm-0"}"#)), ("vm-1", json(r#"{"tap": "vm-1"}"#)), ("vm-2", json(r#"{"tap": "vm-2"}"#))]);
    let (disk_waiting, early_ready, later_taps): (Arc<Event>, Arc<Event>, Arc<Event>) = Default::default();
    // prepared, tapped, ready tracked under one lock.
    let sets: Arc<Mutex<[BTreeSet<String>; 3]>> = Default::default();
    const PREPARED: usize = 0;
    const TAPPED: usize = 1;
    const READY: usize = 2;

    group_b::start_patches(rec, &host.root, &machines(), &addresses);
    host.tunables.create_batch_size = 2;

    let (early, later, state) = (early_ready.clone(), later_taps.clone(), sets.clone());
    rec.on("network.taps", move |call| {
        let chunk = call.get("addresses");
        if chunk.index(0)?.item("tap")? == &serde_json::json!("vm-2") {
            check(early.wait(Some(60.0)), "first VM must be probed before final TAP batch")?;
            later.set();
        }
        let mut sets = state.lock().unwrap();
        for address in chunk.iter()? {
            sets[TAPPED].insert(address.item("tap")?.str());
        }
        Ok(Value::Null)
    });
    let (waiting, later, state) = (disk_waiting.clone(), later_taps.clone(), sets.clone());
    rec.on("vms.prepare_disk", move |call| {
        let id = call.get("vm").item("id")?.str();
        if id == "vm-1" {
            waiting.set();
            check(later.wait(Some(60.0)), "vm-1's disk must still be cloning when the final TAP batch is made")?;
        } else {
            check(waiting.wait(Some(60.0)), "vm-1's disk clone must have begun")?;
        }
        state.lock().unwrap()[PREPARED].insert(id);
        Ok(Value::Null)
    });
    let state = sets.clone();
    rec.on("vms.start", move |call| {
        let id = call.get("vm").item("id")?.str();
        let sets = state.lock().unwrap();
        check(sets[PREPARED].contains(&id), &format!("{id} launched before its disk was prepared"))?;
        check(sets[TAPPED].contains(&id), &format!("{id} launched before its TAP was made"))?;
        if id == "vm-0" {
            check(!sets[PREPARED].contains("vm-1"), "vm-0 must launch while vm-1's disk is still cloning")?;
        }
        Ok(Value::Null)
    });
    // The last VM is not ready until the harness has started: so the harness starts while the
    // launch is in flight, alongside it, whatever the scheduler does (the harness thread once
    // started only after the launch had ended and cleared the launch from the VMs' records, on a loaded
    // machine). Started only after the launch, it never would, and this wait fails.
    let harness_called = Arc::new(Event::new());
    let (early, state, harness) = (early_ready.clone(), sets.clone(), harness_called.clone());
    rec.on("vms.ready", move |call| {
        let id = call.get("vm").item("id")?.str();
        if id == "vm-2" {
            check(harness.wait(Some(60.0)), "the harness must start while the VMs launch")?;
        }
        state.lock().unwrap()[READY].insert(id.clone());
        if id == "vm-0" {
            early.set();
        }
        Ok(Value::Null)
    });
    let (called, launching) = (harness_called.clone(), work.clone());
    rec.on("harness.start", move |_| {
        // Started alongside VM launches (its journal replay needs no
        // VM); a restored agent's command waits for its VM (`vm_exec::await_vm`).
        check(resources::vms::record::read(&launching, "vm-0")?.launching.is_some(), "the VMs' records name the launch while the harness starts")?;
        called.set();
        Ok(Value::Null)
    });

    host.start(&operation_as("start", &request(&work)), None).unwrap();
    let timing = read_json(&work.join("runtime/lifecycle/start-start.json"));
    assert!(!work.join("runtime/last-start.json").exists());
    assert!(timing.item("seconds_cumulative").unwrap().contains("launch_pipeline").unwrap());
    assert!(harness_called.is_set());
    let ready: Vec<String> = sets.lock().unwrap()[READY].iter().cloned().collect();
    assert_eq!(ready, vec!["vm-0", "vm-1", "vm-2"]);
}

#[test]
fn test_disk_failure_never_launches_that_vm_and_is_the_start_error() {
    let world = World::new();
    let rec = &world.rec;
    let work = world.root().join("projects/f");
    mkdirs(&work.join("shared"));
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    host.set_permission(serde_json::from_value(authorize(&work, "uid", &[])).unwrap());
    let addresses = json(r#"{"vm-0": {}, "vm-1": {}, "vm-2": {}}"#);
    group_b::start_patches(rec, &host.root, &machines(), &addresses);
    rec.returns("network.taps", Value::Null);
    rec.on("vms.prepare_disk", |call| {
        if call.get("vm").item("id")? == &serde_json::json!("vm-1") {
            return Err(Error::control("disk failed"));
        }
        Ok(Value::Null)
    });
    for name in ["vms.start", "vms.ready", "harness.start"] {
        rec.returns(name, Value::Null);
    }
    assert_raises(host.start(&operation_as("start", &request(&work)), None), "ControlError", "disk failed");
    // The harness started alongside stays, as after any failed start (a
    // retry rejoins it); the start reports the disk failure.
    let started: Vec<String> = rec.calls_of("vms.start").iter().map(|call| call.item("vm").unwrap().item("id").unwrap().str()).collect();
    assert!(!started.contains(&"vm-1".to_string()), "{started:?}");
}
