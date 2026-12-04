//! Fleet secrets on disk: a secret goes with its fleet's run data, and an unclaimed one
//! (its fleet never created) after an hour.
use nodecore::fleet_secrets as secrets;
use std::{
    fs,
    time::{Duration, SystemTime},
};

#[test]
fn test_secrets_go_with_the_fleets_run_data_and_unclaimed_ones_after_an_hour() {
    let root = tempfile::tempdir().unwrap();
    let names = ["live", "released", "unclaimed"];
    let now = 36000;
    let mtime = |name: &str, t: u64| {
        let path = secrets::directory(root.path(), name);
        fs::File::open(path)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(t)),
            )
            .unwrap();
    };
    for name in names {
        secrets::put(root.path(), name, "k", "example").unwrap();
        mtime(name, now);
    }
    let exists = |n: &str| {
        secrets::path(root.path(), n, "k").is_file()
    };

    // Fresh unclaimed secrets stay before controller.unclaimed_secret_keep_s
    secrets::prune(root.path(), &|f| Ok(f == "live"), now as f64).unwrap();
    assert_eq!(names.map(exists), [true, true, true]);

    // Aged secrets for non-live fleets are pruned while live fleet's secret stays
    for name in ["live", "released"] {
        mtime(name, now - multiplet_config::get().controller.unclaimed_secret_keep_s as u64 - 5);
    }
    secrets::prune(root.path(), &|f| Ok(f == "live"), now as f64).unwrap();
    assert_eq!(names.map(exists), [true, false, true]);
    assert!(!secrets::directory(root.path(), "released").exists());
}

