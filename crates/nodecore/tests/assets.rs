use nodecore::{
    assets, fleet_secrets as sec,
    inline_apps::materialize,

};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
};

#[test]
fn test_asset_decode_verifies_sha256_and_rejects_bad_input() {
    let sha = "e807d7e2d0e7637cbf3eacccc4e094d7f1bb7d83ad82b0d9b7ae442410953808";
    let valid = serde_json::json!({ sha: "c2V0dXAuc2ggY29udGVudHMK" });
    let (good, errors) = assets::decode_assets(&valid).unwrap().into_parts();
    assert!(errors.is_empty());
    assert_eq!(good.get(sha).map(Vec::as_slice), Some(&b"setup.sh contents\n"[..]));

    // Hash mismatch and bad base64 / bad digest key are reported without accepting bytes.
    let bad = serde_json::json!({ sha: "AQ==", "not-a-sha": "AAA=" });
    let (good, errors) = assets::decode_assets(&bad).unwrap().into_parts();
    assert!(good.is_empty());
    assert_eq!(errors.len(), 2);

    let bad_b64 = serde_json::json!({ sha: "AA?" });
    let (good, errors) = assets::decode_assets(&bad_b64).unwrap().into_parts();
    assert!(good.is_empty());
    assert!(errors[0].contains("not valid base64"));

    // Non-object payload is rejected.
    assert_eq!(assets::decode_assets(&serde_json::json!([])).unwrap_err().kind, kernel::Kind::Control);
}

#[test]
fn binary_upload_writes_only_matching_bytes() {
    let d = tempfile::tempdir().unwrap();
    let data = b"asset bytes";
    let digest = format!("{:x}", Sha256::digest(data));
    assert!(!assets::put_asset(d.path(), &digest, b"different").unwrap());
    assert!(!d.path().join("assets").exists());
    assert!(assets::put_asset(d.path(), &digest, data).unwrap());
    assert!(assets::put_asset(d.path(), &digest, data).unwrap());
    assert_eq!(fs::read(d.path().join("assets").join(digest)).unwrap(), data);
}

#[test]
fn test_concurrent_uploads_of_one_asset_both_succeed() {
    let data = b"setup.sh contents\n";
    let digest = format!("{:x}", Sha256::digest(data));
    let supplied = serde_json::json!({ &digest: "c2V0dXAuc2ggY29udGVudHMK" });
    // Many rounds of eight uploads of one asset at once: each stages under its own name,
    // every one succeeds, one file is left and no staged file.
    for _ in 0..25 {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let uploads: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| {
                    start.wait();
                    assets::decode_assets(&supplied)?.store(root)
                }))
                .collect();
            for upload in uploads {
                upload.join().unwrap().unwrap();
            }
        });
        assert_eq!(fs::read(root.join("assets").join(&digest)).unwrap(), data);
        assert_eq!(
            fs::read_dir(root.join("assets"))
                .unwrap()
                .map(|v| v.unwrap().file_name().to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            vec![digest.clone()]
        );
    }
}

#[test]
fn test_secret_storage_enforces_private_modes_and_rejects_traversal_and_bad_values() {
    let d = tempfile::tempdir().unwrap();
    sec::put(d.path(), "f", "one-key", "sk-test=1").unwrap();
    assert_eq!(fs::metadata(d.path().join("secrets")).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(d.path().join("secrets/f")).unwrap().permissions().mode() & 0o777, 0o700);
    let env = d.path().join("secrets/f/one-key.env");
    assert_eq!(fs::metadata(&env).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&env).unwrap(), "MODEL_ENDPOINT_KEY=sk-test=1\n");

    for bad_name in ["", "../escape", "9key", "UPPER"] {
        let tmp = tempfile::tempdir().unwrap();
        let err = sec::put(tmp.path(), "f", bad_name, "valid").unwrap_err();
        assert_eq!(err.kind, kernel::Kind::Control);
        assert!(!tmp.path().join("secrets").exists());
    }
    for bad_val in ["", "has space", "line1\nline2", "\u{03a9}"] {
        let tmp = tempfile::tempdir().unwrap();
        let err = sec::put(tmp.path(), "f", "good-key", bad_val).unwrap_err();
        assert_eq!(err.kind, kernel::Kind::Control);
        assert!(!tmp.path().join("secrets").exists());
    }
}

#[test]
fn test_inline_app_materialization_rewrites_imports_and_detects_manifest_tampering() {
    let d = tempfile::tempdir().unwrap();
    let sdk = d.path().join("sdk/views");
    let view = sdk.join("multiplet/session.tsx");
    fs::create_dir_all(view.parent().unwrap()).unwrap();
    fs::write(&view, "original session").unwrap();
    let code = "import \"@affordance/multiplet/session.tsx\";\nimport \"./helper.tsx\";";
    let app = serde_json::json!({"code": code, "files": {"helper.tsx": "export const x = 7;"}});
    let work = d.path().join("one");

    let entry = materialize(&work, &app, &sdk).unwrap();
    // The snapshot is named by the digest of its files and the library it points into.
    let identity = serde_json::json!({"files": {"app.tsx": code, "helper.tsx": "export const x = 7;"}, "current_library": sdk});
    let digest = format!("{:x}", sha2::Sha256::digest(kernel::json::canonical_text(&identity).unwrap()));
    let snapshot_dir = work.join("runtime/inline-apps").join(digest);
    assert_eq!(entry, snapshot_dir.join("source/app.tsx"));
    assert_eq!(
        fs::read_to_string(&entry).unwrap(),
        format!("import \"{}/multiplet/session.tsx\";\nimport \"./helper.tsx\";", sdk.display())
    );
    assert_eq!(fs::read_to_string(snapshot_dir.join("source/helper.tsx")).unwrap(), "export const x = 7;");
    assert_eq!(
        fs::read_to_string(snapshot_dir.join("sources.json")).unwrap(),
        r#"{"app.tsx":"import \"@affordance/multiplet/session.tsx\";\nimport \"./helper.tsx\";","helper.tsx":"export const x = 7;"}"#
    );
    // Idempotent when untouched; tampering with sources.json is caught.
    assert_eq!(materialize(&work, &app, &sdk).unwrap(), entry);
    fs::write(snapshot_dir.join("sources.json"), "{}").unwrap();
    let err = materialize(&work, &app, &sdk).unwrap_err();
    assert_eq!(err.kind, kernel::Kind::Control);
    assert!(err.to_string().contains("differs from its manifest"));

    // Missing library import fails without leaving partial snapshot directories.
    let missing = serde_json::json!({"code": "import \"@affordance/missing.tsx\";"});
    let work2 = d.path().join("two");
    let err = materialize(&work2, &missing, &sdk).unwrap_err();
    assert_eq!(err.kind, kernel::Kind::Control);
    assert!(err.to_string().contains("current Affordance library has no missing.tsx"), "{err}");
    assert_eq!(fs::read_dir(work2.join("runtime/inline-apps")).unwrap().count(), 0);

    // An app the fleet file's rules refuse is refused here too.
    assert!(materialize(&d.path().join("three"), &serde_json::json!({"code": 7}), &sdk).is_err());
}
