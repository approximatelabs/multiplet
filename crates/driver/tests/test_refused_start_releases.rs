//! A refused start holds nothing: wherever the gate refuses it (after the slot is reserved,
//! after network, NFS, logger and proxy, per VM, or a later attempt refused before anything
//! while an earlier attempt still holds its reservation), the host stops and releases what
//! the start reserved before it answers the refusal. The controller then records
//! that it holds nothing (`fleets.observed`), so a stop of the fleet is immediate (phases).
//!
//! The real `execute`, `start`, `provision` and `stop` run; the seams that acquire a host
//! resource add it to a ledger, the ones that release it remove it.

mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::errors::Error;
use driver::host::Host;
use driver::doc::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

type Ledger = Arc<Mutex<BTreeSet<String>>>;

struct Fixture {
    world: World,
    work: PathBuf,
    host: Host,
    request: Value,
    held: Ledger,
    /// The owner stops the fleet while it is being reserved.
    stop_on_reserve: Arc<std::sync::atomic::AtomicBool>,
}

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
        ("spec", fleet_document(&json(r#"{"vms": [{"id": "vm-0", "image": "worker", "memoryMiB": 512}, {"id": "vm-1", "image": "worker", "memoryMiB": 512}], "agents": [{"id": "a0", "vm": "vm-0"}]}"#))),
        ("permission", authorize(&work, "u", &["vm-0", "vm-1"])),
        ("payload", Value::dict()),
    ]);
    let held: Ledger = Default::default();
    let stop_on_reserve: Arc<std::sync::atomic::AtomicBool> = Default::default();
    let rec = &world.rec;
    rec.otherwise(|_| Ok(Value::Null));
    rec.returns("run_storage.before_start", Value::Null);
    rec.returns("harness.cache_admit", Value::list());
    rec.returns("vms.harness_found", list(vec![Value::Null, Value::Null]));
    let ledger = |held: &Ledger, add: &'static str, remove: &'static str, rec: &World| {
        let (a, r) = (held.clone(), held.clone());
        if !add.is_empty() { rec.rec.on(add, move |_| { a.lock().unwrap().insert(add.into()); Ok(Value::Null) }); }
        rec.rec.on(remove, move |_| { r.lock().unwrap().remove(add_of(remove)); Ok(Value::Null) });
    };
    // Each acquiring seam and the seam that releases it.
    ledger(&held, "network.setup", "network.teardown", &world);
    ledger(&held, "nfs.serve", "nfs.stop", &world);
    ledger(&held, "Host.logger", "Host.stop_logger", &world);
    // The reservation: the slot, the allocation the host keeps for the fleet, its network record.
    {
        let (h, w, root, stop) = (held.clone(), work.clone(), host.root.clone(), stop_on_reserve.clone());
        world.rec.on("Host.reserve", move |_| {
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                stopped_by_its_owner(&w);
            }
            h.lock().unwrap().insert("slot".into());
            store_registry(&root, &json(r#"{"u": {}}"#));
            network::record::hold(&w, "u", 7, driver::driver::typed(&json(r#"{"vm-0": {"ip": "10.7.0.2"}, "vm-1": {"ip": "10.7.0.3"}}"#)).unwrap()).unwrap();
            place(&w, &["vm-0", "vm-1"]); // as the real reservation records the placement
            Ok(list(vec![common::group_b::placed(&json(r#"[{"id": "vm-0", "image": "base"}, {"id": "vm-1", "image": "base"}]"#)), Value::int(7)]))
        });
        let (h, root) = (held.clone(), host.root.clone());
        world.rec.on("Host.release", move |call| {
            if !call.get("keep_slot").truthy() {
                h.lock().unwrap().remove("slot");
                store_registry(&root, &Value::dict());
            }
            Ok(Value::Null)
        });
    }
    // The VMs it placed are stopped (each stop drops its VM's monitor from the record).
    {
        let (h, w) = (held.clone(), work.clone());
        world.rec.on("vms.start", move |call| { launched(&h, &w, &call.get("vm")); Ok(Value::Null) });
        let (h, w) = (held.clone(), work.clone());
        world.rec.on("vms.stop", move |call| {
            h.lock().unwrap().remove(&format!("vm:{}", call.get("vm_id").str()));
            resources::vms::record::update(&w, &call.get("vm_id").str(), |held| Ok(held.process = None)).unwrap();
            Ok(stop_record(&call.str("vm_id"), true))
        });
    }
    Fixture { world, work, host, request, held, stop_on_reserve }
}

/// The acquiring seam a releasing seam undoes.
fn add_of(remove: &str) -> &'static str {
    match remove {
        "network.teardown" => "network.setup",
        "nfs.stop" => "nfs.serve",
        "Host.stop_logger" => "Host.logger",
        _ => unreachable!(),
    }
}

fn refused() -> Error { Error::new("GateRefused", "execution is blocked by current control policy") }

/// The fleet's owner stops it: its published authority asks it stopped.
fn stopped_by_its_owner(work: &std::path::Path) {
    let file = snapshot_file(work);
    let mut snapshot = read_json(&file);
    for key in ["requested", "effective"] {
        snapshot.as_object_mut().unwrap().insert(key.into(), serde_json::json!("stopped"));
    }
    write(&file, &snapshot.to_string());
}

fn held(f: &Fixture) -> Vec<String> { f.held.lock().unwrap().iter().cloned().collect() }

#[test]
fn test_a_start_refused_after_its_slot_is_reserved_holds_nothing() {
    let f = fixture();
    // The owner stops the fleet while it is being reserved: the first gate after the
    // reservation (the "grow" of the fleet's cgroups) refuses.
    f.stop_on_reserve.store(true, std::sync::atomic::Ordering::SeqCst);
    let error = f.host.execute(&operation(&f.request)).unwrap_err();
    assert_eq!(error.kind(), kernel::Kind::Refused, "{} {:?}", error.repr(), f.world.rec.names());
    assert_eq!(f.world.rec.count("Host.reserve"), 1);
    assert_eq!(held(&f), Vec::<String>::new());
}

#[test]
fn test_a_start_refused_per_vm_after_network_nfs_logger_and_proxy_holds_nothing() {
    let f = fixture();
    // vm-0 launched, then the per-VM gate refuses vm-1
    let (h, w) = (f.held.clone(), f.work.clone());
    f.world.rec.on("vms.start", move |call| {
        if call.get("vm").item("id")? == &serde_json::json!("vm-1") {
            return Err(refused());
        }
        launched(&h, &w, &call.get("vm"));
        Ok(Value::Null)
    });
    let error = f.host.execute(&operation(&f.request)).unwrap_err();
    assert_eq!(error.kind(), kernel::Kind::Refused, "{} {:?}", error.repr(), f.world.rec.names());
    for acquired in ["network.setup", "nfs.serve", "Host.logger"] {
        assert_eq!(f.world.rec.count(acquired), 1, "{acquired} ran before the refusal");
    }
    assert_eq!(held(&f), Vec::<String>::new());
}

#[test]
fn test_a_later_attempt_refused_before_anything_releases_what_an_earlier_attempt_holds() {
    let f = fixture();
    // attempt one: the VMs' launch fails (not a refusal): its reservation is kept for the retry
    f.world.rec.raises("network.taps", Error::control("transient"));
    assert!(f.host.execute(&operation(&f.request)).unwrap_err().is_control());
    assert!(held(&f).contains(&"slot".to_string()), "{:?}", held(&f));
    // attempt two: the owner stopped the fleet, refused before anything of it is reserved
    stopped_by_its_owner(&f.work);
    assert_eq!(f.host.execute(&operation(&f.request)).unwrap_err().kind(), kernel::Kind::Refused);
    assert_eq!(held(&f), Vec::<String>::new());
}

#[test]
fn test_a_start_refused_before_any_reservation_stops_nothing() {
    let f = fixture();
    f.world.rec.raises("Host.reserve", Error::new("Capacity", "no room"));
    assert_eq!(f.host.execute(&operation(&f.request)).unwrap_err().kind(), kernel::Kind::Capacity);
    assert_eq!(f.world.rec.count("Host.stop"), 0);
    assert_eq!(f.world.rec.count("harness.pause"), 0);
    assert_eq!(held(&f), Vec::<String>::new());
}

/// A VM launched: its VMM runs (a process record) and holds its share.
fn launched(held: &Ledger, work: &std::path::Path, vm: &Value) {
    let id = vm.item("id").unwrap().str();
    held.lock().unwrap().insert(format!("vm:{id}"));
    vm_state(work, &id, Some(r#"{"pid": 1}"#), None);
}

/// A stop under a permission a newer one superseded answers so, and stops nothing.
#[test]
fn test_a_stop_a_newer_permission_superseded_answers_superseded() {
    let f = fixture();
    let snapshot = snapshot_file(&f.work);
    let mut newer = json(&std::fs::read_to_string(&snapshot).unwrap());
    newer["epoch"] = Value::from(2);
    write(&snapshot, &newer.to_string());
    let mut stop = f.request.clone();
    stop["operation"] = serde_json::json!("stop");
    stop["payload"] = json(r#"{"strategy": "cold"}"#);
    let answer = f.host.execute(&operation(&stop)).unwrap();
    assert_eq!(serde_json::to_string(&answer).unwrap(), r#"{"status":"running","disposition":"superseded","retirement_verified":false}"#);
    assert_eq!(f.world.rec.count("harness.pause"), 0);
}
