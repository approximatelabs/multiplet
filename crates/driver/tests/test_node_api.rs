//! Host driver `stored_shape_warnings` tests.
//! name, and `make_private` used to lay out a private volume for the files endpoints.

mod common;

use common::*;
use driver::driver::stored_shape_warnings;
use driver::doc::Value;

/// "A guarantee must hold the guest kernel's overhead for its ceiling: create refuses
/// 512 MiB under 32 GiB. A fleet stored before the rule still extends, changes priority,
/// stops and resumes; its start logs the shape (driver.stored_shape_warnings)."
///
/// Verify that a stored fleet spec produces the expected single-line shape warning.
#[test]
fn test_the_memory_shape_rule_holds_at_create_and_never_blocks_a_stored_fleet() {

    let world = World::new();
    let rec = &world.rec;
    // What the shape rule says of a 512 MiB guarantee under a 2048 MiB ceiling.
    let problem = "VM memoryMiB 512 is too small for its memoryLimitMiB 2048: a VM that bursts guarantees at least 576 MiB (512 plus 32 MiB per GiB of ceiling: the guest kernel's overhead for its ceiling comes out of the guarantee); raise memoryMiB or lower memoryLimitMiB";
    let stored = json(
        r#"{"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"labels": {}, "name": "01a1eb4c-4f73-7222-b664-a43074b5911a"},
            "spec": {"agents": [{"id": "agent-0000", "vm": "worker-0000"}, {"id": "agent-0001", "vm": "worker-0001"}],
                     "command": "Read the shared task files, collaborate, and leave your results in /shared/results.",
                     "images": {"worker": {"base": "golden", "setup": {"asset": "4e308c7313a6bd8b95e7e9314507e187cb9f052100d909b16c2f4ee840ab1ecf"}}},
                     "lifetime": {"finish": "cold", "seconds": 3600, "warnings": []}, "model": {"profile": "default"}, "priority": 0, "state": "running",
                     "vms": [{"id": "worker-0000", "image": "worker", "memoryMiB": 512, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1, "memoryLimitMiB": 2048},
                             {"id": "worker-0001", "image": "worker", "memoryMiB": 512, "network": {"capture": "connections", "captureContent": false, "internet": false}, "vcpu": 1, "memoryLimitMiB": 2048}],
                     "volumes": {"shared": {"archive": true, "mount": "/shared", "readOnly": false, "scope": "fleet"}}}}"#,
    );
    let lines = stored_shape_warnings(&world.deps(), "u", &serde_json::from_value(stored).unwrap()).unwrap();
    assert_eq!(lines.len(), 1); // one line per shape, not per VM
    assert!(lines[0].contains("memoryMiB 512 is too small for its memoryLimitMiB 2048"));
    assert!(lines[0].contains("started as stored"));
    // The line logged, to the byte, and logged once.
    assert_eq!(lines[0], format!("fleet u: 2 VM(s) (worker-0000...): {problem} (stored before this rule: started as stored; a resize is held to it)"));
    assert_eq!(rec.calls_of("stderr"), vec![Value::String(lines[0].clone())]);
}
