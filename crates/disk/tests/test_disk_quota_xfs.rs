//! Real XFS project quotas on a loop file (opt-in; needs root, `mkfs.xfs`, and
//! `xfs_quota`). Every test here is `#[ignore]` and should only be run as root
//! inside a disposable VM:
//!
//!     sudo MULTIPLET_XFS_QUOTA_TESTS=1 CARGO_TARGET_DIR=... cargo test --test test_disk_quota_xfs -- --ignored --test-threads=1
//!
//! A full fleet gets ENOSPC on its own writes while another fleet keeps writing;
//! sparse files cost nothing; the inode limit holds; a stop's headroom and the release
//! of a stopped fleet's run data lift the limit; admission refuses what the free space cannot hold. Multiplet's
//! records (the overhead project) never fill the limit and have none of their own; a VM's jail chroot links files of
//! both projects only because it does not inherit; a fleet from before the split is split
//! at its next start.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::imagesys::which;
use multiplet_disk::disk_quota::{self, Map, QuotaOptions, Quotas};
use multiplet_disk::exports::system::atomic_json;
use multiplet_disk::system::locked;
use serde_json::{json, Value};

const MIB: i128 = disk_quota::MIB;

fn enabled() -> bool {
    let on = std::env::var("MULTIPLET_XFS_QUOTA_TESTS").as_deref() == Ok("1") && unsafe { libc::geteuid() } == 0
        && which("mkfs.xfs") && which("xfs_quota");
    if !on {
        eprintln!("skipped: set MULTIPLET_XFS_QUOTA_TESTS=1 and run as root with xfsprogs");
    }
    on
}

/// MiB written to ``path`` before ENOSPC (or all of them).
fn write(path: &Path, mib: usize) -> usize {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let block = vec![0xa5u8; MIB as usize];
    let mut written = 0;
    let result = (|| -> std::io::Result<()> {
        let mut handle = std::fs::OpenOptions::new().append(true).create(true).open(path)?;
        for _ in 0..mib {
            handle.write_all(&block)?;
            handle.flush()?;
            handle.sync_all()?;
            written += 1;
        }
        Ok(())
    })();
    if let Err(error) = result {
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC), "{error}");
    }
    written
}

struct RealXfs {
    _scratch: tempfile::TempDir,
    mount: PathBuf,
    config: Value,
    quotas: Arc<Quotas>,
}

impl Drop for RealXfs {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.mount).status();
    }
}

impl RealXfs {
    fn set_up() -> Self {
        let scratch = tempfile::Builder::new().prefix("mpq-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let (image, mount) = (scratch.path().join("data.img"), scratch.path().join("data"));
        std::fs::create_dir(&mount).unwrap();
        std::fs::File::create(&image).unwrap().set_len(6 * 1024 * MIB as u64).unwrap();
        assert!(Command::new("mkfs.xfs").args(["-q", "-m", "reflink=1"]).arg(&image).status().unwrap().success());
        assert!(Command::new("mount").args(["-o", "loop,discard,prjquota"]).arg(&image).arg(&mount).status().unwrap().success());
        let config = json!({"controlRoot": mount.join("control").to_string_lossy(), "hostRoot": mount.join("host").to_string_lossy(),
                            "diskQuota": {"reserveMiB": 1024, "stopHeadroomMiB": 64, "stopHeadroomInodes": 100,
                                          "journalMiB": 512, "journalAgentMiB": 0}});
        let (settings, refused) = multiplet_config::from_platform(&config);
        assert!(refused.is_empty(), "{refused:?}");
        multiplet_config::set_thread(settings);
        std::fs::create_dir_all(mount.join("control/projects")).unwrap();
        let quotas = Arc::new(Quotas::new(config.clone(), QuotaOptions::default()).unwrap());
        RealXfs { _scratch: scratch, mount, config, quotas }
    }

    fn work(&self, name: &str) -> PathBuf {
        let path = self.mount.join("control/projects").join(name);
        std::fs::create_dir_all(path.join("runtime")).unwrap();
        std::fs::create_dir_all(path.join("volumes/shared")).unwrap();
        std::fs::create_dir_all(path.join("vms")).unwrap();
        path
    }

    /// Its run data was released (coldstore tier archived): a sweep releases its project.
    fn release(&self, uid: &str) {
        atomic_json(&self.work(uid).join("runtime/run-storage.json"), &json!({"local": {"state": "released", "revision": 1}})).unwrap();
        let _lock = locked(&self.quotas.root.join("lock")).unwrap();
        let mut registry = self.quotas.registry().unwrap();
        self.quotas.sweep(&mut registry).unwrap();
        self.quotas.save(&registry).unwrap();
    }

    fn project_of(&self, path: &Path) -> i64 {
        self.quotas.backend().unwrap().project_of(path).try_into().unwrap()
    }

    fn fleet(&self, uid: &str) -> Map {
        serde_json::to_value(&self.quotas.registry().unwrap().fleets[uid]).unwrap().as_object().unwrap().clone()
    }
}

fn id(record: &impl serde::Serialize, key: &str) -> i64 {
    json!(record)[key].as_i64().unwrap()
}

fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)
}

#[test]
#[ignore = "needs root and a real XFS: MULTIPLET_XFS_QUOTA_TESTS=1, in a disposable VM"]
fn test_a_full_fleet_fails_only_its_own_writes() {
    if !enabled() {
        return;
    }
    let t = RealXfs::set_up();
    let (a, b) = (t.work("a"), t.work("b"));
    let spec = json!({"vms": [{"id": "vm"}], "diskQuota": {"diskMiB": 1024, "inodes": 1000}});
    t.quotas.admit("a", &a, &spec, &[]).unwrap();
    t.quotas.admit("b", &b, &spec, &["a"]).unwrap();
    // An overlay layer is sparse: its logical size costs nothing.
    std::fs::create_dir_all(a.join("vms/vm")).unwrap();
    std::fs::File::create(a.join("vms/vm/upper.ext4")).unwrap().set_len(16 * 1024 * MIB as u64).unwrap();
    let written = write(&a.join("volumes/shared/big"), 1200);
    assert!(written >= 1000);
    assert!(written <= 1024); // usage may reach the hard limit, not pass it
    assert_eq!(write(&b.join("volumes/shared/fine"), 100), 100);
    // A reflinked image copy is charged in full to the fleet's overhead, though it
    // shares the store's blocks.
    let overhead = id(&t.fleet("b"), "overhead");
    let backend = t.quotas.backend().unwrap();
    let before = backend.report().unwrap().get(&num_bigint::BigInt::from(overhead)).map(|used| used.bytes.clone()).unwrap_or_default();
    assert_eq!(write(&t.mount.join("control/image-store/root.ext4"), 64), 64);
    std::fs::create_dir(b.join("images")).unwrap();
    assert!(Command::new("cp").arg("--reflink=always").arg(t.mount.join("control/image-store/root.ext4")).arg(b.join("images/root.ext4"))
        .status().unwrap().success());
    let after = backend.report().unwrap()[&num_bigint::BigInt::from(overhead)].bytes.clone();
    assert_eq!(after - before, (64 * MIB).into());
    let usage = backend.report().unwrap();
    let project = id(&t.fleet("a"), "project");
    assert!(usage[&num_bigint::BigInt::from(project)].bytes >= (1000 * MIB).into());
    // New files inherit the project; a lost registry finds it on the directory.
    assert_eq!(t.project_of(&a.join("volumes/shared/big")), project);
    assert_eq!(t.project_of(&a.join("volumes/shared")), project);
    t.quotas.set_clock(Arc::new(|| disk_quota::Amount::from_float(1e12).unwrap())); // past the refresh interval
    assert_eq!(t.quotas.refresh("a").unwrap().unwrap()["full"], true);
    assert_eq!(t.quotas.refresh("b").unwrap().unwrap()["full"], false);

    // The inode limit is the fleet's too.
    let mut made = 0;
    let mut caught = None;
    for index in 0..2000 {
        made = index;
        if let Err(error) = std::fs::File::create(b.join("volumes/shared").join(format!("f{index}"))) {
            caught = Some(error);
            break;
        }
    }
    assert_eq!(caught.expect("an IoError").raw_os_error(), Some(libc::ENOSPC));
    assert!(made < 1000);

    // A stop gets its headroom; a release of its run data lifts the limit.
    t.quotas.stopping("a").unwrap();
    assert!(write(&a.join("volumes/shared/checkpoint"), 32) > 30);
    t.quotas.stopped("a").unwrap();
    t.release("a");
    assert_eq!(write(&a.join("volumes/shared/after-release"), 200), 200);
    assert_eq!(disk_quota::fleet_status(Some(&t.config), "a").unwrap().unwrap()["state"], "released");
    disk_quota::join_growth_pass();
}

#[test]
#[ignore = "needs root and a real XFS: MULTIPLET_XFS_QUOTA_TESTS=1, in a disposable VM"]
fn test_multiplets_records_are_outside_the_limit_and_the_jail_links_both() {
    if !enabled() {
        return;
    }
    let t = RealXfs::set_up();
    let a = t.work("a");
    std::fs::create_dir_all(a.join("images/img")).unwrap();
    std::fs::create_dir(a.join("vms/vm-0")).unwrap();
    let spec = json!({"vms": [{"id": "vm-0"}], "diskQuota": {"diskMiB": 1024, "inodes": 1000}});
    let record = t.quotas.admit("a", &a, &spec, &[]).unwrap();
    let (tenant, overhead) = (id(&record, "project"), id(&record, "overhead"));
    assert_eq!(write(&a.join("images/img/prepared.ext4"), 64), 64);
    assert_eq!(write(&a.join("vms/vm-0/upper.ext4"), 1), 1);
    // An inheriting chroot under the VM's directory refuses the image (EXDEV); one
    // that does not inherit takes the image and the VM's disk.
    let chroot = a.join("vms/vm-0/jail/firecracker/x/root");
    std::fs::create_dir_all(&chroot).unwrap();
    let refused = link(&a.join("images/img/prepared.ext4"), &chroot.join("rootfs.ext4")).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EXDEV));
    assert!(disk_quota::inherit_off(&chroot).unwrap());
    link(&a.join("images/img/prepared.ext4"), &chroot.join("rootfs.ext4")).unwrap();
    link(&a.join("vms/vm-0/upper.ext4"), &chroot.join("upper.ext4")).unwrap();
    // The fleet's limit holds its guests' data; Multiplet's records go past it.
    assert!(write(&a.join("vms/vm-0/upper.ext4"), 1200) >= 1000);
    assert_eq!(write(&a.join("requests/w/capture.json"), 300), 300);
    let usage = t.quotas.backend().unwrap().report().unwrap();
    assert!(usage[&num_bigint::BigInt::from(tenant)].bytes <= ((1024 + 64) * MIB).into());
    assert!(usage[&num_bigint::BigInt::from(overhead)].bytes >= (364 * MIB).into());
    assert_eq!(["vms/vm-0/upper.ext4", "requests/w", "images/img/prepared.ext4"].map(|p| t.project_of(&a.join(p))), [tenant, overhead, overhead]);
    // The next start's check walks neither the jail nor anything labelled already.
    t.quotas.stopped("a").unwrap();
    t.quotas.admit("a", &a, &spec, &[]).unwrap();
    assert_eq!(t.project_of(&a.join("images/img/prepared.ext4")), overhead);
    assert_eq!(disk_quota::label_of(&chroot), Some((tenant, false)));
}

#[test]
#[ignore = "needs root and a real XFS: MULTIPLET_XFS_QUOTA_TESTS=1, in a disposable VM"]
fn test_multiplets_records_grow_past_any_allowance_and_journals_never_fail() {
    // Captures grow freely and journals never fail. A fleet's
    // captures far past its journal allowance (512 MiB here) leave its journal writes
    // and checkpoint untouched, as do another fleet's; nothing in the overhead project
    // meets a limit.
    if !enabled() {
        return;
    }
    let t = RealXfs::set_up();
    let (a, b) = (t.work("a"), t.work("b"));
    let spec = json!({"vms": [{"id": "vm"}], "diskQuota": {"diskMiB": 1024, "inodes": 1000}});
    t.quotas.admit("a", &a, &spec, &[]).unwrap();
    t.quotas.admit("b", &b, &spec, &["a"]).unwrap();
    assert_eq!(write(&a.join("requests/w/r1.request.json"), 1200), 1200);
    assert_eq!(write(&a.join("agents/w/journal.jsonl"), 100), 100);
    assert_eq!(write(&b.join("network/proxy.log"), 200), 200);
    for made in 0..5000 {
        // well past any former inode budget
        std::fs::create_dir_all(b.join("requests")).unwrap();
        std::fs::File::create(b.join("requests").join(format!("r{made}"))).unwrap();
    }
    t.quotas.set_clock(Arc::new(|| disk_quota::Amount::from_float(1e12).unwrap())); // past the refresh interval
    let view = t.quotas.refresh("a").unwrap().unwrap()["overhead"].clone();
    assert!(view["bytes"].as_i64().unwrap() as i128 >= 1300 * MIB);
    assert!(view.get("full").is_none());
    t.quotas.stopping("a").unwrap();
    assert_eq!(write(&a.join("agents/checkpoint.json"), 32), 32);
    t.quotas.stopped("a").unwrap();
    t.release("a");
    assert_eq!(write(&a.join("agents/after-release"), 200), 200);
    disk_quota::join_growth_pass();
}

#[test]
#[ignore = "needs root and a real XFS: MULTIPLET_XFS_QUOTA_TESTS=1, in a disposable VM"]
fn test_a_fleet_from_before_the_split_is_split_at_its_next_start() {
    if !enabled() {
        return;
    }
    let t = RealXfs::set_up();
    let a = t.work("a");
    std::fs::create_dir(a.join("vms/vm-0")).unwrap();
    disk_quota::label_tree(&a, u32::try_from(disk_quota::FIRST_PROJECT_ID).unwrap(), &[], None).unwrap(); // the whole workspace, as before
    assert_eq!(write(&a.join("vms/vm-0/upper.ext4"), 100), 100);
    assert_eq!(write(&a.join("agents/w/journal.jsonl"), 50), 50);
    let root = t.mount.join("host/disk-quota");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("projects.json"), serde_json::to_string(&json!({"next": disk_quota::FIRST_PROJECT_ID + 1, "fleets": {"a": {
        "project": disk_quota::FIRST_PROJECT_ID, "work": a.to_string_lossy(), "state": "stopped", "assigned": true,
        "applied": [json!(1024 * MIB), 1000], "diskMiB": 1024, "inodes": 1000}}})).unwrap()).unwrap();
    let record = t.quotas.admit("a", &a, &json!({"vms": [{"id": "vm-0"}], "diskQuota": {"diskMiB": 1024, "inodes": 1000}}), &[]).unwrap();
    assert_eq!(id(&record, "overhead"), disk_quota::FIRST_PROJECT_ID);
    let usage = t.quotas.backend().unwrap().report().unwrap();
    assert!(usage[&num_bigint::BigInt::from(id(&record, "project"))].bytes >= (100 * MIB).into());
    assert!(usage[&num_bigint::BigInt::from(id(&record, "project"))].bytes < (140 * MIB).into());
    assert!(usage[&num_bigint::BigInt::from(id(&record, "overhead"))].bytes >= (50 * MIB).into());
    assert_eq!(t.project_of(&a.join("agents/w/journal.jsonl")), id(&record, "overhead"));
}

#[test]
#[ignore = "needs root and a real XFS: MULTIPLET_XFS_QUOTA_TESTS=1, in a disposable VM"]
fn test_admission_holds_back_the_reserve_and_running_limits() {
    if !enabled() {
        return;
    }
    let t = RealXfs::set_up();
    let (free, _size) = disk_quota::space(&disk_quota::Xfs::new(t.mount.to_string_lossy()), &t.mount, Path::new(disk_quota::MOUNTINFO), Path::new(disk_quota::SYS_BLOCK)).unwrap();
    // Its limit and headroom, and its journal allowance (512): 512 MiB left.
    let held = (free - 1024 * MIB).div_euclid(MIB) - 64 - 512 - 512;
    t.quotas.admit("a", &t.work("a"), &json!({"vms": [], "diskQuota": {"diskMiB": json!(held)}}), &[]).unwrap();
    let waiting = t.quotas.admit("b", &t.work("b"), &json!({"vms": [], "diskQuota": {"diskMiB": 1024}}), &["a"]).unwrap_err();
    assert!(waiting.is_capacity() && waiting.to_string().contains("waiting_disk"), "{waiting:?}");
    t.quotas.stopped("a").unwrap(); // a stopped fleet holds nothing
    t.quotas.admit("b", &t.work("b"), &json!({"vms": [], "diskQuota": {"diskMiB": 1024}}), &[]).unwrap();
}
