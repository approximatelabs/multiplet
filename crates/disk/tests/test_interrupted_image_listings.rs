mod common;

use common::Node;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

#[test]
fn interrupted_image_listings() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("DISK_LISTING_CHILD").is_none() {
        let lib = temp.path().join("scan.so");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&lib)
            .arg(source)
            .arg("-ldl")
            .status()
            .unwrap()
            .success());
        assert!(Command::new(std::env::current_exe().unwrap())
            .env("LD_PRELOAD", lib)
            .env("DISK_LISTING_CHILD", "1")
            .status()
            .unwrap()
            .success());
        return;
    }
    let node = Node::new();
    let work = node.work("f");
    let image = work.join("images/vm/prepared.ext4");
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(image, b"x").unwrap();
    std::env::set_var("DISK_SCAN_FAULT", work.join("images"));
    node.quotas
        .admit("f", &work, &common::spec(0, json!({})), &[])
        .unwrap();
    let status: Value =
        serde_json::from_slice(&fs::read(node.quotas.root.join("fleets/f.json")).unwrap()).unwrap();
    let images = multiplet_disk::images::Images::default();
    fs::write(temp.path().join("src"), b"image").unwrap();
    let stale = temp.path().join(".target.a.partial");
    let file = fs::File::create(&stale).unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    std::env::set_var("DISK_SCAN_FAULT", temp.path());
    let copied = images
        .copy_atomic(&temp.path().join("src"), &temp.path().join("target"), 600.)
        .unwrap();
    assert_eq!(status["overhead"]["images_bytes"].as_u64(), Some(0));
    assert!(copied && stale.exists());
}
