use nodecore::model_grants as g;
use serde_json::{json, Value};
use std::{fs, path::Path};

const URL: &str = "http://127.0.0.1:1";

fn grant(url: &str, seq: i64, admission: i64, cache_share: f64, issued_at: f64) -> Value {
    json!({"server": "gpu-node", "url": url, "admission": admission, "cacheShare": cache_share,
           "floor": {"admission": 128, "cacheShare": 0.05}, "total": {"admission": 2560, "cacheShare": 1.0},
           "seq": seq, "issued_at": issued_at, "hold_s": 120.0, "half_life_s": 60.0})
}

/// The lease in force for `url` at `now`, as the admission daemon reads it.
fn current(root: &Path, url: &str, now: f64) -> Option<Value> {
    let url = url.trim_end_matches('/');
    g::read_all(root).unwrap().get(url).map(|grant| multiplet_spec::grants::effective(grant, now).unwrap())
}

#[test]
fn a_grant_is_kept_in_order_and_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    g::accept(root, &[grant(&format!("{URL}/"), 5, 1000, 0.4, 1000.0)], None, 1000.0).unwrap();
    let cur = current(root, "http://127.0.0.1:1/", 1000.0).unwrap();
    assert_eq!((cur["seq"].as_i64(), cur["admission"].as_i64()), (Some(5), Some(1000)));

    // An older seq is ignored; a newer one replaces.
    g::accept(root, &[grant(URL, 4, 400, 0.4, 1000.0)], None, 1000.0).unwrap();
    assert_eq!(current(root, URL, 1000.0).unwrap()["seq"].as_i64(), Some(5));
    g::accept(root, &[grant(URL, 6, 400, 0.4, 1000.0)], None, 1000.0).unwrap();
    let cur = current(root, URL, 1000.0).unwrap();
    assert_eq!((cur["seq"].as_i64(), cur["admission"].as_i64()), (Some(6), Some(400)));
    assert!(current(root, "http://other:1", 1000.0).is_none());

    // Invalid grants are refused and leave the stored grant as it was:
    // admission > total, floor > granted, non-http URL, unknown key, unmanaged endpoint.
    let mut extra = grant(URL, 7, 1000, 0.4, 1000.0);
    extra["extra"] = 1.into();
    for bad in [grant(URL, 7, 3000, 0.4, 1000.0), grant(URL, 7, 10, 0.4, 1000.0), grant("file:///etc", 7, 1000, 0.4, 1000.0), extra] {
        assert_eq!(g::accept(root, &[bad], None, 1000.0).unwrap_err().kind, kernel::Kind::Invalid);
    }
    let err = g::accept(root, &[grant("http://10.0.0.1:2", 9, 1000, 0.4, 1000.0)], Some(&[URL.into()]), 1000.0).unwrap_err();
    assert_eq!(err.kind, kernel::Kind::Invalid);
    assert_eq!(current(root, URL, 1000.0).unwrap()["seq"].as_i64(), Some(6));
}

#[test]
fn the_lease_holds_then_decays_to_its_floor() {
    let tmp = tempfile::tempdir().unwrap();
    g::accept(tmp.path(), &[grant(URL, 1, 2432, 0.95, 1000.0)], None, 1000.0).unwrap();
    for (now, state, admission) in [(1119.0, "granted", 2432), (1180.0, "decaying", 1280), (1900.0, "floor", 128)] {
        let lease = current(tmp.path(), URL, now).unwrap();
        assert_eq!((lease["state"].as_str(), lease["admission"].as_i64()), (Some(state), Some(admission)), "{now}");
    }
}

#[test]
fn a_late_delivery_is_not_held_longer_than_the_control_plane_assumes() {
    let tmp = tempfile::tempdir().unwrap();
    let stored = g::accept(tmp.path(), &[grant(URL, 1, 2000, 0.4, 940.0)], None, 1000.0).unwrap();
    assert_eq!(stored[URL]["received_at"].as_f64(), Some(940.0 + multiplet_spec::grants::SKEW_S));
}

#[test]
fn root_does_not_follow_a_link_to_read_grants() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(g::FILE);
    g::accept(dir.path(), &[grant(URL, 5, 1000, 0.4, 1000.0)], None, 1000.0).unwrap();
    let target = dir.path().join("elsewhere.json");
    fs::rename(&file, &target).unwrap();
    std::os::unix::fs::symlink(target, file).unwrap();
    assert!(g::read_all(dir.path()).unwrap().is_empty());
}
