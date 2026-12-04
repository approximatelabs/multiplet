//! Cgroup arithmetic: the fleet's memory nodes, the budget, NFS limits and OOM scores.
//! The tree itself is written on real hosts and checked by the acceptance runs.
#[path = "vms_common/mod.rs"] mod common;
use common::{class_of, platform_of};
use serde_json::json;
use resources::vms::cgroups::*;
use resources::vms::peers::Profile;

#[test]
fn test_vm_mems_are_a_subset_of_their_fleet() {
    let plan = json!({"workerCpus":[4,5,6,7],"harnessMemoryNodes":[0,1,2,4,5,6,7],"resources":{"memoryMiB":4096},"vms":[{"id":"a","memoryNodes":[3],"allowedMemoryNodes":[0,1,2,3,4,5,6,7]},{"id":"b","memoryNodes":[5]}]});
    let placement: Placement = serde_json::from_value(plan).unwrap();
    let fleet = fleet_memory_nodes(&placement);
    for vm in &placement.vms {
        let nodes = if vm.allowed_memory_nodes.is_empty() {
            &vm.memory_nodes
        } else {
            &vm.allowed_memory_nodes
        };
        for node in nodes {
            assert!(fleet.contains(node));
        }
    }
    assert!(fleet.contains(&3));
}
#[test]
fn test_budget_defaults_to_pool_plus_host_reserve() {
    let base = json!({
        "capacity": {"cpu": 4, "memoryMiB": 65536, "vms": 100},
        "hostReserveMiB": 8192
    });
    multiplet_config::set_thread(multiplet_config::from_platform(&base).0);
    assert_eq!(budget_mib(&platform_of(&base)).unwrap(), Some(73728));
    let mut explicit = base.clone();
    explicit["multipletMemoryMiB"] = json!(70000);
    assert_eq!(budget_mib(&platform_of(&explicit)).unwrap(), Some(70000));
    assert!(budget_mib(&platform_of(&json!({"hostRoot": "/x"}))).unwrap().is_none());
    let mut low = base;
    low["multipletMemoryMiB"] = json!(69631);
    let err = budget_mib(&platform_of(&low)).unwrap_err();
    assert_eq!(class_of(&err), "ControlError");
    assert!(err.message.contains("below capacity.memoryMiB"));
}

#[test]
fn test_oom_score_ordering() {
    assert!(OOM_SCORE_HARNESS < OOM_SCORE_VM && OOM_SCORE_VM < OOM_SCORE_VM_BURSTING);
    set_oom_score(i32::MAX as i64, OOM_SCORE_VM);
}

#[test]
fn test_nfs_servers_and_the_daemon_share_a_reserve_split_and_a_cpu_quota() {
    assert_eq!(reserve_limits_mib(132096), (16512, 33024));
    let harness = Profile { enabled: true, harness_cpus: vec![2, 3] };
    assert_eq!(nfs_cpu_quota_us(&harness), 2 * CPU_PERIOD_US);
}
