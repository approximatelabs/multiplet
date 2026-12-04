//! VM vCPU derivation and sizing invariants.

use multiplet_spec::fleet;
use serde_json::json;
use resources::vms::model::VmSpec;
use resources::vms::peers::{default_vcpu, vcpu_of};

fn spec(fields: serde_json::Value) -> VmSpec {
    let mut vm = json!({"id": "vm-0", "memoryMiB": 512});
    for (key, value) in fields.as_object().unwrap() {
        vm[key] = value.clone();
    }
    serde_json::from_value(vm).unwrap()
}

#[test]
fn test_vcpu_omitted_derives_default() {
    let cases = [
        (json!({"cpuQuota": 0.25}), 1, json!(0.25)),
        (json!({"cpuLimit": 4}), 4, json!(4)),
        (json!({"cpuQuota": 1, "cpuLimit": 4}), 4, json!(1)),
        (json!({"cpuQuota": 2.5}), 3, json!(2.5)),
        (json!({}), 1, json!(1)),
    ];
    for (fields, expected_vcpu, expected_quota) in cases {
        let vm = spec(fields.clone());
        assert_eq!(default_vcpu(&vm), Some(expected_vcpu));
        assert_eq!(vcpu_of(&vm), expected_vcpu);

        let mut document = json!({"id": "vm-0", "image": "worker", "memoryMiB": 512});
        for (key, value) in fields.as_object().unwrap() {
            document[key] = value.clone();
        }
        let doc_json = json!({
            "apiVersion": "fleet/v1alpha1",
            "kind": "Fleet",
            "metadata": {"name": "vcpu-test"},
            "spec": {
                "command": "test",
                "images": {"worker": {"base": "golden"}},
                "vms": [document],
                "agents": [{"id": "a", "vm": "vm-0"}]
            }
        });
        let normalized = fleet::normalize(&doc_json, true).unwrap();
        let actual = normalized["spec"]["vms"][0].clone();
        let quota = fleet::quota_of(&actual);
        assert_eq!(actual["vcpu"], expected_vcpu);
        assert!(actual.get("cpu").is_none());
        assert_eq!(quota, expected_quota);
    }
}

#[test]
#[ignore = "waits for the controller crate to provide the Rust reflink_payload build VM producer"]
fn test_build_sizing_uses_vcpu() {
    let build_vm = spec(json!({"vcpu": 8, "cpuQuota": 4, "memoryMiB": 32768}));
    assert_eq!(vcpu_of(&build_vm), 8);
    assert!(build_vm.rest.get("cpu").is_none());
    assert_eq!(vcpu_of(&spec(json!({"vcpu": 8, "cpuQuota": 4}))), 8);
}
