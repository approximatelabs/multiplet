use multiplet_meter::effects::{
    fold,
    log::{self, EffectsLog},
    schema::Effect,
};
use std::path::Path;

#[test]
fn descriptor_close_error_preserves_committed_state() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("CLOSE_TEST_CHILD").is_none() {
        let lib = temp.path().join("close.so");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/writer_fault.c");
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
    let err = multiplet_kernel::fs::atomic_json(&state, &serde_json::json!({})).unwrap_err();
    std::env::remove_var("TEST_CLOSE_FAULT_PATH");
    assert_eq!(err.errno, Some(libc::EIO));
    assert_eq!(std::fs::read_to_string(&state).unwrap(), "{}\n");

    std::env::set_current_dir(root).unwrap();
    let path = Path::new("effects.log");
    log::use_clock(path, "test", std::sync::Arc::new(|| 77));
    log::use_wall(path, std::sync::Arc::new(|| 1.));
    let first = EffectsLog::new(path, true)
        .append(&[Effect::Heartbeat])
        .unwrap();
    assert_eq!(first, 2.into());

    std::env::set_var("TEST_CLOSE_FAULT_PATH", root.join(path));
    let err = EffectsLog::new(path, true)
        .append(&[Effect::Heartbeat])
        .unwrap_err();
    std::env::remove_var("TEST_CLOSE_FAULT_PATH");
    assert_eq!(err.errno, Some(libc::EIO));
    assert_eq!(fold::replay(path).unwrap().seq, 3.into());
}
