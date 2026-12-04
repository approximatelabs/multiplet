//! Guards for exact physical RAM headroom, harness headroom, and enforcement error cause preservation.

use resources::{enforce, placement, Kind};
use serde_json::json;
use std::fs;

#[test]
fn physical_ram_shortfall_and_harness_headroom_are_enforced_exactly() {
    let big = 1i64 << 53;
    let mut node_map = serde_json::Map::new();
    node_map.insert("0".to_string(), json!([0, 1]));
    let pools = json!({"nodes": node_map, "workers": [0, 1], "inference": []});
    let nodes = vec![json!({"id": 0, "cpus": [0, 1], "available_mib": 2 * big})];
    let err = placement::plan(
        &json!({"agents": [], "vms": []}),
        &json!({"capacity": {"cpu": 4, "memoryMiB": 2 * big, "vms": 4}, "memoryReclaim": {"floorMiB": 0}}),
        &nodes,
        &pools,
        &[],
        None,
        Some(big as f64),
        (big + 1).into(),
    )
    .unwrap_err();
    assert!(err.is(Kind::Capacity));
    assert!(err.message.contains("host RAM headroom insufficient"));

}

#[test]
fn enforcement_write_error_preserves_underlying_os_cause() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.max");
    fs::create_dir(&path).unwrap();
    let err = enforce::write_verified(&path, "0").unwrap_err();
    assert!(err.is(Kind::Unavailable));
    let cause = std::error::Error::source(&err)
        .and_then(|s| s.downcast_ref::<resources::Error>())
        .expect("underlying OS error cause");
    assert_eq!(cause.errno, Some(libc::EISDIR));
}
