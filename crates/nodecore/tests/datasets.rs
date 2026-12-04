#[path = "support/object_store.rs"]
mod object_store;

use nodecore::datasets as ds;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn sha(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}

/// A stub store serving ``blobs`` by the last path segment (404 for others). With ``fail``, its first ``n``
/// answers are ``status`` and the rest ``abc``; a status of 0 answers the wrong bytes.
fn store(blobs: HashMap<String, Vec<u8>>, fail: Option<(u16, usize)>) -> object_store::Store {
    let attempts = AtomicUsize::new(0);
    object_store::serve(move |r| {
        assert_eq!(r.method, "GET");
        Some(match fail {
            Some((0, _)) => (200, vec![], b"bad".to_vec()),
            Some((status, n)) if attempts.fetch_add(1, Ordering::SeqCst) < n => (status, vec![], vec![]),
            Some(_) => (200, vec![], b"abc".to_vec()),
            None => blobs.get(r.path.rsplit('/').next().unwrap()).map_or((404, vec![], vec![]), |b| (200, vec![], b.clone())),
        })
    })
}

/// A version of four files in two blobs (one packed, one a whole file), as the CLI
/// uploads it: its manifest's canonical bytes, its digest, and the blobs by sha256.
fn version() -> (Value, Vec<u8>, String, HashMap<String, Vec<u8>>) {
    let (blob0, blob1) = (b"big".to_vec(), b"hi#!/bin/sh\n".to_vec());
    let (b0, b1) = (sha(&blob0), sha(&blob1));
    let manifest = json!({"format": "multiplet-dataset/v1", "files": [
        {"path": "a/f", "mode": 420, "size": 2, "sha256": sha(b"hi"), "data": [[1, 0, 2]]},
        {"path": "exe.sh", "mode": 493, "size": 10, "sha256": sha(b"#!/bin/sh\n"), "data": [[1, 2, 10]]},
        {"path": "whole", "mode": 420, "size": 3, "sha256": b0, "data": [[0, 0, 3]]},
        {"path": "zero", "mode": 420, "size": 0, "sha256": sha(b""), "data": []}
    ], "blobs": [{"sha256": b0, "size": 3}, {"sha256": b1, "size": 12}]});
    let bytes = kernel::json::canonical_text(&manifest).unwrap().into_bytes();
    let digest = multiplet_spec::datasets::digest(&manifest);
    assert_eq!(digest, sha(&bytes));
    let blobs = HashMap::from([(digest.clone(), bytes.clone()), (b0, blob0), (b1, blob1)]);
    (manifest, bytes, digest, blobs)
}

/// The pull request for ``blobs`` (the manifest's own digest among them) on ``store``.
fn request(store: &object_store::Store, digest: &str, manifest: &[u8], blobs: &HashMap<String, Vec<u8>>) -> ds::PullRequest {
    let base = store.url("");
    let blobs: Vec<Value> = blobs.iter().filter(|(sha, _)| *sha != digest)
        .map(|(sha, b)| json!({"sha256": sha, "url": format!("{base}/{sha}"), "size": b.len()})).collect();
    serde_json::from_value(json!({"manifest": {"url": format!("{base}/{digest}"), "size": manifest.len()}, "blobs": blobs})).unwrap()
}

/// The version's status once its pull (a thread of its own) is no longer under way.
fn settled(root: &Path, digest: &str) -> Option<ds::DatasetStatus> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = ds::status(root, digest).unwrap();
        if !matches!(status, Some(ds::DatasetStatus::Pulling(_))) {
            return status;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn no_pins() -> Arc<ds::Pins> {
    Arc::new(|| Ok(Default::default()))
}

#[test]
fn test_dataset_pull_downloads_verifies_and_materializes_files_read_only() {
    let (_, bytes, digest, blobs) = version();
    let store = store(blobs.clone(), None);
    let root = tempfile::tempdir().unwrap();
    multiplet_config::set_thread(multiplet_config::config_with(json!({"datasets.cache_bytes": 1_000_000})));
    let before = kernel::clock::wall_time();
    let first = ds::request_pull(root.path(), &digest, request(&store, &digest, &bytes, &blobs), no_pins(), None).unwrap();
    assert!(matches!(first, Some(ds::DatasetStatus::Pulling(_) | ds::DatasetStatus::Ready(_))), "{first:?}");
    let Some(ds::DatasetStatus::Ready(metadata)) = settled(root.path(), &digest) else {
        panic!("the dataset should be ready");
    };
    assert_eq!((metadata.files, metadata.bytes), (4, 15));

    let base = root.path().join("datasets");
    let ds_dir = base.join(&digest);
    assert_eq!(fs::read(ds_dir.join("a/f")).unwrap(), b"hi");
    assert_eq!(fs::read(ds_dir.join("exe.sh")).unwrap(), b"#!/bin/sh\n");
    assert_eq!(fs::read(ds_dir.join("whole")).unwrap(), b"big");
    assert_eq!(fs::read(ds_dir.join("zero")).unwrap(), b"");
    let mode = |p: &str| fs::metadata(ds_dir.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!([mode("a/f"), mode("exe.sh"), mode("whole"), mode("zero"), mode("a"), mode("")], [0o444, 0o555, 0o444, 0o444, 0o555, 0o555]);
    // What stays beside it: the manifest as fetched, the totals, the use; the pull's
    // record and staged blobs are gone.
    assert_eq!(fs::read(base.join(format!("{digest}.manifest"))).unwrap(), bytes);
    let written: Value = serde_json::from_slice(&fs::read(base.join(format!("{digest}.json"))).unwrap()).unwrap();
    assert_eq!(written.as_object().unwrap().keys().collect::<Vec<_>>(), ["files", "bytes", "materialized_at"]);
    assert_eq!((&written["files"], &written["bytes"]), (&json!(4), &json!(15)));
    assert!(written["materialized_at"].as_f64().unwrap() >= before.floor());
    // The pull records the use just after the dataset reads as ready: on a loaded machine a
    // reader can get here first (seen once in a gate).
    let used = base.join(format!("{digest}.used"));
    let waited = Instant::now();
    while !used.is_file() && waited.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(used.is_file());
    assert!(base.join(".reserved").join(&digest).is_file());
    assert!(!base.join(".pulls").join(format!("{digest}.json")).exists());
    assert!(!base.join(".blobs").join(&digest).exists());
}

#[test]
fn a_manifest_whose_canonical_digest_is_not_the_version_asked_for_fails_the_pull() {
    // The same manifest, not in canonical form: its bytes hash to another digest, which
    // the store serves, but the version it names is the canonical one.
    let (manifest, _, digest, mut blobs) = version();
    let pretty = serde_json::to_vec_pretty(&manifest).unwrap();
    let other = sha(&pretty);
    assert_ne!(other, digest);
    blobs.remove(&digest);
    blobs.insert(other.clone(), pretty.clone());
    let store = store(blobs.clone(), None);
    let root = tempfile::tempdir().unwrap();
    multiplet_config::set_thread(multiplet_config::config_with(json!({"datasets.cache_bytes": 1_000_000})));
    ds::request_pull(root.path(), &other, request(&store, &other, &pretty, &blobs), no_pins(), None).unwrap();
    let Some(ds::DatasetStatus::Failed(progress)) = settled(root.path(), &other) else {
        panic!("the pull should have failed");
    };
    assert_eq!(progress.error.unwrap(), format!("the manifest's digest is not {other}"));
    assert!(!root.path().join("datasets").join(&other).exists());
}

#[test]
fn a_manifest_that_is_not_a_valid_version_fails_the_pull() {
    let manifest = json!({"format": "multiplet-dataset/v1", "files": [{"path": "../x", "mode": 420, "size": 0, "sha256": sha(b""), "data": []}], "blobs": []});
    let bytes = kernel::json::canonical_text(&manifest).unwrap().into_bytes();
    let digest = sha(&bytes);
    let blobs = HashMap::from([(digest.clone(), bytes.clone())]);
    let store = store(blobs.clone(), None);
    let root = tempfile::tempdir().unwrap();
    ds::request_pull(root.path(), &digest, request(&store, &digest, &bytes, &blobs), no_pins(), None).unwrap();
    let Some(ds::DatasetStatus::Failed(progress)) = settled(root.path(), &digest) else {
        panic!("the pull should have failed");
    };
    assert!(progress.error.unwrap().starts_with(&format!("the manifest of version {digest} is not valid: ")));
}

#[test]
fn a_ready_version_seeds_writable_copies_and_lends_its_files_to_the_next_pull() {
    let (_, bytes, digest, blobs) = version();
    let root = tempfile::tempdir().unwrap();
    multiplet_config::set_thread(multiplet_config::config_with(json!({"datasets.cache_bytes": 1_000_000})));
    let volumes = root.path().join("volumes");
    fs::create_dir(&volumes).unwrap();
    let err = ds::seed(root.path(), &digest, &volumes.join("early")).err().unwrap();
    assert_eq!(err.class, "NotCached");
    {
        let store = store(blobs.clone(), None);
        ds::request_pull(root.path(), &digest, request(&store, &digest, &bytes, &blobs), no_pins(), None).unwrap();
        assert!(matches!(settled(root.path(), &digest), Some(ds::DatasetStatus::Ready(_))));
    }

    // A fleet's volume: its own writable copy, the version left as it was.
    let target = volumes.join("v");
    let copy = ds::seed(root.path(), &digest, &target).unwrap();
    let copy = serde_json::to_value(copy).unwrap();
    assert_eq!((&copy["files"], &copy["bytes"], copy["reflink"].is_boolean()), (&json!(4), &json!(15), true));
    assert_eq!(copy.as_object().unwrap().keys().collect::<Vec<_>>(), ["files", "bytes", "reflink"]);
    let mode = |p: &str| fs::metadata(target.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!([mode("a/f"), mode("exe.sh"), mode("whole"), mode("a"), mode("")], [0o644, 0o755, 0o644, 0o755, 0o755]);
    fs::write(target.join("a/f"), b"changed").unwrap();
    assert_eq!(fs::read(root.path().join("datasets").join(&digest).join("a/f")).unwrap(), b"hi");
    assert!(!volumes.join("v.staging").exists());
    let err = ds::seed(root.path(), &digest, &target).err().unwrap();
    assert_eq!(err.to_string(), "the volume's directory already exists");

    // The next version holds "whole" unchanged: copied from the cached one, not fetched
    // (the store no longer has it).
    let whole = sha(b"big");
    let manifest = json!({"format": "multiplet-dataset/v1", "files": [
        {"path": "new", "mode": 420, "size": 3, "sha256": sha(b"new"), "data": [[0, 0, 3]]},
        {"path": "whole", "mode": 420, "size": 3, "sha256": whole, "data": [[1, 0, 3]]}
    ], "blobs": [{"sha256": sha(b"new"), "size": 3}, {"sha256": whole, "size": 3}]});
    let next_bytes = kernel::json::canonical_text(&manifest).unwrap().into_bytes();
    let next = multiplet_spec::datasets::digest(&manifest);
    let mut next_blobs = HashMap::from([(next.clone(), next_bytes.clone()), (sha(b"new"), b"new".to_vec())]);
    let store = store(next_blobs.clone(), None);
    next_blobs.insert(whole.clone(), b"big".to_vec());
    ds::request_pull(root.path(), &next, request(&store, &next, &next_bytes, &next_blobs), no_pins(), None).unwrap();
    let status = settled(root.path(), &next);
    assert!(matches!(status, Some(ds::DatasetStatus::Ready(_))), "{status:?}");
    assert_eq!(fs::read(root.path().join("datasets").join(&next).join("whole")).unwrap(), b"big");
}

#[test]
fn test_dataset_request_validation_rejects_malformed_fields() {
    let digest = "a".repeat(64);
    let ok = serde_json::from_str(&format!(
        r#"{{"manifest":{{"url":"https://blob/m","size":10}},"blobs":[{{"sha256":"{digest}","url":"https://blob/b","size":3}}]}}"#
    ))
    .unwrap();
    ds::check_request(&ok).unwrap();

    for bad in [
        r#"{"blobs":[]}"#,
        r#"{"manifest":{"url":"ftp://bad","size":10},"blobs":[]}"#,
        r#"{"manifest":{"url":"https://ok","size":0},"blobs":[]}"#,
        r#"{"manifest":{"url":"https://ok","size":10},"blobs":"not-a-list"}"#,
        r#"{"manifest":{"url":"https://ok","size":10},"blobs":[{"sha256":"bad","url":"https://ok","size":3}]}"#,
        &format!(r#"{{"manifest":{{"url":"https://ok","size":10}},"blobs":[{{"sha256":"{digest}","url":"not-a-url","size":3}}]}}"#),
    ] {
        if let Ok(request) = serde_json::from_str(bad) {
            assert!(ds::check_request(&request).is_err(), "{bad}");
        }
    }
}

#[test]
fn test_dataset_fetch_retries_500_and_stops_immediately_on_refusal_or_corruption() {
    let abc_sha = sha(b"abc");

    // Two answers of 500: waits of 1 and 2 seconds, then the bytes.
    let tmp = tempfile::tempdir().unwrap();
    let begun = Instant::now();
    assert_eq!(ds::_fetch(tmp.path(), &abc_sha, &store(HashMap::new(), Some((500, 2))).url("/"), 3).unwrap(), 3);
    let waited = begun.elapsed();
    assert!(waited >= Duration::from_secs(3) && waited < Duration::from_secs(7), "{waited:?}");
    assert_eq!(fs::read(tmp.path().join(&abc_sha)).unwrap(), b"abc");

    for code in [403, 404] {
        let tmp = tempfile::tempdir().unwrap();
        let begun = Instant::now();
        let err = ds::_fetch(tmp.path(), &abc_sha, &store(HashMap::new(), Some((code, 1))).url("/"), 3).unwrap_err();
        assert!(nodecore::presigned::url_refused(&err));
        assert!(begun.elapsed() < Duration::from_secs(1), "no retry");
        assert!(!tmp.path().join(&abc_sha).exists());
    }

    let tmp = tempfile::tempdir().unwrap();
    let begun = Instant::now();
    let err = ds::_fetch(tmp.path(), &abc_sha, &store(HashMap::new(), Some((0, 1))).url("/"), 3).unwrap_err();
    assert!(err.is(kernel::Kind::Invalid));
    assert!(err.to_string().contains("sha256"));
    assert!(begun.elapsed() < Duration::from_secs(1), "no retry");
    assert!(!tmp.path().join(&abc_sha).exists());
}

#[test]
fn refused_manifest_download_is_reported_as_a_failed_pull() {
    let tmp = tempfile::tempdir().unwrap();
    let digest = sha(b"abc");
    let store = store(HashMap::new(), Some((403, 1)));
    let body = serde_json::from_value(json!({"manifest": {"url": store.url("/"), "size": 3}, "blobs": []})).unwrap();
    ds::request_pull(tmp.path(), &digest, body, no_pins(), None).unwrap();
    let Some(ds::DatasetStatus::Failed(progress)) = settled(tmp.path(), &digest) else {
        panic!("the dataset pull should have failed");
    };
    assert!(progress.error.unwrap().contains("403"));
}

#[test]
fn a_persisted_pull_resumes_and_clears_an_old_image_wait_on_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let digest = sha(b"abc");
    let pulls = tmp.path().join("datasets/.pulls");
    fs::create_dir_all(&pulls).unwrap();
    let path = pulls.join(format!("{digest}.json"));
    let store = store(HashMap::new(), Some((404, 1)));
    fs::write(
        &path,
        format!(r#"{{"manifest":{{"url":"{}","size":3}},"blobs":[],"state":"pulling","error":null,"requested_at":10,"waiting_for":"host to create dataset image abc"}}"#, store.url("/")),
    )
    .unwrap();
    ds::ensure(tmp.path(), &digest, no_pins(), None).unwrap();
    assert!(matches!(settled(tmp.path(), &digest), Some(ds::DatasetStatus::Failed(_))));
    let written: Value = kernel::fs::read(&path).unwrap().unwrap();
    assert!(!written.as_object().unwrap().contains_key("waiting_for"));
}

#[test]
fn persisted_pull_record_ignores_unknown_source_fields_while_wire_request_rejects_them() {
    let tmp = tempfile::tempdir().unwrap();
    let digest = sha(b"abc");
    let pulls = tmp.path().join("datasets/.pulls");
    fs::create_dir_all(&pulls).unwrap();
    fs::write(
        pulls.join(format!("{digest}.json")),
        format!(
            r#"{{"manifest":{{"url":"https://test/","size":3,"extra":1}},"blobs":[{{"sha256":"{digest}","url":"https://test/b","size":3,"extra":"v"}}],"state":"pulling","error":null,"requested_at":10}}"#
        ),
    )
    .unwrap();
    let status = ds::status(tmp.path(), &digest).unwrap();
    assert!(matches!(status, Some(ds::DatasetStatus::Pulling(_))), "{status:?}");
    assert!(serde_json::from_str::<ds::PullRequest>(
        r#"{"manifest":{"url":"https://test/","size":3},"blobs":[],"extra":true}"#
    )
    .is_err());
}

/// The versions a fleet's volumes seed, every other shape of document skipped; the
/// versions still wanted; the read-only mode of a version's files.
#[test]
fn seeds_wanted_and_read_only_modes() {

    let (a, b) = ("a".repeat(64), "b".repeat(64));
    let doc = json!({"name": "f", "spec": {"vms": {}, "volumes": {
        "a": {"seed": {"digest": a, "dataset": "d"}, "size": 1},
        "b": {"seed": {"digest": "a1"}}, "c": {"seed": "x"}, "d": 5, "e": {"size": 1},
        "f": {"seed": {"digest": 7}}, "g": {"seed": {"digest": b}}, "h": {"seed": {"digest": a}}}}});
    assert_eq!(ds::digests_of(&doc).unwrap(), [a.clone(), b.clone()].into_iter().collect());
    for doc in [json!(null), json!({}), json!({"spec": null}), json!({"spec": {}}), json!({"spec": {"volumes": null}}), json!({"spec": {"volumes": {}}})] {
        assert!(ds::digests_of(&doc).unwrap().is_empty(), "{doc}");
    }
    for doc in [json!(3), json!({"spec": 3}), json!({"spec": {"volumes": [1]}}), json!({"spec": {"volumes": "v"}})] {
        assert!(ds::digests_of(&doc).is_err(), "{doc}");
    }
    let tmp = tempfile::tempdir().unwrap();
    let ready = tmp.path().join("datasets").join(&b);
    fs::create_dir_all(&ready).unwrap();
    fs::write(tmp.path().join("datasets").join(format!("{b}.json")), "{}").unwrap();
    assert_eq!(ds::wanted(tmp.path(), &["a1".into(), b, a.clone()], kernel::clock::wall_time()).unwrap(), [a]);
    for (mode, expected) in [(json!(0o755), 0o555), (json!(0o644), 0o444), (json!(0o100), 0o555), (json!(0), 0o444), (json!(null), 0o444)] {
        assert_eq!(ds::read_only(&mode).unwrap(), expected, "{mode}");
    }
}
