//! Archive seal verifies version manifests, blob hashes, and rejects unexpected or tampered files.
use multiplet_archive::seal::{seal, FORMAT, MANIFEST};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

struct Fixture {
    sha_a: String,
    sha_b: String,
    manifest_sha: String,
    manifest_len: usize,
    total_bytes: usize,
}

fn build_version(root: &Path) -> Fixture {
    let data_a = "alpha".repeat(1000);
    let data_b = "bravo".repeat(3000);
    let sha_a = sha256_hex(data_a.as_bytes());
    let sha_b = sha256_hex(data_b.as_bytes());
    let empty_sha = sha256_hex(b"");

    fs::create_dir_all(root.join("blobs")).unwrap();
    fs::write(root.join("blobs").join(&sha_a), &data_a).unwrap();
    fs::write(root.join("blobs").join(&sha_b), &data_b).unwrap();

    let manifest = format!(
        r#"{{"blobs":[{{"sha256":"{sha_a}","size":{la}}},{{"sha256":"{sha_b}","size":{lb}}}],"files":[{{"data":[[0,0,{la}]],"mode":420,"path":"a","sha256":"{sha_a}","size":{la}}},{{"data":[[1,0,{lb}]],"mode":420,"path":"b","sha256":"{sha_b}","size":{lb}}},{{"data":[],"mode":420,"path":"c","sha256":"{empty_sha}","size":0}}],"format":"multiplet-dataset/v1"}}"#,
        la = data_a.len(),
        lb = data_b.len(),
    );
    fs::write(root.join(MANIFEST), &manifest).unwrap();
    let manifest_sha = sha256_hex(manifest.as_bytes());
    let manifest_len = manifest.len();
    let total_bytes = data_a.len() + data_b.len() + manifest_len;
    Fixture { sha_a, sha_b, manifest_sha, manifest_len, total_bytes }
}

#[test]
fn seal_verifies_valid_version_and_lists_blobs_before_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("v");
    let fx = build_version(&root);

    let out = seal(&root, None, 2, None).unwrap();
    assert_eq!(out["format"].as_str().unwrap(), FORMAT);
    assert_eq!(out["digest"].as_str().unwrap(), fx.manifest_sha);
    assert_eq!(out["bytes"].as_u64().unwrap() as usize, fx.total_bytes);

    let files = &out["files"];
    let paths: Vec<String> = files
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_string())
        .collect();
    let mut expected_blobs = vec![format!("blobs/{}", fx.sha_a), format!("blobs/{}", fx.sha_b)];
    expected_blobs.sort();
    expected_blobs.push(MANIFEST.to_string());
    assert_eq!(paths, expected_blobs);
    assert_eq!(
        files[2]["size"].as_u64().unwrap() as usize,
        fx.manifest_len
    );

    let mut new_blobs: Vec<String> = out["new"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    new_blobs.sort();
    let mut expected_new = vec![fx.sha_a, fx.sha_b];
    expected_new.sort();
    assert_eq!(new_blobs, expected_new);
}

#[test]
fn seal_rejects_missing_or_corrupt_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("missing");
    build_version(&root);
    fs::remove_file(root.join(MANIFEST)).unwrap();
    let err = seal(&root, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("no readable version manifest"), "{}", err.message);

    let bad = tmp.path().join("bad");
    build_version(&bad);
    fs::write(bad.join(MANIFEST), "{not json").unwrap();
    let err = seal(&bad, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("no readable version manifest"), "{}", err.message);
}

#[test]
fn seal_rejects_unexpected_files_dirs_and_symlinks() {
    let tmp = tempfile::tempdir().unwrap();

    let extra_blob = tmp.path().join("extra_blob");
    build_version(&extra_blob);
    fs::write(extra_blob.join("blobs").join("0".repeat(64)), "zz").unwrap();
    let err = seal(&extra_blob, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("not in the manifest"), "{}", err.message);

    let extra_top = tmp.path().join("extra_top");
    build_version(&extra_top);
    fs::write(extra_top.join("notes.txt"), "x").unwrap();
    let err = seal(&extra_top, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("notes.txt: not in the manifest"), "{}", err.message);

    let stray_dir = tmp.path().join("stray_dir");
    build_version(&stray_dir);
    fs::create_dir(stray_dir.join("logs")).unwrap();
    fs::write(stray_dir.join("logs/x"), "y").unwrap();
    let err = seal(&stray_dir, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("logs/: not in the manifest"), "{}", err.message);

    let symlink_blob = tmp.path().join("symlink_blob");
    build_version(&symlink_blob);
    std::os::unix::fs::symlink(
        "../manifest.json",
        symlink_blob.join("blobs").join("1".repeat(64)),
    )
    .unwrap();
    let err = seal(&symlink_blob, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("not a regular file"), "{}", err.message);
}

#[test]
fn seal_rejects_missing_and_tampered_blobs() {
    let tmp = tempfile::tempdir().unwrap();

    let missing = tmp.path().join("missing_blob");
    let fx = build_version(&missing);
    fs::remove_file(missing.join("blobs").join(&fx.sha_a)).unwrap();
    let err = seal(&missing, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("missing"), "{}", err.message);

    let flipped = tmp.path().join("flipped_blob");
    let fx = build_version(&flipped);
    let blob_path = flipped.join("blobs").join(&fx.sha_a);
    let mut data = fs::read(&blob_path).unwrap();
    data[0] ^= 1;
    fs::write(&blob_path, data).unwrap();
    let err = seal(&flipped, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("does not match its sha256 and size"), "{}", err.message);

    let wrong_size = tmp.path().join("wrong_size");
    let fx = build_version(&wrong_size);
    fs::write(wrong_size.join("blobs").join(&fx.sha_b), "short").unwrap();
    let err = seal(&wrong_size, None, 2, None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("does not match its sha256 and size"), "{}", err.message);
}

#[test]
fn seal_only_scopes_hashing_to_requested_blobs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("only");
    let fx = build_version(&root);

    // Flip bytes of sha_a while keeping its size intact; verifying only sha_b succeeds.
    let blob_a = root.join("blobs").join(&fx.sha_a);
    let mut data = fs::read(&blob_a).unwrap();
    data[0] ^= 1;
    fs::write(&blob_a, data).unwrap();

    let out = seal(&root, Some(&[fx.sha_b.clone()]), 2, None).unwrap();
    assert_eq!(out["digest"].as_str().unwrap(), fx.manifest_sha);
    let new_blobs: Vec<String> = out["new"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(new_blobs, vec![fx.sha_b]);
}
