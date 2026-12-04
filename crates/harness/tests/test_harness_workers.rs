//! The harness worker pool follows the CPUs the harness may use.
mod common;

use harness::doc::NodeConfig;
use harness::harness::{default_workers, start_cpus};
use serde_json::{json, Value};

fn contract(inference: Vec<i64>, control: Vec<i64>, harness: Vec<i64>, worker: Vec<i64>) -> Value {
    json!({"version": 1, "inferenceCpus": inference, "controlCpus": control, "harnessCpus": harness, "workerCpus": worker})
}

fn work() -> Value {
    contract((0..32).collect(), (32..34).collect(), (34..44).collect(), (44..192).collect())
}

fn gpu_node() -> Value {
    contract(
        (0..8).collect(),
        (8..10).collect(),
        (10..16).collect(),
        (16..64).collect(),
    )
}

fn with_contract(contract: Value) -> NodeConfig {
    NodeConfig { resource_contract: Some(contract), ..NodeConfig::default() }
}

#[test]
fn test_follows_the_cpus_the_harness_may_use() {
    let empty = NodeConfig::default();
    assert_eq!(default_workers(513, &empty, Some((34..192).len())).unwrap(), 158);
    assert_eq!(default_workers(1219, &empty, Some((0..400).len())).unwrap(), 256);
}

#[test]
fn test_the_start_burst_on_a_contract_host() {
    let cpus = start_cpus(&with_contract(work()), Some(1)).unwrap().unwrap();
    assert_eq!(default_workers(513, &NodeConfig::default(), Some(cpus.len())).unwrap(), 158);
    let cpus = start_cpus(&with_contract(gpu_node()), Some(1)).unwrap().unwrap();
    assert_eq!(default_workers(128, &NodeConfig::default(), Some(cpus.len())).unwrap(), 54);
}

#[test]
fn test_without_a_contract_follows_this_process_affinity_outside_inference() {
    assert!(start_cpus(&NodeConfig::default(), None).unwrap().is_none());
    // This thread may run on CPU 0 only: a small host keeps the old floor.
    std::thread::spawn(|| {
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        unsafe { libc::CPU_SET(0, &mut set) };
        assert_eq!(unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) }, 0);
        assert_eq!(default_workers(513, &NodeConfig::default(), None).unwrap(), 32);
        // Every CPU it may use is an inference CPU: still the floor.
        let pinned = NodeConfig { inference_cpus: vec![0], ..NodeConfig::default() };
        assert_eq!(default_workers(513, &pinned, None).unwrap(), 32);
    }).join().unwrap();
}

#[test]
fn test_never_more_than_agents() {
    assert_eq!(default_workers(5, &NodeConfig::default(), Some((0..512).len())).unwrap(), 5);
}

#[test]
fn test_small_hosts_keep_the_old_floor() {
    assert_eq!(default_workers(100, &NodeConfig::default(), Some((0..8).len())).unwrap(), 32);
}
