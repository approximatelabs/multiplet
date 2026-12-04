//! Observer memory-reclaim safety tests: ledger cursor reads and observation after a
//! failed tier-3 restart.
//! (`Host.boot_balloon`) and test_host_start_passes_the_balloon_and_clears_a_recovered_marker
//! are in tests/test_memreclaim_safety_host.rs; the reclaimer's tests are its crate's.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;
use std::path::Path;

/// "A ledger of ``count`` records as ledger_append writes them (without its per-record
/// fsyncs, which make long ledgers slow to build)."
fn write_ledger(work: &Path, count: i64) {
    let folder = work.join("runtime/memory");
    let lines: String = (1..=count).map(|seq| format!("{{\"seq\": {seq}, \"kind\": \"vm.memory_reclaimed\"}}\n")).collect();
    write(&folder.join("ledger.jsonl"), &lines);
    write(&folder.join("seq.json"), &format!("{{\"seq\": {count}}}"));
}

/// Stored fleet spec as the node reads it.
fn spec() -> Value { json(specs::SPEC_SAFETY) }

/// A preemption that is over (a restart that failed) no longer holds recovery off.
#[test]
fn observe_reports_a_vm_whose_preemption_is_over() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/f");
    write(&work.join("runtime/phase.json"), r#"{"phase": "running"}"#);
    let expired = now();
    // What a restart that ended leaves: a preemption over by now.
    resources::vms::record::update(&work, "vm-0", |held| Ok(held.preempting_until = Some(expired))).unwrap();
    // observe() no longer holds recovery off.
    let observation = observe(&world, &dict(vec![("workspace", Value::String(s(&work))), ("spec", spec())]));
    let issues = observation.item("issues").unwrap().iter().unwrap();
    assert!(issues.contains(&json(r#"{"kind": "vm-process-exited", "vm": "vm-0"}"#)), "{issues:?}");
    assert_eq!(*at(&observation, &["vms"]).index(0).unwrap().item("memory").unwrap().item("preempting").unwrap(), Value::Bool(false));
}

#[test]
fn test_observe_uses_the_cursor_when_given() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/f");
    write_ledger(&work, 300);
    let request = |cursor: Option<Value>| {
        let mut pairs = vec![("workspace", Value::String(s(&work))), ("spec", spec())];
        if let Some(cursor) = cursor {
            pairs.push(("memory_after_seq", cursor));
        }
        dict(pairs)
    };
    let seq = |record: &Value| record.item("seq").unwrap().clone();
    let ledger = observe(&world, &request(Some(Value::int(10)))).item("memory_ledger").unwrap().iter().unwrap();
    assert_eq!((seq(&ledger[0]), seq(ledger.last().unwrap())), (Value::int(11), Value::int(300)));
    let tail = observe(&world, &request(None)).item("memory_ledger").unwrap().iter().unwrap();
    assert_eq!((seq(&tail[0]), tail.len()), (Value::int(101), 200));
    // A cursor of 0 or more reads after it (from the first record); a negative one reads the tail.
    let from = |cursor: i64| observe(&world, &request(Some(Value::int(cursor.into())))).item("memory_ledger").unwrap().iter().unwrap();
    let all = from(0);
    assert_eq!((seq(&all[0]), all.len()), (Value::int(1), 300));
    let tail = from(-1);
    assert_eq!((seq(&tail[0]), tail.len()), (Value::int(101), 200));
    // A cursor that is not a whole number is no observe request: the host refuses it at its
    // entry, before any ledger is read.
    for cursor in [Value::Bool(true), serde_json::json!("10"), Value::float(10.5), Value::Null] {
        let mut fields = request(Some(cursor.clone()));
        fields.as_object_mut().unwrap().insert("fleet_uid".into(), Value::from("u"));
        assert!(serde_json::from_value::<driver::hostops::Observe>(fields).is_err(), "{}", cursor.repr());
    }
}
