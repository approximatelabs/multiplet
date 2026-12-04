//! A fleet's harness reservation, the harness pool's cap, and admission of a fleet whose
//! harness does not fit.

use resources::{enforce, placement, Kind};
use serde_json::{json, Value};

/// `config` as this thread reads it (config store defaults plus these platform keys).
fn layered(config: Value) -> Value {
    let store = (*multiplet_config::from_platform(&config).0).clone();
    multiplet_config::set_thread(std::sync::Arc::new(store));
    config
}

fn topology() -> (Vec<Value>, Value) {
    let nodes = vec![json!({"id": 0, "cpus": [0, 1, 2, 3, 4, 5, 6, 7], "available_mib": 1 << 20})];
    let pools = json!({"workers": [0, 1, 2, 3, 4, 5, 6, 7], "inference": [], "nodes": {"0": [0, 1, 2, 3, 4, 5, 6, 7]}});
    (nodes, pools)
}

/// `agents` agents, each on its own 1 GiB VM.
fn fleet(agents: usize) -> Value {
    let vms: Vec<Value> = (0..agents).map(|n| json!({"id": format!("vm-{n}"), "vcpu": 1, "cpuQuota": 0.01, "memoryMiB": 1024})).collect();
    let bound: Vec<Value> = (0..agents).map(|n| json!({"id": format!("a-{n}"), "vm": format!("vm-{n}")})).collect();
    json!({"vms": vms, "agents": bound})
}

/// harnessBaseMiB + max(harnessFloorMiB, agents x agentOverheadMiB) + relays x toolTransportMiB,
/// one relay (vm_exec and its ssh) per agent: 1024 + max(512, 16 n) + 32 n with the defaults.
#[test]
fn the_harness_reservation_grows_with_the_agent_count() {
    let config = layered(json!({}));
    let reserve = |agents| placement::harness_memory_mib(agents, &config).unwrap();
    assert_eq!(reserve(0), 0);
    assert_eq!(reserve(1), 1024 + 512 + 32);
    assert_eq!(reserve(16), 1024 + 512 + 16 * 32);
    assert_eq!(reserve(512), 1024 + 512 * 16 + 512 * 32);
    // Each relay's share covers what one relay holds: its meter reads one fleet's usage now,
    // a few MiB, not the 60-160 MiB a fold of every fleet on the node cost.
    assert!(multiplet_config::get().resources.tool_transport_mib >= 16);
}

/// The pool holds every slot's cap (HARNESS_CAP_FACTOR x reservation), so a harness over its
/// reservation is limited by its own slot, never by the pool at the sum of reservations.
#[test]
fn the_harness_pool_holds_every_slots_cap_within_the_budget() {
    layered(json!({}));
    let factor = enforce::HARNESS_CAP_FACTOR;
    for reservation in [1568, 2048, 25600] {
        let cap = enforce::harness_pool_cap_mib([Ok(reservation)], 65, 1 << 20).unwrap();
        assert_eq!(cap, reservation * factor + 65);
        assert!(cap >= enforce::harness_cap_mib(reservation).unwrap(), "the slot's cap is reachable");
    }
    let two = [2048, 1568, 0];
    assert_eq!(enforce::harness_pool_cap_mib(two.map(Ok), 0, 1 << 20).unwrap(), (2048 + 1568) * factor);
    // Within the workload budget, and never under the reservations.
    assert_eq!(enforce::harness_pool_cap_mib(two.map(Ok), 0, 5000).unwrap(), 5000);
    assert_eq!(enforce::harness_pool_cap_mib(two.map(Ok), 10, 100).unwrap(), 2048 + 1568 + 10);
}

/// Admission counts the harness reservation: a fleet whose VMs fit but whose harness does
/// not is refused as a capacity wait (queued), never admitted for the kernel to kill.
#[test]
fn a_fleet_whose_harness_reservation_does_not_fit_waits() {
    let (nodes, pools) = topology();
    let spec = fleet(16);
    let vm_need = 16.0 * (1024.0 + 64.0);
    let harness = 1024.0 + 512.0 + 16.0 * 32.0;
    let plan = |memory: f64| {
        let config = layered(json!({"capacity": {"cpu": 8, "memoryMiB": memory, "vms": 64}, "hostReserveMiB": 0, "vmOverheadMiB": 64}));
        placement::plan(&spec, &config, &nodes, &pools, &[], None, None, 0)
    };
    let admitted = plan(vm_need + harness).unwrap();
    assert_eq!(admitted["harnessMemoryMiB"], json!(harness as i64));
    assert_eq!(admitted["resources"]["memoryMiB"].as_f64().unwrap(), vm_need + harness);
    let refused = plan(vm_need + harness - 1.0).unwrap_err();
    assert!(refused.is(Kind::Capacity), "{refused:?}");
    assert!(refused.message.contains("memoryMiB"), "{}", refused.message);
}
