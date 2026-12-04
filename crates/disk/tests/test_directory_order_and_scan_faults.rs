use serde_json::json;
use std::path::Path;
#[test]
fn directory_order_and_interrupted_scan() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("CLOSE_TEST_CHILD").is_none() {
        let lib = temp.path().join("close.so");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(std::process::Command::new("cc").args(["-shared","-fPIC","-o"]).arg(&lib).arg(source).arg("-ldl").status().unwrap().success());
        assert!(std::process::Command::new(std::env::current_exe().unwrap()).env("LD_PRELOAD",lib).env("CLOSE_TEST_CHILD","1").status().unwrap().success());
        return;
    }

    use common::Node;
    use std::{sync::Arc,ffi::OsStr,os::unix::ffi::OsStrExt};
    let node=Node::new();
    let work=node.work("f");
    let spec=common::spec(1,json!({}));
    node.quotas.admit("f",&work,&spec,&[]).unwrap();
    let raw=work.join(OsStr::from_bytes(b"\xff"));
    let other=work.join("\u{e000}");
    for path in [&raw,&other] {
        std::fs::create_dir(path).unwrap();
        node.xfs.state.lock().unwrap().assigned.insert(multiplet_disk::exports::text::fsdecode(path.as_os_str()),0.into());
    }
    let raw_key = multiplet_disk::exports::text::fsdecode(raw.as_os_str());
    node.xfs.fail_where(Some(Arc::new(move |p|p == raw_key)));
    node.quotas.admit("f",&work,&spec,&[]).unwrap_err();
    let changed=node.xfs.assigned()[other.to_str().unwrap()]!=0;
    let mount=work.join("images/x/mount");
    let ssh=mount.join("etc/ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    let key=ssh.join("ssh_host_a");
    std::fs::write(&key,[]).unwrap();
    std::fs::create_dir_all(mount.join("usr/local/sbin")).unwrap();
    let boot=work.join("boot");
    std::fs::write(&boot,[]).unwrap();
    std::env::set_var("DISK_SCAN_FAULT",&ssh);
    multiplet_disk::images::prepare_mounted(&mount,&boot,Some(&boot)).unwrap();
    std::env::remove_var("DISK_SCAN_FAULT");
    assert!(!changed);
    assert!(key.exists());
}
mod common;
