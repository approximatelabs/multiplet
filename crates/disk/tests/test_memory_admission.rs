//! Page-cache drop check when copying images.

use std::path::Path;

/// Run under a preloaded posix_fadvise that notes each whole-file DONTNEED.
#[test]
fn test_an_image_copy_drops_its_clean_cache() {
    let directory = tempfile::tempdir().unwrap();
    if std::env::var_os("CACHE_TEST_CHILD").is_none() {
        let lib = directory.path().join("fault.so");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(std::process::Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(&lib).arg(source).arg("-ldl").status().unwrap().success());
        assert!(std::process::Command::new(std::env::current_exe().unwrap()).env("LD_PRELOAD", lib).env("CACHE_TEST_CHILD", "1").status().unwrap().success());
        return;
    }
    let source = directory.path().join("golden.ext4");
    std::fs::write(&source, vec![b'x'; 65536]).unwrap();
    let trace = directory.path().join("advice");
    let target = directory.path().join("out").join("copy.ext4");
    std::env::set_var("DISK_CACHE_ADVICE", &trace);
    let copied = multiplet_disk::images::Images::default().copy_atomic(&source, &target, 600.0);
    std::env::remove_var("DISK_CACHE_ADVICE");
    assert!(copied.unwrap());
    assert_eq!(std::fs::read(&trace).unwrap().len(), 2); // the copy and its source
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&source).unwrap());
}
