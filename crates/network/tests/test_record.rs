//! The network section of a fleet's record (src/record.rs): the one holder of a slot lease,
//! the collision check on kernel names, and teardown by exactly what the section names.
mod common;

use network::record::{self, Installed, Lease};
use serde_json::json;
use std::path::{Path, PathBuf};

fn workspace(root: &Path, name: &str) -> PathBuf {
    root.join("projects").join(name)
}

fn rows(uid: &str, slot: u8) -> network::network::AddressMap {
    let vms = common::vm_policy(&[json!({"id": "vm-0", "network": {"internet": true}})]);
    network::network::address_map(uid, slot, &vms, None).unwrap()
}

#[test]
fn a_slot_is_free_iff_no_section_leases_it_and_a_fleet_keeps_its_own() {
    let root = tempfile::tempdir().unwrap();
    let (a, b, c) = (workspace(root.path(), "a"), workspace(root.path(), "b"), workspace(root.path(), "c"));
    record::hold(&a, "aaaaaaa000000001", 128, rows("aaaaaaa000000001", 128)).unwrap();
    // A leases 128: B gets 129.
    let (slot, _) = record::lease(root.path(), &b, "bbbbbbb000000001", 128..240).unwrap();
    assert_eq!(slot, 129);
    record::hold(&b, "bbbbbbb000000001", slot, rows("bbbbbbb000000001", slot)).unwrap();
    // A releases its lease: 128 is free for C, its addresses moved there.
    record::update(&a, |n| Ok(n.lease = Lease::Released)).unwrap();
    let (slot, addresses) = record::lease(root.path(), &c, "ccccccc000000001", 128..240).unwrap();
    assert_eq!(slot, 128);
    assert!(addresses.is_empty(), "a new fleet has no addresses yet");
    // B starting again keeps its own slot; A, starting again while C holds 128, moves.
    assert_eq!(record::lease(root.path(), &b, "bbbbbbb000000001", 128..240).unwrap().0, 129);
    record::hold(&c, "ccccccc000000001", 128, rows("ccccccc000000001", 128)).unwrap();
    let (slot, moved) = record::lease(root.path(), &a, "aaaaaaa000000001", 128..240).unwrap();
    assert_eq!(slot, 130);
    assert_eq!(moved["vm-0"].ip.unwrap().to_string(), "10.130.1.2");
    // Every slot leased: refused.
    let error = record::lease(root.path(), &a, "aaaaaaa000000001", 128..130).unwrap_err();
    assert_eq!(error.to_string(), "all project network leases are allocated");
}

#[test]
fn a_fleet_whose_kernel_names_would_collide_with_another_is_refused_before_anything_is_created() {
    let root = tempfile::tempdir().unwrap();
    record::hold(&workspace(root.path(), "a"), "abcdef0111111111", 128, rows("abcdef0111111111", 128)).unwrap();
    let error = record::lease(root.path(), &workspace(root.path(), "b"), "abcdef0222222222", 128..240).unwrap_err();
    assert!(error.to_string().contains("begins with the same 7 characters as the fleet at"), "{error}");
    assert_eq!(record::read(&workspace(root.path(), "b")).unwrap(), record::Network::default(), "nothing recorded for it");
    // Once the other is released and names nothing, the uid is free to use.
    record::update(&workspace(root.path(), "a"), |n| Ok(n.lease = Lease::Released)).unwrap();
    assert!(record::lease(root.path(), &workspace(root.path(), "b"), "abcdef0222222222", 128..240).is_ok());
}

#[test]
fn a_released_section_names_nothing_and_a_repeated_teardown_runs_no_command() {
    let root = tempfile::tempdir().unwrap();
    let work = workspace(root.path(), "a");
    record::hold(&work, "abcdef0123456789", 128, rows("abcdef0123456789", 128)).unwrap();
    record::update(&work, |n| Ok(n.lease = Lease::Released)).unwrap();
    // A released section with nothing named runs no command (here none could succeed:
    // the test is not root).
    record::teardown(&work, "abcdef0123456789", None).unwrap();
    assert_eq!(record::read(&work).unwrap().installed, Installed::default());
}

#[test]
fn a_stop_before_network_setup_preserves_the_running_fleets_record() {
    let root = tempfile::tempdir().unwrap();
    let work = workspace(root.path(), "running");
    let uid = "abcdef0123456789";
    let vms = common::vm_policy(&[json!({"id": "vm-0", "network": {"internet": true}})]);
    record::hold(&work, uid, 128, rows(uid, 128)).unwrap();
    record::update(&work, |n| {
        n.installed.devices.push(network::wireguard::device(uid, 0));
        n.installed.chains.push("MPABCDEF0123F".into());
        Ok(())
    }).unwrap();
    let file = kernel::fleet_record::home(&work).unwrap().join(kernel::fleet_record::NAME);
    let bytes = std::fs::read(&file).unwrap();
    let error = record::setup(&work, uid, &vms, None, &|waiting| {
        assert_eq!(waiting[0].id, "vm-0");
        Err(network::Error::StopPreempted)
    }).unwrap_err();
    assert_eq!(error, network::Error::StopPreempted);
    assert_eq!(std::fs::read(file).unwrap(), bytes);
}

#[test]
fn setup_observes_a_lease_released_during_the_wait() {
    let root = tempfile::tempdir().unwrap();
    let work = workspace(root.path(), "running");
    let uid = "abcdef0123456789";
    // A stale read would fail planning the missing address before it could touch the kernel.
    multiplet_config::set_thread(Default::default());
    let vms = common::vm_policy(&[json!({"id": "vm-0", "network": {"internet": true}})]);
    record::hold(&work, uid, 128, Default::default()).unwrap();
    let error = record::setup(&work, uid, &vms, None, &|_| {
        record::update(&work, |n| Ok(n.lease = Lease::Released))?;
        Ok(0.0)
    }).unwrap_err();
    assert_eq!(error, network::Error::control("the fleet's network section leases no slot: it is not set up"));
}
