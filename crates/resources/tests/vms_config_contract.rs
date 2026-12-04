//! Native Rust VM configuration, Firecracker socket, NFS identity, and guest readiness guards (US-10, US-42, SR-05).

#[path = "vms_common/mod.rs"] mod common;

use common::{address_of, platform_of, vm_of};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
use resources::vms::model::Volume;
use resources::vms::{config, disks};

#[test]
fn nfs_uses_host_cpu_count() {
    let mut cpus: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&cpus), &mut cpus) },
        0
    );
    let original = cpus;
    let mut selected = 0;
    for n in 0..libc::CPU_SETSIZE as usize {
        if unsafe { libc::CPU_ISSET(n, &cpus) } {
            selected += 1;
            if selected > 4 {
                unsafe { libc::CPU_CLR(n, &mut cpus) };
            }
        }
    }
    assert_eq!(
        unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&cpus), &cpus) },
        0
    );
    let quota = resources::vms::cgroups::nfs_cpu_quota_us(&resources::vms::peers::Profile::default());
    assert_eq!(
        unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&original), &original) },
        0
    );
    let total = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) } as i64;
    let share = total.min(resources::vms::cgroups::NFS_CPU_FLOOR.max(total / resources::vms::cgroups::NFS_CPU_SHARE));
    assert_eq!(quota, share * resources::vms::cgroups::CPU_PERIOD_US);
}

#[test]
fn test_vm_config_overlay_balloon_nfs_identity_and_volumes() {
    let vm = json!({
        "id": "vm-0",
        "vcpu": 2,
        "memoryMiB": 1024,
        "memoryLimitMiB": 2048,
        "network": {"internet": false, "capture": "connections", "captureContent": false}
    });
    let address = json!({
        "ip": "10.128.1.2",
        "gateway": "10.128.1.1",
        "mac": "02:ac:80:01:02:01",
        "tap": "mtabc0000"
    });
    let platform = json!({"kernel": "/k/vmlinux", "extraBootArgs": "quiet"});
    let volumes: Vec<Volume> = vec![
        serde_json::from_value(json!({"name": "atlas", "mount": "/data/atlas", "readOnly": true, "scope": "fleet"})).unwrap(),
        serde_json::from_value(json!({"name": "shared", "mount": "/shared", "readOnly": false, "scope": "vm"})).unwrap(),
    ];
    let features = BTreeSet::from(["volume-mounts".to_string()]);
    let vm = vm_of(vm);
    let address = address_of(address);
    let platform = platform_of(&platform);

    // Overlay mode attaches rootfs read-only and upper writable, sets balloon deflate_on_oom=false,
    // appends extra boot args, and encodes every volume mount.
    let cfg = config::firecracker_config(
        "fleet-a",
        &vm,
        &address,
        &platform,
        Path::new("/d/rootfs.ext4"),
        Some(5000),
        Some(Path::new("/d/upper.ext4")),
        None,
        &volumes,
        &features,
    )
    .unwrap();
    assert_eq!(cfg.drives.len(), 2);
    assert_eq!(cfg.drives[0].drive_id, "rootfs");
    assert!(cfg.drives[0].is_read_only);
    assert_eq!(cfg.drives[1].drive_id, "upper");
    assert!(!cfg.drives[1].is_read_only);
    assert_eq!(cfg.machine_config.vcpu_count, 2);
    assert_eq!(cfg.machine_config.mem_size_mib, 2048);
    let balloon = cfg.balloon.as_ref().unwrap();
    assert!(!balloon.deflate_on_oom);
    assert_eq!(balloon.amount_mib, 1024); // capped at limit - guarantee
    let boot_args = cfg.boot_source.boot_args.as_str();
    assert!(boot_args.contains("quiet"));
    assert!(boot_args.contains("mem_guarantee_mib=1024"));
    assert!(boot_args.contains("/data/atlas"));
    assert!(boot_args.contains("/shared"));

    // NFS client identities are distinct across fleets, VMs, and ambiguous concatenations,
    // fit the kernel parameter limit, and cannot inject kernel arguments.
    let id_a = config::nfs_client_identity("fleet-a", "vm-0").unwrap();
    let id_b = config::nfs_client_identity("fleet-b", "vm-0").unwrap();
    let id_c = config::nfs_client_identity("fleet-", "avm-0").unwrap();
    assert_ne!(id_a, id_b);
    assert_ne!(id_a, id_c);
    assert!(id_a.len() <= 64);
    let injected = config::nfs_client_identity("f init=/bin/sh", "v").unwrap();
    assert!(!injected.contains(' ') && !injected.contains("init="));

    // Unknown disk model is rejected.
    assert!(disks::disk_model(&platform_of(&json!({"diskModel": "bogus"}))).is_err());
    assert_eq!(disks::disk_model(&platform_of(&json!({}))).unwrap(), "overlay");
}

