#[path = "support/object_store.rs"]
mod object_store;

use md5::{Digest, Md5};
use nodecore::archive_copy as c;
use serde_json::json;
use sha2::Sha256;
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn seal_doc() -> c::Seal {
    serde_json::from_value(json!({"files": [{"path": "a", "size": 11}, {"path": "b", "size": 7}, {"path": "manifest.json", "size": 2}],
        "digest": "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a", "bytes": 20}))
    .unwrap()
}

#[test]
fn test_upload_layout_validates_single_and_multipart_parts_and_rejects_invalid_entries() {
    let valid = serde_json::from_value::<Vec<c::UploadFile>>(json!([{"path": "a", "url": "http://a"},
        {"path": "b", "upload_id": "u", "part_size": 5, "parts": [{"part_number": 2, "url": "http://b2"}, {"part_number": 1, "url": "http://b1"}]}]))
    .unwrap();
    let units = c::units(&seal_doc(), &valid, 5).unwrap();
    let got: Vec<_> = units.iter().map(|u| (u.path.as_str(), u.n, u.offset, u.length)).collect();
    assert_eq!(got, [("a", None, 0, 11), ("b", Some(2), 5, 2), ("b", Some(1), 0, 5)]);

    for bad in [
        json!([{"path": "a", "url": "http://a", "extra": 1}]),
        json!([{"path": "b", "upload_id": "u", "part_size": 5, "parts": "not-a-list"}]),
    ] {
        assert!(serde_json::from_value::<Vec<c::UploadFile>>(bad).is_err());
    }
    for bad in [
        json!([{"path": "unknown", "url": "http://x"}]),
        json!([{"path": "b", "upload_id": "u", "part_size": 1, "parts": [{"part_number": 1, "url": "http://b1"}]}]),
        json!([{"path": "b", "upload_id": "u", "part_size": 5, "parts": [{"part_number": 0, "url": "http://b1"}]}]),
        json!([{"path": "b", "upload_id": "u", "part_size": 5, "parts": [{"part_number": 3, "url": "http://b1"}]}]),
    ] {
        let files = serde_json::from_value::<Vec<c::UploadFile>>(bad.clone()).unwrap();
        assert_eq!(c::units(&seal_doc(), &files, 5).unwrap_err().kind, kernel::Kind::Conflict, "{bad}");
    }
}

/// A version folder as a pack leaves it: ``manifest.json`` and its blobs, one larger than
/// a part. Its manifest's bytes and the blobs' contents by sha256.
fn version(at: &Path) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let big: Vec<u8> = (0..nodecore::presigned::MIN_PART + 3).map(|i| (i % 251) as u8).collect();
    let small = b"small".to_vec();
    let mut blobs: Vec<(String, Vec<u8>)> = [big, small].into_iter().map(|b| (format!("{:x}", Sha256::digest(&b)), b)).collect();
    blobs.sort();
    let files: Vec<_> = blobs.iter().enumerate()
        .map(|(i, (sha, b))| json!({"path": format!("f{i}"), "mode": 420, "size": b.len(), "sha256": sha, "data": [[i, 0, b.len()]]})).collect();
    let manifest = json!({"format": "multiplet-dataset/v1", "files": files,
        "blobs": blobs.iter().map(|(sha, b)| json!({"sha256": sha, "size": b.len()})).collect::<Vec<_>>()});
    let bytes = kernel::json::canonical_text(&manifest).unwrap().into_bytes();
    fs::create_dir_all(at.join("blobs")).unwrap();
    fs::write(at.join("manifest.json"), &bytes).unwrap();
    for (sha, b) in &blobs {
        fs::write(at.join("blobs").join(sha), b).unwrap();
    }
    (bytes, blobs)
}

/// The copy's status once ``done`` holds of it.
fn until(control: &Path, source: u64, archive: &Path, done: impl Fn(&c::CopyStatus) -> bool) -> c::CopyStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let st = c::status(control, "fleet", source, archive).unwrap();
        if done(&st) {
            return st;
        }
        assert!(Instant::now() < deadline, "{st:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_archive_is_sealed_in_the_background_and_uploaded_in_parts() {
    let root = tempfile::tempdir().unwrap();
    let control = root.path().join("control");
    let archive = root.path().join("archive/1");
    fs::create_dir_all(&control).unwrap();
    let (manifest, blobs) = version(&archive);
    let (big, small) = if blobs[0].1.len() > 5 { (&blobs[0], &blobs[1]) } else { (&blobs[1], &blobs[0]) };

    // Sealed here (the pack left no seal), in a thread of its own; kept beside the copies.
    let before = kernel::clock::wall_time();
    let sealed = until(&control, 1, &archive, |st| st.state != c::SealState::Sealing);
    assert_eq!(sealed.state, c::SealState::Sealed, "{sealed:?}");
    assert_eq!(sealed.digest.as_deref(), Some(format!("{:x}", Sha256::digest(&manifest)).as_str()));
    assert_eq!(sealed.manifest.as_ref().unwrap(), &serde_json::from_slice::<serde_json::Value>(&manifest).unwrap());
    let mut want: Vec<_> = blobs.iter().map(|(sha, b)| (format!("blobs/{sha}"), b.len() as u64)).collect();
    want.push(("manifest.json".into(), manifest.len() as u64));
    let mut got: Vec<_> = sealed.files.as_ref().unwrap().iter().map(|f| (f.path.clone(), f.size)).collect();
    got.sort();
    want.sort();
    assert_eq!(got, want);
    let written: c::Seal = serde_json::from_slice(&fs::read(control.join("archive-copies/fleet-1.seal.json")).unwrap()).unwrap();
    assert!(written.sealed_at.unwrap() >= before.floor());
    assert_eq!(written.files, *sealed.files.as_ref().unwrap());

    // The PUTs: the manifest and the small blob whole, the big one in two parts.
    let store = object_store::serve(|r| {
        assert_eq!(r.method, "PUT");
        Some((200, vec![("ETag", format!("\"{}\"", r.path.trim_start_matches('/')))], vec![]))
    });
    let files = serde_json::from_value::<Vec<c::UploadFile>>(json!([
        {"path": "manifest.json", "url": store.url("/m")},
        {"path": format!("blobs/{}", small.0), "url": store.url("/s")},
        {"path": format!("blobs/{}", big.0), "upload_id": "u1", "part_size": nodecore::presigned::MIN_PART,
         "parts": [{"part_number": 1, "url": store.url("/b1")}, {"part_number": 2, "url": store.url("/b2")}]}])).unwrap();
    c::upload(&control, "fleet", 1, &archive, &files, Some(1 << 30)).unwrap();
    let done = until(&control, 1, &archive, |st| !st.upload.active && st.upload.finished_at.is_some());
    assert_eq!(done.upload.error, None);
    assert_eq!(done.upload.bytes, (manifest.len() + big.1.len() + small.1.len()) as u64);
    let mut puts: Vec<_> = store.requests().into_iter().map(|r| (r.path, r.body)).collect();
    puts.sort();
    let part = nodecore::presigned::MIN_PART as usize;
    assert_eq!(puts, [("/b1".to_string(), big.1[..part].to_vec()), ("/b2".into(), big.1[part..].to_vec()),
                      ("/m".into(), manifest.clone()), ("/s".into(), small.1.clone())]);
    // Every ETag and MD5 is recorded as it lands, so a restart offers only what is missing.
    let md5 = |b: &[u8]| format!("{:x}", Md5::digest(b));
    let record: serde_json::Value = serde_json::from_slice(&fs::read(control.join("archive-copies/fleet-1.json")).unwrap()).unwrap();
    assert_eq!(record["files"][format!("blobs/{}", big.0)], json!({"upload_id": "u1", "parts": {"1": "\"b1\"", "2": "\"b2\""},
        "md5s": {"1": md5(&big.1[..part]), "2": md5(&big.1[part..])}, "etag": null, "md5": null}));
    assert_eq!(record["files"]["manifest.json"], json!({"upload_id": null, "parts": {}, "md5s": {}, "etag": "\"m\"", "md5": md5(&manifest)}));
    assert_eq!(record.as_object().unwrap().keys().collect::<Vec<_>>(), ["files", "error", "started_at", "finished_at", "seconds", "bytes", "rate_bps"]);
    assert_eq!(record["rate_bps"], 1 << 30);

    // Tampering with manifest.json after sealing is detected on status.
    fs::write(archive.join("manifest.json"), b"[]").unwrap();
    let bad = c::status(&control, "fleet", 1, &archive).unwrap();
    assert_eq!(bad.state, c::SealState::Failed);
    assert!(bad.error.unwrap().contains("manifest"));
}

#[test]
fn a_refused_part_is_the_uploads_error() {
    let root = tempfile::tempdir().unwrap();
    let (control, archive) = (root.path().join("control"), root.path().join("archive/1"));
    fs::create_dir_all(&control).unwrap();
    let (_, blobs) = version(&archive);
    until(&control, 1, &archive, |st| st.state == c::SealState::Sealed);
    let store = object_store::serve(|_| Some((403, vec![], vec![])));
    let files = serde_json::from_value::<Vec<c::UploadFile>>(json!([{"path": format!("blobs/{}", blobs[0].0), "url": store.url("/x")}])).unwrap();
    c::upload(&control, "fleet", 1, &archive, &files, None).unwrap();
    let done = until(&control, 1, &archive, |st| !st.upload.active && st.upload.finished_at.is_some());
    assert!(done.upload.error.as_deref().unwrap().starts_with("1 failed: "), "{:?}", done.upload.error);
    assert_eq!(done.upload.bytes, 0);
}

#[test]
fn an_upload_is_refused_below_one_mib_a_second_and_before_its_archive_is_sealed() {
    let root = tempfile::tempdir().unwrap();
    let (control, archive) = (root.path().join("control"), root.path().join("archive/1"));
    fs::create_dir_all(&control).unwrap();
    version(&archive);
    until(&control, 1, &archive, |st| st.state == c::SealState::Sealed);
    let files = serde_json::from_value::<Vec<c::UploadFile>>(json!([{"path": "manifest.json", "url": "http://127.0.0.1:9/m"}])).unwrap();
    let err = c::upload(&control, "fleet", 1, &archive, &files, Some(100)).unwrap_err();
    assert_eq!(err.kind, kernel::Kind::Conflict);

    // Not a version (no manifest): not sealed yet, then the seal's failure, which is final.
    let empty = root.path().join("archive/3");
    fs::create_dir_all(&empty).unwrap();
    let err = c::upload(&control, "fleet", 3, &empty, &files, Some(1 << 20)).unwrap_err();
    assert_eq!(err.kind, kernel::Kind::Conflict);
    let failed = until(&control, 3, &empty, |st| st.state != c::SealState::Sealing);
    assert_eq!(failed.state, c::SealState::Failed);
    assert!(failed.error.as_deref().unwrap().contains("no readable version manifest"), "{failed:?}");
    assert_eq!(c::status(&control, "fleet", 3, &empty).unwrap().state, c::SealState::Failed);
    assert!(!control.join("archive-copies/fleet-3.seal.json").exists());
}
