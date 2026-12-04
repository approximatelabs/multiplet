//! Meter accounting for agent lifetime versus platform overhead time.

mod common;

use common::{j, number, typed, World};
use multiplet_meter::execution_meter::Update;

/// Boot, a harness restart and a stop are Multiplet's (the effects fold's
/// multiplet time): they never count against the lifetime, so nothing like a
/// start credit is needed.
///
/// Of a 600 s lifetime, 590 s is billed, a 100 s harness restart is counted as
/// Multiplet time, and billing resumes once the agents are back at work.
#[test]
fn test_the_lifetime_counts_only_time_with_agents_at_work() {

    let mut world = World::new(true);
    world.write_authority("f", &j(r#"{"version": 1, "uid": "u1", "epoch": 1, "effective": "running", "budget": {"ceiling_seconds": 600}}"#));
    let work = world.work("f");
    let grant = world.grant("f", "u1");
    let spec = j(r#"{"vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 256}], "agents": [{"id": "agent-0", "vm": "vm-0"}]}"#);
    world.meter.update(&work, Update { spec: Some(typed(&spec)), running: Some(true), permission: Some(grant.clone()), ready: true, ..Update::default() }).unwrap();
    world.advance(590.0);
    world.meter.update(&work, Update { agents: Some(vec![]), permission: Some(grant.clone()), ..Update::default() }).unwrap(); // the harness restarts: VMs up, no agent
    world.advance(100.0);
    let view = world.live("f");
    assert!((600.0 - number(&view, "billable_seconds") - 10.0).abs() <= 1.0); // remaining_seconds
    assert!((number(&view, "multiplet_seconds") - 100.0).abs() <= 1.0);
    world.meter.update(&work, Update { agents: Some(typed(&spec["agents"])), permission: Some(grant.clone()), ready: true, ..Update::default() }).unwrap();
    world.advance(20.0);
    // Past the lifetime: capped at the ceiling, the rest Multiplet's.
    let view = world.live("f");
    assert_eq!(number(&view, "billable_seconds"), 600.0);
    assert!((number(&view, "multiplet_seconds") - 110.0).abs() <= 1.0);
}
