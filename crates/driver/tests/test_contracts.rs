//! The host contract at the host's entry: a malformed request is refused by dispatch
//! with a ContractError naming its field (never a late MissingKey deep in the driver),
//! before anything is asked of the modules below or any job is made. The placement plan
//! keeps its own check.

mod common;

use common::group_d::*;
use common::*;
use driver::dispatch::dispatch;
use driver::driver::validate_allocation;
use driver::doc::{self, Value, DocExt as _};
use std::path::Path;

/// `<root>/config.json`: `{"hostRoot": <root>/host, "controlRoot": <root>/control}`.
fn config_path(world: &World) -> std::path::PathBuf {
    let root = world.root();
    let path = root.join("config.json");
    put_json(&path, &dict(vec![("hostRoot", Value::String(s(&root.join("host")))), ("controlRoot", Value::String(s(&root.join("control"))))]));
    path
}

/// Dispatch refuses `request` as a contract violation naming `field`, asking nothing and
/// making no job.
fn refused(request: Value, field: &str) {
    let world = World::new();
    let config_path = config_path(&world);
    let error = dispatch(&request, &config_path, Path::new("/bin/true"), &world.deps()).unwrap_err();
    assert_eq!(error.class, "ContractError", "{}", error.repr());
    assert!(error.to_string().contains(field), "{error}");
    assert_eq!(world.rec.calls().len(), 0);
    assert!(!world.root().join("host/jobs").exists());
}

#[test]
fn test_missing_field_is_rejected_with_clear_error() {
    refused(without(&sample_request(vec![]), "fleet_uid"), "fleet_uid");
}

#[test]
fn test_wrong_type_is_rejected() {
    refused(sample_request(vec![("payload", strs(&["not", "a", "dict"]))]), "payload");
}

#[test]
fn test_spec_must_wrap_normalized_spec() {
    refused(sample_request(vec![("spec", json(r#"{"vms": []}"#))]), "spec");
}

#[test]
fn test_malformed_lifecycle_request_rejected() {
    refused(without(&sample_request(vec![("operation", serde_json::json!("start"))]), "spec"), "spec");
}

#[test]
fn test_invalid_generation_is_rejected() {
    refused(sample_request(vec![("generation", Value::int(0))]), "generation");
}

// ---- PlanContract

#[test]
fn test_round_trip() {
    let plan = json(r#"{"resources": {"memoryMiB": 1024}, "cpuByNode": {"0": 4}, "memoryByNode": {"0": 1024}, "vms": [{"id": "vm-0", "cpuQuota": 2}], "scheduledAt": 5.0}"#);
    let before = doc::encode(&plan).unwrap();
    validate_allocation(&serde_json::from_value(plan.clone()).unwrap()).unwrap();

    assert_eq!(doc::encode(&plan).unwrap(), before);
}

#[test]
fn test_missing_field_rejected() {
    let error = validate_allocation(&serde_json::from_str(r#"{"resources": {}, "vms": []}"#).unwrap()).unwrap_err();
    assert_eq!(error.class, "ContractError");
    assert!(error.to_string().contains("cpuByNode"), "{error}");
}

#[test]
fn test_capabilities_request_still_works() {
    let world = World::new();
    let config_path = config_path(&world);
    // What the modules below answer for this platform file.
    capabilities_node(&world.rec);
    let request = dict(vec![("protocol", serde_json::json!(driver::driver::PROTOCOL)), ("operation", serde_json::json!("capabilities"))]);
    let result = dispatch(&request, &config_path, Path::new("/bin/true"), &world.deps()).unwrap();
    assert!(result.item("capabilities").unwrap().as_list().unwrap().contains(&serde_json::json!("cold_stop")));
}
