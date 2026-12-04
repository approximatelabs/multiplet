//! The jailer platform checks, ids and the VM monitor socket guard. The jail itself
//! (uid leases, chroot ownership, PID handoff, namespaces) needs root and is exercised by
//! the acceptance runs on real VMs.

#[path = "vms_common/mod.rs"] mod common;

use common::*;
use serde_json::json;
use std::fs;
use resources::vms::{jail, Error};


fn assert_raises(result: resources::vms::Result<impl std::fmt::Debug>, class: &str, pattern: &str) -> Error {
    let error = result.expect_err("an error was expected");
    if class == "ControlError" {
        assert!(error.is_control(), "{error}");
    } else {
        assert_eq!(class_of(&error), class, "{error}");
    }
    assert!(regex::Regex::new(pattern).unwrap().is_match(&error.message), "{:?} does not match {pattern:?}", error.message);
    error
}

#[test]
fn test_the_range_is_validated() {
    for bad in [json!({"base": 0, "count": 10}), json!({"base": (1i64 << 31) - 5, "count": 10}), json!({"base": 100_000, "count": 0})] {
        let error = jail::id_range(&platform_of(&json!({"jailIds": bad}))).expect_err(&bad.to_string());
        assert!(error.is_control(), "{bad} {error}");
    }
    // A non-integer is refused while reading the platform, before the range check.
    for bad in [json!({"base": "1", "count": 1}), json!({"base": true, "count": 1})] {
        let error = resources::vms::Platform::parse(&json!({"jailIds": bad})).expect_err(&bad.to_string());
        assert_eq!(error.kind, resources::vms::Kind::Invalid, "{bad} {error}");
    }
    assert_eq!(jail::id_range(&platform_of(&json!({}))).unwrap(), (jail::ID_BASE, jail::ID_COUNT));
}

#[test]
fn test_jail_ids_are_valid_jailer_ids() {
    let jid = jail::jail_id("0123456789abcdef", "agent-0001");
    assert!(regex::Regex::new(r"^[a-zA-Z0-9-]{1,64}$").unwrap().is_match(&jid));
    assert_ne!(jid, jail::jail_id("0123456789abcdef", "agent-0002"));
}

#[test]
fn test_a_platform_without_the_jailer_is_refused() {
    assert_raises(jail::jailer(&platform_of(&json!({"firecracker": "/fc"}))), "ControlError", "jailer");
}

#[test]
fn test_connect_reaches_the_vmm_socket_and_refuses_symlinks_the_vmm_planted() {
    let dir = tempdir();
    let tmp = resolved(&dir);
    let chroot = tmp.join("jail/firecracker/mp-x/root");
    fs::create_dir_all(chroot.join("run")).unwrap();
    let path = chroot.join("run/firecracker.socket");
    let _server = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let client = jail::connect(&path, 2.0).unwrap();
    drop(client);
    // A VMM that swapped its socket or run/ for a symlink to another host socket.
    let other = tmp.join("other");
    fs::create_dir(&other).unwrap();
    fs::rename(&path, other.join("host.sock")).unwrap();
    std::os::unix::fs::symlink(other.join("host.sock"), &path).unwrap();
    let refused = jail::connect(&path, 2.0).unwrap_err();
    assert!(refused.is_control(), "{refused:?}");
    assert!(refused.message.contains("symlink"), "{refused:?}");
    fs::remove_file(&path).unwrap();
    fs::rename(chroot.join("run"), chroot.join("run.real")).unwrap();
    std::os::unix::fs::symlink(&other, chroot.join("run")).unwrap();
    let refused = jail::connect(&chroot.join("run/host.sock"), 2.0).unwrap_err();
    assert!(refused.is_control(), "{refused:?}");
    assert!(refused.message.contains("symlink"), "{refused:?}");
    fs::write(chroot.join("run.real/plain"), "not a socket").unwrap();
    let refused = jail::connect(&chroot.join("run.real/plain"), 2.0).unwrap_err();
    assert!(refused.is_control(), "{refused:?}");
    assert!(refused.message.contains("not a socket"), "{refused:?}");
}


#[test]
fn test_the_vm_monitor_logs_to_its_own_file_in_the_chroot() {
    let dir = tempdir();
    let firecracker = dir.path().join("firecracker");
    fs::write(&firecracker, b"").unwrap();
    let config = platform_of(&json!({"jailer": "/j", "firecracker": firecracker}));
    let argv = jail::argv(&config, "mp-x", 1, 1, std::path::Path::new("/w/jail"), std::path::Path::new("/sys/fs/cgroup/pool/vm"), std::path::Path::new("/run/netns/t")).unwrap();
    assert_eq!(argv[argv.len() - 2..], ["--log-path".to_string(), format!("/{}", jail::LOG)]);
}
