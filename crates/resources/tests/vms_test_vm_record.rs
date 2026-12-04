//! A VM’s recorded lifecycle and parallel writes across many VMs.

#[path = "vms_common/mod.rs"] mod common;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use resources::vms::model::{Address, Platform, VmNetwork, VmSpec};
use resources::vms::peers::{Admission, Peers, Profile};
use resources::vms::record::{self, Ready};
use resources::vms::records::{Boot, Incarnation, StopReport};
use resources::vms::{lifecycle, PidIdentity, Result};

/// Peers a test never reaches: a kill-mode stop and the record ask nothing of them.
#[derive(Clone)]
struct Unreached;

impl Peers for Unreached {
    fn guest_features(&self, _: &Path) -> BTreeSet<String> { unreachable!() }
    fn renew_guest_boot(&self, _: &Path, _: &Platform) -> Result<bool> { unreachable!() }
    fn tap_ready(&self, _: &Address) -> Result<bool> { unreachable!() }
    fn tap(&self, _: &Address) -> Result<()> { unreachable!() }
    fn shape(&self, _: &Address, _: &VmNetwork) -> Result<()> { unreachable!() }
    fn authority_check(&self, _: &Path, _: &str, _: &Value, _: Option<&str>) -> Result<()> { unreachable!() }
    fn authority_effect(&self, _: &Path, _: &str, _: &Value, _: Option<&str>, _: &mut dyn FnMut() -> Result<()>) -> Result<()> { unreachable!() }
    fn authority_admit(&self, _: &Path, _: &str, _: &Value, _: Option<&str>, _: Admission) -> Result<()> { unreachable!() }
    fn execution_meter_ensure(&self, _: &Path, _: &VmSpec, _: &Value) -> Result<()> { unreachable!() }
    fn stop_requested(&self, _: &Path) -> Result<bool> { unreachable!() }
    fn inherit_off(&self, _: &Path) -> Result<bool> { unreachable!() }
    fn enforce_guest(&self, _: &Path, _: &VmSpec, _: bool) -> Result<PathBuf> { unreachable!() }
    fn enforce_cpu(&self, _: &Path, _: &VmSpec) -> Result<()> { unreachable!() }
    fn safe_memory_cap(&self, _: &Path, _: i64) -> Result<()> { unreachable!() }
    fn harness_place(&self, _: &Path, _: &str) -> Result<(PathBuf, PathBuf)> { unreachable!() }
    fn harness(&self, _: &Path, _: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)> { unreachable!() }
    fn release_harness(&self, _: &Path, _: &str) -> Result<bool> { unreachable!() }
    fn profile(&self, _: &Platform) -> Result<Profile> { unreachable!() }
    fn root_cpuset(&self) -> Result<(Vec<i64>, Vec<i64>)> { unreachable!() }
}

fn workspace(root: &Path) -> PathBuf {
    let work = root.join("projects/f1");
    fs::create_dir_all(work.join("vms/vm-1")).unwrap();
    work
}

fn boot(nonce: &str) -> Incarnation {
    let boot: Boot = serde_json::from_value(json!({
        "at": 1.0, "socket": "/s", "jail": {"id": "j", "uid": 1, "chroot": "/c", "netns": "/n"},
        "address": {"ip": "10.1.0.2", "gateway": "10.1.0.1", "mac": "06:00:00:00:00:01", "tap": "tap0"},
        "console_offset": 0, "disk_model": "clone", "readiness": "ssh", "boot_nonce": nonce,
        "launch_seconds_cumulative": {}, "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0},
        "memory_events_at_start": {},
    }))
    .unwrap();
    // No cgroup of a contract: a stop removes none.
    Incarnation { permission: Value::Null, cgroup: String::new(), resource_contract: 1, boot: Some(boot) }
}

fn spawn(work: &Path, log: &fs::File, fail: bool) -> Result<lifecycle::Spawned> {
    lifecycle::spawn_in(&work.join("group"), &["/bin/sleep".into(), "60".into()], log, &mut |pid| {
        let identity = PidIdentity::of(pid).expect("the gated shell runs");
        record::update(work, "vm-1", |held| Ok(held.process = Some(identity)))?;
        if fail { Err(resources::vms::Error::control("the node stopped here")) } else { Ok(()) }
    })
}

#[test]
fn test_a_vms_life_through_its_record() {
    let dir = common::tempdir();
    let work = workspace(dir.path());
    fs::create_dir(work.join("group")).unwrap();
    fs::write(work.join("group/cgroup.procs"), "").unwrap();
    let log = tempfile::tempfile().unwrap();
    // Named, then the launch stops before the monitor runs: the record names a process
    // that is gone, which counts as not running and is cleared by the next stop.
    assert!(spawn(&work, &log, true).is_err());
    let named = record::read(&work, "vm-1").unwrap();
    assert!(named.process.is_some());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while record::read(&work, "vm-1").unwrap().alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!record::read(&work, "vm-1").unwrap().alive());
    let report = lifecycle::stop(&Unreached, &work, "vm-1", &common::address_of(Value::Null), "kill", &Value::Null).unwrap();
    assert!(matches!(report, StopReport::Already(_)));
    assert_eq!(record::read(&work, "vm-1").unwrap().process, None);
    // Launched: the monitor runs, its boot is recorded, then confirmed ready for that boot.
    let mut child = spawn(&work, &log, false).unwrap();
    record::update(&work, "vm-1", |held| Ok(held.incarnation = Some(boot("n1")))).unwrap();
    let held = record::read(&work, "vm-1").unwrap();
    assert!(held.alive() && !held.confirmed_ready());
    record::update(&work, "vm-1", |held| Ok(held.ready = Some(Ready { boot: "n1".into(), document: Default::default() }))).unwrap();
    assert!(record::read(&work, "vm-1").unwrap().confirmed_ready());
    // A later boot is not ready until it says so.
    record::update(&work, "vm-1", |held| Ok(held.incarnation = Some(boot("n2")))).unwrap();
    assert!(!record::read(&work, "vm-1").unwrap().confirmed_ready());
    // Stopped: killed first, then dropped from the record.
    let report = lifecycle::stop(&Unreached, &work, "vm-1", &common::address_of(Value::Null), "kill", &Value::Null).unwrap();
    assert!(matches!(report, StopReport::Stopped(_)));
    child.wait(Some(5.0)).unwrap(); // reaped already by the stop, or now
    let stopped = record::read(&work, "vm-1").unwrap();
    assert!(stopped.process.is_none() && !stopped.alive());
    assert!(stopped.incarnation.is_some()); // the last boot stays for the observer's OOM check
    // Kept beside the workspace, one file for this VM.
    assert!(dir.path().join("fleet-control/f1/vms/vm-1.json").is_file());
    assert!(!work.join("vms/vm-1/process.json").exists());
}

#[test]
fn test_thousands_of_vms_are_recorded_in_parallel_without_a_shared_lock() {
    let dir = common::tempdir();
    let work = workspace(dir.path());
    let ids: Vec<String> = (0..2048).map(|n| format!("agent-{n:04}")).collect();
    let owner = PidIdentity::of(i64::from(std::process::id())).unwrap();
    let begun = std::time::Instant::now();
    record::set_launching(&work, &ids, Some(&owner)).unwrap();
    let launched = begun.elapsed();
    let records = record::read_all(&work, ids.iter().map(String::as_str)).unwrap();
    assert!(records.values().all(|held| held.launching.as_ref() == Some(&owner)));
    let begun = std::time::Instant::now();
    record::set_launching(&work, &ids, None).unwrap();
    let ended = begun.elapsed();
    assert!(record::read_all(&work, ids.iter().map(String::as_str)).unwrap().values().all(|held| held.launching.is_none()));
    eprintln!("2048 VM records: launch named in {launched:?}, cleared in {ended:?}");
    // The fleet's own record is not touched by its VMs' writes.
    assert_eq!(multiplet_kernel::fleet_record::generation(&work).unwrap(), 0);
}

#[test]
fn stopped_reports_preserve_the_required_identity_document() {
    use resources::vms::records::AlreadyStopped;
    let mut report = json!({"vm":"v","already_stopped":true});
    assert!(serde_json::from_value::<AlreadyStopped>(report.clone()).is_err());
    for identity in [Value::Null, json!({}), json!({"pid":1,"start_ticks":"2","extra":3}), json!(42)] {
        report["identity"] = identity;
        let decoded: AlreadyStopped = serde_json::from_value(report.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), report);
    }
}

#[test]
fn sync_status_round_trips_unknown_text_and_refuses_objects() {
    use resources::vms::records::SyncStatus;
    for value in [json!("skipped"), json!("confirmed"), json!("")] {
        let status: SyncStatus = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(status).unwrap(), value);
    }
    assert!(serde_json::from_value::<SyncStatus>(json!({"confirmed":null})).is_err());
}
