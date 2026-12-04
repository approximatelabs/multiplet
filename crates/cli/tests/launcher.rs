use std::process::Command;

#[test]
fn help_exits_successfully_on_stdout() {
    for args in [
        &["--help"][..],
        &["node", "--help"][..],
        &["archive", "--help"][..],
        &["view", "--help"][..],
    ] {
        let done = Command::new(env!("CARGO_BIN_EXE_multiplet"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(done.status.code(), Some(0), "{args:?}");
        assert!(!done.stdout.is_empty(), "{args:?}");
        assert!(done.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn local_validation_succeeds_for_minimal_fleet() {
    let manifest = "\
apiVersion: fleet/v1
kind: Fleet
spec:
  command: work
  agents: [{count: 1, vm: {memoryMiB: 512}}]
";
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("fleet.yaml");
    std::fs::write(&path, manifest).unwrap();
    let done = Command::new(env!("CARGO_BIN_EXE_multiplet"))
        .args(["validate", "--local"])
        .arg(&path)
        .env("MULTIPLET_CONFIG_DIR", root.path())
        .output()
        .unwrap();
    assert_eq!(done.status.code(), Some(0), "{}", String::from_utf8_lossy(&done.stderr));
    assert!(done.stderr.is_empty());
    let out: serde_json::Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(out["valid"], true);
    assert_eq!(out["checked"], "local");
    assert_eq!(out["summary"]["agents"], 1);
    assert_eq!(out["summary"]["memory_mib"], 512);
}

#[test]
fn production_archive_materializer_preserves_bytes_modes_and_mtime() {
    use multiplet_cli::*;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        os::unix::{ffi::OsStringExt, fs::MetadataExt},
    };
    let root = tempfile::tempdir().unwrap();
    let payload = b"content";
    let sha = hex::encode(Sha256::digest(payload));
    fs::create_dir(root.path().join("blobs")).unwrap();
    fs::write(root.path().join("blobs").join(&sha), payload).unwrap();

    let file = |path: &str| json!({"path": path, "mode": 0o755, "size": payload.len(), "sha256": sha, "data": [[0, 0, payload.len()]], "mtime": 13});
    let manifest = json!({
        "format": "multiplet-dataset/v1",
        "files": [file("volume/a"), file(r"volume/dir/raw-\xff")],
        "blobs": [{"sha256": sha, "size": payload.len()}],
    });

    let reader = archive_pull::local_reader(root.path(), manifest).unwrap();
    let entries = reader.entries("").collect::<multiplet_spec::Result<Vec<_>>>().unwrap();
    let out = root.path().join("out");
    restore::materialize(&reader, &out, &entries, "volume", &Default::default(), true, false, 2)
        .unwrap();

    for rel in [b"a".as_slice(), b"dir/raw-\xff".as_slice()] {
        let p = out.join(std::ffi::OsString::from_vec(rel.to_vec()));
        let meta = fs::metadata(&p).unwrap();
        assert_eq!(fs::read(&p).unwrap(), payload);
        assert_eq!(meta.mode() & 0o7777, 0o755);
        assert_eq!(meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128, 13);
    }
}

