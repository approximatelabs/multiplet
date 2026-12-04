//! Billing and lifetime accounting guards for the execution meter (US-12, US-23).

mod common;

use common::{almost, j, number, typed, Json, World};
use multiplet_meter::authority::Permission;
use multiplet_meter::execution_meter::Update;

const SPEC: &str = r#"{"vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 256}], "agents": [{"id": "agent-0", "vm": "vm-0"}]}"#;

fn snapshot_with_ceiling(effective: &str, ceiling: i64, sequence: i64) -> Json {
    j(&format!(
        r#"{{"version": 1, "uid": "u1", "epoch": 1, "sequence": {sequence}, "effective": "{effective}", "budget": {{"ceiling_seconds": {ceiling}, "remaining_seconds": {ceiling}, "deadline": null}}}}"#
    ))
}

fn snapshot(effective: &str) -> Json {
    snapshot_with_ceiling(effective, 3600, 1)
}

fn started_with_ceiling(ceiling: i64) -> (World, std::path::PathBuf, Permission) {
    let mut world = World::new(true);
    world.write_authority("f", &snapshot_with_ceiling("running", ceiling, 1));
    let work = world.work("f");
    let grant = world.grant("f", "u1");
    let spec = j(SPEC);
    world
        .meter
        .update(
            &work,
            Update {
                spec: Some(typed(&spec)),
                running: Some(true),
                permission: Some(grant.clone()),
                ready: true,
                ..Update::default()
            },
        )
        .unwrap();
    (world, work, grant)
}

fn started() -> (World, std::path::PathBuf, Permission) {
    started_with_ceiling(3600)
}

/// A stop's checkpoint drain is Multiplet time, not billed; withdrawing a stop
/// resumes billing; a maintenance drain is also Multiplet time.
#[test]
fn test_a_stop_drain_is_multiplet_time_not_billed() {
    let (mut world, work, _) = started();
    world.advance(20.0);
    let billed = number(&world.live("f"), "billable_seconds");
    assert!(billed > 0.0);
    world.meter.not_ready(&work).unwrap();
    world.advance(100.0);
    let drained = world.live("f");
    almost(number(&drained, "billable_seconds"), billed, 3);
    assert!(number(&drained, "multiplet_seconds") >= 100.0);
    assert!(world.meter.withheld(&work).unwrap());
    world.meter.ready_again(&work).unwrap();
    world.advance(10.0);
    almost(number(&world.live("f"), "billable_seconds"), billed + 10.0, 3);
    world.meter.not_ready(&work).unwrap();
    world.advance(50.0);
    almost(number(&world.live("f"), "billable_seconds"), billed + 10.0, 3);
}

/// A start that completes during a stop's drain leaves the drain Multiplet's.
#[test]
fn test_a_start_that_completes_after_a_stop_was_asked_for_is_not_billed() {
    let (mut world, work, grant) = started();
    world.write_authority("f", &snapshot("stopped"));
    world.meter.not_ready(&work).unwrap();
    let billed = number(&world.live("f"), "billable_seconds");
    let spec = j(SPEC);
    world
        .meter
        .update(
            &work,
            Update {
                spec: Some(typed(&spec)),
                running: Some(true),
                permission: Some(grant.clone()),
                ready: true,
                ..Update::default()
            },
        )
        .unwrap();
    world.advance(30.0);
    almost(number(&world.live("f"), "billable_seconds"), billed, 3);
}

/// A fleet retired at its ceiling stops billing at the ceiling even if the VM
/// continues running until teardown finishes.
#[test]
fn test_a_fleet_the_host_retired_at_its_ceiling_stops_on_the_meter() {
    let (mut world, work, grant) = started_with_ceiling(30);
    world.advance(45.0);
    almost(number(&world.live("f"), "billable_seconds"), 30.0, 3);
    world.meter.not_ready(&work).unwrap();
    world.advance(20.0);
    world
        .meter
        .update(
            &work,
            Update {
                running: Some(false),
                permission: Some(grant.clone()),
                ..Update::default()
            },
        )
        .unwrap();
    let final_view = world.view("f");
    almost(number(&final_view, "billable_seconds"), 30.0, 3);
    assert!(!final_view.running);
}

#[test]
fn authority_intent_uses_the_string_wire_format() {
    use multiplet_meter::authority::Intent;
    for raw in [r#""running""#, r#""stopped""#, r#""other""#] {
        let intent: Intent = serde_json::from_str(raw).unwrap();
        assert_eq!(serde_json::to_string(&intent).unwrap(), raw);
    }
    for raw in [r#"{"running":null}"#, "null", "3", "[]"] {
        assert_eq!(serde_json::from_str::<Intent>(raw).unwrap_err().to_string(),
                   serde_json::from_str::<String>(raw).unwrap_err().to_string());
    }
}
