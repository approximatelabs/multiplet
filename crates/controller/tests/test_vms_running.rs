//! Whether a fleet's VMs still run after one of them failed to boot: the VMs' own records
//! answer, and the meter only when no VM is named or the records cannot be read. The meter
//! still counted a one-VM fleet whose only VM had been killed at boot, so its start was
//! retried for ever.
#[path = "support/store.rs"]
mod store;
use ::controller::{effects::Backend, fleet::Fleet, Controller, Result, Value};
use multiplet_meter::authority::Permission;
use multiplet_meter::execution_meter::{FleetShape, Update, View};

struct QuietBackend;

impl Backend for QuietBackend {
    fn name(&self) -> Result<String> { Ok("quiet".into()) }
    fn capabilities(&self) -> Result<Vec<String>> { Ok(vec![]) }
    fn advertised(&self) -> Result<hostbase::hostops::Capabilities> { unreachable!() }
    fn observe(&self, _: &hostbase::hostops::Observe) -> Result<Value> { unreachable!() }
}

fn fleet(vms: &[&str]) -> Fleet {
    let vms: Vec<_> = vms.iter().map(|id| serde_json::json!({"id": id})).collect();
    serde_json::from_value(serde_json::json!({
        "name": "f", "uid": "u", "generation": 1, "phase": "starting", "workspace": "projects/f",
        "spec": {"spec": {"state": "running", "vms": vms, "agents": []}},
    }))
    .unwrap()
}

/// A node whose meter counts the fleet `f` (uid `u`) with `vms` as running.
fn metered(dir: &tempfile::TempDir, vms: &[&str]) -> Controller<QuietBackend> {
    let c = Controller::new(store::node(dir.path()), QuietBackend);
    let work = c.workspace("projects/f");
    std::fs::create_dir_all(work.join("runtime")).unwrap();
    let vms: Vec<_> = vms.iter().map(|id| serde_json::json!({"id": id, "memoryMiB": 512})).collect();
    let spec: FleetShape = serde_json::from_value(serde_json::json!({"vms": vms})).unwrap();
    let permission = Permission { uid: "u".into(), workspace: work.clone(), ..Permission::default() };
    c.meter
        .update(&work, Update { spec: Some(spec), running: Some(true), permission: Some(permission), ready: true, ..Update::default() })
        .unwrap();
    let usage = c.meter.view(&work, View { uid: Some("u"), ..View::default() }).unwrap().unwrap();
    assert!(usage.running && usage.quality == "exact", "the meter counts the fleet as running");
    c
}

#[test]
fn a_one_vm_fleet_whose_only_vm_failed_to_boot_is_not_running_whatever_the_meter_says() {
    let dir = tempfile::tempdir().unwrap();
    let c = metered(&dir, &["vm-0"]);
    assert!(!c.vms_running(&fleet(&["vm-0"]), Some("vm-0")).unwrap());
}

#[test]
fn another_vm_without_a_live_monitor_is_not_running_whatever_the_meter_says() {
    let dir = tempfile::tempdir().unwrap();
    let c = metered(&dir, &["vm-0", "vm-1"]);
    assert!(!c.vms_running(&fleet(&["vm-0", "vm-1"]), Some("vm-0")).unwrap());
}

#[test]
fn without_a_failed_vm_the_meter_answers() {
    let dir = tempfile::tempdir().unwrap();
    let c = metered(&dir, &["vm-0"]);
    assert!(c.vms_running(&fleet(&["vm-0"]), None).unwrap());
    let unmetered = tempfile::tempdir().unwrap();
    let c = Controller::new(store::node(unmetered.path()), QuietBackend);
    assert!(!c.vms_running(&fleet(&["vm-0"]), None).unwrap(), "no counter: not running");
}
