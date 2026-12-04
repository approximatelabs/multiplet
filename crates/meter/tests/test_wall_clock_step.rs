//! Monotonic metering across wall-clock steps within a boot.

mod common;

use common::{j, number, typed, World, WALL0};
use multiplet_meter::effects::log as effects_log;
use multiplet_meter::execution_meter::Update;
use std::sync::Arc;

#[test]
fn test_wall_clock_step_within_a_boot_is_not_a_latch() {

    let mut world = World::new(true);
    let work = world.work("f");
    let grant = world.grant("f", "u1");
    let spec = j(r#"{"vms": [{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}], "agents": [{"id": "x", "vm": "a"}]}"#);
    world.meter.update(&work, Update { spec: Some(typed(&spec)), running: Some(true), permission: Some(grant.clone()), ready: true, ..Update::default() }).unwrap();
    let before = number(&world.live("f"), "active_seconds");
    // wall time steps 600 s; monotonic advanced 10 s
    let t = world.t.clone();
    effects_log::use_wall(&world.log("f"), Arc::new(move || WALL0 + 600.0 + *t.lock().unwrap()));
    world.advance(10.0);
    let seen = world.live("f");
    assert_eq!(seen.quality, "exact");
    assert!((number(&seen, "active_seconds") - before - 10.0).abs() <= 0.5);
}

