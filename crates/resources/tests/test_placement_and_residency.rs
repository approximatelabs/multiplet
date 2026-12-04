//! Placement, derived contract, NUMA headroom, live replay, and residency invariants.

use resources::{
    model::{self, Profile},
    placement, policy,
    Kind,
};
use serde_json::{json, Value};

fn num_f64(value: &serde_json::Value) -> f64 {
    value.as_f64().unwrap_or_else(|| value.as_i64().expect("number") as f64)
}

/// `config` as this thread reads it: its knobs are config store keys, the reclaimer on only
/// where memoryReclaim says so.
fn layered(config: Value) -> Value {
    let mut store = (*multiplet_config::from_platform(&config).0).clone();
    store.reclaim.enabled = config.pointer("/memoryReclaim/enabled") == Some(&json!(true));
    multiplet_config::set_thread(std::sync::Arc::new(store));
    config
}

fn two_node_topology(avail0: i64, avail1: i64) -> (Vec<Value>, Value) {
    let nodes = vec![
        json!({"id": 0, "cpus": [0, 1, 2, 3], "available_mib": avail0}),
        json!({"id": 1, "cpus": [4, 5, 6, 7], "available_mib": avail1}),
    ];
    let mut node_map = serde_json::Map::new();
    node_map.insert("0".to_string(), json!([0, 1, 2, 3]));
    node_map.insert("1".to_string(), json!([4, 5, 6, 7]));
    let pools = json!({"workers": [0, 1, 2, 3, 4, 5, 6, 7], "inference": [], "nodes": node_map});
    (nodes, pools)
}

#[test]
fn derived_contract_partitions_cpus_and_protects_reserved_and_inference_sets() {
    // Small host: 8 CPUs -> 2 control, 2 harness, 4 worker.
    let small = model::derived_contract(vec![(0, (0..=7).collect())], 0, &[]).unwrap();
    assert_eq!(small.control_cpus, [0, 1]);
    assert_eq!(small.harness_cpus, [2, 3]);
    assert_eq!(small.worker_cpus, [4, 5, 6, 7]);
    assert!(small.enabled);

    // Too small (< 5 CPUs available) is rejected.
    assert!(model::derived_contract(vec![(0, (0..=3).collect())], 0, &[])
        .unwrap_err()
        .is(Kind::Control));
    assert!(model::derived_contract(vec![(0, (0..=7).collect())], 4, &[])
        .unwrap_err()
        .is(Kind::Control));

    // Reserved host CPUs are excluded from every pool; negative reserve is rejected.
    let cpus: Vec<i64> = (0..64).collect();
    let reserved = model::derived_contract(vec![(0, cpus.into_iter().map(|id| id as i32).collect())], 8, &[]).unwrap();
    for pool in [reserved.control_cpus, reserved.harness_cpus, reserved.worker_cpus] {
        assert!(pool.iter().all(|c| *c >= 8));
    }
    assert!(model::derived_contract(vec![(0, (0..=5).collect())], -1, &[])
        .unwrap_err()
        .is(Kind::Control));

    // Inference CPUs stay disjoint from worker, control, and harness pools.
    let nodes: Vec<Value> = (0..4)
        .map(|n| json!({"id": n, "cpus": ((n * 16)..((n + 1) * 16)).collect::<Vec<i64>>()}))
        .collect();
    let inf_ids: Vec<i64> = vec![0, 1, 16, 17, 32, 33, 48, 49];
    let inf: Vec<i32> = inf_ids.iter().copied().map(|id| i32::try_from(id).unwrap()).collect();
    let profile = model::derived_contract((0..4).map(|n| (n, (n * 16..(n + 1) * 16).collect())).collect(), 0, &inf).unwrap();
    assert_eq!(profile.inference_cpus, inf);
    let pools = profile.pools(&nodes).unwrap();
    for key in ["workers", "control", "harness"] {
        assert!(pools[key].as_array().unwrap().iter().all(|id| !inf_ids.contains(&id.as_i64().unwrap())));
    }
    // Overlapping inference & worker CPUs are rejected by Profile validation.
    let derived = json!({"version": 1, "controlCpus":profile.control_cpus, "harnessCpus":profile.harness_cpus,
                         "workerCpus":profile.worker_cpus, "inferenceCpus":[profile.worker_cpus[0]]});
    assert!(Profile::from_config(&json!({"resourceContract": derived}))
        .unwrap_err()
        .message
        .contains("must be disjoint"));
}

#[test]
fn plan_and_decide_agree_on_fit_and_consumption() {
    let (nodes, pools) = two_node_topology(8192, 8192);
    let config = layered(json!({"capacity": {"cpu": 8, "memoryMiB": 16384, "vms": 16}, "hostReserveMiB": 0, "vmOverheadMiB": 64}));
    let spec = json!({
        "vms": [
            {"id": "vm-0", "vcpu": 2, "cpuQuota": 1.0, "memoryMiB": 2048},
            {"id": "vm-1", "vcpu": 2, "cpuQuota": 1.0, "memoryMiB": 2048},
            {"id": "vm-2", "vcpu": 2, "cpuQuota": 1.0, "memoryMiB": 4096},
        ],
        "agents": []
    });
    let planned = placement::plan(&spec, &config, &nodes, &pools, &[], None, None, 0).unwrap();
    let decide_vms: Vec<Value> = spec["vms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| json!({"id": v["id"], "vcpu": v["vcpu"], "cpu": v["cpuQuota"], "memoryMiB": v["memoryMiB"].as_i64().unwrap() + 64}))
        .collect();
    let decide_nodes = vec![
        json!({"id": 0, "cpu": 4.0, "cpuTotal": 4, "memoryMiB": 8192, "vms": 16}),
        json!({"id": 1, "cpu": 4.0, "cpuTotal": 4, "memoryMiB": 8192, "vms": 16}),
    ];
    let decision = policy::decide(&decide_vms, 0.0, &decide_nodes).unwrap();
    assert!(decision.fits);
    for node_id in [0i64, 1] {
        let key = (node_id).to_string();
        let consumed = 8192.0 - num_f64(&decision.headroom[&key]["memoryMiB"]);
        let planned_mem = num_f64(&planned["memoryByNode"][&key]);
        assert!((consumed - planned_mem).abs() < 1e-6);
    }
}

#[test]
fn combined_capacity_overcommit_and_oversized_vm_are_rejected() {
    let (nodes, pools) = two_node_topology(4096, 4096);
    let config = layered(json!({"capacity": {"cpu": 8, "memoryMiB": 8192, "vms": 8}, "hostReserveMiB": 0, "vmOverheadMiB": 64}));
    let existing = vec![json!({
        "resources": {"cpu": 2.0, "memoryMiB": 6144, "vms": 2},
        "cpuByNode": {"0": 1.0, "1": 1.0},
        "memoryByNode": {"0": 3072, "1": 3072},
    })];
    let spec = json!({"vms": [{"id": "v", "vcpu": 1, "cpuQuota": 1.0, "memoryMiB": 3072}], "agents": []});
    // Combined projects cannot overcommit RAM -> Capacity requeue.
    assert!(placement::plan(&spec, &config, &nodes, &pools, &existing, None, None, 0)
        .unwrap_err()
        .is(Kind::Capacity));

    // A VM wider than every NUMA worker pool is a hard ControlError, not a capacity wait.
    let wide = json!({"vms": [{"id": "wide", "vcpu": 16, "cpuQuota": 1.0, "memoryMiB": 512}], "agents": []});
    assert!(placement::plan(&wide, &config, &nodes, &pools, &[], None, None, 0)
        .unwrap_err()
        .is(Kind::Control));
}

#[test]
fn live_replay_admits_harness_growth_within_headroom_and_rejects_new_vms() {
    let (nodes, pools) = two_node_topology(4096, 4096);
    let config = layered(json!({"capacity": {"cpu": 8, "memoryMiB": 8192, "vms": 8}, "hostReserveMiB": 0, "vmOverheadMiB": 64}));
    let spec = json!({"vms": [{"id": "v", "vcpu": 1, "cpuQuota": 1.0, "memoryMiB": 512}], "agents": []});
    let mut prev = placement::plan(&spec, &config, &nodes, &pools, &[], None, None, 0).unwrap();
    prev["liveVmIds"] = json!(["v"]);

    // Identical verified live reservation replays even when node available_mib drops to 0.
    let (tight_nodes, _) = two_node_topology(0, 0);
    let replayed = placement::plan(&spec, &config, &tight_nodes, &pools, &[], Some(&prev), None, 0).unwrap();
    assert_eq!(replayed["vms"][0]["id"], json!("v"));

    // Harness-only growth replays VM layout when host headroom covers host floor (2048 MiB) + delta.
    let (delta_nodes, _) = two_node_topology(256, 256);
    let grown = placement::plan(&spec, &config, &delta_nodes, &pools, &[], Some(&prev), Some((2048 + 256) as f64), 128).unwrap();
    assert_eq!(grown["harnessMemoryMiB"], json!(128));

    // Adding a new VM cannot reuse live replay when nodes have no headroom.
    let two_vms = json!({
        "vms": [
            {"id": "v", "vcpu": 1, "cpuQuota": 1.0, "memoryMiB": 512},
            {"id": "w", "vcpu": 1, "cpuQuota": 1.0, "memoryMiB": 512},
        ],
        "agents": []
    });
    assert!(placement::plan(&two_vms, &config, &tight_nodes, &pools, &[], Some(&prev), None, 0)
        .unwrap_err()
        .is(Kind::Capacity));
}

#[test]
fn fat_vm_places_despite_one_swamped_node_and_only_nonreclaimable_pages_count() {
    // One node swamped (128 MiB free), second node has plenty (16 GiB free) -> VM places on node 1.
    let (nodes, pools) = two_node_topology(128, 16384);
    let config = layered(json!({"capacity": {"cpu": 8, "memoryMiB": 16384, "vms": 8}, "hostReserveMiB": 0, "vmOverheadMiB": 64}));
    let spec = json!({"vms": [{"id": "fat", "vcpu": 2, "cpuQuota": 1.0, "memoryMiB": 4096}], "agents": []});
    let placed = placement::plan(&spec, &config, &nodes, &pools, &[], None, None, 0).unwrap();
    assert_eq!(placed["vms"][0]["memoryNodes"], json!([1]));

    // Only nonreclaimable resident pages (anon + shmem + unevictable, not clean file cache) are counted.
    let root = tempfile::tempdir().unwrap();
    let mib: i64 = 1024 * 1024;
    std::fs::write(
        root.path().join("memory.numa_stat"),
        format!(
            "anon N0={} N1={}\nfile N0={} N1={}\nshmem N0={} N1=0\n",
            100 * mib,
            50 * mib,
            5000 * mib,
            5000 * mib,
            28 * mib,
        ),
    )
    .unwrap();
    let res = placement::resident_by_node(root.path()).unwrap();
    assert_eq!(*res.at(0).unwrap(), 128.0);
    assert_eq!(*res.at(1).unwrap(), 50.0);
}

#[test]
fn pack_validates_fractional_cpu_and_nonfinite_inputs() {
    let mut node = json!({"id":0,"cpu":2,"cpuTotal":4,"memoryMiB":1024,"vms":4});
    let mut vm = json!({"id":"v","cpu":0.001,"vcpu":1,"memoryMiB":1});
    let place = |vm: &Value, node: &Value| resources::policy::decide(std::slice::from_ref(vm), 0.0, std::slice::from_ref(node));
    let decision = place(&vm, &node).unwrap();
    assert!(decision.fits);
    assert_eq!(decision.headroom["0"]["cpu"], 1.99);
    for bad in [-1.0, 0.0, f64::NAN, f64::INFINITY, 101.0, 1e20] {
        vm["cpu"] = json!(bad);
        assert!(!place(&vm, &node).unwrap().fits);
    }
    vm["cpu"] = json!(1);
    vm["memoryMiB"] = json!(f64::NAN);
    assert_eq!(place(&vm, &node).unwrap_err().kind, Kind::Invalid);
    node["cpuTotal"] = serde_json::from_str("1e400").unwrap();
    assert_eq!(resources::policy::decide(&[], 0.0, &[node]).unwrap_err().kind, Kind::Invalid);
}

#[test]
fn placement_errors_follow_the_first_relevant_field() {
    use resources::policy::decide;
    let node = json!({"id":0,"cpu":4,"memoryMiB":4096,"vms":4});
    let wide = json!({"id":"v1","cpu":1,"vcpu":64,"memoryMiB":"bad"});
    let d = decide(&[wide, json!({})], 0.0, std::slice::from_ref(&node)).unwrap();
    assert!(!d.fits);
    assert_eq!(d.reason.as_deref(), Some("VM v1 does not fit a worker NUMA CPU pool"));
    let mut node = node;
    node["cpuTotal"] = json!("bad");
    assert_eq!(decide(&[], 0.5, &[node]).unwrap_err().message, "harness reservation must be a whole number of MiB");
    let (nodes, pools) = two_node_topology(4096, 4096);
    let cfg = layered(json!({"capacity":{"cpu":8,"memoryMiB":8192,"vms":8}}));
    let spec = json!({"vms":[{"id":"v1","vcpu":999,"cpuQuota":1,"memoryMiB":512}],"agents":[]});
    let prev = json!({"vms":[{"id":"v1","cpuNode":0}],"resources":{"memoryMiB":512}});
    let err = placement::plan(&spec, &cfg, &nodes, &pools, &[], Some(&prev), None, 0).unwrap_err();
    assert_eq!(err.kind, Kind::Control);
    assert_eq!(err.message, "VM v1 does not fit a worker NUMA CPU pool");
}

#[test]
fn headroom_checks_first_node_before_later_residency() {
    let (mut nodes, pools) = two_node_topology(4096, 4096);
    nodes[0]["available_mib"] = json!("bad");
    let cfg = layered(json!({"capacity":{"cpu":8,"memoryMiB":8192,"vms":8}}));
    let spec = json!({"vms":[],"agents":[]});
    let others = [json!({"resources":{"cpu":0,"memoryMiB":0,"vms":0},"residentByNode":{"1":"bad"}})];
    let error = placement::plan(&spec, &cfg, &nodes, &pools, &others, None, None, 0).unwrap_err();
    assert_eq!(error.message, "available_mib must be a number");
}

#[test]
fn empty_topology_still_checks_allocated_vm_bursts() {
    let (_, pools) = two_node_topology(4096, 4096);
    let cfg = layered(json!({"capacity":{"cpu":8,"memoryMiB":8192,"vms":8}}));
    let other = json!({"resources":{"cpu":0,"memoryMiB":0,"vms":0},"vms":["bad"]});
    let error = placement::plan(&json!({"vms":[],"agents":[]}), &cfg, &[], &pools, &[other], None, None, 0).unwrap_err();
    assert_eq!(error.message, "expected an object");
}
