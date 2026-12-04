//! The readers a control plane uses for organization limits, stored specs and storage
//! messages.
use multiplet_spec::{endpoints, fleet, limit_registry, limits, upgrade};
use serde_json::json;

#[test]
fn test_storage_sizes_read_in_decimal_units() {
    assert_eq!(limits::fmt_bytes(0.0), "0 B");
    assert_eq!(limits::fmt_bytes(999.0), "999 B");
    assert_eq!(limits::fmt_bytes(1000.0), "1 kB");
    assert_eq!(limits::fmt_bytes(1_234_567.0), "1.2 MB");
    assert_eq!(limits::fmt_bytes(512e6), "512 MB");
    assert_eq!(limits::fmt_bytes(2e18), "2000 PB");
}

#[test]
fn test_a_fleet_over_its_org_fleet_limits_is_named_by_part() {
    let org = limit_registry::org_limits(&json!({"fleet_cpu": 4, "fleet_vms": 2}));
    let demand = json!({"cpu": 6.0, "memory_mib": 4096, "vms": 3});
    assert_eq!(
        limits::reservation_errors(&demand, &org, None),
        [
            "this organization may reserve at most 4 reserved CPU cores per fleet; this fleet needs 6 (limit fleet_cpu; an operator can raise it)",
            "this organization may reserve at most 2 VMs per fleet; this fleet needs 3 (limit fleet_vms; an operator can raise it)",
        ]
    );
    // A resize checks only what grows.
    let before = json!({"cpu": 8, "memory_mib": 4096, "vms": 2});
    assert_eq!(limits::reservation_errors(&demand, &org, Some(&before)).len(), 1);
    assert_eq!(
        limit_registry::fleet_reservation(),
        [("cpu", "fleet_cpu"), ("memory_mib", "fleet_memory_mib"), ("vms", "fleet_vms")]
    );
}

#[test]
fn test_org_total_messages_name_each_part_and_write_whole_amounts_plainly() {
    let org = limit_registry::org_limits(&json!({"total_vms": 4, "total_cpu": 4}));
    let others = json!({"fleets": 1, "agents": 0, "vms": 3, "cpu": 2.0, "memory_mib": 0});
    let demand = json!({"vms": 2, "cpu": 3.0, "memory_mib": 0, "agents": 0});
    let errors = limits::total_errors(&demand, &others, &org, None);
    assert!(errors.contains(&"this organization may hold at most 4 VMs across its fleets; its other fleets hold 3 and this fleet needs 2 (limit total_vms; an operator can raise it)".to_string()), "{errors:?}");
    assert!(errors.contains(&"this organization may hold at most 4 reserved CPU cores across its fleets; its other fleets hold 2 and this fleet needs 3 (limit total_cpu; an operator can raise it)".to_string()), "{errors:?}");
}

#[test]
fn org_limits_read_only_the_quantities_being_checked() {
    let org = limit_registry::org_limits(&json!({"total_vms": 2, "fleet_vms": 2}));
    assert_eq!(org["fleet_vms"].to_string(), r#"{"value":2,"source":"org"}"#);
    assert_eq!(org["total_memory_mib"]["source"], "default");
    let need = json!({"vms": 2.5, "cpu": "unknown", "agents": []});
    let others = json!({"vms": -0.25, "fleets": false});
    assert_eq!(limits::total_errors(&need, &others, &org, None), [
        "this organization may hold at most 2 VMs across its fleets; its other fleets hold -0.25 and this fleet needs 2.5 (limit total_vms; an operator can raise it)"
    ]);
    assert_eq!(limits::reservation_errors(&need, &org, None), [
        "this organization may reserve at most 2 VMs per fleet; this fleet needs 2.5 (limit fleet_vms; an operator can raise it)"
    ]);
    assert!(limits::reservation_errors(&need, &org, Some(&json!({"vms": "unknown"}))).is_empty());
}

#[test]
fn test_a_fleets_demand_counts_its_agents() {
    let body = json!({"vms": [{"vcpu": 2, "memoryMiB": 2048}], "agents": [{"id": "a"}, {"id": "b"}]});
    assert_eq!(json!(limits::demand_of(&body)), json!({"cpu": 2, "memory_mib": 2048, "vms": 1, "agents": 2}));
}

#[test]
fn test_a_declared_lifetime_is_whole_positive_seconds() {
    let doc = |seconds| json!({"spec": {"lifetime": {"seconds": seconds}}});
    assert_eq!(limits::spec_lifetime(&doc(json!(90))), Some(90));
    assert_eq!(limits::spec_lifetime(&doc(json!(90.7))), Some(90));
    assert_eq!(limits::spec_lifetime(&doc(json!(0))), None);
    assert_eq!(limits::spec_lifetime(&doc(json!(true))), None);
    assert_eq!(limits::spec_lifetime(&json!({"spec": {}})), None);
}

#[test]
fn test_published_limits_read_as_default_or_node() {
    let rows = limit_registry::table();
    let name = rows.iter().find(|r| !r["default"].is_null()).unwrap()["name"].as_str().unwrap().to_string();
    let default = limit_registry::limit(&name).default.unwrap();
    let sources = limit_registry::sources(&json!({name.clone(): default, "not_a_limit": 1}));
    assert_eq!(sources, json!({name.clone(): "default"}).as_object().unwrap().clone());
    let sources = limit_registry::sources(&json!({name.clone(): default + 1}));
    assert_eq!(sources[&name], "node");
}

#[test]
fn test_volume_readers() {
    let body = json!({"volumes": {"work": {"scope": "vm"}, "shared": {"scope": "fleet"}, "a": {"scope": "vm", "readOnly": true}}});
    assert_eq!(fleet::private_volumes(&body), ["a", "work"]);
    assert_eq!(fleet::burst_of(&json!({"memoryMiB": 1024, "memoryLimitMiB": 4096})), json!(3072));
    assert_eq!(fleet::burst_of(&json!({"memoryMiB": 1024})), json!(0));
    assert!(fleet::is_image_tag(&format!("img-sha256-{}", "a".repeat(64))));
    assert!(!fleet::is_image_tag("img-sha256-abc"));
    assert!(endpoints::is_secret_value("sk-abc_123"));
    assert!(!endpoints::is_secret_value("has space"));
    assert!(!endpoints::is_secret_value(""));
}

#[test]
fn test_a_stored_shared_folder_becomes_a_volume_once() {
    let doc = json!({"apiVersion": "fleet/v1alpha1", "spec": {"shared": {"seed": {"asset": "x"}}}});
    let moved = upgrade::shared_to_volume_document(&doc).unwrap();
    assert_eq!(moved["spec"]["volumes"]["shared"]["seed"], json!({"asset": "x"}));
    assert_eq!(upgrade::tar_seed(&moved["spec"]), Some(&json!({"asset": "x"})));
    assert!(upgrade::without_tar_seed(&moved["spec"])["volumes"]["shared"].get("seed").is_none());
    assert_eq!(upgrade::shared_to_volume_document(&moved), None);
    assert_eq!(upgrade::shared_to_volume_document(&json!({"apiVersion": "fleet/v1", "spec": {"shared": {}}})), None);
}
