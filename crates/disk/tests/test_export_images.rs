//! Export images (exportfs): every directory a fleet's file server exports is an XFS
//! image mounted on its own path.
//!
//! Without privilege: what tells an unmounted image (or an adoption under way) from the
//! fleet's data, the copy that moves a directory into its image, and where the module is
//! called. With root, real images (`real_images`: ignored, opt-in; a scratch
//! directory on an XFS filesystem with project quotas also runs the limits):
//!
//!     sudo MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=/path/to/scratch \
//!         cargo test --test test_export_images -- --ignored --test-threads=1
//!
//! `ensure` is idempotent and remounts an image by its name; a directory with content is
//! adopted with everything it held, in a workspace labelled with XFS projects as a real
//! one is (where a rename out of `volumes/` is refused); a crash at each step of an
//! adoption leaves the directory whole or a complete image, and the next `ensure`
//! finishes it; the limits inside an image hold; nothing reads the directory under an
//! unmounted image.

mod exports_common;
#[path="../../disk/tests/common/mod.rs"]
mod disk_fixture;

use exports_common::tree::*;
use exports_common::*;
use multiplet_disk::exports::exportfs::{self, Exportfs};
use multiplet_disk::exports::sealed;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Work {
    base: Base,
    work: PathBuf,
}

fn work() -> Work {
    let base = Base::new(None, "mp-export-images-");
    let work = base.path().join("work");
    std::fs::create_dir_all(work.join("volumes/shared")).unwrap();
    Work { base, work }
}

fn plain(t: &Work) -> Exportfs {
    real_exportfs(&t.base.path().join("locks"))
}

fn mkdirs(work: &Path, names: &[&str]) {
    for name in names {
        std::fs::create_dir_all(work.join(name)).unwrap();
    }
}

mod guards {
    use super::*;

    #[test]
    fn test_a_directory_that_never_had_an_image_is_its_own_content() {
        let t = work();
        let x = plain(&t);
        let shared = t.work.join("volumes/shared");
        assert_eq!(x.unavailable(&shared).unwrap(), None);
        std::fs::write(shared.join("results.txt"), "x").unwrap();
        assert_eq!(x.unavailable(&shared).unwrap(), None);
        // A tenant's file of the image's name beside other files is content too.
        std::fs::write(shared.join(exportfs::IMAGE), "tenant").unwrap();
        assert_eq!(x.unavailable(&shared).unwrap(), None);
        x.require(&[&shared, &t.work.join("missing")]).unwrap();
    }

    #[test]
    fn test_the_directory_under_an_unmounted_image_is_never_read_as_the_fleets_data() {
        let t = work();
        let x = plain(&t);
        let shared = t.work.join("volumes/shared");
        fake_image(&shared);
        assert!(x.unavailable(&shared).unwrap().unwrap().contains("not mounted"));
        let refused = x.require(&[&t.work.join("other"), &shared]).unwrap_err();
        assert!(refused.is_unavailable() && refused.to_string().contains("not mounted"), "{refused}");
    }

    #[test]
    fn test_an_adoption_under_way_is_not_readable_either() {
        let t = work();
        let x = plain(&t);
        let shared = t.work.join("volumes/shared");
        std::fs::create_dir(t.work.join(format!("volumes/shared{}", exportfs::ADOPTING))).unwrap();
        assert!(x.unavailable(&shared).unwrap().unwrap().contains("being moved"));
        assert!(x.require(&[&shared]).unwrap_err().is_unavailable());
    }

    #[test]
    fn test_a_workspaces_exports() {
        let t = work();
        mkdirs(&t.work, &["fleet", "volumes/out", "volumes/in", &format!("volumes/in{}", exportfs::ADOPTING), "vms", "network"]);
        std::fs::write(t.work.join("volumes/file"), "").unwrap();
        assert_eq!(
            exportfs::exports(&t.work).unwrap(),
            [t.work.join("fleet"), t.work.join("volumes/in"), t.work.join("volumes/out"), t.work.join("volumes/shared")]
        );
        assert_eq!(exportfs::exports(&t.base.path().join("none")).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn test_a_private_volume_has_one_export_per_vm_after_its_parent() {
        let t = work();
        mkdirs(
            &t.work,
            &[
                "fleet",
                "volumes/shared/vms/b",
                "volumes/shared/vms/a",
                "volumes/shared/vms/.c.partial",
                &format!("volumes/shared/vms/d{}", exportfs::ADOPTING),
                "fleet/vms/a",
                "fleet/vms/b",
                "volumes/out/vms/a",
                "volumes/notes/vms/a",
            ],
        );
        let top = vec![t.work.join("fleet"), t.work.join("volumes/notes"), t.work.join("volumes/out"), t.work.join("volumes/shared")];
        assert_eq!(exportfs::exports(&t.work).unwrap(), top); // not private: a guest's vms/ is content
        std::fs::create_dir(t.work.join(exportfs::PRIVATE).parent().unwrap()).unwrap();
        std::fs::write(t.work.join(exportfs::PRIVATE), r#"{"volumes": ["notes", "shared"]}"#).unwrap();
        assert_eq!(exportfs::private_volumes(&t.work), ["notes", "shared"]);
        // The registry's and each private volume's VM directories, each after its parent;
        // volumes/out is not private, so its vms/ stays a guest's content.
        let mut all = top.clone();
        all.extend(["fleet/vms/a", "fleet/vms/b", "volumes/notes/vms/a", "volumes/shared/vms/a", "volumes/shared/vms/b"].iter().map(|n| t.work.join(n)));
        assert_eq!(exportfs::exports(&t.work).unwrap(), all);
        // A reader of a private volume reads each VM's directory: one whose image is not
        // mounted makes it unavailable.
        // A marker this release cannot read names no private volume.
        std::fs::write(t.work.join(exportfs::PRIVATE), "{}").unwrap();
        assert_eq!(exportfs::exports(&t.work).unwrap(), top);
    }


    #[test]
    fn test_a_reader_with_nothing_to_mount_writes_nothing() {
        let t = work();
        let x = plain(&t);
        assert_eq!(x.mount_workspace(&t.work).unwrap(), 0);
        assert_eq!(exportfs::listdir(&t.work).unwrap(), ["volumes"]);
        assert_eq!(x.mount_workspace(&t.base.path().join("gone")).unwrap(), 0);
        assert!(!t.base.path().join("gone").exists());
    }

}

/// Where the node calls the module: once each, beside what it already did. These judge
/// the callers (driver.Host.export_images, disk_quota.Quotas, coldstore, the dataset
/// operation), which are not this crate's modules.
mod callers {
    use super::*;

    /// Exercise quota application, lift and restore through the disk crate, then the non-image case.
    #[test]
    fn test_the_tenant_limit_is_set_inside_writable_volumes_only() {
        let node = crate::disk_fixture::Node::new();
        let work_path = node.work("f");
        for name in ["fleet","volumes/out"] { std::fs::create_dir_all(work_path.join(name)).unwrap(); }
        let record = serde_json::json!({"project":1000001,"overhead":1000000,"work":work_path,"state":"active","assigned":true,"applied":[5242880,99]});
        let registry = serde_json::json!({"next":1000002,"fleets":{"u":record},"builds":{}});
        node.quotas.save(&crate::disk_fixture::decode(registry)).unwrap();
        for (phase, bytes, inodes) in [("limit",5242880,99),("lift",0,0),("restore",5242880,99)] {
            match phase {
                "limit" => node.quotas.limit(&crate::disk_fixture::decode(record.clone()),bytes.into(),inodes.into()),
                "lift" => node.quotas.lift("u"),
                _ => node.quotas.restore("u"),
            }.unwrap();
            assert_eq!(node.xfs.take_calls(), vec![serde_json::json!(["limit",1000001,bytes as i64,inodes as i64])]);
            let mut calls = std::mem::take(&mut *node.xfs.inner_limits.lock().unwrap());
            calls.sort();
            let expected = if phase == "lift" { vec![] } else { vec![(work_path.join("volumes/out"),bytes.into(),inodes.into()),(work_path.join("volumes/shared"),bytes.into(),inodes.into())] };
            assert_eq!(calls, expected);
        }
        let t = work();
        let x = plain(&t);
        assert!(!x.limit(&t.work.join("volumes/shared"), MIB, 1).unwrap()); // not a mounted image: nothing to do
    }

}

/// Real images: root with xfsprogs, MULTIPLET_EXPORT_TESTS=1 and
/// MULTIPLET_EXPORT_SCRATCH=<directory>. Never run on a shared host by default: every
/// test is `#[ignore]` and returns at once without both variables.
mod real_images {
    use super::*;
    use multiplet_disk::exports::unmounts::Unmounts;
    use std::os::unix::fs::MetadataExt;

    /// XFS project ids for the root tests' scratch workspaces: far above any fleet's (ids
    /// count up from disk_quota.FIRST_PROJECT_ID), two per test process.
    const SCRATCH_PROJECTS: u32 = 4_200_000_000;

    fn enabled() -> Option<PathBuf> {
        let scratch = std::env::var("MULTIPLET_EXPORT_SCRATCH").ok().filter(|s| !s.is_empty())?;
        let tools = ["mkfs.xfs", "losetup", "xfs_quota"].iter().all(|tool| {
            std::env::var("PATH").unwrap_or_default().split(':').any(|dir| Path::new(dir).join(tool).exists())
                || Path::new("/usr/sbin").join(tool).exists()
                || Path::new("/sbin").join(tool).exists()
        });
        (std::env::var("MULTIPLET_EXPORT_TESTS").as_deref() == Ok("1") && euid() == 0 && tools).then(|| PathBuf::from(scratch))
    }

    fn set_label(path: &Path, project: u32, inherit: bool) -> bool {
        let fd = unsafe { libc::open(c(path).as_ptr(), libc::O_RDONLY) };
        let labelled = exportfs::quota_label(fd, project, inherit).is_ok();
        unsafe { libc::close(fd) };
        labelled
    }

    /// Read the XFS project ID and inherit flag of `path`, if supported.
    fn label_of(path: &Path) -> Option<(u32, bool)> {
        let fd = unsafe { libc::open(c(path).as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let attrs = exportfs::quota_attrs(fd);
        unsafe { libc::close(fd) };
        attrs.ok().map(|a| (a[3], a[0] & exportfs::PROJINHERIT != 0))
    }

    struct Real {
        base: Base,
        path: PathBuf,
        overhead: u32,
        tenant: u32,
        labelled: bool,
    }

    impl Drop for Real {
        fn drop(&mut self) {
            let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            for line in table.lines().rev() {
                if let Some(point) = line.split_whitespace().nth(4) {
                    if point.starts_with(&format!("{}/", p(self.base.path()))) {
                        let _ = std::process::Command::new("umount").arg(point).status();
                    }
                }
            }
        }
    }

    fn real() -> Option<Real> {
        let scratch = enabled()?;
        let base = Base::new(Some(&scratch), "mp-export-images-");
        let path = base.path().join("work/volumes/shared");
        std::fs::create_dir_all(&path).unwrap();
        // As a real workspace after its admission (disk_quota.Quotas._label): the
        // workspace in the fleet's overhead project, volumes/ in its tenant project, both
        // inheriting. XFS refuses a rename or link into an inheriting directory of
        // another project (EXDEV), so what works without labels may not with them.
        let overhead = SCRATCH_PROJECTS + (std::process::id() % 10_000) * 2;
        let tenant = overhead + 1;
        let labelled = set_label(&base.path().join("work"), overhead, true) && set_label(path.parent().unwrap(), tenant, true) && set_label(&path, tenant, true);
        Some(Real { base, path, overhead, tenant, labelled })
    }

    impl Real {
        /// The module as the node runs it: real tools, the real guard (its records in the
        /// test's own directory), the export locks in a directory of the test's.
        fn x(&self) -> Exportfs {
            let mut guard = Unmounts::default();
            guard.markers = self.base.path().join("unmount-markers");
            guard.drain_since = self.base.path().join("drain.json");
            guard.waits = self.base.path().join("waits.json");
            let mut x = Exportfs::new(Arc::new(guard));
            x.locks = self.base.path().join("locks");
            x
        }

        fn loops(&self) -> usize {
            let out = std::process::Command::new("losetup").args(["--list", "--noheadings", "--output", "BACK-FILE"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).matches(&p(self.base.path())).count()
        }

        /// The loop devices on this test's files (one is freed a moment after its unmount).
        fn assert_loops(&self, count: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.loops() != count && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert_eq!(self.loops(), count);
        }
    }

    fn chown(path: &Path, uid: u32, gid: u32) {
        assert_eq!(unsafe { libc::chown(c(path).as_ptr(), uid, gid) }, 0);
    }

    fn names(path: &Path) -> Vec<String> {
        let mut names = exportfs::listdir(path).unwrap();
        names.sort();
        names.into_iter().map(|n| n.into_string().unwrap()).collect()
    }

    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_ensure_makes_mounts_and_is_idempotent() {
        let Some(t) = real() else { return };
        let x = t.x();
        chown(&t.path, 2500, 2501);
        chmod(&t.path, 0o2770);
        assert!(!x.mounted(&t.path).unwrap());
        assert!(x.ensure(&t.path, false, true).unwrap());
        assert!(x.mounted(&t.path).unwrap());
        let info = std::fs::metadata(&t.path).unwrap();
        assert_eq!((info.uid(), info.gid(), info.mode() & 0o7777), (2500, 2501, 0o2770));
        let options = std::process::Command::new("findmnt").args(["-no", "OPTIONS"]).arg(&t.path).output().unwrap();
        let options = String::from_utf8_lossy(&options.stdout).trim().to_string();
        for option in ["rw", "nosuid", "nodev", "noatime", "discard", "prjquota"] {
            assert!(options.split(',').any(|o| o == option), "{option}: {options}");
        }
        assert_eq!(names(&t.path), Vec::<String>::new());
        assert_eq!(x.unavailable(&t.path).unwrap(), None);
        // Nothing to do: no tool, no mount.
        let mut quiet = real_exportfs(&x.locks);
        quiet.unmounts = x.unmounts.clone();
        assert!(!quiet.ensure(&t.path, false, true).unwrap());
        std::fs::write(t.path.join("kept.txt"), "kept").unwrap();
        t.assert_loops(1);
        assert!(x.release(&t.path).unwrap());
        assert!(!x.release(&t.path).unwrap());
        t.assert_loops(0); // the loop device went with the mount
        // Unmounted: the image alone in its directory, sparse, marked, and not the fleet's data.
        assert_eq!(names(&t.path), [exportfs::IMAGE]);
        let image = std::fs::metadata(t.path.join(exportfs::IMAGE)).unwrap();
        assert_eq!(image.size(), exportfs::SIZE_MIB * MIB);
        assert!(image.blocks() * 512 < 128 * MIB);
        assert!(getxattr(&t.path.join(exportfs::IMAGE), exportfs::MARK).map(|v| !v.is_empty()).unwrap_or(false));
        assert!(x.unavailable(&t.path).unwrap().unwrap().contains("not mounted"));
        assert!(x.ensure(&t.path, false, true).unwrap()); // the image there is mounted again, not made again
        assert_eq!(std::fs::read_to_string(t.path.join("kept.txt")).unwrap(), "kept");
        // Read-only on request (a dataset version once complete), and back.
        assert!(x.ensure(&t.path, true, true).unwrap());
        assert!(std::fs::write(t.path.join("refused"), "x").is_err());
        assert!(!x.ensure(&t.path, true, true).unwrap());
        assert!(x.ensure(&t.path, false, true).unwrap());
        std::fs::write(t.path.join("allowed"), "x").unwrap();
    }

    /// A seeded volume at a fleet's first start, labelled as the admission leaves
    /// it: the content moves into the image, the image is charged to the tenant
    /// project, its root carries that project, and nothing is left in the workspace.
    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_adoption_in_a_labelled_workspace_stays_in_the_tenant_project() {
        let Some(t) = real() else { return };
        if !t.labelled {
            eprintln!("skipped: the scratch directory is not on a filesystem with project labels");
            return;
        }
        let x = t.x();
        std::fs::create_dir(t.path.join("seed")).unwrap();
        std::fs::write(t.path.join("seed/data.txt"), "seeded\n").unwrap();
        assert_eq!(label_of(&t.path.join("seed/data.txt")), Some((t.tenant, false)));
        assert!(x.ensure(&t.path, false, true).unwrap());
        assert!(x.mounted(&t.path).unwrap());
        assert_eq!(std::fs::read_to_string(t.path.join("seed/data.txt")).unwrap(), "seeded\n");
        assert_eq!(label_of(&t.path), Some((t.tenant, true)));
        assert_eq!(label_of(&t.path.join("seed/data.txt")), Some((t.tenant, false)));
        assert_eq!(names(t.path.parent().unwrap()), ["shared"]);
        x.release(&t.path).unwrap();
        assert_eq!(names(&t.path), [exportfs::IMAGE]);
        assert_eq!(label_of(&t.path.join(exportfs::IMAGE)), Some((t.tenant, false)));
        assert_eq!(label_of(&t.path), Some((t.tenant, true)));
        // The registry beside it is the overhead project's, and a volume is in a tenant directory.
        for (name, project) in [("fleet", t.overhead), ("volumes/out", t.tenant)] {
            let path = t.base.path().join("work").join(name);
            std::fs::create_dir_all(&path).unwrap();
            set_label(&path, project, true);
            std::fs::write(path.join("file"), "x").unwrap();
            assert!(x.ensure(&path, false, true).unwrap());
            assert_eq!(std::fs::read_to_string(path.join("file")).unwrap(), "x");
            x.release(&path).unwrap();
            assert_eq!(label_of(&path.join(exportfs::IMAGE)), Some((project, false)));
        }
    }


    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_adoption_keeps_everything_and_removes_the_old_directory() {
        let Some(t) = real() else { return };
        let x = t.x();
        chown(&t.path, 2500, 2500);
        chmod(&t.path, 0o777);
        let xattr = populate(&t.path);
        chown(&t.path.join("dir/file.txt"), 1234, 4321);
        assert!(setxattr(&t.path.join("run.sh"), "trusted.host", b"1"));
        assert!(x.ensure(&t.path, false, true).unwrap());
        assert!(x.mounted(&t.path).unwrap());
        check(&t.path, xattr);
        let info = std::fs::metadata(t.path.join("dir/file.txt")).unwrap();
        assert_eq!((info.uid(), info.gid()), (1234, 4321));
        assert_eq!(getxattr(&t.path.join("run.sh"), "trusted.host").as_deref(), Some(&b"1"[..]));
        let top = std::fs::metadata(&t.path).unwrap();
        assert_eq!((top.uid(), top.gid(), top.mode() & 0o7777), (2500, 2500, 0o777));
        assert_eq!(names(t.path.parent().unwrap()), ["shared"]); // no .adopting left
        x.release(&t.path).unwrap();
        assert_eq!(names(&t.path), [exportfs::IMAGE]);
    }

    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_a_released_fleets_images_go_only_with_a_release_and_come_back_while_it_is_read() {
        let Some(t) = real() else { return };
        let x = t.x();
        let control = t.base.path().join("control");
        let work = control.join("projects/f");
        let paths = [work.join("volumes/shared"), work.join("fleet"), work.join("volumes/out")];
        for path in &paths {
            std::fs::create_dir_all(path).unwrap();
            x.ensure(path, false, true).unwrap();
            std::fs::write(path.join("content"), path.file_name().unwrap().to_string_lossy().as_bytes()).unwrap();
        }
        let before = t.loops();
        {
            // A file of one is open (an export being read): its release fails, never lazily.
            let reading = std::fs::File::open(paths[0].join("content")).unwrap();
            let busy = x.release(&paths[0]).unwrap_err();
            assert!(busy.is_control() && busy.to_string().contains("busy"), "{busy}");
            assert!(sealed::is_mount(&paths[0]).unwrap());
            let mut text = String::new();
            std::io::Read::read_to_string(&mut &reading, &mut text).unwrap();
            assert_eq!(text, "shared");
        }
        for path in &paths {
            assert!(x.release(path).unwrap());
        }
        t.assert_loops(before - 3);
        assert!(x.unavailable(&paths[0]).unwrap().unwrap().contains("not mounted"));
        assert!(!paths.iter().any(|path| sealed::is_mount(path).unwrap()));
        // A reader: mounted again, until it lets go.
        assert_eq!(x.mount_workspace(&work).unwrap(), 3);
        let contents: Vec<String> = paths.iter().map(|path| std::fs::read_to_string(path.join("content")).unwrap()).collect();
        assert_eq!(contents, ["shared", "fleet", "out"]);
        assert_eq!(x.unavailable(&paths[0]).unwrap(), None);
        assert_eq!(x.mount_workspace(&work).unwrap(), 0);
        for path in &paths {
            x.release(path).unwrap();
        }
        t.assert_loops(before - 3);
    }

    /// Each VM's volumes/shared/vms/<id> of a private volume is an image inside the
    /// volume's image: made side by side, charged to the tenant project, released before
    /// the volume's image, mounted again after it at the node's start, and read as part
    /// of the volume.
    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_a_private_volumes_vm_images_nest_in_its_image() {
        let Some(t) = real() else { return };
        let x = t.x();
        let work = t.path.parent().unwrap().parent().unwrap().to_path_buf();
        std::fs::create_dir(work.join(exportfs::PRIVATE).parent().unwrap()).unwrap();
        std::fs::write(work.join(exportfs::PRIVATE), r#"{"volumes": ["shared"]}"#).unwrap();
        x.ensure(&t.path, false, true).unwrap();
        let vms: Vec<PathBuf> = (0..8).map(|i| t.path.join("vms").join(format!("vm-{i}"))).collect();
        for vm in &vms {
            std::fs::create_dir_all(vm).unwrap();
            std::fs::write(vm.join("seed.txt"), vm.file_name().unwrap().to_string_lossy().as_bytes()).unwrap();
        }
        std::thread::scope(|scope| {
            let made: Vec<_> = vms.iter().map(|vm| scope.spawn(|| x.ensure(vm, false, true).unwrap())).collect();
            assert!(made.into_iter().all(|thread| thread.join().unwrap()));
        });
        let mut devices: Vec<u64> = std::iter::once(&t.path).chain(vms.iter()).map(|path| std::fs::metadata(path).unwrap().dev()).collect();
        devices.sort();
        devices.dedup();
        assert_eq!(devices.len(), 9);
        for vm in &vms {
            assert_eq!(std::fs::read_to_string(vm.join("seed.txt")).unwrap(), vm.file_name().unwrap().to_string_lossy());
        }
        if t.labelled {
            assert!(vms.iter().all(|vm| label_of(vm) == Some((t.tenant, true))));
            // Inside the volume's image, a VM's image file carries no project: its log's
            // allocated (unwritten) 64 MiB is not counted against the tenant once per VM.
            x.release(&vms[0]).unwrap();
            assert_eq!(label_of(&vms[0].join(exportfs::IMAGE)), Some((0, false)));
            x.ensure(&vms[0], false, false).unwrap();
        }
        assert_eq!(x.unavailable(&t.path).unwrap(), None);
        let mut all = vec![t.path.clone()];
        all.extend(vms.iter().cloned());
        assert_eq!(exportfs::exports(&work).unwrap(), all);
        // The volume's image goes after the images in it, never before.
        assert!(x.release(&work).unwrap());
        assert!(!all.iter().any(|path| sealed::is_mount(path).unwrap()));
        t.assert_loops(0);
        // A reader: the volume's image, then the VMs' inside it.
        let control = t.base.path();
        std::fs::create_dir(control.join("projects")).unwrap();
        let moved = control.join("projects/f");
        std::fs::rename(&work, &moved).unwrap();
        assert!(x.mount_workspace(&moved).unwrap() > 0);
        assert!(vms.iter().all(|vm| x.mounted(&moved.join("volumes/shared/vms").join(vm.file_name().unwrap())).unwrap()));
        t.assert_loops(9);
        // One VM's image not mounted: the volume is not readable as the fleet's data.
        x.release(&moved.join("volumes/shared/vms/vm-3")).unwrap();
        assert!(x.unavailable(&moved.join("volumes/shared")).unwrap().unwrap().contains("vm-3"));
        x.ensure(&moved.join("volumes/shared/vms/vm-3"), false, false).unwrap();
        assert_eq!(x.unavailable(&moved.join("volumes/shared")).unwrap(), None);
        x.release(&moved).unwrap();
        t.assert_loops(0);
    }



    /// As root, a tenant's file named as the image, alone in its directory, is its
    /// content (only the marker makes an image); and a copied file keeps its file
    /// capabilities, which a chown after setting them would clear.
    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_only_a_marked_image_is_unmounted_and_a_copy_keeps_capabilities() {
        let Some(t) = real() else { return };
        let x = t.x();
        let tenant = t.base.path().join("work/volumes/plain");
        std::fs::create_dir_all(&tenant).unwrap();
        std::fs::write(tenant.join(exportfs::IMAGE), "a tenant's own file of that name").unwrap();
        assert_eq!(x.unavailable(&tenant).unwrap(), None);
        assert!(setxattr(&tenant.join(exportfs::IMAGE), exportfs::MARK, b"1"));
        assert!(x.unavailable(&tenant).unwrap().unwrap().contains("not mounted"));
        let (source, target) = (t.base.path().join("caps-from"), t.base.path().join("caps-to"));
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&target).unwrap();
        let tool = source.join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        chown(&tool, 1234, 1234);
        // cap_net_bind_service, effective (vfs_cap_data v2, five little-endian u32 words).
        let capability: Vec<u8> = [0x0200_0001u32, 1 << 10, 0, 0, 0].iter().flat_map(|word| word.to_le_bytes()).collect();
        assert!(setxattr(&tool, "security.capability", &capability));
        let first = unsafe { libc::open(c(&source).as_ptr(), libc::O_RDONLY) };
        let second = unsafe { libc::open(c(&target).as_ptr(), libc::O_RDONLY) };
        let copied = x.copy_tree(first, second);
        unsafe {
            libc::close(first);
            libc::close(second);
        }
        copied.unwrap();
        assert_eq!(getxattr(&target.join("tool"), "security.capability"), Some(capability));
        assert_eq!(std::fs::metadata(target.join("tool")).unwrap().uid(), 1234);
    }

    /// The image's root has the project of the directory it covers; the limit set on
    /// it holds for blocks and for files; the image itself is charged to that project
    /// on the data filesystem.
    #[test]
    #[ignore = "root with xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<directory>"]
    fn test_limits_inside_the_image_and_the_outer_project() {
        use std::io::Write;
        let Some(t) = real() else { return };
        let x = t.x();
        let project = 999_000 + std::process::id() % 1000;
        if !set_label(&t.path, project, true) {
            eprintln!("skipped: the scratch directory is not on a filesystem with project labels");
            return;
        }
        assert!(x.ensure(&t.path, false, true).unwrap());
        assert_eq!(label_of(&t.path), Some((project, true)));
        assert!(x.limit(&t.path, 8 * MIB, 20).unwrap());
        std::fs::create_dir(t.path.join("sub")).unwrap();
        assert_eq!(label_of(&t.path.join("sub")), Some((project, true)));
        let full = (|| -> std::io::Result<()> {
            let mut handle = std::fs::File::create(t.path.join("sub/big"))?;
            for _ in 0..32 {
                handle.write_all(&vec![0xa5u8; MIB as usize])?;
                handle.sync_all()?;
            }
            Ok(())
        })()
        .unwrap_err();
        assert!([libc::ENOSPC, libc::EDQUOT].contains(&full.raw_os_error().unwrap()));
        assert!(std::fs::metadata(t.path.join("sub/big")).unwrap().size() <= 8 * MIB);
        std::fs::remove_file(t.path.join("sub/big")).unwrap();
        let files = (0..40).map(|index| std::fs::write(t.path.join(format!("file-{index}")), "")).find_map(|r| r.err()).unwrap();
        assert!([libc::ENOSPC, libc::EDQUOT].contains(&files.raw_os_error().unwrap()));
        assert!(x.limit(&t.path, 0, 0).unwrap()); // lifted (a released fleet)
        std::fs::write(t.path.join("after"), vec![0xa5u8; 16 * MIB as usize]).unwrap();
        x.release(&t.path).unwrap();
        assert_eq!(label_of(&t.path.join(exportfs::IMAGE)), Some((project, false)));
    }
}
