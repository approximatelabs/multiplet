//! Native durability, symlink canonicalization, and atomic persistence guards.

mod common;

#[test]
fn corrupt_cache_falls_back_to_log_replay() {
    use multiplet_meter::effects::fold::Folder;
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("log");
    std::fs::write(&log, []).unwrap();
    let cache = tmp.path().join("cache");

    // Malformed / non-JSON cache falls back cleanly to seq 0.
    std::fs::write(&cache, "{corrupt").unwrap();
    let p = Folder::new(&log, Some(&cache)).unwrap().catch_up().unwrap();
    assert_eq!(p.snapshot().seq, 0.into());

    // Valid cache restores its seq when log is empty.
    std::fs::write(&cache, r#"{"offset":0,"seq":7}"#).unwrap();
    let p = Folder::new(&log, Some(&cache)).unwrap().catch_up().unwrap();
    assert_eq!(p.snapshot().seq, 7.into());
}

#[test]
fn atomic_json_preserves_existing_file_on_serialization_error() {
    use multiplet_kernel::fs::atomic_json;
    // A map whose keys are not text has no JSON form.
    let floats: std::collections::BTreeMap<(i32, i32), i32> = [((1, 2), 3)].into();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("state");
    std::fs::write(&path, "before").unwrap();
    assert!(atomic_json(&path, &floats).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
}
