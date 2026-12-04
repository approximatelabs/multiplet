mod common;

use serde_json::json;
use std::path::Path;

#[test]
fn descriptor_close_errors_are_not_silently_dropped() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("CLOSE_TEST_CHILD").is_none() {
        let lib = temp.path().join("close.so");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&lib)
            .arg(source)
            .arg("-ldl")
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .env("LD_PRELOAD", lib)
            .env("CLOSE_TEST_CHILD", "1")
            .status()
            .unwrap()
            .success());
        return;
    }

    let root = temp.path();
    let state = root.join("state");
    std::env::set_var("TEST_CLOSE_FAULT_PATH", root);
    let err = multiplet_disk::exports::system::atomic_json(&state, &json!({})).unwrap_err();
    std::env::remove_var("TEST_CLOSE_FAULT_PATH");
    assert!(err.errno() == Some(libc::EIO), "{err:?}");
    assert_eq!(std::fs::read_to_string(&state).unwrap(), "{}\n");

    let source = root.join("src");
    std::fs::write(&source, []).unwrap();
    let images = multiplet_disk::images::Images::default();
    std::env::set_var("TEST_CLOSE_FAULT_PATH", ".partial");
    let err = images.copy_atomic(&source, &root.join("dst"), 60.0).unwrap_err();
    std::env::remove_var("TEST_CLOSE_FAULT_PATH");
    assert!(err.errno() == Some(libc::EIO), "{err:?}");
    assert!(!root.join("dst").exists()); // the copy never ran
    let partials = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|x| x == "partial"))
        .count();
    assert_eq!(partials, 1);
}
