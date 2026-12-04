//! Volumes on the host (`spec.volumes`): each is one export of the fleet's NFS server at
//! `/volumes/<name>`, a read-only one straight from the node's dataset cache (Access_Type
//! RO, root squashed), a writable one the fleet's own volumes/<name>, a private one (scope
//! vm) one export per VM at /volumes/<name>/<vm>; the registry lists them all; a fleet
//! without volumes exports its registry alone."
//!
//! Verifies the volume export arguments the host driver hands to the NFS export layer.

mod common;

use common::group_c::*;
use driver::doc::DocExt as _;
use common::*;
use driver::driver::{volume_exports, write_registry};
use driver::doc::Value;
use driver::system;
use std::path::PathBuf;

fn digest() -> String { "d".repeat(64) }

/// Build a minimal fleet spec with optional `volumes`.
fn body(volumes: Option<Value>) -> Value {
    let mut pairs = vec![("vms", json(r#"[{"id": "vm-0000"}]"#)), ("agents", list(vec![]))];
    if let Some(volumes) = volumes {
        pairs.push(("volumes", volumes));
    }
    dict(pairs)
}

struct Fixture {
    world: World,
    root: PathBuf,
    work: PathBuf,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    let root = world.root();
    let work = root.join("projects").join("fleet");
    mkdirs(&work);
    Fixture { world, root, work }
}

/// Populate a cached dataset entry under `root/datasets/<digest>`.
fn cache(f: &Fixture) {
    mkdirs(&f.root.join("datasets").join(digest()));
    write(&f.root.join("datasets").join(format!("{}.json", digest())), "{}");
}

#[test]
fn test_read_only_volumes_are_the_cached_version_and_writable_ones_the_fleets_own() {

    let f = fixture();
    cache(&f);
    for name in ["results", "scratch"] {
        mkdirs(&f.work.join("volumes").join(name));
    }
    let body = body(Some(json(&format!(
        r#"{{"atlas": {{"mount": "/data/atlas", "readOnly": true, "archive": false, "scope": "fleet",
                       "seed": {{"dataset": "atlas@v1", "digest": "{}"}}}},
            "results": {{"mount": "/results", "readOnly": false, "archive": true, "scope": "fleet"}},
            "scratch": {{"mount": "/scratch", "readOnly": false, "archive": true, "scope": "vm"}}}}"#,
        digest()
    ))));
    let volumes = driver::driver::untyped(&volume_exports(&f.work, &layout(&body), Some(&f.root)).unwrap()).unwrap();
    let entry = |name: &str, mount: &str, path: PathBuf, read_only: bool, scope: &str| {
        dict(vec![("name", serde_json::json!(name)), ("mount", serde_json::json!(mount)), ("path", Value::String(s(&path))), ("readOnly", Value::Bool(read_only)), ("scope", serde_json::json!(scope))])
    };
    assert_eq!(
        volumes,
        list(vec![
            entry("atlas", "/data/atlas", system::resolve(&f.root.join("datasets").join(digest())).unwrap(), true, "fleet"),
            entry("results", "/results", f.work.join("volumes").join("results"), false, "fleet"),
            entry("scratch", "/scratch", f.work.join("volumes").join("scratch"), false, "vm"),
        ])
    );
    // The entries in name order, with every key nfs.exports and nfs.render read.
    let keys: Vec<std::collections::BTreeSet<String>> = volumes.iter().unwrap().iter().map(|v| v.as_dict().unwrap().keys().cloned().collect()).collect();
    assert_eq!(keys, vec![["mount", "name", "path", "readOnly", "scope"].map(String::from).into(); 3]);
}

#[test]
fn test_a_fleet_without_volumes_exports_its_registry_alone() {

    let f = fixture();
    assert!(volume_exports(&f.work, &layout(&body(None)), Some(&f.root)).unwrap().is_empty());
}

#[test]
fn test_a_version_not_in_the_cache_or_a_volume_not_made_is_refused() {
    let f = fixture();
    let atlas = body(Some(json(&format!(r#"{{"atlas": {{"mount": "/a", "readOnly": true, "archive": false, "seed": {{"dataset": "a@v", "digest": "{}"}}}}}}"#, digest()))));
    assert_raises(volume_exports(&f.work, &layout(&atlas), Some(&f.root)), "ControlError", "is not in this node's cache");
    let results = body(Some(json(r#"{"results": {"mount": "/results", "readOnly": false, "archive": true}}"#)));
    assert_raises(volume_exports(&f.work, &layout(&results), Some(&f.root)), "ControlError", "directory was not made");
}

#[test]
fn test_the_registry_lists_every_volume() {

    let f = fixture();
    let deps = f.world.deps();
    let vms_list = json(r#"[{"id": "vm-0000", "network": {}}]"#);
    let volumes = json(&format!(
        r#"{{"atlas": {{"mount": "/data/atlas", "readOnly": true, "archive": false, "scope": "fleet",
                       "seed": {{"dataset": "atlas@v1", "digest": "{}"}}}},
            "shared": {{"mount": "/shared", "readOnly": false, "archive": true, "scope": "fleet"}}}}"#,
        digest()
    ));
    let body = dict(vec![("vms", vms_list.clone()), ("agents", list(vec![])), ("volumes", volumes)]);
    let plan = dict(vec![("vms", vms_list)]);
    // network.address_map(UID, 140, vms_list)
    let addresses = driver::driver::typed(&input("vol_addresses")).unwrap();
    write_registry(&deps, &f.work, driver::driver::registry_view(&common::registry_spec(&body), &driver::driver::typed(&plan).unwrap(), &addresses, Some("fleet")).unwrap()).unwrap();
    let listed = read_json(&f.work.join("fleet").join("volumes.json")).item("volumes").unwrap().clone();
    assert_eq!(
        listed,
        json(&format!(
            r#"[{{"name": "atlas", "mount": "/data/atlas", "access": "read", "scope": "fleet",
                  "source": {{"dataset": "atlas@v1", "digest": "{}"}}}},
                {{"name": "shared", "mount": "/shared", "access": "write", "scope": "fleet", "source": null}}]"#,
            digest()
        ))
    );
    // A fleet without volumes says so.
    let other = f.root.join("other");
    mkdirs(&other);
    write_registry(&deps, &other, driver::driver::registry_view(&common::registry_spec(&with(&body, vec![("volumes", Value::dict())])), &driver::driver::typed(&plan).unwrap(), &addresses, Some("fleet")).unwrap()).unwrap();
    assert_eq!(read_json(&other.join("fleet").join("volumes.json")).item("volumes").unwrap(), &list(vec![]));
}
