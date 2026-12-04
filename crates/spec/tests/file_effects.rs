use base64::Engine;
use multiplet_spec::{
    inputs,
    json,
};
use std::path::PathBuf;

fn load(text: &str) -> serde_json::Value {
    json::parse(text.as_bytes()).unwrap()
}

fn setup_fleet_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("fleet");
    let outside = temp.path().join("fleet-secret");
    std::fs::create_dir_all(root.join("seed")).unwrap();
    std::fs::write(root.join("setup.sh"), b"#!/bin/sh\necho setup\n").unwrap();
    std::fs::write(root.join("start.sh"), b"#!/bin/sh\necho start\n").unwrap();
    std::fs::write(&outside, b"secret\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link.sh")).unwrap();
    (temp, root, outside)
}

#[test]
fn test_v1_and_v1alpha1_inputs_pack_to_assets_and_find_local_seeds() {
    let (_tmp, root, _) = setup_fleet_dir();
    let doc = load(
        r#"{
            "apiVersion": "fleet/v1",
            "kind": "Fleet",
            "spec": {
                "command": "Do the task.",
                "images": {"worker": {"setup": "setup.sh"}},
                "vms": [{"name": "db", "startup": "start.sh"}],
                "agents": [
                    {"name": "w", "vm": {"image": "worker", "startup": "start.sh"}},
                    {"name": "x", "vm": "none"}
                ],
                "storage": {
                    "shared": {"seed": "seed"},
                    "later": {"seed": {"fleet": "earlier-run"}}
                }
            }
        }"#,
    );

    let mut doc = doc;
    let packed = inputs::pack(&mut doc, &root).unwrap();
    let setup_sha = inputs::sha(b"#!/bin/sh\necho setup\n");
    let start_sha = inputs::sha(b"#!/bin/sh\necho start\n");
    assert_eq!(packed.len(), 2);
    assert!(packed.contains_key(&setup_sha));
    assert!(packed.contains_key(&start_sha));

    assert_eq!(inputs::asset_refs(&doc).len(), 3);

    let seeds = inputs::local_seeds(&doc, &root).unwrap();
    assert_eq!(seeds.len(), 1);
    assert_eq!(seeds[0].label, "storage.shared.seed");

    // Startup scripts with env variables are shell-quoted and content-addressed.
    let with_env = load(
        r#"{
            "apiVersion": "fleet/v1alpha1",
            "kind": "Fleet",
            "metadata": {},
            "spec": {
                "command": "Do the task.",
                "vms": [{"id": "solo", "startup": {"file": "start.sh", "env": {"MODE": "fast it's"}}}]
            }
        }"#,
    );
    let assets = inputs::pack(&mut with_env.clone(), &root).unwrap();
    assert_eq!(assets.len(), 1);
    let body = assets.values().next().unwrap();
    let text = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(body.as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(text.contains("export MODE='fast it'\"'\"'s'\n"), "{text}");

    // Existing asset references pass through untouched.
    let existing = load(
        r#"{
            "apiVersion": "fleet/v1alpha1",
            "kind": "Fleet",
            "metadata": {},
            "spec": {
                "command": "Do the task.",
                "images": {"worker": {"base": "golden", "setup": {"asset": "0000000000000000000000000000000000000000000000000000000000000000"}}}
            }
        }"#,
    );
    assert_eq!(
        inputs::pack(&mut existing.clone(), &root).unwrap().len(),
        0
    );
}

#[test]
fn test_inputs_stay_inside_the_fleet_files_directory() {
    let (_tmp, root, outside) = setup_fleet_dir();
    for escape in [outside.to_str().unwrap(), "../fleet-secret", "link.sh"] {
        let file = serde_json::json!(escape);
        for spec in [
            serde_json::json!({"images": {"w": {"setup": file}}}),
            serde_json::json!({"vms": [{"startup": {"file": file, "env": {}}}]}),
        ] {
            let doc = load(
                &serde_json::json!({"apiVersion": "fleet/v1", "kind": "Fleet", "spec": spec})
                    .to_string(),
            );
            let err = inputs::pack(&mut doc.clone(), &root).unwrap_err();
            assert_eq!(err.kind, "SpecError");
            assert!(err.message.contains("outside the fleet file"), "{err}");
        }
        let doc = load(
            &serde_json::json!({"spec": {"storage": {"shared": {"seed": file}}}}).to_string(),
        );
        let err = inputs::local_seeds(&doc, &root).unwrap_err();
        assert_eq!(err.kind, "SpecError");
        assert!(err.message.contains("outside the fleet file"), "{err}");
    }

    // Internal normalized traversal back into fleet dir is allowed.
    let nested = load(r#"{"spec": {"images": {"w": {"setup": "seed/../setup.sh"}}}}"#);
    assert_eq!(
        inputs::pack(&mut nested.clone(), &root).unwrap().len(),
        1
    );
}

#[test]
fn test_input_refusals_and_io_error_propagation() {
    let (_tmp, root, _) = setup_fleet_dir();

    // Directory passed as script is refused.
    let dir_script = load(r#"{"spec": {"images": {"w": {"setup": "seed"}}}}"#);
    let err = inputs::pack(&mut dir_script.clone(), &root).unwrap_err();
    assert_eq!(err.kind, "SpecError");
    assert!(err.message.contains("is a directory"), "{err}");

    // File passed as seed directory is refused.
    let file_seed = load(r#"{"spec": {"storage": {"shared": {"seed": "setup.sh"}}}}"#);
    let err = inputs::local_seeds(&file_seed, &root).unwrap_err();
    assert_eq!(err.kind, "SpecError");
    assert!(err.message.contains("is not a directory"), "{err}");

    // Invalid shell variable name in startup env is refused.
    let bad_env = load(
        r#"{"spec": {"vms": [{"id": "solo", "startup": {"file": "start.sh", "env": {"1BAD": "x"}}}]}}"#,
    );
    let err = inputs::pack(&mut bad_env.clone(), &root).unwrap_err();
    assert_eq!(err.kind, "SpecError");
    assert!(err.message.contains("shell variable"), "{err}");

    // Embedded NUL in path is refused.
    let nul = load(r#"{"spec": {"images": {"w": {"setup": "setup\u0000.sh"}}}}"#);
    assert!(inputs::pack(&mut nul.clone(), &root).is_err());

    // An I/O failure reading a script propagates cleanly: here, one its owner cannot read.
    use std::os::unix::fs::PermissionsExt;
    let script = root.join("setup.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = std::fs::read(&script).unwrap_err();
    let doc = load(r#"{"spec": {"images": {"w": {"setup": "setup.sh"}}}}"#);
    let err = inputs::pack(&mut doc.clone(), &root).unwrap_err();
    assert_eq!(err.message, inputs::file_error(denied, &script).message);
}
