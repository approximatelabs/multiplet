//! A start replays the harness while its VMs launch in parallel.
//!
//! Journal replay needs no VM: it begins as soon as the network is set up, and any
//! restored agent command waits for its VM to finish launching and booting (`vm_exec`).
//!
//! Instead of real sleeps, the two fake stages synchronize directly (failing if run
//! sequentially) and advance an injected clock whose reading reflects the concurrent
//! timelines.

mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::errors::{Error, Result};
use driver::host::Host;
use driver::doc::Value;
use driver::seam::{Call, Event};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const REPLAY_S: f64 = 0.8; // stands for the harness's journal replay (95 s on one node)
const LAUNCH_S: f64 = 0.6; // stands for taps and VM launches (59 s on one node)

/// The injected clock: `reach(t)` is a thread having spent until `t` of its own timeline.
#[derive(Clone, Default)]
struct Clock(Arc<Mutex<f64>>);

impl Clock {
    fn now(&self) -> f64 { *self.0.lock().unwrap() }
    fn reach(&self, at: f64) {
        let mut now = self.0.lock().unwrap();
        if at > *now {
            *now = at;
        }
    }
}

struct Fixture {
    world: World,
    work: PathBuf,
    host: Host,
    spec: Value,
    addresses: Value,
    clock: Clock,
    /// Set when the launch fake, the harness fake has begun, and when the launch is done.
    launch_in: Arc<Event>,
    harness_in: Arc<Event>,
    launched: Arc<Event>,
    /// Simulated wall clock time driven by the injected clock.
    wall: Mutex<f64>,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    let work = world.root().join("projects").join("fleet");
    mkdirs(&work.join("runtime"));
    let host = world.plain_host();
    host.set_permission(serde_json::from_value(authorize(&work, "uid", &[])).unwrap());
    let spec = json(r#"{"vms": [{"id": "vm-0", "image": "base", "memoryMiB": 512}, {"id": "vm-1", "image": "base", "memoryMiB": 512}], "agents": [{"id": "a0", "vm": "vm-0"}, {"id": "a1", "vm": "vm-1"}]}"#);
    let addresses = json(r#"{"vm-0": {"ip": "10.128.0.2"}, "vm-1": {"ip": "10.128.0.3"}}"#);
    Fixture { world, work, host, spec, addresses, clock: Clock::default(), launch_in: Default::default(), harness_in: Default::default(), launched: Default::default(), wall: Mutex::new(0.0) }
}

fn failed(text: &str) -> Error { Error::new("Assertion", text) }

impl Fixture {
    /// Run the real start and VM launch, with TAP creation and harness start faked.
    fn start(
        &self,
        taps: impl for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync + 'static,
        harness_start: impl for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync + 'static,
    ) -> Result<driver::host::Answer> {
        let rec = &self.world.rec;
        let plan = group_b::placed(self.spec.item("vms").unwrap());
        let request = dict(vec![
            ("operation_id", serde_json::json!("op")),
            ("workspace", Value::String(s(&self.work))),
            ("fleet_uid", serde_json::json!("uid")),
            ("spec", dict(vec![("spec", self.spec.clone())])),
        ]);
        // Standard stand-ins for start and launch dependencies.
        group_b::start_real(rec);
        group_b::launch_real(rec);
        group_b::reserved(rec, &self.host.root, list(vec![plan, Value::int(128), self.addresses.clone()]));
        for name in [
            "network.setup",
            "nfs.serve",
            "Host.logger",
            "vms.prepare_disk",
            "vms.start",
            "vms.settle_cpu",
        ] {
            rec.returns(name, Value::Null);
        }
        rec.on("network.taps", taps);
        let (clock, launched, ready) = (self.clock.clone(), self.launched.clone(), Arc::new(Mutex::new(0)));
        rec.on("vms.ready", move |_| {
            let mut count = ready.lock().unwrap();
            *count += 1;
            if *count == 2 {
                clock.reach(clock.now() + LAUNCH_S / 2.0);
                launched.set();
            }
            Ok(Value::Null)
        });
        rec.on("harness.start", harness_start);
        for name in ["wall_clock", "monotonic_clock"] {
            let clock = self.clock.clone();
            rec.on(name, move |_| Ok(Value::float(clock.now())));
            rec.quiet(name);
        }
        let begun = self.clock.now();
        let outcome = self.host.start(&operation_as("start", &request), Some(Value::dict()));
        *self.wall.lock().unwrap() = self.clock.now() - begun;
        outcome
    }

    /// `taps`: the first half of the launch; with `meet`, only once the harness start has
    /// begun. The VMs' readiness (`vms.ready`) is the second half.
    fn taps(&self, meet: bool) -> impl for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync + 'static {
        let (clock, launch_in, harness_in) = (self.clock.clone(), self.launch_in.clone(), self.harness_in.clone());
        move |_| {
            launch_in.set();
            if meet && !harness_in.wait(Some(5.0)) {
                return Err(failed("the harness start did not begin while the VMs launched"));
            }
            clock.reach(clock.now() + LAUNCH_S / 2.0);
            Ok(Value::Null)
        }
    }

    /// `replay`: the journal replay, which outlasts the launch.
    fn replay(&self) -> impl for<'a, 'b> Fn(&'a Call<'b>) -> Result<Value> + Send + Sync + 'static {
        let (clock, launch_in, harness_in, launched) = (self.clock.clone(), self.launch_in.clone(), self.harness_in.clone(), self.launched.clone());
        let record = self.work.join("runtime/lifecycle/op-start.json");
        move |_| {
            let begun = clock.now();
            harness_in.set();
            if !launch_in.wait(Some(5.0)) {
                return Err(failed("the VM launches did not begin while the harness replayed"));
            }
            if !launched.wait(Some(5.0)) {
                return Err(failed("the VM launches did not finish while the harness replayed"));
            }
            // The launch has recorded its last stage before the replay ends.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let completed = |record: &std::path::Path| driver::system::read(record).ok().flatten().is_some_and(|r| r.find("seconds_cumulative").ok().flatten().is_some_and(|s| s.contains("launch_pipeline").unwrap_or(false)));
            while !completed(&record) {
                if std::time::Instant::now() > deadline {
                    return Err(failed("the VM launches did not record their pipeline stage"));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            clock.reach(begun + REPLAY_S);
            Ok(Value::Null)
        }
    }
}

#[test]
fn test_the_harness_replays_while_the_vms_launch() {
    let f = fixture();
    assert_eq!(serde_json::to_value(f.start(f.taps(true), f.replay()).unwrap()).unwrap(), json(r#"{"status": "running"}"#));
    let wall = *f.wall.lock().unwrap();
    // Concurrent: the longer of the two, not their sum.
    // Overlapped: faster than replay then launch (a loaded host stretches both; the
    // stage records below show the overlap itself).
    assert!(wall < REPLAY_S + LAUNCH_S, "{wall}");
    let record = read_json(&f.work.join("runtime/lifecycle/op-start.json"));
    let cumulative = record.item("seconds_cumulative").unwrap();
    let seconds = |name: &str| cumulative.item(name).unwrap().num().unwrap().f();
    assert!(seconds("harness") > seconds("launch_pipeline"), "{}", record.repr());
    // The record lists the stages in the order they completed, so each phase's
    // seconds (inspection.lifecycle_timings) are the critical path's.
    let order: Vec<String> = record.item("stage_order").unwrap().as_list().unwrap().iter().map(|n| n.str()).filter(|n| cumulative.contains(n).unwrap()).collect();
    let mut by_time = order.clone();
    by_time.sort_by(|a, b| seconds(a).partial_cmp(&seconds(b)).unwrap()); // stable, as sorted() is
    assert_eq!(order, by_time);
    assert!(record.item("harness_seconds").unwrap().num().unwrap().f() >= REPLAY_S);
    assert!(["vm-0", "vm-1"].iter().all(|vm| resources::vms::record::read(&f.work, vm).unwrap().launching.is_none())); // every VM is launched
}

#[test]
fn test_a_failed_launch_does_not_wait_for_the_replay() {
    let f = fixture();
    let harness_in = f.harness_in.clone();
    let failing = move |_: &Call<'_>| -> Result<Value> {
        // Ensure the harness replay is under way when the launch fails.
        if !harness_in.wait(Some(5.0)) {
            return Err(failed("the harness start did not begin while the VMs launched"));
        }
        Err(Error::control("tap vm-1 failed readiness verification"))
    };
    let harness_in = f.harness_in.clone();
    let waiting = move |call: &Call<'_>| -> Result<Value> {
        // The real wait loop polls observed.json every 0.2 s; abandon ends it.
        harness_in.set();
        if let Some(abandon) = call.event("abandon") {
            if abandon.wait(Some(30.0)) {
                return Err(Error::control("harness start abandoned"));
            }
        }
        Ok(Value::Null)
    };
    let begun = std::time::Instant::now();
    assert_raises(f.start(failing, waiting), "ControlError", "tap vm-1");
    // The one real clock of this file: a start that waited for the replay would take the
    // fake's 30 s.
    assert!(begun.elapsed().as_secs_f64() < 2.0);
    assert!(["vm-0", "vm-1"].iter().all(|vm| resources::vms::record::read(&f.work, vm).unwrap().launching.is_none()));
}

#[test]
fn test_a_failed_replay_is_the_start_error() {
    let f = fixture();
    let broken = |_: &Call<'_>| -> Result<Value> { Err(Error::control("harness exited during start: boom")) };
    assert_raises(f.start(f.taps(false), broken), "ControlError", "boom");
}
