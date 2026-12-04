//! OutOfMemory observer tests: agent VMs killed for memory must be recorded once
//! and shown as failures, never as "stopped".
//!
//! The observer uses the native memory failure and ledger modules; these tests
//! cover the observations and ledger effects emitted on OOM kills.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;
use std::path::PathBuf;

struct Fixture {
    world: World,
    work: PathBuf,
    cg: PathBuf,
    boot: f64,
    spec: Value,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    observer(&world.rec);
    let (work, cg) = (world.root().join("projects/work"), world.root().join("cg"));
    mkdirs(&cg);
    let root = work.join("vms/vm-0");
    mkdirs(&root);
    let boot = now() - 600.0;
    let incarnation = booted_with(dict(vec![("at", Value::float(boot)), ("cgroup", Value::String(s(&cg))), ("memory_events_at_start", json(r#"{"oom": 0, "oom_kill": 0}"#))]));
    vm_state(&work, "vm-0", None, Some(incarnation));
    let spec = json(r#"{"spec": {"vms": [{"id": "vm-0", "memoryMiB": 256}], "agents": [{"id": "agent-0", "vm": "vm-0"}, {"id": "agent-1", "vm": "vm-1"}]}}"#);
    Fixture { world, work, cg, boot, spec }
}

impl Fixture {
    fn observe(&self) -> Value { observe(&self.world, &dict(vec![("workspace", Value::String(s(&self.work))), ("spec", self.spec.clone()), ("fleet_uid", serde_json::json!("u1"))])) }
}

fn exited(result: &Value) -> Value { result.item("issues").unwrap().iter().unwrap().into_iter().find(|i| i.item("kind").unwrap() == &serde_json::json!("vm-process-exited")).unwrap() }

fn out_of_memory(result: &Value) -> Vec<Value> {
    result.item("memory_ledger").unwrap().iter().unwrap().into_iter().filter(|r| r.item("kind").unwrap() == &serde_json::json!("vm.out_of_memory")).collect()
}

#[test]
fn test_an_oom_killed_vm_is_a_failure_with_its_reason_everywhere() {

    let f = fixture();
    // A limit above the VM chose it: only its oom_kill counter moved (no ancestor
    // was observed before, so which one is not known).
    write(&f.cg.join("memory.events"), "low 0\nhigh 9\nmax 0\noom 0\noom_kill 1\noom_group_kill 1\n");
    let result = f.observe();
    assert_eq!(*at(&exited(&result), &["reason"]), serde_json::json!("out_of_memory"));
    let events = out_of_memory(&result);
    assert_eq!(events.len(), 1);
    assert_eq!(
        (at(&events[0], &["reason"]).str(), at(&events[0], &["limit"]).str(), at(&events[0], &["agents"]).clone(), at(&events[0], &["fleet_uid"]).str()),
        ("agent VM out of memory".to_string(), "above".to_string(), strs(&["agent-0"]), "u1".to_string())
    );
    let again = f.observe();
    assert_eq!(out_of_memory(&again).len(), 1);
    // The kill is recorded once for the VM, though every observation sees it.
    let oom = read_json(&f.work.join("vms/vm-0/oom.json"));
    assert_eq!(*at(&oom, &["count"]), Value::int(1));
    assert_eq!(*at(&oom, &["last", "limit"]), serde_json::json!("above"));
    // No ancestor group was found (the fake cgroup has no cgroup.type above it): nothing
    // to remember for the next observation.
    assert!(kernel::fleet_record::read::<driver::observe::MemoryLimits>(&f.work).unwrap().counts.is_empty());
    // "The harness only saw its commands fail: "stopped". Every view says failed.": the
    // overlay, the counts and the overview read vms/vm-0/oom.json (memory_failures').
}

#[test]
fn test_a_vm_at_its_own_limit_and_an_ordinary_exit_are_told_apart() {

    let f = fixture();
    // Through `observe`, these OOM counters map to the `"vm"` limit record below.
    write(&f.cg.join("memory.events"), "oom 0\noom_kill 0\n");
    let result = f.observe();
    assert!(!exited(&result).contains("reason").unwrap());
    assert!(!result.contains("memory_ledger").unwrap());
    assert!(!f.work.join("vms/vm-0/oom.json").exists());
    write(&f.cg.join("memory.events"), "oom 1\noom_kill 1\n");
    let result = f.observe();
    assert_eq!(*at(&out_of_memory(&result)[0], &["limit"]), serde_json::json!("vm"));
}

#[test]
fn test_an_agent_that_had_stopped_before_the_vm_booted_is_left_alone() {

    let f = fixture();
    write(&f.cg.join("memory.events"), "oom_kill 1\n");
    f.observe();
    // memory_failures.overlay leaves such an agent "stopped" by the killed incarnation's
    // boot time and counts the kill: both come from the record observe had made, with the
    // incarnation it read.
    let oom = read_json(&f.work.join("vms/vm-0/oom.json"));
    assert_eq!(*at(&oom, &["count"]), Value::int(1));
    assert_eq!(*at(&oom, &["last", "incarnation_at"]), Value::float(f.boot));
    assert_eq!(*at(&oom, &["last", "limit"]), serde_json::json!("above"));
}

/// A harness the kernel killed in the harness pool (its slot's oom_kill moved, the pool's
/// own oom count too) is reported with that limit, not as a bare exit.
#[test]
fn test_an_oom_killed_harness_names_the_memory_limit() {
    let f = fixture();
    let service = f.world.root().join("service");
    let (vm_pool, pool) = (service.join("vm-pool"), service.join("harness"));
    let slot = pool.join("slot-0");
    mkdirs(&vm_pool);
    mkdirs(&slot.join("u1"));
    write(&pool.join("memory.max"), &(2113u64 << 20).to_string());
    write(&pool.join("memory.events.local"), "low 0\nhigh 0\nmax 4\noom 2\noom_kill 0\n");
    write(&slot.join("memory.max"), &(8192u64 << 20).to_string());
    write(&slot.join("memory.events"), "low 0\nhigh 0\nmax 0\noom 0\noom_kill 20\n");
    write(&slot.join("memory.events.local"), "low 0\nhigh 0\nmax 0\noom 0\noom_kill 20\n");
    let request = dict(vec![("workspace", Value::String(s(&f.work))), ("spec", f.spec.clone()), ("fleet_uid", serde_json::json!("u1"))]);
    let harness = |observation: &Value| observation.item("issues").unwrap().iter().unwrap().into_iter()
        .find(|i| i.item("kind").unwrap() == &serde_json::json!("harness-process-exited")).unwrap();
    // Nothing moved since the first observation: a bare exit.
    assert!(harness(&observe_at(&f.world, &vm_pool, &request)).find("reason").unwrap().is_none());
    write(&pool.join("memory.events.local"), "low 0\nhigh 0\nmax 9\noom 3\noom_kill 0\n");
    write(&slot.join("memory.events"), "low 0\nhigh 0\nmax 0\noom 0\noom_kill 41\n");
    let issue = harness(&observe_at(&f.world, &vm_pool, &request));
    assert_eq!(issue.item("reason").unwrap(), &serde_json::json!("out_of_memory"));
    assert_eq!(issue.item("memory_limit").unwrap(), &Value::String(s(&pool)));
    assert_eq!(issue.item("memory_limit_mib").unwrap(), &Value::int(2113));
}
