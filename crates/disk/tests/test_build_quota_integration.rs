//! Build-bound disk quota through the host (US-09):
//! a standalone build is admitted under `build_limits` from the golden disk,
//! a failure at that bound names the bound and grants cleanup headroom,
//! and a preparation VM does not take a project of its own.
//! The host holds the real quotas over the fake XFS of `common::Node`.

mod common;

use common::{Node, GIB, MIB};
use driver::host::Host;
use driver::seam::{Deps, Recorder};
use multiplet_disk::disk_quota::State;
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A host on `node` (its control and host roots) with `config` added, holding its quotas.
fn setup_host(node: &Node, config: Value) -> Host {
    let rec = Recorder::new();
    rec.quiet("exportfs.settle_all");
    rec.returns("exportfs.settle_all", Value::Null);
    let mut full = json!({"hostRoot": s(&node.root.join("host")), "controlRoot": s(&node.root.join("control"))});
    for (key, value) in config.as_object().cloned().unwrap_or_default() {
        full[key] = value;
    }
    let mut deps = Deps::recorded(&rec);
    deps.quotas = node.quotas.clone();
    Host::new(full, deps).unwrap()
}

/// A sparse 16 GiB golden image with 3 MiB written; its allocated MiB.
fn golden(dir: &Path) -> (std::path::PathBuf, i64) {
    use std::io::Write;
    let golden = dir.join("golden.ext4");
    let mut file = std::fs::File::create(&golden).unwrap();
    file.write_all(&vec![b'x'; (3 * MIB) as usize]).unwrap();
    file.set_len((16 * GIB) as u64).unwrap();
    let allocated = (std::fs::metadata(&golden).unwrap().blocks() * 512).div_ceil(MIB as u64) as i64;
    assert!(allocated < 64);
    (golden, allocated)
}

fn build_request(work: &Path, image: &str) -> Value {
    json!({
        "workspace": s(work),
        "fleet_uid": "build-abc",
        "spec": {"spec": {"images": {"image": serde_json::from_str::<Value>(image).unwrap()}, "vms": []}},
    })
}

/// A test request typed as the host receives it (the fields the host does not read filled in).
fn op(request: &Value) -> driver::hostops::Operation {
    let mut full = json!({"protocol": driver::driver::PROTOCOL, "policy": driver::hostops::POLICY, "operation": "build", "operation_id": "", "payload": {"tags": {}, "build": []}, "spec": {"spec": {}}});
    full.as_object_mut().unwrap().extend(request.as_object().unwrap().clone());
    serde_json::from_value(full).unwrap()
}

fn project(record: &Value) -> i64 {
    record["project"].to_string().parse::<f64>().unwrap() as i64
}

#[test]
fn standalone_build_is_admitted_under_real_build_limits() {
    let node = Node::settings(json!({"buildMiB": 2048}));
    let (golden, allocated) = golden(&node.root);
    let host = setup_host(&node, json!({"goldenImage": s(&golden)}));
    let work = node.work("_build-abc");
    let bounds = |record: &Value| (record["diskMiB"].clone(), record["inodes"].clone(), record["expectedMiB"].clone());
    let expected = |disk: i64| (json!(2 * disk + 2048), json!(1_000_000), json!(2 * allocated + 2048));

    host.disk_admit(&op(&build_request(&work, r#"{"base": "golden"}"#))).unwrap();
    let record = node.registry()["builds"]["build-abc"].clone();
    assert_eq!(bounds(&record), expected(16384));
    assert_eq!(record["work"], json!(s(&work)));

    host.disk_admit(&op(&build_request(&work, r#"{"base": "golden", "sizeMiB": 65536}"#))).unwrap();
    assert_eq!(bounds(&node.registry()["builds"]["build-abc"]), expected(65536));
    assert_eq!(node.registry()["fleets"], json!({}));

    // The stop grants headroom past the bound; the release ends the reservation, and a
    // failure of it never fails the stop.
    let grown = build_request(&work, r#"{"base": "golden", "sizeMiB": 65536}"#);
    let id = project(&node.registry()["builds"]["build-abc"]);
    let held = node.xfs.limit_of(id);
    host.disk_stop(&op(&grown), false).unwrap();
    let headroom = node.xfs.limit_of(id);
    assert!(headroom.0 > held.0, "{headroom:?} after {held:?}");
    let records = node.root.join("host/disk-quota");
    std::fs::set_permissions(&records, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
    let refused = host.disk_stop(&op(&grown), true);
    std::fs::set_permissions(&records, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    refused.unwrap();
    assert_eq!(node.registry()["builds"]["build-abc"]["state"], json!("active"));
    host.disk_stop(&op(&grown), true).unwrap();
    assert_eq!(node.registry()["builds"]["build-abc"]["state"], json!("idle"));
    assert_eq!(node.registry()["fleets"], json!({}));
}

#[test]
fn build_bound_failure_wraps_real_bound_error_and_grants_cleanup_headroom() {
    let node = Node::settings(json!({"buildMiB": 2048}));
    let (golden, _) = golden(&node.root);
    let host = setup_host(&node, json!({"goldenImage": s(&golden)}));
    let work = node.work("_build-abc");
    let build = build_request(&work, r#"{"base": "golden", "sizeMiB": 23552}"#);
    let raw = driver::errors::Error::control("cp: error writing '/shared/corpus.bin': No space left on device");

    // No build admitted: nothing to say, no headroom.
    assert!(host.build_bound_failure(&op(&build), &raw).unwrap().is_none());
    assert_eq!(node.xfs.take_calls(), Vec::<Value>::new());

    // A build at its bound: the error names the bound, and the cleanup gets headroom.
    host.disk_admit(&op(&build)).unwrap();
    let id = project(&node.registry()["builds"]["build-abc"]);
    let held = node.xfs.limit_of(id);
    node.xfs.set_usage(id, held.0, 0);
    let wrapped = host.build_bound_failure(&op(&build), &raw).unwrap().unwrap();
    assert!(node.xfs.limit_of(id).0 > held.0);
    assert_eq!(wrapped.class, "ControlError");
    assert!(wrapped.to_string().contains("49,152 MiB"), "{wrapped}");
    assert!(wrapped.to_string().contains("corpus.bin"), "{wrapped}");

    assert!(host.build_bound_failure(&op(&build), &driver::errors::Error::capacity("placement does not fit")).unwrap().is_none());
    let fleet = json!({"workspace": s(&node.work("a")), "fleet_uid": "a"});
    assert!(host.build_bound_failure(&op(&fleet), &raw).unwrap().is_none());
    // The quota report failing: no wrapping, and the build's own failure stands.
    node.xfs.set_usage(id, 0, 0);
    host.disk_admit(&op(&build)).unwrap();
    *node.xfs.fail_next.lock().unwrap() = Some("report".into());
    assert!(host.build_bound_failure(&op(&build), &raw).unwrap().is_none());
    assert!(node.xfs.take_calls().contains(&json!(["failed", "report"])));
}

#[test]
fn preparation_vms_share_parent_project_and_stops_survive_quota_errors() {
    let node = Node::new();
    let host = setup_host(&node, json!({}));
    let spec = json!({"spec": {"vms": [{"id": "vm-0"}]}});
    for parent in ["_build-abc", "a"] {
        let prep = json!({
            "workspace": s(&node.work(parent).join("preparations/image")),
            "fleet_uid": "b",
            "spec": spec,
        });
        host.disk_admit(&op(&prep)).unwrap();
        host.disk_stop(&op(&prep), false).unwrap();
        host.disk_stop(&op(&prep), true).unwrap();
    }
    assert_eq!(node.xfs.take_calls(), Vec::<Value>::new());
    assert!(!node.root.join("host/disk-quota/projects.json").exists());

    let fleet = json!({"workspace": s(&node.work("a")), "fleet_uid": "a", "spec": spec});
    host.disk_admit(&op(&fleet)).unwrap();
    // The headroom fails (the quota report does); the stop and its release go on.
    *node.xfs.fail_next.lock().unwrap() = Some("report".into());
    host.disk_stop(&op(&fleet), false).unwrap();
    host.disk_stop(&op(&fleet), true).unwrap();
    assert!(node.xfs.take_calls().contains(&json!(["failed", "report"])));
    assert_eq!(node.record("a")["state"], json!("stopped"));

    // A start that placed nothing holds no reservation; one that placed VMs keeps it.
    host.disk_admit(&op(&fleet)).unwrap();
    host.resources.replace(json!({"a": {}}).as_object().unwrap()).unwrap();
    host.disk_withdraw(&op(&fleet)).unwrap();
    assert_eq!(node.record("a")["state"], json!("active"));
    host.resources.replace(&serde_json::Map::new()).unwrap();
    host.disk_withdraw(&op(&fleet)).unwrap();
    assert_eq!(node.quotas.registry().unwrap().fleets["a"].state, State::Stopped);
}
