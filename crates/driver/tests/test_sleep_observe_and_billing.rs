//! Regression tests for VM sleep/wake observation grace window and sibling-recovery billing.

mod common;

use common::group_a::*;
use common::*;
use driver::doc::Value;
use resources::vms::record::SleepRecord;
use serde_json::json;

fn fake_sleep_record() -> SleepRecord {
    SleepRecord {
        at: 100.0,
        snap_path: "/tmp/vm.snap".into(),
        mem_path: "/tmp/vm.mem".into(),
        sparse_bytes: 1024,
        firecracker: "/usr/bin/firecracker".into(),
        firecracker_sha256: "0".repeat(64),
        kernel: "/usr/share/vmlinux".into(),
        kernel_sha256: "1".repeat(64),
        boot_nonce: "nonce1".into(),
        disk_model: "overlay".into(),
        address: serde_json::from_value(json!({
            "tap": "tap0",
            "ip": "10.0.0.2",
            "gateway": "10.0.0.1",
            "mac": "02:00:00:00:00:01"
        }))
        .unwrap(),
        cgroup: "/sys/fs/cgroup/multiplet.slice/vms/u/a".into(),
    }
}

#[test]
fn stale_waking_since_does_not_hide_dead_vm_while_fresh_waking_since_does() {
    let world = World::new();
    observer(&world.rec);
    let now = kernel::clock::wall_time();
    let work = world.root().join("projects/tiny");
    mkdirs(&work.join("vms/a"));
    let body = json!({
        "vms": [{"id": "a", "cpuQuota": 1, "memoryMiB": 2048}],
        "agents": []
    });
    let request = dict(vec![
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", json!("u")),
        ("spec", dict(vec![("spec", body)])),
    ]);

    // Case 1: waking_since within 120s grace window suppresses vm-process-exited.
    resources::vms::record::update(&work, "a", |r| {
        r.process = None;
        r.sleeping = None;
        r.waking_since = Some(now - 30.0); // 30s ago < 120s
        Ok(())
    })
    .unwrap();
    let obs = observe(&world, &request);
    assert!(
        !kinds(&obs).iter().any(|k| k == "vm-process-exited"),
        "fresh waking_since should suppress vm-process-exited: {obs}"
    );

    // Case 2: stale waking_since (>= 120s old, e.g. host crashed mid-wake) MUST report vm-process-exited!
    resources::vms::record::update(&work, "a", |r| {
        r.process = None;
        r.sleeping = None;
        r.waking_since = Some(now - 200.0); // 200s ago >= 120s
        Ok(())
    })
    .unwrap();
    let obs = observe(&world, &request);
    assert!(
        kinds(&obs).iter().any(|k| k == "vm-process-exited"),
        "stale waking_since must not hide a dead VM: {obs}"
    );
    assert_eq!(obs["healthy"], json!(false));
}

#[test]
fn sibling_recovery_launch_vms_does_not_rebill_sleeping_vm() {
    let world = World::new();
    for call in ["network.taps", "vms.prepare_disk", "vms.start", "vms.ready", "vms.settle_cpu", "vms.startup"] {
        world.rec.on(call, |_| Ok(Value::Null));
    }
    let work = world.root().join("projects/tiny");
    mkdirs(&work.join("runtime"));
    mkdirs(&work.join("images/img"));
    write(&work.join("images/img/prepared.ext4"), "");

    // VM "a" is durably sleeping on disk; VM "b" is awake/recovering.
    resources::vms::record::update(&work, "a", |r| {
        r.process = None;
        r.sleeping = Some(fake_sleep_record());
        Ok(())
    })
    .unwrap();

    let permission = authorize(&work, "u", &["a", "b"]);
    let perm_typed: meter::authority::Permission = driver::driver::typed(&permission).unwrap();

    let host_root = world.root().join("host");
    mkdirs(&host_root);
    let config = json!({
        "controlRoot": s(&world.root()),
        "hostRoot": s(&host_root),
    });
    let host = driver::host::Host::new(config, world.deps()).unwrap();
    host.set_permission(Some(perm_typed));

    let plan: resources::manager::Allocation = serde_json::from_value(json!({
        "vms": [
            {"id": "a", "image": "img", "memoryMiB": 512, "memoryGrantMiB": 512, "vcpu": 1, "resourceContract": 1},
            {"id": "b", "image": "img", "memoryMiB": 512, "memoryGrantMiB": 512, "vcpu": 1, "resourceContract": 1}
        ]
    }))
    .unwrap();
    let addresses = serde_json::from_value(json!({
        "a": {"tap": "tap0", "ip": "10.0.0.2", "gateway": "10.0.0.1", "mac": "02:00:00:00:00:01"},
        "b": {"tap": "tap1", "ip": "10.0.0.3", "gateway": "10.0.0.1", "mac": "02:00:00:00:00:02"}
    }))
    .unwrap();

    host.launch_vms("u", &work, &plan, &addresses, &|_| Ok(()), None, None, None)
        .unwrap();

    // Only awake VM "b" must be billed in the execution meter; sleeping VM "a" must stay excluded.
    let (billed_vms, _) = metered(&work, "u");
    assert_eq!(billed_vms, vec!["b".to_string()], "sleeping VM 'a' must not be re-billed");
}
