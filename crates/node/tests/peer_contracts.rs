use driver::{
    dispatch::dispatch,
    seam::{Deps, Recorder},
};
use serde_json::{json, Value};
use std::path::Path;
use driver::doc::DocExt as _;

fn driver_case(request: &Value, nft: Option<&str>) -> driver::errors::Result<Value> {
    let rec = Recorder::new();
    rec.returns("find_executable", serde_json::json!(nft));
    rec.returns("storage_health.status", Value::dict());
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("config.json");
    std::fs::write(
        &file,
        json!({"hostRoot": tmp.path(), "controlRoot": tmp.path(), "models": {}}).to_string(),
    )
    .unwrap();
    dispatch(
        &request,
        &file,
        Path::new("/bin/true"),
        &Deps::recorded(&rec),
    )
}

fn capabilities(nft: Option<&str>) -> Value {
    let result = driver_case(
        &json!({"protocol": "fleet-driver/v1alpha1", "operation": "capabilities"}),
        nft,
    )
    .unwrap();
    result.clone()
}

#[test]
fn test_capabilities_request_and_peer_policy_gating() {
    let public = node::handlers::PUBLIC_CAPABILITIES;
    for name in [
        "peer_policy",
        "egress_allowlist",
        "upload_limit",
        "capture_per_vm",
    ] {
        assert!(public.contains(&name), "missing public capability {name}");
    }

    let with_nft = capabilities(Some("/usr/sbin/nft"));
    let caps_on = with_nft["capabilities"].as_array().unwrap();
    assert!(caps_on.contains(&json!("cold_stop")));
    assert!(caps_on.contains(&json!("peer_policy")));
    assert!(caps_on.contains(&json!("egress_allowlist")));

    let without_nft = capabilities(None);
    let caps_off = without_nft["capabilities"].as_array().unwrap();
    assert!(!caps_off.contains(&json!("peer_policy")));
    assert!(caps_off.contains(&json!("egress_allowlist")));
}

