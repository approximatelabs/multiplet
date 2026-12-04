//! The reclaimer starting before any node process after an upgrade imports the node's
//! platform.json (run_while's multiplet_config::start_file) and defends its floor, not
//! the product default.
#[test]
fn the_reclaimer_started_first_defends_the_platform_floor() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("platform.json");
    let platform = format!(r#"{{"controlRoot": "{}", "hostReserveMiB": 131072,
        "memoryReclaim": {{"enabled": true, "floorMiB": 65536, "hysteresisMiB": 16384, "maxTier": 3}}}}"#,
        dir.path().join("control").display());
    std::fs::write(&file, platform).unwrap();
    multiplet_config::start_file(&file, "memreclaim").unwrap();
    assert_eq!(driver::memreclaim::views::host_floor_mib(), 65536);
    let settings = driver::memreclaim::views::settings().unwrap();
    assert_eq!(format!("{:?}", settings.hysteresis_mib), format!("{:?}", 16384.0));
    assert_eq!(multiplet_config::get().resources.host_reserve_mib, 131072);
}
