//! Native Rust guards for CPU rounding, NUMA packing, queue protection, and placement math.

use resources::model::{self, Profile};
use resources::{placement, policy, Kind};
use serde_json::{json, Value};

#[test]
fn cpu_units_weight_and_limits_enforce_bounds() {
    assert_eq!(model::cpu_units("0.5").unwrap(), 50);
    assert_eq!(model::cpu_weight(&json!(0.015)).unwrap() as f64 / 100.0, 0.02);
    assert_eq!(model::cpu_weight(&json!(1.0)).unwrap(), 100);
    assert!(model::vm_limit(0, 1.0).is_err());
    assert!(model::vm_limit(1, f64::NAN).is_err());
    assert!(model::vm_limit(1, f64::INFINITY).is_err());
    assert_eq!(model::cpu_total(["0.25", "0.75"].map(model::cpu_units)).unwrap(), 100);
    assert_eq!(model::vm_limit(model::cpu_units("0.5").unwrap(), 1.5).unwrap(), (1.5));
    assert!(model::vm_limit(model::cpu_units("2.0").unwrap(), 1.0)
        .unwrap_err()
        .is(Kind::Control));
}

#[test]
fn policy_pack_places_every_vm() {
    let nodes = [0, 1].map(|id| json!({"id":id,"cpu":4,"memoryMiB":4096,"vms":4}));
    let vms = ["vm-0", "vm-1"].map(|id| json!({"id":id,"vcpu":2,"cpu":2,"memoryMiB":2048}));
    let decision = policy::decide(&vms, 512.0, &nodes).unwrap();
    assert!(decision.fits);
    assert_eq!(decision.headroom["0"]["vms"], 3);
    assert_eq!(decision.headroom["1"]["vms"], 3);
}

#[test]
fn placement_topology_and_cpu_pools_parse_sysfs_and_reserve_inference() {
    let d = tempfile::tempdir().unwrap();
    let sys = d.path().join("sys");
    for (node, cpus, mem_kb) in [(0, "0-3", 8 * 1024 * 1024), (1, "4-7", 8 * 1024 * 1024)] {
        let dir = sys.join(format!("node{node}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cpulist"), format!("{cpus}\n")).unwrap();
        std::fs::write(
            dir.join("meminfo"),
            format!("Node {node} MemTotal: {mem_kb} kB\nNode {node} MemFree: {mem_kb} kB\n"),
        )
        .unwrap();
    }
    let effective = d.path().join("cpuset.cpus.effective");
    std::fs::write(&effective, "0-7\n").unwrap();
    let topo = placement::topology(&sys, &effective).unwrap();
    assert_eq!(topo.len(), 2);

    let cpu_sys = d.path().join("cpu");
    for i in 0..8 {
        let t = cpu_sys.join(format!("cpu{i}/topology"));
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join("thread_siblings_list"), format!("{i}\n")).unwrap();
    }
    let pools = placement::cpu_pools(&topo, 1, &cpu_sys).unwrap();
    // 1 inference CPU reserved per NUMA node (2 nodes -> 2 inference, 6 workers).
    assert_eq!(pools["inference"].as_array().unwrap().len(), 2);
    assert_eq!(pools["workers"].as_array().unwrap().len(), 6);

    let profile = Profile::from_config(&json!({
        "resourceContract": {"version": 1, "controlCpus": [0], "harnessCpus": [1], "workerCpus": [2, 3, 4, 5, 6, 7]}
    }))
    .unwrap();
    let assigned = profile.pools(&topo).unwrap();
    assert_eq!(assigned["workers"], json!([2, 3, 4, 5, 6, 7]));
    assert!(serde_json::to_string(&Value::Object(placement::demand(
        &json!({"vms": [{"id": "v", "vcpu": 1, "memoryMiB": 512}], "agents": []}),
        &json!({"vmOverheadMiB": 64})
    ).unwrap())).is_ok());
}
