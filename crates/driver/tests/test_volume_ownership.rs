//! Seeded volume trees (`/shared` and every writable volume) must be writable by the
//! guest agent user (UID 2500), even when the seed was extracted as the host user with
//! restrictive directory permissions.
//!
//! Real file operations in a temporary directory, unprivileged: where a test gives no
//! `chown`, the tree is already owned by this user, so none is made.

mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::driver::own_volume;
use driver::errors::Result;
use driver::seam::Recorder;
use driver::system::WALK_DEPTH_MAX;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

fn chmod(path: &Path, mode: u32) { std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap() }

fn mode(path: &Path) -> u32 { std::fs::metadata(path).unwrap().permissions().mode() & 0o777 }

fn me() -> (u32, u32) { unsafe { (libc::getuid(), libc::getgid()) } }

#[test]
fn test_every_directory_and_file_becomes_guest_owned_and_dirs_writable() {
    let directory = tempfile::tempdir().unwrap();
    let shared = directory.path().join("shared");
    mkdirs(&shared.join("reports"));
    mkdirs(&shared.join("results/agent-0000"));
    mkdirs(&shared.join("tools"));
    write(&shared.join("reports/summary.txt"), "x");
    write(&shared.join("tools/run.py"), "print()");
    chmod(&shared.join("reports"), 0o755);
    chmod(&shared.join("results"), 0o1777);
    chmod(&shared.join("tools/run.py"), 0o644);
    let chowns: Mutex<Vec<(PathBuf, u32, u32, bool)>> = Mutex::new(Vec::new());
    let chmods: Mutex<Vec<(PathBuf, u32)>> = Mutex::new(Vec::new());
    let on_chown = |path: &Path, uid: i128, gid: i128, follow_symlinks: bool| -> Result<()> {
        chowns.lock().unwrap().push((path.to_path_buf(), uid as u32, gid as u32, follow_symlinks));
        Ok(())
    };
    let on_chmod = |path: &Path, mode: u32| -> Result<()> {
        chmods.lock().unwrap().push((path.to_path_buf(), mode));
        Ok(())
    };
    let rec = Recorder::new();
    let changed = own_volume(&*rec, &shared, 2500, 2500, Some(&on_chown), Some(&on_chmod), WALK_DEPTH_MAX).unwrap();
    let (chowns, chmods) = (chowns.into_inner().unwrap(), chmods.into_inner().unwrap());
    let owned: BTreeSet<PathBuf> = chowns.iter().map(|(path, _, _, _)| path.clone()).collect();
    let all: BTreeSet<PathBuf> = [
        shared.clone(),
        shared.join("reports"),
        shared.join("results"),
        shared.join("results/agent-0000"),
        shared.join("tools"),
        shared.join("reports/summary.txt"),
        shared.join("tools/run.py"),
    ]
    .into_iter()
    .collect();
    assert_eq!(owned, all);
    assert!(chowns.iter().all(|(_, uid, gid, follow)| *uid == 2500 && *gid == 2500 && !*follow));
    let modes: BTreeMap<PathBuf, u32> = chmods.iter().cloned().collect();
    assert_eq!(modes[&shared.join("reports")], 0o775);
    assert!(!modes.contains_key(&shared.join("tools/run.py")), "file modes are preserved");
    // Sticky world-writable results directory already permits agent writes.
    assert!(!modes.contains_key(&shared.join("results")));
    assert_eq!(changed, (chowns.len() + chmods.len()) as i64);
}

#[test]
fn test_already_owned_tree_is_untouched() {
    let directory = tempfile::tempdir().unwrap();
    let shared = directory.path().join("shared");
    mkdirs(&shared.join("a"));
    chmod(&shared, 0o775);
    chmod(&shared.join("a"), 0o775);
    let (uid, gid) = me();
    let calls: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let on_chown = |path: &Path, _: i128, _: i128, _: bool| -> Result<()> {
        calls.lock().unwrap().push(path.to_path_buf());
        Ok(())
    };
    let on_chmod = |path: &Path, _: u32| -> Result<()> {
        calls.lock().unwrap().push(path.to_path_buf());
        Ok(())
    };
    let rec = Recorder::new();
    let changed = own_volume(&*rec, &shared, uid.into(), gid.into(), Some(&on_chown), Some(&on_chmod), WALK_DEPTH_MAX).unwrap();
    assert_eq!(*calls.lock().unwrap(), Vec::<PathBuf>::new());
    assert_eq!(changed, 0);
}

/// Open child directory `name` relative to directory descriptor `fd`.
fn open_at(fd: RawFd, name: &str) -> RawFd {
    let name = std::ffi::CString::new(name).unwrap();
    let child = unsafe { libc::openat(fd, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    assert!(child >= 0, "{}", std::io::Error::last_os_error());
    child
}

/// Clean up the fixture's deeply nested chain of directories iteratively without
/// changing the process working directory: `fd` is the deepest directory.
struct Chain {
    fd: RawFd,
    depth: usize,
}

impl Chain {
    fn new(top: &Path, depth: usize) -> Chain {
        let c = std::ffi::CString::new(s(top)).unwrap();
        let mut fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        assert!(fd >= 0);
        let name = std::ffi::CString::new("d").unwrap();
        for _ in 0..depth {
            assert_eq!(unsafe { libc::mkdirat(fd, name.as_ptr(), 0o700) }, 0, "{}", std::io::Error::last_os_error());
            let next = open_at(fd, "d");
            unsafe { libc::close(fd) };
            fd = next;
        }
        Chain { fd, depth }
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        let name = std::ffi::CString::new("d").unwrap();
        for _ in 0..self.depth {
            let parent = open_at(self.fd, "..");
            unsafe {
                libc::close(self.fd);
                libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR);
            }
            self.fd = parent;
        }
        unsafe { libc::close(self.fd) };
    }
}

#[test]
fn test_agent_written_tree_beyond_path_max_and_symlinks_do_not_fail() {
    // Deep nested paths under /shared beyond PATH_MAX and symlinks must not fail
    // ownership traversal. Real operations, descriptor-relative.
    let directory = tempfile::tempdir().unwrap();
    let shared = directory.path().join("shared");
    mkdirs(&shared);
    let _chain = Chain::new(&shared, 3000);
    let outside = directory.path().join("outside");
    mkdirs(&outside);
    chmod(&outside, 0o700);
    std::os::unix::fs::symlink(&outside, shared.join("escape")).unwrap();
    let (uid, gid) = me();
    let rec = Recorder::new();
    own_volume(&*rec, &shared, uid.into(), gid.into(), None, None, WALK_DEPTH_MAX).unwrap();
    assert_eq!(mode(&outside), 0o700, "symlink target untouched");
    assert_eq!(mode(&shared.join("d")), 0o775);
}

/// "An agent's chain of directories: the walk holds one descriptor and one name per level
/// up to the bound (a path per level took memory quadratic in the depth), and what lies
/// deeper is skipped and counted, never a failed start."
#[test]
fn test_the_walk_stops_at_its_depth_bound_and_reports_what_it_left() {
    let directory = tempfile::tempdir().unwrap();
    let shared = directory.path().join("shared");
    let level = |depth: usize| {
        let mut path = shared.clone();
        for _ in 0..depth {
            path.push("d");
        }
        path
    };
    mkdirs(&level(12));
    // Set `shared` explicitly to 0o755 so the assertion does not depend on process umask.
    chmod(&shared, 0o755);
    for depth in 1..13 {
        chmod(&level(depth), 0o700);
    }
    let chmods: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let on_chmod = |path: &Path, _: u32| -> Result<()> {
        chmods.lock().unwrap().push(path.to_path_buf());
        Ok(())
    };
    let (uid, gid) = me();
    // Cap traversal depth to 5 and capture stderr warnings.
    let rec = Recorder::new();
    own_volume(&*rec, &shared, uid.into(), gid.into(), None, Some(&on_chmod), 5).unwrap();
    // Five directories are open at most (shared and four below it); the fifth
    // level's entry is fixed by the pass over its parent and not entered.
    assert_eq!(*chmods.lock().unwrap(), (0..6).map(level).collect::<Vec<_>>());
    let log: String = rec.calls_of("stderr").iter().map(|line| line.str()).collect();
    assert!(log.contains("skipped 1 entries"), "{log}");
}

#[test]
fn test_a_missing_volume_is_a_noop() {
    let directory = tempfile::tempdir().unwrap();
    let rec = Recorder::new();
    assert_eq!(own_volume(&*rec, &directory.path().join("absent"), 2500, 2500, None, None, WALK_DEPTH_MAX).unwrap(), 0);
}
