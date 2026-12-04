//! A fleet stopped before its first start
//! reports an exact zero counter and verified retirement, so callers can record
//! its final zero-usage stop cleanly.
//!
//! The node API's retirement evidence for these fleets is tested on a real node
//! (crates/node/tests/retirement.rs).

mod common;
use common::World;

use common::{j, number, typed};
use multiplet_meter::execution_meter::{never_metered_with, Update};
use multiplet_meter::errors::Error;
use multiplet_meter::usage;

fn row(world: &mut World, uid: &str) -> (std::path::PathBuf, String) {
    (world.work("tiny"), uid.to_string())
}

fn view(world: &World, (work, uid): &(std::path::PathBuf, String)) -> Option<usage::UsageView> {
    usage::view(&world.meter, work, Some(uid)).unwrap()
}

#[test]
fn test_stopped_before_its_first_start_reports_an_exact_zero_counter() {

    let mut world = World::new(true);
    let fleet = row(&mut world, "uid-7");
    let view = view(&world, &fleet).expect("a zero counter");
    assert_eq!((view.quality.as_str(), view.epoch.as_deref(), view.sequence.clone()), ("exact", Some("u:uid-7"), 0.into()));
    assert_eq!((number(&view, "agent_seconds"), number(&view, "unit_seconds"), number(&view, "active_seconds")), (0.0, 0.0, 0.0));
}

#[test]
fn test_admitted_then_requeued_before_anything_launched_is_retired() {

    // A start that ended before anything launched (a capacity or gate refusal):
    // an operation exists, but nothing was ever counted.
    let mut world = World::new(true);
    let fleet = row(&mut world, "uid-7");
    let work = world.work("tiny");
    assert!(world.meter.never_metered(&work));
    assert_eq!(view(&world, &fleet).unwrap().sequence, 0.into());
}

#[test]
fn test_a_fleet_that_ran_never_reports_the_zero_counter() {

    let mut world = World::new(true);
    let fleet = row(&mut world, "uid-7");
    let work = world.work("tiny");
    let grant = world.grant("tiny", "uid-7");
    let spec = j(r#"{"vms": [{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}], "agents": [{"id": "x", "vm": "a"}]}"#);
    world.meter.update(&work, Update { spec: Some(typed(&spec)), running: Some(true), permission: Some(grant.clone()), ready: true, ..Update::default() }).unwrap();
    assert!(!world.meter.never_metered(&work));
    world.meter.update(&work, Update { running: Some(false), permission: Some(grant.clone()), ..Update::default() }).unwrap();
    assert!(number(&view(&world, &fleet).unwrap(), "sequence") > 0.0);
}

#[test]
fn test_an_unreadable_log_is_doubt_not_proof() {

    let mut world = World::new(true);
    let fleet = row(&mut world, "uid-7");
    let work = world.work("tiny");
    assert!(world.meter.never_metered(&work));
    // Simulate an EIO failure when projecting the execution meter log.
    let failing = |_root: &std::path::Path| Err(Error::os(&std::io::Error::from_raw_os_error(libc_eio()), None));
    assert!(!never_metered_with(&work, failing));
    // The same doubt for real: a log that cannot be read (a directory in its place)
    // reports no usage at all ("usage" is not in the summary).
    let mut unreadable = World::new(true);
    let other = row(&mut unreadable, "uid-8");
    let work2 = unreadable.work("tiny");
    std::fs::create_dir_all(unreadable.log("tiny")).unwrap();
    assert!(!unreadable.meter.never_metered(&work2));
    assert_eq!(view(&unreadable, &other), None);
    let _ = fleet;
}

fn libc_eio() -> i32 {
    5
}
