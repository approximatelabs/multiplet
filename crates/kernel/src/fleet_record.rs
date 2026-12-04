//! A fleet's record: the one file that says what the node has set up for a fleet.
//!
//! It is one JSON object with a typed section per part of the machine (`Section`): the
//! network a fleet was given, where its VMs were placed, its harness. A section belongs to
//! the crate that changes that part. Every change is made under the record's lock and
//! replaces the file whole, so a reader sees every section as of one moment and a fact is
//! written in one place only.
//!
//! Where it lives: `<controlRoot>/fleet-control/NAME` for the workspace
//! `<controlRoot>/projects/NAME` (`home`), outside the fleet's disk quota: a fleet that
//! filled its workspace must still be able to record its own teardown.
//!
//! The order that keeps record and machine from disagreeing across a crash:
//! - name a thing in the record before creating it;
//! - remove a thing from the machine before removing it from the record.
//!
//! What the record names is then always everything that may exist. Teardown removes exactly
//! what the record names, and "not there" counts as removed, so tearing down twice is safe
//! and nothing is ever found by a pattern that another fleet's things could match.
//!
//! A VM has a record of its own (`vms/<vm>.json`, with its own lock), not a section of the
//! fleet's: a launch states each VM's facts several times from workers running in parallel,
//! and with thousands of VMs one shared file would serialize them behind one lock and
//! rewrite every VM's facts for each change. The fleet's record keeps the fleet-wide facts;
//! which VMs a fleet has comes from its placement, never from listing the directory.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::fs;

pub const NAME: &str = "fleet.json";
pub const LOCK: &str = "fleet.lock";
/// Beside `NAME`: one record per VM.
pub const VMS: &str = "vms";
/// Under the control root, beside `projects/`.
pub const HOME: &str = "fleet-control";
/// How many times the record was written: a reader that kept a copy compares.
const GENERATION: &str = "generation";

/// One part of a fleet's record, with its key in the file. A section that was never written
/// reads as its default.
pub trait Section: Serialize + DeserializeOwned + Default {
    const KEY: &'static str;
}

/// The control directory of the workspace `work`: `<controlRoot>/fleet-control/NAME` for
/// `<controlRoot>/projects/NAME`; an image preparation's (`projects/NAME/preparations/P`)
/// is `fleet-control/NAME/preparations/P`.
pub fn home(work: &Path) -> Result<PathBuf> {
    let work = fs::normalize(work);
    let name = work.file_name().unwrap_or_default().to_os_string();
    let parent = work.parent().filter(|_| work.file_name().is_some());
    match parent.and_then(Path::file_name).and_then(|n| n.to_str()) {
        Some("projects") => Ok(parent.and_then(Path::parent).unwrap_or(Path::new("")).join(HOME).join(name)),
        Some("preparations") => Ok(home(parent.and_then(Path::parent).unwrap_or(Path::new("")))?.join("preparations").join(name)),
        _ => Err(Error::control(format!("{} is not a workspace (<controlRoot>/projects/NAME)", work.display()))),
    }
}

fn open_dir_nofollow(path: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| Error::os(&e, Some(path)))
}

fn fchown_dir_if_needed(path: &Path, uid: u32, gid: u32) -> Result<()> {
    let dir_file = open_dir_nofollow(path)?;
    let held = dir_file.metadata().map_err(|e| Error::os(&e, Some(path)))?;
    if (held.uid(), held.gid()) != (uid, gid) {
        std::os::unix::fs::fchown(&dir_file, Some(uid), Some(gid))
            .map_err(|e| Error::os(&e, Some(path)))?;
    }
    Ok(())
}

/// `home(work)`, created. Created by a root service, it is given to the owner of the
/// control root, like the workspace: the unprivileged services write there too.
pub fn made_home(work: &Path) -> Result<PathBuf> {
    let directory = home(work)?;
    if directory.is_dir() {
        return Ok(directory);
    }
    let control_root =
        directory.ancestors().skip(1).find(|p| p.file_name().is_some_and(|n| n == HOME)).and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    let missing: Vec<PathBuf> =
        directory.ancestors().filter(|d| d.ancestors().skip(1).any(|p| p == control_root) && !d.exists()).map(Path::to_path_buf).collect();
    fs::mkdirs(&directory)?;
    if unsafe { libc::geteuid() } == 0 {
        let owner = std::fs::metadata(&control_root).map_err(|e| Error::os(&e, Some(&control_root)))?;
        for created in missing {
            fchown_dir_if_needed(&created, owner.uid(), owner.gid())?;
        }
    }
    Ok(directory)
}

/// `directory` inside `home`, created. Like the home, a directory a root service creates
/// (the VMs' records are written by the host service) belongs to the home's owner: the
/// unprivileged node service removes the fleet's record when the fleet goes, and cannot
/// empty a directory that is root's. Checked at every update, so a directory an earlier
/// release left as root's is handed over at the VM's next change.
fn made_under(home: &Path, directory: &Path) -> Result<()> {
    fs::mkdirs(directory)?;
    if directory != home && unsafe { libc::geteuid() } == 0 {
        let owner = std::fs::metadata(home).map_err(|e| Error::os(&e, Some(home)))?;
        fchown_dir_if_needed(directory, owner.uid(), owner.gid())?;
    }
    Ok(())
}

/// The VMs' records directory of `work`, handed to the record home's owner when it is not
/// theirs (a release created it as root's). For the root service's pass over the
/// workspaces at its start.
pub fn hand_over(work: &Path) -> Result<()> {
    let home = home(work)?;
    let directory = home.join(VMS);
    if directory.is_dir() {
        made_under(&home, &directory)?;
    }
    Ok(())
}

/// Where one record lives: the fleet's (`home/fleet.json`) or one VM's
/// (`home/vms/<vm>.json`), each with its own lock beside it.
struct Place {
    what: &'static str,
    directory: PathBuf,
    file: PathBuf,
    lock: PathBuf,
}

fn place(work: &Path, vm: Option<&str>) -> Result<Place> {
    let home = home(work)?;
    let Some(vm) = vm else {
        return Ok(Place { what: "fleet", file: home.join(NAME), lock: home.join(LOCK), directory: home });
    };
    if vm.is_empty() || vm.starts_with('.') || vm.contains('/') || vm.contains('\0') {
        return Err(Error::invalid(format!("{vm:?} is not a VM name")));
    }
    let directory = home.join(VMS);
    Ok(Place { what: "VM", file: directory.join(format!("{vm}.json")), lock: directory.join(format!("{vm}.lock")), directory })
}

fn sections(place: &Place) -> Result<Map<String, Value>> {
    Ok(fs::read(&place.file)?.unwrap_or_default())
}

fn section<S: Section>(record: &Map<String, Value>, place: &Place) -> Result<S> {
    match record.get(S::KEY) {
        Some(stored) => S::deserialize(stored).map_err(|e| Error::invalid(format!("{}: the {} record's {}: {e}", place.file.display(), place.what, S::KEY))),
        None => Ok(S::default()),
    }
}

fn read_at<S: Section>(place: &Place) -> Result<S> {
    section(&sections(place)?, place)
}

fn update_at<S: Section, T>(work: &Path, place: &Place, change: impl FnOnce(&mut S) -> Result<T>) -> Result<T> {
    let home = made_home(work)?;
    made_under(&home, &place.directory)?;
    let _lock = fs::locked(&place.lock)?;
    let mut record = sections(place)?;
    let mut held: S = section(&record, place)?;
    let before = serde_json::to_value(&held)?;
    let out = change(&mut held)?;
    let stored = serde_json::to_value(&held)?;
    if stored != before {
        record.insert(S::KEY.into(), stored);
        record.insert(GENERATION.into(), (record.get(GENERATION).and_then(Value::as_u64).unwrap_or(0) + 1).into());
        let mut text = serde_json::to_vec(&record)?;
        text.push(b'\n');
        fs::atomic_write_with(&place.file, Some(0o644), |file| std::io::Write::write_all(file, &text))?;
    }
    Ok(out)
}

fn remove_at(place: &Place) -> Result<()> {
    let _lock = if place.directory.is_dir() { Some(fs::locked(&place.lock)?) } else { None };
    match std::fs::remove_file(&place.file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::os(&e, Some(&place.file))),
        _ => Ok(()),
    }
}

/// The section as last written. No lock: a write replaces the file whole.
pub fn read<S: Section>(work: &Path) -> Result<S> {
    read_at(&place(work, None)?)
}

/// How many times the record was written (0: never).
pub fn generation(work: &Path) -> Result<u64> {
    Ok(sections(&place(work, None)?)?.get(GENERATION).and_then(Value::as_u64).unwrap_or(0))
}

/// Change one section under the record's lock. The file is written only when the section
/// changed, readable by the node's other services. A `change` that fails changes nothing.
pub fn update<S: Section, T>(work: &Path, change: impl FnOnce(&mut S) -> Result<T>) -> Result<T> {
    update_at(work, &place(work, None)?, change)
}

/// The fleet is gone: so is its record. Its lock stays for whoever holds it; the directory
/// (with its VMs' records) goes with the fleet's other control files.
pub fn remove(work: &Path) -> Result<()> {
    remove_at(&place(work, None)?)
}

/// VM `vm`'s section as last written.
pub fn read_vm<S: Section>(work: &Path, vm: &str) -> Result<S> {
    read_at(&place(work, Some(vm))?)
}

/// Change VM `vm`'s section under that VM's own lock (see the module doc).
pub fn update_vm<S: Section, T>(work: &Path, vm: &str, change: impl FnOnce(&mut S) -> Result<T>) -> Result<T> {
    update_at(work, &place(work, Some(vm))?, change)
}

/// VM `vm` is gone from the fleet: so is its record.
pub fn remove_vm(work: &Path, vm: &str) -> Result<()> {
    remove_at(&place(work, Some(vm))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Network {
        slot: Option<u8>,
        installed: Vec<String>,
    }
    impl Section for Network {
        const KEY: &'static str = "network";
    }

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Harness {
        pid: Option<u32>,
    }
    impl Section for Harness {
        const KEY: &'static str = "harness";
    }

    fn workspace(root: &Path) -> PathBuf {
        let work = root.join("projects/f1");
        std::fs::create_dir_all(&work).unwrap();
        work
    }

    #[test]
    fn a_section_never_written_reads_as_its_default_and_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let work = workspace(root.path());
        assert_eq!(read::<Network>(&work).unwrap(), Network::default());
        update::<Network, _>(&work, |_| Ok(())).unwrap();
        assert_eq!(generation(&work).unwrap(), 0);
        assert!(!home(&work).unwrap().join(NAME).exists());
    }

    #[test]
    fn sections_share_one_file_and_a_change_to_one_leaves_the_others() {
        let root = tempfile::tempdir().unwrap();
        let work = workspace(root.path());
        update::<Network, _>(&work, |n| {
            n.slot = Some(7);
            n.installed.push("tap-a".into());
            Ok(())
        })
        .unwrap();
        update::<Harness, _>(&work, |h| Ok(h.pid = Some(42))).unwrap();
        assert_eq!(read::<Network>(&work).unwrap(), Network { slot: Some(7), installed: vec!["tap-a".into()] });
        assert_eq!(read::<Harness>(&work).unwrap(), Harness { pid: Some(42) });
        assert_eq!(generation(&work).unwrap(), 2);
        // Kept beside the workspace, not in it: outside the fleet's quota.
        assert_eq!(home(&work).unwrap(), root.path().join("fleet-control/f1"));
        assert!(!work.join(NAME).exists());
    }

    #[test]
    fn a_change_that_fails_or_changes_nothing_does_not_write() {
        let root = tempfile::tempdir().unwrap();
        let work = workspace(root.path());
        update::<Network, _>(&work, |n| Ok(n.slot = Some(7))).unwrap();
        let refused: Result<()> = update::<Network, _>(&work, |n| {
            n.slot = Some(9);
            Err(Error::control("no"))
        });
        assert!(refused.is_err());
        update::<Network, _>(&work, |n| Ok(n.slot = Some(7))).unwrap();
        assert_eq!((read::<Network>(&work).unwrap().slot, generation(&work).unwrap()), (Some(7), 1));
    }

    #[test]
    fn changes_from_many_threads_are_all_kept() {
        let root = tempfile::tempdir().unwrap();
        let work = workspace(root.path());
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let work = &work;
                scope.spawn(move || {
                    for item in 0..25 {
                        update::<Network, _>(work, |n| Ok(n.installed.push(format!("{thread}-{item}")))).unwrap();
                    }
                });
            }
        });
        assert_eq!(read::<Network>(&work).unwrap().installed.len(), 200);
        assert_eq!(generation(&work).unwrap(), 200);
    }

    #[test]
    fn a_deleted_fleet_has_no_record_and_removing_twice_is_fine() {
        let root = tempfile::tempdir().unwrap();
        let work = workspace(root.path());
        update::<Network, _>(&work, |n| Ok(n.slot = Some(7))).unwrap();
        remove(&work).unwrap();
        remove(&work).unwrap();
        assert_eq!(read::<Network>(&work).unwrap(), Network::default());
    }

    #[test]
    fn a_vm_has_its_own_file_and_lock_beside_the_fleet_record() {
        let root = tempfile::tempdir().unwrap();
        let work = workspace(root.path());
        update_vm::<Harness, _>(&work, "vm-1", |h| Ok(h.pid = Some(7))).unwrap();
        update::<Harness, _>(&work, |h| Ok(h.pid = Some(1))).unwrap();
        assert_eq!(read_vm::<Harness>(&work, "vm-1").unwrap(), Harness { pid: Some(7) });
        assert_eq!(read_vm::<Harness>(&work, "vm-2").unwrap(), Harness::default());
        assert_eq!(read::<Harness>(&work).unwrap(), Harness { pid: Some(1) });
        assert!(home(&work).unwrap().join("vms/vm-1.json").is_file());
        for bad in ["", "..", ".hidden", "a/b"] {
            assert!(read_vm::<Harness>(&work, bad).is_err(), "{bad:?}");
        }
        remove_vm(&work, "vm-1").unwrap();
        remove_vm(&work, "vm-1").unwrap();
        assert_eq!(read_vm::<Harness>(&work, "vm-1").unwrap(), Harness::default());
    }

    #[test]
    fn a_path_that_is_not_a_workspace_is_refused() {
        assert!(home(Path::new("/somewhere/else")).is_err());
    }

    #[test]
    fn fchown_dir_refuses_symlinks_with_o_nofollow() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let link = root.path().join("link");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = fchown_dir_if_needed(&link, 0, 0).unwrap_err();
        assert!(
            matches!(err.errno, Some(libc::ELOOP | libc::ENOTDIR)),
            "expected ELOOP or ENOTDIR, got {err}"
        );
    }
}
