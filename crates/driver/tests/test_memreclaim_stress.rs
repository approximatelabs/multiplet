//! Observer VM OOM cause classification tests: distinguish per-VM, CPU-domain,
//! pool, and external OOM kills accurately.
//! the reclaimer (its crate).
//!
//! The native failure detector and ledger identify the limit that triggered the kill.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;
use std::path::PathBuf;

struct Fixture {
    world: World,
    pool: PathBuf,
    work: PathBuf,
    spec: Value,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    observer(&world.rec);
    let root = world.root();
    let slice = root.join("multiplet.slice");
    let pool = slice.join("multiplet-host.service").join("vm-pool");
    let vm_group = pool.join("domain-0-0").join("u1").join("vm-0");
    mkdirs(&vm_group);
    let above = [slice.clone(), slice.join("multiplet-host.service"), pool.clone(), pool.join("domain-0-0"), pool.join("domain-0-0").join("u1")];
    for group in above.iter().chain([&vm_group]) {
        write(&group.join("cgroup.type"), "domain\n");
        write(&group.join("memory.events.local"), "oom 0\noom_kill 0\n");
    }
    write(&vm_group.join("memory.events"), "oom 0\noom_kill 1\n");
    let work = root.join("projects/work");
    let incarnation = booted_with(dict(vec![("at", Value::float(now() - 60.0)), ("cgroup", Value::String(s(&vm_group))), ("memory_events_at_start", json(r#"{"oom": 0, "oom_kill": 0}"#))]));
    vm_state(&work, "vm-0", None, Some(incarnation));
    let spec = json(r#"{"spec": {"vms": [{"id": "vm-0", "memoryMiB": 20480}], "agents": [{"id": "a", "vm": "vm-0"}]}}"#);
    // A previous observation saw every level's counts.
    let counts = above.iter().map(|group| (s(group), 0)).collect();
    kernel::fleet_record::update::<driver::observe::MemoryLimits, _>(&work, |limits| Ok(limits.counts = counts)).unwrap();
    Fixture { world, pool, work, spec }
}

impl Fixture {
    fn observe(&self) -> Vec<Value> {
        let request = dict(vec![("workspace", Value::String(s(&self.work))), ("spec", self.spec.clone()), ("fleet_uid", serde_json::json!("u1"))]);
        let result = observe_at(&self.world, &self.pool, &request);
        let ledger = result.find("memory_ledger").unwrap().cloned().unwrap_or_else(Value::list);
        ledger.iter().unwrap().into_iter().filter(|r| r.item("kind").unwrap() == &serde_json::json!("vm.out_of_memory")).collect()
    }
}

#[test]
fn test_the_limit_that_fired_is_named() {
    let f = fixture();
    write(&f.pool.join("domain-0-0").join("memory.events.local"), "oom 1\noom_kill 0\n");
    let records = f.observe();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!((at(record, &["limit"]).str(), at(record, &["limit_group"]).str()), ("domain".to_string(), s(&f.pool.join("domain-0-0"))));
    assert!(at(record, &["detail"]).str().contains("every VM on its CPU domain"));
    // The VM's own kill record names the same limit.
    let oom = read_json(&f.work.join("vms/vm-0/oom.json"));
    assert_eq!(*at(&oom, &["last", "limit"]), serde_json::json!("domain"));
}

#[test]
fn test_no_limit_fired_is_the_host_running_out() {
    let f = fixture();
    let records = f.observe();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(*at(record, &["limit"]), serde_json::json!("host"));
    assert!(at(record, &["detail"]).str().contains("no Multiplet limit was reached"));
    assert!(!at(record, &["detail"]).str().contains("for all VMs"));
}

#[test]
fn test_the_pool_and_the_vms_own_limit() {
    let f = fixture();
    write(&f.pool.join("memory.events.local"), "oom 3\noom_kill 0\n");
    assert_eq!(*at(&f.observe()[0], &["limit"]), serde_json::json!("pool"));
    // Direct `memory_failures::detect` coverage lives in `nodecore`; observer usage is in `test_memory_admission.rs`.
}
