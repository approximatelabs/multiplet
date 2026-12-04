//! Host driver lifecycle timing tests: cold stop timing records, collector stop
//! escalation, network lease retention/release, and retried start records.
//!
//! Timing uses the recorder's `monotonic_clock` handler.

mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::errors::Error;
use driver::host::Host;
use driver::doc::Value;
use driver::seam::Recorder;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Fixture {
    world: World,
    work: PathBuf,
    host: Host,
    request: Value,
    now: Arc<Mutex<f64>>,
}

/// Stop timing test fixture.
fn fixture() -> Fixture {
    let world = World::new();
    let work = world.root().join("projects/test");
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    place(&work, &["vm-1"]);
    network::record::hold(&work, "test", 128, driver::driver::typed(&json(r#"{"vm-1": {}}"#)).unwrap()).unwrap();
    let request = dict(vec![("operation", serde_json::json!("stop")), ("operation_id", serde_json::json!("stop-1")), ("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("test")), ("permission", metered_start(&work, "test", &["vm-1"]))]);
    real(&world.rec);
    Fixture { world, work, host, request, now: Default::default() }
}

/// Default quiet stand-ins for cross-module calls made during a stop in a temp folder:
/// - vms.harness_found: `(None, None)`, the fleet has no harness group;
/// - vms.remove_fleet_cgroup: True, the fleet has no cgroup;
/// - nfs.stop: "Nothing to stop is not an error";
fn real(rec: &Arc<Recorder>) {
    for name in ["vms.harness_found", "vms.remove_fleet_cgroup", "nfs.stop"] {
        rec.quiet(name);
    }
    rec.returns("vms.harness_found", json("[null, null]"));
    rec.returns("vms.remove_fleet_cgroup", Value::Bool(true));
    rec.returns("nfs.stop", Value::Null);
    rec.returns("exportfs.release", Value::Bool(true));
}

impl Fixture {
    /// Stub `name` to advance the fake monotonic clock by `seconds` and return `result`.
    fn advance(&self, name: &str, seconds: f64, result: Value) {
        let now = self.now.clone();
        self.world.rec.on(name, move |_| {
            *now.lock().unwrap() += seconds;
            Ok(result.clone())
        });
    }

    /// Run a cold stop against the fixture, optionally failing network teardown.
    fn exercise(&self, fail_network: bool) -> Value {
        let rec = &self.world.rec;
        rec.clear();
        let now = self.now.clone();
        rec.on("monotonic_clock", move |_| Ok(Value::float(*now.lock().unwrap())));
        self.advance("harness.pause", 1.0, json(r#"{"checkpoint": true}"#));
        self.advance("vms.stop", 2.0, stop_record("vm-1", true));
        let now = self.now.clone();
        rec.on("network.teardown", move |_| {
            *now.lock().unwrap() += 3.0;
            if fail_network {
                return Err(Error::control("network deletion failed"));
            }
            Ok(Value::Null)
        });
        rec.returns("nfs.stop", Value::Null);
        rec.returns("exportfs.release", Value::Bool(true));
        self.advance("Host.stop_logger", 4.0, Value::Null);
        self.advance("Host.release", 5.0, Value::Null);
        if fail_network {
            assert_raises(self.host.stop(&operation(&self.request)), "ControlError", "network deletion failed");
            // Capacity is freed with the VMs; only the network lease is kept.
            assert_eq!(rec.calls_of("Host.release"), vec![json(r#"{"uid": "test", "keep_slot": true}"#)]);
        } else {
            self.host.stop(&operation(&self.request)).unwrap();
        }
        read_json(&self.work.join("runtime/lifecycle/stop-1-stop.json"))
    }
}

// ---- Stop timing

#[test]
fn test_completed_stop_accounts_for_each_phase_and_keeps_history() {
    let mut f = fixture();
    let result = f.exercise(false);
    assert_eq!(result.item("status").unwrap(), &serde_json::json!("complete"));
    assert_eq!(result.item("operation_id").unwrap(), &serde_json::json!("stop-1"));
    assert_eq!(result.item("total_seconds").unwrap(), &Value::float(20.0));
    hostbase::assert_same!(
        result.item("seconds_by_stage").unwrap(),
        &json(
            r#"{"harness_checkpoint": 1, "vm_stop_and_sync": 2, "logger_stop": 4, "nfs_stop": 0, "images_release": 0,
                "allocation_release": 5, "network_cleanup": 8}"# // network_cleanup: teardown, then the lease
        )
    );
    hostbase::assert_same!(result.item("seconds_cumulative").unwrap().item("allocation_release").unwrap(), &Value::int(12));
    assert!(result.contains("finished_at").unwrap());
    assert!(!f.work.join("runtime/last-stop.json").exists());
    let progress = read_json(&f.work.join("runtime/stop-progress.json"));
    assert_eq!(progress.item("stage").unwrap(), &serde_json::json!("complete"));
    assert_eq!(progress.item("details").unwrap(), &Value::dict());
    f.request = group_b::merged(&f.request, vec![("operation_id", serde_json::json!("stop-2"))]);
    f.exercise(false);
    assert_eq!(read_json(&f.work.join("runtime/lifecycle/stop-1-stop.json")), result);
    assert!(f.work.join("runtime/lifecycle/stop-2-stop.json").exists());
}

#[test]
fn test_failure_retains_only_completed_phases_and_keeps_the_lease() {
    let f = fixture();
    let result = f.exercise(true);
    // Usage ends with the VMs, not when a stalled cleanup finally completes.
    assert_eq!(meter::execution_meter::running(&f.work).unwrap(), Some(false));
    assert_eq!(metered(&f.work, "test"), (Vec::new(), false));
    assert_eq!(result.item("status").unwrap(), &serde_json::json!("failed"));
    assert_eq!(result.item("stage").unwrap(), &serde_json::json!("network_cleanup"));
    assert_eq!(result.item("last_completed_stage").unwrap(), &serde_json::json!("allocation_release"));
    assert_eq!(result.item("total_seconds").unwrap(), &Value::float(15.0));
    assert!(!result.item("seconds_by_stage").unwrap().contains("network_cleanup").unwrap());
    assert!(!f.work.join("runtime/last-stop.json").exists());
}

#[test]
fn test_a_vm_that_will_not_stop_leaves_the_stopped_ones_unmetered() {
    // When one VM survives its SIGKILL the stop fails and is retried;
    // the VMs that did stop count no longer.
    let f = fixture();
    let rec = &f.world.rec;
    place(&f.work, &["vm-1", "vm-2"]);
    network::record::hold(&f.work, "test", 128, driver::driver::typed(&json(r#"{"vm-1": {}, "vm-2": {}}"#)).unwrap()).unwrap();
    metered_start(&f.work, "test", &["vm-1", "vm-2"]);
    rec.returns("harness.pause", json(r#"{"checkpoint": true}"#));
    rec.on("vms.stop", |call| {
        let name = call.str("vm_id");
        if name == "vm-2" {
            return Err(Error::control("VM vm-2 is still alive after SIGKILL"));
        }
        Ok(stop_record(&name, true))
    });
    rec.returns("Host.release", Value::Null);
    assert_raises(f.host.stop(&operation(&f.request)), "ControlError", "still alive");
    assert_eq!(metered(&f.work, "test").0, ["vm-2"]); // vm-1 stopped, no longer counted
    assert_eq!(rec.count("Host.release"), 0); // vm-2's capacity stays held
}

#[test]
fn test_stop_flushes_the_guest_before_the_kill() {
    let f = fixture();
    let rec = &f.world.rec;
    rec.returns("harness.pause", json(r#"{"checkpoint": true}"#));
    rec.returns("vms.stop", stop_record("vm-1", false));
    for name in ["network.teardown", "Host.stop_logger", "Host.release"] {
        rec.returns(name, Value::Null);
    }
    let result = f.host.stop(&operation(&f.request)).unwrap();
    let stop = rec.calls_of("vms.stop").pop().unwrap();
    assert_eq!(stop.item("mode").unwrap(), &serde_json::json!("sync"));
    assert_eq!(stop.item("operation_id").unwrap(), &serde_json::json!("stop-1"));
    // The answer's fields in their wire order (the timing record between them is the one written).
    let answer = serde_json::to_string(&result).unwrap();
    let timing = std::fs::read_to_string(f.work.join("runtime/lifecycle/stop-1-stop.json")).unwrap();
    assert_eq!(answer, format!(r#"{{"status":"stopped","retirement_verified":true,"timing":{},"sync_failures":["vm-1"]}}"#, serde_json::to_string(&serde_json::from_str::<serde_json::Value>(&timing).unwrap()).unwrap()));
}

#[test]
fn test_a_retried_stop_keeps_its_earlier_attempt() {
    let f = fixture();
    let failed = f.exercise(true);
    let result = f.exercise(false);
    assert_eq!(result.item("attempts").unwrap(), &list(vec![failed]));
    assert_eq!(result.item("status").unwrap(), &serde_json::json!("complete"));
}

#[test]
fn test_a_hot_stop_is_rejected_without_a_cold_measurement() {
    let mut f = fixture();
    f.request = group_b::merged(&f.request, vec![("payload", json(r#"{"strategy": "hot"}"#))]);
    assert_raises(f.host.stop(&operation(&f.request)), "ControlError", "a hot stop is not implemented");
    assert!(!f.work.join("runtime/lifecycle").exists());
}

/// Monotonic clock advancing by 10 s per read.
fn counting_clock(rec: &Arc<Recorder>) {
    let next = Mutex::new(0.0);
    rec.on("monotonic_clock", move |_| {
        let mut next = next.lock().unwrap();
        let now = *next;
        *next += 10.0;
        Ok(Value::float(now))
    });
}

#[test]
fn test_collector_escalates_and_confirms_exit_without_removing_logs() {
    let f = fixture();
    let rec = &f.world.rec;
    write(&f.work.join("network/collector-process.json"), r#"{"pid": 12345, "start_ticks": "4", "boot_id": "fixture-boot"}"#);
    let log = f.work.join("network/connections.log");
    write(&log, "retained raw connection events\n");
    let live = Arc::new(Mutex::new(true));
    let state = live.clone();
    rec.on("alive", move |_| Ok(Value::Bool(*state.lock().unwrap())));
    let state = live.clone();
    rec.on("signal_owned", move |call| {
        assert_eq!(call.get("identity").item("boot_id")?, &serde_json::json!("fixture-boot"));
        if call.get("signum") == Value::int(libc::SIGKILL as i128) {
            *state.lock().unwrap() = false;
        }
        Ok(Value::Bool(true))
    });
    rec.raises("waitpid", Error::new("NoChildProcess", ""));
    counting_clock(rec);
    f.host.stop_logger(&f.work).unwrap();
    let signals: Vec<Value> = rec.calls_of("signal_owned").iter().map(|call| call.item("signum").unwrap().clone()).collect();
    assert_eq!(signals, vec![Value::int(libc::SIGTERM as i128), Value::int(libc::SIGKILL as i128)]);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "retained raw connection events\n");
}

/// A kernel without process 12345 (the pid of the fixture's collector record):
/// `signal_owned` finds no such process and sends no signal; any signal fails the test.
struct NoSuchProcess;
impl driver::system::Kernel for NoSuchProcess {
    fn proc_stat(&self, _name: &str) -> driver::errors::Result<String> { Err(Error::os(libc::ENOENT, None)) }
    fn pidfd_open(&self, _pid: i64) -> driver::errors::Result<std::os::fd::RawFd> { Err(Error::os(libc::ESRCH, None)) }
    fn pidfd_send(&self, _descriptor: std::os::fd::RawFd, signum: i32) -> driver::errors::Result<()> { panic!("signal {signum} sent to a process that is not the collector") }
    fn killpg(&self, pgid: i64, signum: i32) -> driver::errors::Result<()> { panic!("signal {signum} sent to group {pgid}") }
}

#[test]
fn test_collector_failure_prevents_stop_acknowledgement_and_release() {
    let f = fixture();
    let rec = &f.world.rec;
    write(&f.work.join("network/collector-process.json"), r#"{"pid": 12345, "start_ticks": "4"}"#);
    rec.returns("harness.pause", json(r#"{"checkpoint": true}"#));
    rec.returns("vms.stop", stop_record("vm-1", true));
    rec.returns("network.teardown", Value::Null);
    rec.returns("alive", Value::Bool(true));
    // Use the real `signal_owned` over a fake kernel with no such process.
    rec.on("signal_owned", |call| Ok(Value::Bool(driver::system::signal_owned(&NoSuchProcess, &call.get("identity"), call.get("signum").as_i64().unwrap() as i32)?)));
    counting_clock(rec);
    rec.returns("Host.release", Value::Null);
    assert_raises(f.host.stop(&operation(&f.request)), "ControlError", "collector is still alive after SIGKILL");
    assert_eq!(rec.count("Host.release"), 0);
    let record = read_json(&f.work.join("runtime/lifecycle/stop-1-stop.json"));
    assert_eq!(record.item("status").unwrap(), &serde_json::json!("failed"));
    assert_eq!(record.item("last_completed_stage").unwrap(), &serde_json::json!("vm_stop_and_sync"));
    assert!(!f.work.join("runtime/last-stop.json").exists());
}

// ---- Network lease release: a stopped project releases its /16 lease.

#[test]
fn test_completed_stop_tears_down_the_section_and_drops_the_reservation() {
    // The teardown releases the section's lease (network::record::teardown); the ledger
    // keeps an empty reservation (its published ports) until it is done.
    let f = fixture();
    f.exercise(false);
    let rec = &f.world.rec;
    assert_eq!(rec.calls_of("network.teardown"), vec![dict(vec![("uid", serde_json::json!("test")), ("work", Value::String(s(&f.work))), ("progress", serde_json::json!("<callable>"))])]);
    assert_eq!(rec.calls_of("Host.release"), vec![json(r#"{"uid": "test", "keep_slot": true}"#), json(r#"{"uid": "test", "keep_slot": false}"#)]);
}

#[test]
fn test_failed_network_cleanup_keeps_the_lease() {
    let f = fixture();
    f.exercise(true);
    assert_eq!(network::record::read(&f.work).unwrap().lease, network::record::Lease::Leased);
}

// ---- Start timing

#[test]
fn a_corrupt_start_attempt_is_refused_without_rewriting_the_record() {
    let world = World::new();
    let work = world.root().join("projects/uid");
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    let request = dict(vec![
        ("operation_id", serde_json::json!("op")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("uid")),
        ("spec", json(r#"{"spec":{"vms":[],"agents":[]}}"#)),
    ]);
    let path = work.join("runtime/lifecycle/op-start.json");
    write(&path, r#"{"attempt":NaN}"#);
    group_b::start_real(&world.rec);

    let error = host.start(&operation_as("start", &request), Some(Value::dict())).unwrap_err();
    assert!(error.is_value(), "{}", error.repr());
    assert_eq!(std::fs::read_to_string(path).unwrap(), r#"{"attempt":NaN}"#);
    assert_eq!(world.rec.count("Host.provision"), 0);
}

#[test]
fn test_a_retried_start_keeps_one_record_from_its_first_attempt() {
    // The start record includes time spent on earlier attempts.
    let world = World::new();
    let rec = &world.rec;
    let work = world.root().join("projects/uid");
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    host.set_permission(serde_json::from_value(authorize(&work, "uid", &[])).unwrap());
    let request = dict(vec![
        ("operation_id", serde_json::json!("op")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("uid")),
        ("spec", json(r#"{"spec": {"vms": [], "agents": []}}"#)),
    ]);
    group_b::start_real(rec);
    // Wall clock advancing by 30 s per read.
    let clock = Mutex::new(1000.0);
    rec.on("wall_clock", move |_| {
        let mut clock = clock.lock().unwrap();
        let now = *clock;
        *clock += 30.0;
        Ok(Value::float(now))
    });
    let failed = Mutex::new(false);
    rec.on("Host.provision", move |call| {
        (call.stage("stage").unwrap())("reservation")?;
        let mut failed = failed.lock().unwrap();
        if !*failed {
            *failed = true;
            return Err(Error::control("resource limit write pending"));
        }
        // The hook expects a `(plan, slot)` pair.
        Ok(json("[null, null]"))
    });
    let error = host.start(&operation_as("start", &request), Some(Value::dict())).unwrap_err();
    assert!(error.is_control(), "{}", error.repr());
    host.start(&operation_as("start", &request), Some(Value::dict())).unwrap();
    let record = read_json(&work.join("runtime/lifecycle/op-start.json"));
    assert_eq!((record.item("attempt").unwrap(), record.item("started_at").unwrap()), (&Value::int(2), &Value::float(1000.0)));
    assert_eq!(record.item("stage_order").unwrap().index(0).unwrap(), &serde_json::json!("earlier_attempts"));
    let cumulative = record.item("seconds_cumulative").unwrap();
    let seconds = |name: &str| cumulative.item(name).unwrap().num().unwrap().f();
    assert!(seconds("earlier_attempts") < seconds("reservation"));
    assert_eq!(record.item("total_seconds").unwrap(), cumulative.item("complete").unwrap());
    assert!(record.item("total_seconds").unwrap().num().unwrap().f() > 60.0);
}
