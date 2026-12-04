//! The archive mount sweep. A killed pack can leave its read-only loop mounts of VM disks
//! behind. A live reader keeps its mount, and a failed guarded unmount keeps its owner
//! record for the next sweep.

use multiplet_disk::exports::unmounts::Unmounts;
use multiplet_kernel::process::Identity;
use multiplet_kernel::Result;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const PREFIX: &str = "multiplet-archive-";
const OWNER: &str = ".owner.json";
const MOUNTINFO: &str = "/proc/self/mountinfo";

/// A mount the sweep unmounted, or tried to.
#[derive(Debug, Clone, PartialEq)]
pub struct Released {
    pub point: PathBuf,
    pub reason: String,
    /// The disk image behind the loop device, and whether it has been deleted since.
    pub backing: Option<(String, bool)>,
    /// Why the unmount failed (the mount stays for the next sweep).
    pub error: Option<String>,
}

struct Entry {
    point: PathBuf,
    device: (u32, u32),
    filesystem: String,
    readonly: bool,
}

fn table() -> Vec<Entry> {
    let Ok(text) = fs::read_to_string(MOUNTINFO) else { return Vec::new() };
    text.lines().filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let dash = fields.iter().position(|s| *s == "-")?;
        fields.get(dash + 2)?;
        let (major, minor) = fields.get(2)?.split_once(':')?;
        Some(Entry {
            point: multiplet_disk::exports::exportfs::unescape(fields.get(4)?).ok()?.into(),
            device: (major.parse().ok()?, minor.parse().ok()?),
            filesystem: fields.get(dash + 1)?.to_string(),
            readonly: fields.get(5)?.split(',').any(|s| s == "ro"),
        })
    }).collect()
}

fn owner_path(point: &Path) -> PathBuf {
    multiplet_kernel::fs::sibling(point, OWNER)
}

/// The pack that made the mount, as its owner record names it; None when unreadable.
fn owner(point: &Path) -> Option<Identity> {
    multiplet_kernel::fs::read::<Identity>(&owner_path(point)).ok().flatten()
}

fn unclaim(point: &Path) {
    if fs::remove_dir(point).err().is_none_or(|e| e.kind() == std::io::ErrorKind::NotFound) {
        let _ = fs::remove_file(owner_path(point));
    }
}

/// The loop device's backing file, and whether it was deleted.
fn backing((major, minor): (u32, u32)) -> Option<(String, bool)> {
    if major != 7 {
        return None;
    }
    fs::read_to_string(format!("/sys/dev/block/{major}:{minor}/loop/backing_file")).ok().map(|text| backing_text(&text))
}

fn backing_text(text: &str) -> (String, bool) {
    let text = text.trim_end_matches('\n');
    (text.strip_suffix(" (deleted)").unwrap_or(text).into(), text.ends_with(" (deleted)"))
}

/// Whether `args` (a command line) is an archive pack's.
fn is_pack(args: &[String]) -> bool {
    let program = args.first().map(|a| Path::new(a).file_name().unwrap_or_default().to_string_lossy().into_owned());
    program.as_deref() == Some("archive_job") && args.get(1).map(String::as_str) == Some("pack")
}

/// The paths running packs read (their absolute arguments, and the paths their job names),
/// or None when no pack runs.
fn packs_at(proc: &Path) -> Result<Option<HashSet<PathBuf>>> {
    #[derive(serde::Deserialize)]
    struct Job {
        project: Option<PathBuf>,
        work: Option<PathBuf>,
        out: Option<PathBuf>,
    }
    let mut paths = HashSet::new();
    let mut found = false;
    for entry in fs::read_dir(proc).map_err(|e| multiplet_kernel::Error::os(&e, Some(proc)))?.flatten() {
        if !entry.file_name().as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else { continue };
        let args: Vec<String> = bytes.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
        if !is_pack(&args) {
            continue;
        }
        found = true;
        for arg in args.iter().skip(1) {
            if arg.starts_with('/') {
                paths.insert(PathBuf::from(arg));
            } else if arg.starts_with('{') {
                // A pack whose job cannot be read may still own mounts.
                let job: Job = serde_json::from_str(arg)?;
                paths.extend(job.out.iter().map(|out| multiplet_kernel::fs::sibling(out, ".snapshot")));
                paths.extend([job.project, job.work, job.out].into_iter().flatten());
            }
        }
    }
    Ok(found.then_some(paths))
}

/// `losetup` of the loop device: what it is bound to now, if anything.
fn binding((major, minor): (u32, u32)) -> Option<String> {
    if major != 7 {
        return None;
    }
    let done = std::process::Command::new("losetup")
        .args(["--list", "--noheadings", "--raw", "--output", "BACK-MAJ:MIN,BACK-INO,BACK-FILE"])
        .arg(format!("/dev/loop{minor}"))
        .output().ok()?;
    let stdout = String::from_utf8_lossy(&done.stdout);
    (done.status.success() && !stdout.trim().is_empty()).then(|| stdout.trim().to_owned())
}

/// Remove the empty mount points and stale owner records under `folder` that no mount uses.
fn tidy(folder: &Path, points: &HashSet<PathBuf>, remove: bool) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    let now = std::time::SystemTime::now();
    let old = |meta: &fs::Metadata| meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age.as_secs() >= 3600);
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(PREFIX) {
            continue;
        }
        if let Some(stem) = name.strip_suffix(OWNER) {
            let point = folder.join(stem);
            if !points.contains(&point) && !owner(&point).is_some_and(|o| o.alive()) {
                unclaim(&point);
            }
        } else if let Ok(meta) = path.symlink_metadata() {
            if name.ends_with(".owner.json.tmp") {
                if old(&meta) {
                    let _ = fs::remove_file(&path);
                }
            } else if old(&meta) && meta.is_dir() && !points.contains(&path) && !owner_path(&path).exists() {
                let _ = fs::remove_dir(&path);
            }
        }
    }
    if remove {
        let _ = fs::remove_dir(folder);
    }
}

/// `path` with `.` and `..` folded away, without looking at the filesystem.
fn normal(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` is `folder` or lies below it (both normalized lexically).
fn within_folder(path: &Path, folder: &Path) -> bool {
    normal(path).starts_with(normal(folder))
}

/// Unmount the archive mounts whose pack is gone: one with an owner record whose process
/// is gone, or one without a record that no running pack reads. Only those under `within`
/// when given; then the empty mount points under `within` and each `<root>/<fleet>/*.mounts`
/// are removed, and without `within` the legacy ones in the temporary directories.
pub fn sweep(unmounts: &Unmounts, within: Option<&Path>, roots: &[PathBuf]) -> Result<Vec<Released>> {
    let mut entries = table();
    let mut live = None;
    let mut released = Vec::new();
    let mut devices: HashMap<(u32, u32), Option<String>> = HashMap::new();
    let mut device_order = Vec::new();
    for entry in &entries {
        let point = entry.point.as_path();
        if within.is_some_and(|folder| !within_folder(point, folder))
            || !point.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(PREFIX.as_bytes()))
            || entry.filesystem != "ext4"
            || !entry.readonly
        {
            continue;
        }
        let reason = if let Some(record) = owner(point) {
            if record.alive() {
                continue;
            }
            format!("its owner (pid {}) is gone", record.pid)
        } else {
            if live.is_none() {
                live = Some(packs_at(Path::new("/proc"))?);
            }
            match live.as_ref().unwrap() {
                None => "no owner record, and no pack runs on this node".into(),
                Some(paths) if backing(entry.device).is_some_and(|(disk, _)| !paths.iter().any(|root| within_folder(Path::new(&disk), root))) => {
                    "no owner record, and no running pack reads its disk".into()
                }
                _ => continue,
            }
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = devices.entry(entry.device) {
            slot.insert(binding(entry.device));
            device_order.push(entry.device);
        }
        let error = match unmounts.unmount(point, &Default::default()) {
            Ok(_) => {
                unclaim(point);
                None
            }
            Err(e) => Some(e.to_string()).filter(|text| !text.is_empty()).or_else(|| Some(e.class().to_owned())),
        };
        released.push(Released { point: entry.point.clone(), reason, backing: backing(entry.device), error });
    }
    if !devices.is_empty() {
        // A loop device no longer mounted and still bound to the same disk is detached.
        let mounted: HashSet<_> = table().into_iter().map(|e| e.device).collect();
        for device in device_order {
            let prior = &devices[&device];
            if prior.is_some() && !mounted.contains(&device) && binding(device) == *prior {
                let _ = std::process::Command::new("losetup").arg("--detach").arg(format!("/dev/loop{}", device.1)).output();
            }
        }
    }
    if !released.is_empty() {
        entries = table();
    }
    let points: HashSet<PathBuf> = entries.into_iter().map(|e| e.point).collect();
    if let Some(folder) = within {
        tidy(folder, &points, true);
    }
    for root in roots {
        for fleet in fs::read_dir(root).into_iter().flatten().flatten() {
            for entry in fs::read_dir(fleet.path()).into_iter().flatten().flatten() {
                if entry.file_name().as_encoded_bytes().ends_with(b".mounts") && entry.path().is_dir() {
                    tidy(&entry.path(), &points, true);
                }
            }
        }
    }
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_is_compared_on_normalized_paths() {
        let cases = [
            ("/runs/f/disk.img", "/runs/staging/../f", true),
            ("/archives/g/m", "/archives/f/../g", true),
            ("a/x/../disk", "a", true),
            ("a/b", "ab", false),
            ("/runs/fx/disk.img", "/runs/f", false),
        ];
        for (path, folder, expected) in cases {
            assert_eq!(within_folder(Path::new(path), Path::new(folder)), expected, "{path} in {folder}");
        }
    }

    #[test]
    fn a_deleted_backing_file_is_reported_once() {
        let (name, deleted) = backing_text("disk (deleted) (deleted)\n");
        assert_eq!((name.as_str(), deleted), ("disk (deleted)", true));
    }

    #[test]
    fn running_packs_are_found_by_their_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let proc = dir.path();
        assert_eq!(packs_at(proc).unwrap(), None);
        fs::create_dir(proc.join("123")).unwrap();
        fs::write(proc.join("123/cmdline"), "/opt/bin/archive_job\0pack\0{\"work\":\"/w\",\"out\":\"/a/f/3\"}\0").unwrap();
        fs::create_dir(proc.join("124")).unwrap();
        fs::write(proc.join("124/cmdline"), "sleep\0/elsewhere\0").unwrap();
        let found = packs_at(proc).unwrap().unwrap();
        let expected: HashSet<PathBuf> = ["/w", "/a/f/3", "/a/f/3.snapshot"].map(PathBuf::from).into();
        assert_eq!(found, expected);
        fs::write(proc.join("123/cmdline"), format!("archive_job\0pack\0{{\"work\":{}{}}}", "[".repeat(100000), "]".repeat(100000))).unwrap();
        assert!(packs_at(proc).is_err());
    }
}
