//! Native Rust guards for XFS quota reporting/enforcement, image tools, ext4 reading, and failure recovery.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::imagesys::*;
use common::*;
use multiplet_disk::disk_quota::{self, Backend};
use multiplet_disk::errors::Result;
use multiplet_disk::images::{self, Images};
use num_bigint::BigInt;
use serde_json::{json, Value};

fn set_of(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn xfs_report_parses_block_and_inode_usage() {
    let report = disk_quota::parse_report(
        "Project ID Used Soft Hard Warn/Grace\n#9 4 0 0 00 [------]\n#2 10 0 0 00 [------]\n",
        "#9 12 0 0 00 [------]\n#2 3 0 0 00 [------]\n");
    let keys: Vec<i64> = report.keys().map(|k| k.to_string().parse().unwrap()).collect();
    assert_eq!(keys, vec![9, 2]);
    assert_eq!(report[&BigInt::from(9)].bytes, BigInt::from(4 * 1024));
    assert_eq!(report[&BigInt::from(9)].inodes, BigInt::from(12));
    assert_eq!(report[&BigInt::from(2)].bytes, BigInt::from(10 * 1024));
    assert_eq!(report[&BigInt::from(2)].inodes, BigInt::from(3));
}

#[test]
fn image_tool_argv_confines_process_and_passes_fd() {
    let argv = images::image_tool_argv(&["debugfs", "-w", "-f", "-"], 7, 1 << 30, 300.0).unwrap();
    assert_eq!(argv[0], "unshare");
    assert!(argv.contains(&"--net".to_string()));
    assert!(argv.contains(&"--pid".to_string()));
    assert!(argv.contains(&"--kill-child".to_string()));
    assert!(argv.contains(&"setpriv".to_string()));
    assert!(argv.contains(&"--no-new-privs".to_string()));
    assert!(argv.contains(&"--pdeathsig=KILL".to_string()));
    assert!(argv.contains(&"--cpu=300".to_string()));
    assert!(argv.contains(&"--fsize=1073741824".to_string()));
    assert_eq!(argv.last().map(String::as_str), Some("/proc/self/fd/7"));
}

#[test]
fn parse_guest_features_reads_header_within_first_twenty_lines() {
    assert_eq!(
        images::parse_guest_features(
            "#!/bin/bash\n# multiplet-guest-features: ready-marker overlay-root volume-mounts\nset -eu\n"
        ),
        set_of(&["overlay-root", "ready-marker", "volume-mounts"])
    );
    assert_eq!(images::parse_guest_features("#!/bin/sh\necho old\n"), BTreeSet::new());
    let line20 = format!("{}# multiplet-guest-features: twentieth\n", "\n".repeat(19));
    assert_eq!(images::parse_guest_features(&line20), set_of(&["twentieth"]));
    let line21 = format!("{}# multiplet-guest-features: too-late\n", "\n".repeat(20));
    assert_eq!(images::parse_guest_features(&line21), BTreeSet::new());
    assert_eq!(
        images::parse_guest_features(" # multiplet-guest-features: indented\n"),
        BTreeSet::new()
    );
}

#[test]
fn authorized_line_normalizes_the_public_key() {
    let dir = tempfile::tempdir().unwrap();
    let pubkey = dir.path().join("id.pub");
    std::fs::write(&pubkey, "ssh-ed25519 AAAA root@node-name extra\n").unwrap();
    assert_eq!(images::authorized_line(&pubkey).unwrap(), "ssh-ed25519 AAAA\n");
    assert!(images::authorized_line(&dir.path().join("missing.pub")).is_err());


}

#[test]
fn authorize_verifies_key_owner_mode_and_contents() {
    let dir = scratch();
    let root = dir.path().canonicalize().unwrap();
    let pubkey = root.join("id.pub");
    std::fs::write(&pubkey, "ssh-ed25519 AAAA root@node\n").unwrap();
    std::fs::create_dir(root.join("empty")).unwrap();
    // The edit runs, then `tamper` changes what it wrote: the key read back must be refused.
    let run_case = |tamper: &'static str| -> Result<()> {
        let image = root.join("prepared.ext4");
        ext4_image(&image, &root.join("empty"), 8);
        let sys = FakeSys::default();
        set(&sys.image_tool, Box::new(move |tool: &[&str], image: &Path, input: Option<&str>, _: f64| {
            unconfined(tool, image, input.map(|script| format!("{script}{tamper}")).as_deref())
        }));
        let (images, _) = images_over(sys);
        images.authorize(&image, &pubkey)
    };
    run_case("").unwrap();
    for tamper in ["sif /home/agent/.ssh/authorized_keys mode 0100644\n", "sif /home/agent/.ssh/authorized_keys uid 0\n",
                   "sif /home/agent/.ssh/authorized_keys size 4\n"] {
        assert!(run_case(tamper).unwrap_err().to_string().contains("could not write the fleet key"), "{tamper}");
    }
}

#[test]
fn copy_atomic_sweeps_stale_partials_and_cleans_up_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let src = root.join("prepared.ext4");
    std::fs::write(&src, b"ext4-payload").unwrap();
    let dst = root.join("store/tag/root.ext4");
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();

    let stale = dst.parent().unwrap().join(".root.ext4.old.partial");
    let fresh = dst.parent().unwrap().join(".root.ext4.new.partial");
    std::fs::write(&stale, b"x").unwrap();
    std::fs::write(&fresh, b"x").unwrap();
    stale.metadata().unwrap();
    std::fs::File::options().write(true).open(&stale).unwrap()
        .set_modified(std::time::UNIX_EPOCH).unwrap();

    // A failed copy (cp: no such source) removes its own partial and leaves the target absent.
    let images = Images::default();
    assert!(images.copy_atomic(&root.join("missing.ext4"), &dst, 60.0).is_err());
    assert!(!dst.exists());

    // A copy writes the target, sweeps the stale partial and keeps the fresh one.
    assert!(images.copy_atomic(&src, &dst, 60.0).unwrap());
    assert!(!images.copy_atomic(&src, &dst, 60.0).unwrap()); // already exists
    assert_eq!(std::fs::read(&dst).unwrap(), b"ext4-payload");
    assert!(!stale.exists());
    assert!(fresh.exists());
    assert_eq!(std::fs::read_dir(dst.parent().unwrap()).unwrap().count(), 2); // the target and the fresh partial
}

#[test]
fn base_copy_strips_host_keys_and_swap_and_rejects_fifo() {
    let dir = scratch(); // cp --reflink=always: the scratch filesystem has reflinks
    let root = dir.path().canonicalize().unwrap();
    let work = root.join("w");
    let golden = root.join("golden.ext4");
    std::fs::write(&golden, b"golden").unwrap();
    std::fs::create_dir(root.join("guest")).unwrap();
    let boot = root.join("guest/agent-boot");
    std::fs::write(&boot, "#!/bin/sh\n# multiplet-guest-features: volume-mounts\n").unwrap();
    std::fs::write(root.join("guest/aff-watch"), b"watch").unwrap();

    // The test's loop mount is the directory itself: the golden disk's tree is put there.
    let mount = work.join("images/x/mount");
    std::fs::create_dir_all(mount.join("usr/local/sbin")).unwrap();
    std::fs::create_dir_all(mount.join("etc/ssh")).unwrap();
    std::fs::write(mount.join("etc/ssh/ssh_host_ed25519_key"), "secret").unwrap();
    std::fs::write(mount.join("etc/ssh/sshd_config"), "cfg").unwrap();
    std::fs::write(mount.join("etc/fstab"), "/dev/vda / ext4 defaults 0 1\n/swapfile none swap sw 0 0\n# a swap note\n").unwrap();

    let (images, sys) = images_over(FakeSys::default());
    let config = json!({"goldenImage": golden, "guestBoot": boot});
    let out = images.base_copy(&work, "x", &config, None).unwrap();
    assert_eq!(out, work.join("images/x/prepared.ext4"));
    assert_eq!(std::fs::read(&out).unwrap(), b"golden");
    assert!(sys.mounted.lock().unwrap().is_empty());
    assert!(!mount.join("etc/ssh/ssh_host_ed25519_key").exists());
    assert!(mount.join("etc/ssh/sshd_config").exists());
    assert_eq!(std::fs::read_to_string(mount.join("etc/fstab")).unwrap(), "/dev/vda / ext4 defaults 0 1\n# a swap note\n");
    assert_eq!(std::fs::read(mount.join("usr/local/sbin/agent-boot")).unwrap(), std::fs::read(&boot).unwrap());
    assert_eq!(std::fs::read(mount.join("usr/local/bin/aff-watch")).unwrap(), b"watch");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(mount.join("usr/local/bin/aff-watch")).unwrap().permissions().mode() & 0o777, 0o755);

    // A FIFO guestBoot is refused without hanging.
    let fifo = root.join("guest/fifo-boot");
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let error = images::prepare_mounted(&mount, &fifo, None).unwrap_err();
    assert!(error.to_string().contains("is a named pipe"), "{error:?}");
}

#[test]
fn grow_rejects_overflowing_size_without_truncating() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("root.ext4");
    std::fs::File::create(&image).unwrap().set_len(16 * 1024 * 1024).unwrap();
    let images = Images::default();
    assert!(images.grow(&image, 1i64 << 44).is_err());
    images.grow(&image, 16).unwrap();
    let smaller = images.grow(&image, 3).unwrap_err();
    assert!(smaller.is_control() && smaller.to_string().contains("sizeMiB 3"));
    assert_eq!(std::fs::metadata(&image).unwrap().len(), 16 * 1024 * 1024);
}

#[test]
fn quota_settings_enforce_bounds() {
    // diskQuota is the config store's: a value in range is imported, one above is refused.
    let (config, refused) = multiplet_config::from_platform(&json!({"diskQuota": {"maxMiB": 1 << 30}}));
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(multiplet_config::with(config, disk_quota::settings).max_mib, 1 << 30);
    assert!(!multiplet_config::from_platform(&json!({"diskQuota": {"maxMiB": (1 << 30) + 1}})).1.is_empty());
}

#[test]
fn tenant_limit_is_set_inside_writable_volumes_only() {
    let node = Node::new();
    let work = node.work("f");
    for name in ["fleet", "volumes/out"] {
        std::fs::create_dir_all(work.join(name)).unwrap();
    }
    let real_paths = multiplet_disk::exports::exportfs::exports(&work).unwrap();
    let rel: Vec<PathBuf> = real_paths
        .iter()
        .map(|p| p.strip_prefix(&work).unwrap().to_path_buf())
        .collect();
    assert_eq!(rel, vec![PathBuf::from("fleet"), PathBuf::from("volumes/out"), PathBuf::from("volumes/shared")]);

    let record = json!({
        "project": 1000001,
        "overhead": 1000000,
        "work": work,
        "state": "active",
        "assigned": true,
        "applied": [5 * MIB as i64, 99]
    });
    node.quotas
        .save(&decode(json!({"next": 1000002, "fleets": {"u": record}, "builds": {}})))
        .unwrap();

    // Apply limit: outer XFS limit + both writable volume exports.
    node.quotas.limit(&decode(record), (5 * MIB).into(), 99.into()).unwrap();
    assert_eq!(node.xfs.limit_of(1000001), (5 * MIB, 99));
    let mut inner = std::mem::take(&mut *node.xfs.inner_limits.lock().unwrap());
    inner.sort();
    assert_eq!(inner.len(), 2);
    assert!(inner.iter().all(|(_, b, i)| *b == (5 * MIB).into() && *i == 99.into()));

    // Lift: removes outer and inner limits (0, 0).
    node.quotas.lift("u").unwrap();
    assert_eq!(node.xfs.limit_of(1000001), (0, 0));
    let inner = std::mem::take(&mut *node.xfs.inner_limits.lock().unwrap());
    assert!(inner.iter().all(|(_, b, i)| *b == 0.into() && *i == 0.into()));

    // Restore: reapplies recorded limits.
    node.quotas.restore("u").unwrap();
    assert_eq!(node.xfs.limit_of(1000001), (5 * MIB, 99));
    let inner = std::mem::take(&mut *node.xfs.inner_limits.lock().unwrap());
    assert!(inner.iter().all(|(_, b, i)| *b == (5 * MIB).into() && *i == 99.into()));

    assert!(
        !disk_quota::Xfs::new("/")
            .limit_export(&work.join("volumes/shared"), MIB.into(), 1.into())
            .unwrap()
    );
}

#[test]
fn quota_admission_requires_enforcement_on_the_actual_mount() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mounted = root.join("volumes");
    std::fs::create_dir(&mounted).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&mounted, &alias).unwrap();
    let table = root.join("mountinfo");
    let path = alias.join("data");
    for (options, problem) in [
        ("prjquota", None),
        ("noquota", Some("is mounted without prjquota")),
        ("pqnoenforce", Some("accounts project quota without enforcing it")),
    ] {
        std::fs::write(
            &table,
            format!(
                "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:17 / {} rw - xfs /dev/sdb1 rw,{options}\n",
                mounted.display(),
            ),
        )
        .unwrap();
        let actual = disk_quota::mount_of(&path, &table).unwrap();
        assert_eq!(actual.mount, mounted);
        assert_eq!(actual.source, "/dev/sdb1");
        let actual = disk_quota::quota_problem(&path, &table).unwrap();
        match problem {
            Some(text) => assert!(actual.unwrap().contains(text)),
            None => assert_eq!(actual, None),
        }
    }
}

#[test]
fn loop_backing_storage_limits_reported_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backing = root.join("data.img");
    std::fs::File::create(&backing).unwrap().set_len(8192).unwrap();
    let sys_block = root.join("sys");
    std::fs::create_dir_all(sys_block.join("loop3/loop")).unwrap();
    std::fs::write(sys_block.join("loop3/loop/backing_file"), format!("{}\n", backing.display())).unwrap();
    let table = root.join("mountinfo");
    std::fs::write(&table, format!("2 1 7:3 / {} rw - xfs /dev/loop3 rw,prjquota\n", root.display())).unwrap();
    let effects = FakeXfs::default();
    effects.queue.lock().unwrap().extend([
        (966_367_641_600, 4_398_046_511_104),
        (53_687_091_200, 1_099_511_627_776),
    ]);
    assert_eq!(
        disk_quota::space(&effects, root, &table, &sys_block).unwrap(),
        (53_687_091_200, 1_099_511_627_776),
    );
    assert_eq!(*effects.asked.lock().unwrap(), [root, root]);
}


#[test]
fn mount_of_and_copy_atomic_handle_symlinks_and_non_utf8_names() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("volume")).unwrap();
    for i in 0..41 {
        symlink(
            if i < 40 { (i + 1).to_string() } else { "volume".into() },
            root.join(i.to_string()),
        )
        .unwrap();
    }
    let table = root.join("mountinfo");
    std::fs::write(
        &table,
        format!("1 0 0 / / rw - ext4 root rw\n2 0 1 / {}/volume rw - xfs volume rw\n", root.display()),
    )
    .unwrap();
    // 41-hop symlink chain resolves through to the xfs volume mount.
    assert_eq!(disk_quota::mount_of(&root.join("0"), &table).unwrap().source, "volume");

    let source = root.join(std::ffi::OsStr::from_bytes(b"raw-\xff"));
    std::fs::write(&source, "disk").unwrap();
    let dest = root.join("copy");
    Images::default().copy_atomic(&source, &dest, 10.0).unwrap();
    assert_eq!(std::fs::read_to_string(dest).unwrap(), "disk");

    // Stale partials of this target are swept. A different name, including one that
    // a glob of the target would have caught, stays.
    let partials = [".disk-é.old.partial", ".disk-e.old.partial", ".disk-az.old.partial"];
    for name in partials {
        std::fs::File::create(root.join(name)).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    }
    Images::default()
        .copy_atomic(&source, &root.join("disk-é"), 10.0)
        .unwrap();
    assert!(!root.join(".disk-é.old.partial").exists());
    assert!(root.join(".disk-e.old.partial").exists());
    assert!(root.join(".disk-az.old.partial").exists());
}

#[test]
fn build_admission_holds_lock_across_backend_resolution() {
    use std::io::Write;
    let node = Node::new();
    let quotas = disk_quota::Quotas::new(
        node.config.clone(),
        disk_quota::QuotaOptions { mountinfo: node.mountinfo.clone(), ..Default::default() },
    )
    .unwrap();
    let work = node.work("build");
    let data = std::fs::read(&node.mountinfo).unwrap();
    std::fs::remove_file(&node.mountinfo).unwrap();
    let fifo = node.mountinfo.clone();
    let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let feed = std::thread::spawn(move || {
        let mut file = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        std::fs::remove_file(fifo).unwrap();
        file.write_all(&data).unwrap();
    });
    let err = quotas.admit_build("b", &work, &decode(json!({"diskMiB": 10, "inodes": 10}))).unwrap_err();
    feed.join().unwrap();
    assert!(err.errno() == Some(libc::ENOENT), "{err:?}");
    assert!(quotas.root.join("lock").exists());
}

#[test]
fn large_ordered_object_parses_in_linear_time() {
    fn cpu_ns() -> i128 {
        let mut clock = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut clock) }, 0);
        i128::from(clock.tv_sec) * 1_000_000_000 + i128::from(clock.tv_nsec)
    }
    let parse = |count: usize| {
        let fields: Vec<_> = (0..count).map(|i| format!(r#""f{i}":{i}"#)).collect();
        let text = format!(r#"{{{},"f0":42}}"#, fields.join(","));
        let start = cpu_ns();
        let doc = serde_json::from_str::<Value>(&text).unwrap();
        (cpu_ns() - start, doc)
    };
    let small = (0..3).map(|_| parse(2000).0).min().unwrap();
    let (large, doc) = parse(20000);
    let entries = doc.as_object().unwrap();
    assert_eq!(entries.len(), 20000);
    assert_eq!(entries.get("f0"), Some(&json!(42)));
    assert!(large < 40 * small, "2,000 fields used {small} ns, 20,000 used {large} ns");
}

#[test]
fn ext4_reader_handles_block_sizes_and_feature_flags() {
    use multiplet_disk::ext4::read_file;
    use std::os::unix::fs::{FileExt, PermissionsExt};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let tree = root.join("tree");
    let boot = tree.join("usr/local/sbin/agent-boot");
    std::fs::create_dir_all(boot.parent().unwrap()).unwrap();
    let boot_text = b"# multiplet-guest-features: ready-marker overlay-root\n";
    std::fs::write(&boot, boot_text).unwrap();
    std::fs::set_permissions(&boot, std::fs::Permissions::from_mode(0o644)).unwrap();

    let images = Images::default();
    for (block, features) in [(1024u64, "extents"), (4096u64, "extents,64bit")] {
        let path = root.join(format!("image-{block}.ext4"));
        std::fs::File::create(&path).unwrap().set_len(8 << 20).unwrap();
        assert!(std::process::Command::new("mkfs.ext4")
            .args(["-q", "-F", "-b", &block.to_string(), "-O", features, "-d"])
            .arg(&tree)
            .arg(&path)
            .status()
            .unwrap()
            .success());

        // Write a sparse file with a hole before `block`.
        let sample = root.join(format!("sample-{block}"));
        let file = std::fs::File::create(&sample).unwrap();
        file.write_at(b"X", block).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o644)).unwrap();
        let cmd = format!("write {} /sample", sample.display());
        assert!(std::process::Command::new("debugfs")
            .args(["-w", "-R", &cmd])
            .arg(&path)
            .output()
            .unwrap()
            .status
            .success());

        assert_eq!(
            read_file(&path, "/usr/local/sbin/agent-boot", 4096).unwrap(),
            boot_text
        );
        let sparse = read_file(&path, "/sample", 8192).unwrap();
        assert_eq!(sparse.len(), block as usize + 1);
        assert!(sparse[..block as usize].iter().all(|&b| b == 0));
        assert_eq!(sparse[block as usize], b'X');
        assert_eq!(
            images.guest_features(&path),
            set_of(&["overlay-root", "ready-marker"])
        );
    }
}
