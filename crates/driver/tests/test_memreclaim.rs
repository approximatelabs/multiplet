//! Preemption marker observation: a preempted VM remains distinguishable from a crashed VM.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;

#[test]
fn test_preemption_marker_suppresses_the_recovery_issue() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/f");
    // normalize(doc(memoryMiB=1024, memoryLimitMiB=2048))
    let spec = json(specs::SPEC_MEMRECLAIM_BURST);
    let root = work.join("vms/vm-0");
    mkdirs(&root);
    let request = |spec: &Value| dict(vec![("workspace", Value::String(s(&work))), ("spec", spec.clone())]);
    let exited = observe(&world, &request(&spec));
    assert!(kinds(&exited).contains(&"vm-process-exited".to_string()));
    // A tier-3 preemption stops and restarts the VM from its disk; the gap is the
    // reclaimer's, not a crash.
    resources::vms::record::update(&work, "vm-0", |held| Ok(held.preempting_until = Some(now() + 60.0))).unwrap();
    assert!(!kinds(&observe(&world, &request(&spec))).contains(&"vm-process-exited".to_string()));
    let result = observe(&world, &request(&spec));
    let memory = at(&result, &["vms"]).index(0).unwrap().item("memory").unwrap();
    assert_eq!(*at(memory, &["preempting"]), Value::Bool(true));
    assert_eq!(*at(memory, &["guarantee_mib"]), Value::int(1024));
    assert_eq!(*at(&result, &["memory_ledger"]), Value::list());
    // A plain VM's observation has neither field.
    let plain = observe(&world, &request(&json(specs::SPEC_MEMRECLAIM_PLAIN)));
    assert!(!at(&plain, &["vms"]).index(0).unwrap().contains("memory").unwrap());
    assert!(!plain.contains("memory_ledger").unwrap());
}
