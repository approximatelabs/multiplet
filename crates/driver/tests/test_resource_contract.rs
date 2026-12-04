//! Reclaim admission waits while memory returns and leaves a stalled start queued.

mod common;

use common::group_d::*;
use driver::doc::DocExt as _;
use common::*;
use driver::errors::Error;
use driver::host::Host;
use driver::doc::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// `c = config(root / "host"); c["controlRoot"] = str(root / "control")`.
fn config(root: &Path) -> Value { with(&resource_config(&root.join("host")), vec![("controlRoot", Value::String(s(&root.join("control"))))]) }

// ---- Reclaim wait: a start that fits once grants come back waits for them in place.

struct Waiting {
    world: World,
    host: Host,
    work: PathBuf,
}

/// Test fixture: uses a controllable clock where sleep advances it.
fn waiting() -> Waiting {
    let world = World::new();
    let root = world.root();
    let host = world.host(config(&root));
    let work = root.join("projects/fleet");
    mkdirs(&work.join("runtime"));
    let clock = Arc::new(Mutex::new(0.0f64));
    let now = clock.clone();
    world.rec.on("monotonic_clock", move |_| Ok(Value::float(*now.lock().unwrap())));
    world.rec.on("sleep", move |call| {
        *clock.lock().unwrap() += call.get("seconds").num().unwrap().f();
        Ok(Value::Null)
    });
    Waiting { world, host, work }
}

impl Waiting {
    /// Run `reserve_waiting` with scripted `Host.reserve` outcomes, returning
    /// `(result, recorded_stages, reserve_call_count)`.
    fn wait(&self, outcomes: Vec<driver::Result<Value>>) -> (driver::Result<(resources::manager::Allocation, u8)>, Vec<String>, usize) {
        let stages: Mutex<Vec<String>> = Mutex::new(Vec::new());
        self.world.rec.script("Host.reserve", outcomes);
        let stage = |name: &str| -> driver::Result<()> {
            stages.lock().unwrap().push(name.to_string());
            Ok(())
        };
        let result = self.host.reserve_waiting("f", &common::registry_spec(&json(r#"{"vms": [], "agents": []}"#)), &self.work, &stage);
        let calls = self.world.rec.count("Host.reserve");
        (result, stages.into_inner().unwrap(), calls)
    }
}

fn awaiting(mib: i64) -> driver::Result<Value> { Err(Error::awaiting_reclaim(serde_json::json!(mib), "waiting_reclaim")) }

#[test]
fn test_the_start_takes_its_reservation_once_the_grants_are_back() {
    let f = waiting();
    let (result, stages, calls) = f.wait(vec![awaiting(4096), awaiting(4096), awaiting(2048), Ok(json(r#"[{"resourceContract": 1, "vms": [{"id": "vm-0"}]}, 1]"#))]);
    assert_eq!(result.unwrap(), (driver::driver::typed(&json(r#"{"resourceContract": 1, "vms": [{"id": "vm-0"}]}"#)).unwrap(), 1));
    assert_eq!((stages, calls), (vec!["reclaim_wait".to_string()], 4));
}

#[test]
fn test_a_reclaim_that_stops_progressing_returns_the_start_to_the_queue() {
    let f = waiting();
    let (result, _stages, calls) = f.wait((0..100).map(|_| awaiting(1024)).collect());
    let error = result.unwrap_err();
    assert!(error.is_awaiting_reclaim(), "{}", error.repr());
    let d = multiplet_config::Config::default().driver;
    assert_eq!(calls as f64, d.reclaim_stall_s / d.reclaim_poll_s + 1.0);
}

#[test]
fn test_a_fleet_that_does_not_fit_is_not_held() {
    let f = waiting();
    let (result, _stages, calls) = f.wait(vec![Err(Error::capacity("memory_queue: short"))]);
    assert_kind(result, kernel::Kind::Capacity, "memory_queue");
    assert_eq!(calls, 1);
}

#[test]
fn a_reclaim_shortfall_keeps_its_mib() {
    let refusal = driver::driver::resource_error(resources::placement::awaiting_reclaim(256.0, "waiting for burst reclaim"));
    assert_eq!(refusal.kind(), kernel::Kind::Capacity);
    assert_eq!(refusal.attrs.get("mib"), Some(&256i64.into()));
}
