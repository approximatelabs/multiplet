//! What `/healthz` reports about the config store (`multiplet_config::problems`): a value
//! the last import refused, until the store sets that key; a conflict the store won is not one.
//! Its own test binary: `bind` is process-wide.
use multiplet_config::store::Store;
use serde_json::json;

#[test]
fn store_wins_conflicts_are_not_problems() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    store.set(&[("reclaim.floor_mib", json!(65536))], "alice", "").unwrap();
    let platform = json!({"memoryReclaim": {"floorMiB": 32768, "statsIntervalS": 99}});
    let report = store.import(&platform, "platform.json", false).unwrap();
    assert_eq!(report.conflicts.len(), 1);

    // The conflict is reported alongside a real refusal in a pre-upgrade import.
    let legacy = json!({
        "source": report.source, "imported": [], "errors": report.messages().collect::<Vec<_>>(),
        "refused": ["reclaim.stats_interval_s"]
    });
    std::fs::write(dir.path().join("import.json"), legacy.to_string()).unwrap();
    multiplet_config::bind(dir.path(), None);
    let problems = multiplet_config::problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("reclaim.stats_interval_s"), "{problems:?}");

    store.set(&[("reclaim.stats_interval_s", json!(2))], "alice", "").unwrap();
    assert!(multiplet_config::problems().is_empty());
    store.import(&platform, "platform.json", false).unwrap();
    assert!(multiplet_config::problems().is_empty());
}
