use super::*;
use std::os::unix::fs::symlink;

#[test]
fn diagnose_ganesha_and_distinguish_kernel_wildcard_sockets_from_fleet_sockets() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("net"))?;
    fs::create_dir_all(root.join("arch/ganesha"))?;
    fs::File::create(root.join("arch/ganesha/libfsalvfs.so"))?;
    let check = |version, enabled| {
        let mut errors = Vec::new();
        nfs_problems(root, root, version, enabled, &mut errors);
        errors.join("\n")
    };
    let qualified = "1:4.3-8ubuntu1";
    assert!(check(qualified, false).is_empty());
    assert!(check("", false).contains("missing"));
    assert!(check("7.0-1", false).contains("NFS-Ganesha 4.3"));
    fs::remove_file(root.join("arch/ganesha/libfsalvfs.so"))?;
    assert!(check(qualified, false).contains("VFS backend"));
    fs::File::create(root.join("arch/ganesha/libfsalvfs.so"))?;
    let table = |local: &str| format!("header\n0: {local} peer 0A q t r 0 0 73991 1\n");
    fs::write(root.join("net/tcp"), table("018C800A:0801"))?;
    assert!(check(qualified, false).is_empty());
    assert!(check(qualified, true).contains("next boot"));
    fs::write(root.join("net/tcp6"), table("00000000000000000000000000000000:0801"))?;
    let kernel = check(qualified, true);
    assert!(kernel.contains("Never stop it"));
    assert!(!kernel.contains("mask --now"));
    fs::create_dir_all(root.join("103/fd"))?;
    symlink("socket:[73991]", root.join("103/fd/9"))?;
    assert!(check(qualified, false).contains("mask --now nfs-ganesha"));
    Ok(())
}

#[test]
fn identify_account_and_subordinate_range_collisions_at_the_actual_boundaries() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    fs::write(dir.join("passwd"), "before:x:49:0\ninside:x:51:0\n")?;
    fs::write(dir.join("group"), "after:x:53:\nlast:x:52:\n")?;
    fs::write(dir.join("subuid"), "overlap:47:4\ntouches:47:3\n")?;
    fs::write(dir.join("subgid"), "touches:53:4\n")?;
    let mut errors = vec![];
    let cfg = JailIdsConfig {
        base: Some(50),
        count: Some(3),
    };
    check_jail_ids(Some(&cfg), dir, &mut errors)?;
    assert_eq!(errors.len(), 3);
    for name in ["inside", "last", "overlap"] {
        assert!(errors.iter().any(|e| e.contains(name)));
    }
    Ok(())
}


#[test]
fn all_platform_limits_are_checked_by_the_config_store() -> Result<()> {
    // What preflight reports: the values the config store would refuse at import.
    let platform_errors = |text: &str| -> Result<Vec<String>> { Ok(multiplet_config::from_platform(&serde_json::from_str(text)?).1) };
    assert!(platform_errors("{}")?.is_empty());
    assert!(platform_errors(r#"{"limits":{"max_agents_per_fleet":64}}"#)?.is_empty());
    assert!(platform_errors(r#"{"limits":5}"#)?[0].contains("must be an object"));
    let errors =
        platform_errors(r#"{"limits":{"example_unknown_limit":1,"max_vm_cpu":64,"max_agents_per_fleet":true}}"#)?;
    assert_eq!(errors.len(), 3);
    for key in ["example_unknown_limit", "max_vm_cpu", "max_agents_per_fleet"] {
        assert!(errors.iter().any(|e| e.contains(key)));
    }
    Ok(())
}

#[test]
fn loop_images_require_both_direct_io_and_safe_attachment_reuse() {
    let device = Path::new("/dev/null");
    assert!(loop_problem(device, "--direct-io --nooverlap").is_none());
    assert!(loop_problem(device, "--direct-io").unwrap().contains("no --nooverlap"));
    assert!(loop_problem(device, "--nooverlap").unwrap().contains("no --direct-io"));
    assert!(loop_problem(Path::new("/does-not-exist/loop-control"), "")
        .unwrap()
        .contains("is missing"));
    for tool in ["mkfs.xfs", "losetup", "mount", "umount", "ldd", "xfs_quota", "setpriv"] {
        assert!(TOOLS.iter().any(|(_, tools)| tools.contains(&tool)));
    }
}
