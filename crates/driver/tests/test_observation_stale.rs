//! A live harness whose status snapshot is slightly stale is not restarted.
//!
//! The runtime skips status snapshots while journal lines wait for their fsync, so slow
//! disk I/O can age `agents/observed.json` while every agent is still working.
//!
//! The harness record is this test process's own identity (alive, read from `/proc`) and
//! the clock is the wall clock.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;
use driver::system::atomic_json;

fn issues(age: f64) -> Vec<String> {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/w");
    resources::harness_record::update(&work, |held| held.process = kernel::process::Identity::of(std::process::id() as i64)).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    atomic_json(&work.join("agents/observed.json"), &dict(vec![("at", Value::float(now - age)), ("agents", Value::list())])).unwrap();
    let request = dict(vec![("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("u")), ("spec", json(r#"{"spec": {"vms": [], "agents": []}}"#))]);
    kinds(&observe(&world, &request))
}

#[test]
fn test_a_snapshot_a_minute_old_is_not_a_stuck_harness() {
    assert_eq!(issues(60.0), Vec::<String>::new());
}

#[test]
fn test_a_snapshot_minutes_old_is() {
    assert_eq!(issues(300.0), vec!["harness-observation-stale"]);
    // "A harness that is really stuck is still restarted, two minutes after its last snapshot."
    assert_eq!(multiplet_config::Config::default().driver.observation_stale_s, 120.0);
}
