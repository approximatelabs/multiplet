//! Execution-authority metering tests. The fixture mirrors what the controller leaves
//! for the host for a running fleet ("tiny", lifetime 3600 s): a published snapshot
//! (epoch 1, ceiling 3600) and a counter open with the fleet's own VMs and agents.

mod common;

use common::{almost, j, number, typed, Json, World};
use multiplet_meter::authority::Permission;
use multiplet_meter::effects::capture;
use multiplet_meter::execution_meter::{self, Update, View};
use std::path::PathBuf;
use std::sync::Arc;

struct Fixture {
    world: World,
    work: PathBuf,
    permission: Permission,
}

fn snapshot(work: &std::path::Path, ceiling: i64, sequence: i64) -> Json {
    let mut value = j(&format!(
        r#"{{"version": 1, "uid": "u1", "epoch": 1, "effective": "running", "requested":"running", "constraints":[], "mode":"managed", "generation":1, "sequence": {sequence}, "vms": ["vm-0"],
            "budget": {{"ceiling_seconds": {ceiling}, "remaining_seconds": {ceiling}, "deadline": null}}}}"#
    ));
    value["workspace"] = work.to_str().unwrap().into();
    value
}

/// Start a test fixture fleet with running VMs and active agents.
fn set_up() -> Fixture {
    let mut world = World::new(true);
    let work = world.work("f");
    world.write_authority("f", &snapshot(&work, 3600, 1));
    let permission = Permission { epoch: 1, generation: 1, version: 1, ..world.grant("f", "u1") };
    let spec = j(r#"{"vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 256}, {"id": "vm-1", "vcpu": 1, "memoryMiB": 256}],
                    "agents": [{"id": "agent-0", "vm": "vm-0"}, {"id": "agent-1", "vm": "vm-1"}]}"#);
    world.meter.update(&work, Update { spec: Some(typed(&spec)), running: Some(true), permission: Some(permission.clone()), ready: true, ..Update::default() }).unwrap();
    Fixture { world, work, permission }
}

impl Fixture {
    fn view(&self) -> multiplet_meter::usage::UsageView {
        self.world.meter.view(&self.work, View::default()).unwrap().unwrap()
    }
    fn update(&self, args: Update) {
        self.world.meter.update(&self.work, Update { permission: Some(self.permission.clone()), ..args }).unwrap();
    }
}

#[test]
fn test_physical_usage_integrates_actual_vm_boundaries() {
    let f = set_up();
    let u0 = f.view(); // the fixture's fleet already runs its own VMs
    f.update(Update { vms: typed(&j(r#"[{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}]"#)), ..Update::default() });
    f.world.advance(10.0);
    f.world.beat();
    let u1 = f.view();
    f.update(Update { vms: typed(&j(r#"[{"id": "a", "cpuQuota": 4, "memoryMiB": 2048}]"#)), ..Update::default() });
    f.world.advance(10.0);
    f.world.beat();
    let u2 = f.view();
    almost(number(&u2, "active_seconds") - number(&u0, "active_seconds"), 20.0, 6);
    // a counted 1 standard unit, then 4: the second interval adds 3 units x 10 s more
    let unit = |v: &multiplet_meter::usage::UsageView| number(v, "unit_seconds");
    almost((unit(&u2) - unit(&u1)) - (unit(&u1) - unit(&u0)), 30.0, 6);
}

#[test]
fn test_a_start_counts_its_vms_in_one_write() {
    let mut f = set_up();
    let machines: Vec<Json> = (0..3).map(|i| j(&format!(r#"{{"id": "vm-{i}", "cpuQuota": 1, "memoryMiB": 512, "image": "x"}}"#))).collect();
    f.update(Update { vms: typed(&Json::Array(machines.to_vec())), ..Update::default() });
    // Fail if update is called redundantly while ensuring already-counted VMs.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    f.world.meter.on_update = Some(Arc::new(move || {
        seen.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
        panic!("rewrote");
    }));
    let returns: Vec<_> = machines.iter().map(|vm| f.world.meter.ensure(&f.work, &typed(vm), &f.permission).unwrap()).collect();
    f.world.meter.on_update = None;
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(returns.len(), 3);
    let mut resized = machines[0].clone();
    resized["cpuQuota"] = 2.into();
    f.world.meter.ensure(&f.work, &typed(&resized), &f.permission).unwrap();
    let root = &f.world.root;
    let p = execution_meter::projection(root).unwrap().snapshot();
    let (_, counter) = execution_meter::current(&p, &capture::fleet_key(root, &f.work).unwrap(), Some("u1"));
    let units: Vec<num_bigint::BigInt> = (0..3).map(|i| counter.unwrap().vms.get(&format!("vm-{i}")).unwrap().cpu_units.clone()).collect();
    assert_eq!(units, [200, 100, 100].map(num_bigint::BigInt::from));
}

/// Stalled stops metered every agent for up to 21 h after the lifetime ran
/// out and the harness and VMs had stopped.
#[test]
#[ignore = "awaits harness::pause driving the native meter"]
fn test_usage_stops_at_the_lifetime_and_when_the_harness_is_gone() {
    let f = set_up();
    f.update(Update { vms: typed(&j(r#"[{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}]"#)), ..Update::default() });
    f.update(Update { agents: Some(typed(&j(r#"[{"id": "x", "vm": "a"}]"#))), ready: true, ..Update::default() });
    f.world.advance(80000.0);
    f.world.beat();
    almost(number(&f.view(), "billable_seconds"), 3600.0, 3);
    // harness.pause(work): the harness already exited, its agents stop counting.
    f.world.meter.update(&f.work, Update { agents: Some(vec![]), ..Update::default() }).unwrap();
    assert!(!f.world.meter.agents_at_work(&f.work).unwrap());
}

/// A health observation stops counting what has exited without waiting for a stop
/// operation to reach the harness or VMs.
#[test]
#[ignore = "awaits driver observe issuing native exit events and returning both process issues"]
fn test_usage_stops_when_the_harness_and_a_vm_exit_not_when_a_stop_reaches_them() {
    let f = set_up();
    let machines = [j(r#"{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}"#), j(r#"{"id": "b", "cpuQuota": 1, "memoryMiB": 2048}"#)];
    f.update(Update { vms: typed(&Json::Array(machines.to_vec())), ..Update::default() });
    f.update(Update { agents: Some(typed(&j(r#"[{"id": "x", "vm": "a"}]"#))), ..Update::default() });
    // observe(): b runs; a and the harness exited.
    f.world.meter.exited(&f.work, &["a".to_string()], true).unwrap();
    let root = &f.world.root;
    let p = execution_meter::projection(root).unwrap().snapshot();
    let (_, counter) = execution_meter::current(&p, &capture::fleet_key(root, &f.work).unwrap(), Some("u1"));
    let counter = counter.unwrap();
    assert!(counter.agents.is_empty());
    assert!(counter.vms.contains_key("b"));
    assert!(!counter.vms.contains_key("a"));
    f.world.beat();
    let first = f.view();
    f.world.advance(600.0);
    f.world.beat();
    let later = f.view();
    assert_eq!(number(&later, "agent_seconds"), number(&first, "agent_seconds")); // no agent counts on
    let log = f.world.log("f");
    let frames = std::fs::read(&log).unwrap().iter().filter(|b| **b == b'\n').count();
    f.world.meter.exited(&f.work, &["a".to_string()], true).unwrap(); // nothing more has exited: no write
    assert_eq!(std::fs::read(&log).unwrap().iter().filter(|b| **b == b'\n').count(), frames);
}

/// An agent bound to no VM, once ready, bills from that point onward.
#[test]
fn test_the_controller_mirrors_the_fold_while_starting() {

    let f = set_up();
    let before = number(&f.view(), "billable_seconds");
    f.update(Update { agents: Some(typed(&j(r#"[{"id": "a", "vm": null}]"#))), ready: true, ..Update::default() });
    f.world.advance(2.0);
    f.world.beat();
    almost(number(&f.view(), "billable_seconds"), before + 2.0, 3);
}

