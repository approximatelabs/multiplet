//! Node work (image builds and preparation VMs) is never treated as a fleet's run.

use driver::driver::node_work;
use std::path::Path;

#[test]
fn test_builds_and_preparation_vms_are_node_work() {
    let root = "/data/multiplet/control/projects";
    assert!(node_work(Path::new(&format!("{root}/_build-5080"))));
    // Preparation VMs under a build or fleet workspace are node work, never archived as runs.
    assert!(node_work(Path::new(&format!("{root}/_build-5080/preparations/image"))));
    assert!(node_work(Path::new(&format!("{root}/01a19eed-7b3f/preparations/worker"))));
}

#[test]
fn test_fleet_runs_are_not() {
    let root = "/data/multiplet/control/projects";
    assert!(!node_work(Path::new(&format!("{root}/01a19eed-7b3f-73b3-85a4-946b"))));
    assert!(!node_work(Path::new(&format!("{root}/image"))));
}
