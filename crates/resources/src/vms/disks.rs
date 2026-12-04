//! A VM's disk: a reflink clone, or an overlay upper layer on a shared image.

use std::os::unix::fs::MetadataExt;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::vms::errors::{Error, Result};
use crate::vms::peers::Peers;
use crate::vms::model::{Address, FileIdentity, GuestFeatures, Platform, VmSpec};
use crate::vms::peers::REQUIRED_GUEST_FEATURE;
use crate::vms::records::{DiskPreparation, HostOperation};
use crate::vms::slots::Lease;
use crate::vms::system;

const MIB: u64 = 1024 * 1024;

pub const DISK_MODELS: [&str; 2] = ["clone", "overlay"];
pub const CLONE_DISK: &str = "root.ext4";
pub const UPPER_DISK: &str = "upper.ext4";
pub const DISK_FILES: [&str; 2] = [CLONE_DISK, UPPER_DISK];
pub const UPPER_BYTES_PER_INODE: i64 = 131072;
pub const UPPER_JOURNAL_MIB: i64 = 16;

pub fn disk_model(config: &Platform) -> Result<String> {
    let model = config.disk_model.as_deref().unwrap_or("overlay");
    if DISK_MODELS.contains(&model) {
        Ok(model.to_string())
    } else {
        Err(Error::invalid(format!("diskModel must be one of {}, not {model}", DISK_MODELS.join(", "))))
    }
}

/// The VM's persistent writable disk. A stop keeps it. Only a fresh disk follows diskModel.
pub fn vm_disk(root: &Path) -> Option<PathBuf> {
    DISK_FILES
        .iter()
        .map(|name| root.join(name))
        .find(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file()))
}

pub fn file_identity(path: &Path) -> Result<FileIdentity> {
    let st = std::fs::metadata(path).map_err(|e| Error::os(&e, Some(path)))?;
    Ok(FileIdentity { inode: st.ino(), size: st.size(), mtime_ns: st.mtime() * 1_000_000_000 + st.mtime_nsec() })
}

pub fn upper_size_mib(config: &Platform, image: &Path) -> Result<i64> {
    if let Some(size) = config.overlay_upper_mib.filter(|n| *n > 0) {
        return Ok(size);
    }
    let bytes = std::fs::metadata(image).map_err(|e| Error::os(&e, Some(image)))?.len();
    Ok(i64::try_from(bytes.div_ceil(MIB).max(64)).unwrap_or(i64::MAX))
}

fn mkstemp(directory: &Path, prefix: &str, suffix: &str) -> Result<(File, PathBuf)> {
    for _ in 0..64 {
        let path = directory.join(format!("{prefix}{}{suffix}", system::random_hex(8)?));
        match OpenOptions::new().read(true).write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::os(&e, Some(&path))),
        }
    }
    Err(Error::os(&std::io::Error::from_raw_os_error(libc::EEXIST), Some(directory)))
}

fn truncate_mib(file: &File, size_mib: i64) -> Result<()> {
    if size_mib < 0 {
        return Err(Error::invalid("disk size is negative"));
    }
    let bytes = u64::try_from(size_mib).map_err(|_| Error::invalid("disk size does not fit"))?.saturating_mul(MIB);
    file.set_len(bytes).map_err(|e| Error::os(&e, None))
}

fn fsync_readable(path: &Path) -> Result<()> {
    let handle = File::open(path).map_err(|e| Error::os(&e, Some(path)))?;
    let result = multiplet_kernel::fs::sync(&handle, false);
    multiplet_kernel::fs::close_file(handle).and(result)
}

pub fn fsync_directory(path: &Path) -> Result<()> {
    let handle = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path).map_err(|e| Error::os(&e, Some(path)))?;
    let result = multiplet_kernel::fs::sync(&handle, false);
    multiplet_kernel::fs::close_file(handle).and(result)
}

/// Make `path` a fresh empty ext4 of `size_mib`, with discard as a default mount option.
pub fn format_upper(path: &Path, size_mib: i64) -> Result<()> {
    {
        let handle = OpenOptions::new().read(true).write(true).open(path).map_err(|e| Error::os(&e, Some(path)))?;
        let resized = truncate_mib(&handle, size_mib);
        multiplet_kernel::fs::close_file(handle).and(resized)?;
    }
    system::run(&[
        "mkfs.ext4".into(), "-q".into(), "-F".into(), "-m".into(), "0".into(), "-L".into(), "multiplet-upper".into(),
        "-i".into(), UPPER_BYTES_PER_INODE.to_string(), "-J".into(), format!("size={UPPER_JOURNAL_MIB}"),
        "-E".into(), "lazy_itable_init=0,lazy_journal_init=0,nodiscard".into(), path.display().to_string(),
    ], 300.0)?;
    system::run(&["tune2fs".into(), "-o".into(), "discard".into(), path.display().to_string()], 60.0)?;
    Ok(())
}

fn vm_component(id: &str) -> Result<&str> {
    if id.is_empty() || id.contains('/') || id.contains('\0') || id == "." || id == ".." {
        Err(Error::invalid(format!("VM id {id} is not a single path component")))
    } else {
        Ok(id)
    }
}

/// Prepare a missing VM disk. An existing disk is left as it is.
pub fn prepare_disk<H: Peers>(h: &H, work: &Path, vm: &VmSpec, address: &Address, image: &Path, config: &Platform, model: Option<&str>) -> Result<()> {
    let root = work.join("vms").join(vm_component(&vm.id)?);
    if vm_disk(&root).is_some() {
        let existing = multiplet_kernel::fs::locked(&root.join("disk.lock"))?.run(|| Ok::<_, multiplet_kernel::Error>(vm_disk(&root).is_some()))?;
        if existing {
            return Ok(());
        }
    }
    let slot = crate::vms::slots::host_operation()?;
    slot.with(|lease| prepare_one(h, work, vm, address, image, lease, config, model))
}

fn resolve_model<H: Peers>(h: &H, config: &Platform, image: &Path, model: Option<&str>) -> Result<(String, Option<&'static str>)> {
    let model = match model.filter(|m| !m.is_empty()) {
        Some(model) => model.to_string(),
        None => disk_model(config)?,
    };
    if !DISK_MODELS.contains(&model.as_str()) {
        return Err(Error::invalid(format!("diskModel must be one of {}, not {model}", DISK_MODELS.join(", "))));
    }
    if model == "overlay" && !h.guest_features(image).contains("overlay-root") {
        return Ok(("clone".into(), Some("image agent-boot predates overlay-root")));
    }
    Ok((model, None))
}

pub fn clone_timeout(source: &Path) -> Result<f64> {
    Ok(clone_timeout_for(std::fs::metadata(source).map_err(|e| Error::os(&e, Some(source)))?.len()))
}

pub fn clone_timeout_for(size: u64) -> f64 {
    let vm = &multiplet_config::get().vm;
    vm.clone_timeout_s + vm.clone_timeout_per_gib_s * (size as f64 / (1024.0 * MIB as f64))
}

fn scrub_partials(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::os(&e, Some(root))),
    };
    for entry in entries {
        let path = entry.map_err(|e| Error::os(&e, Some(root)))?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let partial = DISK_FILES.iter().any(|disk| {
            let prefix = format!(".{disk}.");
            name.starts_with(&prefix) && name.ends_with(".partial")
        });
        if partial {
            multiplet_kernel::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_one<H: Peers>(
    h: &H,
    work: &Path,
    vm: &VmSpec,
    address: &Address,
    image: &Path,
    lease: &Lease,
    config: &Platform,
    model: Option<&str>,
) -> Result<()> {
    let begun = multiplet_kernel::clock::monotonic();
    let root = work.join("vms").join(vm_component(&vm.id)?);
    multiplet_kernel::fs::mkdirs(&root)?;
    multiplet_kernel::fs::locked(&root.join("disk.lock"))?.run(|| {
        if vm_disk(&root).is_some() {
            return Ok(());
        }
        if crate::vms::record::read(work, &vm.id)?.alive() {
            return Err(Error::control(format!("VM {} is alive but its root disk is missing", vm.id)));
        }
        scrub_partials(&root)?;
        let (model, fallback) = resolve_model(h, config, image, model)?;
        crate::vms::slots::disk_operation()?.with(|disk_lease| {
            let known = work.join("keys").join(format!("known_hosts.{}", address.ip));
            multiplet_kernel::fs::remove_file(&known)?;
            let (source, disk) = if model == "overlay" {
                (None, root.join(UPPER_DISK))
            } else {
                (Some(image), root.join(CLONE_DISK))
            };
            let disk_name = disk.file_name().and_then(|n| n.to_str()).unwrap_or("disk");
            let (handle, temporary) = mkstemp(&root, &format!(".{disk_name}."), ".partial")?;
            multiplet_kernel::fs::close_file(handle)?;
            let mut published = false;
            let attempt = (|| -> Result<()> {
                let mut source_record: Option<HostOperation> = None;
                let clone_seconds;
                match source {
                    None => {
                        let clone_begun = multiplet_kernel::clock::monotonic();
                        format_upper(&temporary, upper_size_mib(config, image)?)?;
                        clone_seconds = multiplet_kernel::clock::monotonic() - clone_begun;
                    }
                    Some(source) => {
                        let (duration, record) = crate::vms::slots::source_operation(source)?.with(|source_lease| {
                            let clone_begun = multiplet_kernel::clock::monotonic();
                            let timeout = clone_timeout(source)?;
                            system::run(
                                &["cp".into(), "--reflink=always".into(), "--sparse=auto".into(), source.display().to_string(), temporary.display().to_string()],
                                timeout,
                            )?;
                            Ok((multiplet_kernel::clock::monotonic() - clone_begun, source_lease.record()))
                        })?;
                        clone_seconds = duration;
                        source_record = Some(record);
                    }
                }
                let sync_begun = multiplet_kernel::clock::monotonic();
                fsync_readable(&temporary)?;
                let file_sync_seconds = multiplet_kernel::clock::monotonic() - sync_begun;
                let publish_begun = multiplet_kernel::clock::monotonic();
                system::link(&temporary, &disk)?;
                published = true;
                fsync_directory(&root)?;
                let overlay = model == "overlay";
                let record = DiskPreparation {
                    vm: vm.id.clone(),
                    created: true,
                    at: multiplet_kernel::clock::wall_time(),
                    model: model.clone(),
                    seconds: multiplet_kernel::clock::monotonic() - begun,
                    clone_seconds,
                    file_sync_seconds,
                    publish_seconds: multiplet_kernel::clock::monotonic() - publish_begun,
                    guest_features: GuestFeatures(h.guest_features(image)),
                    host_operation: lease.record(),
                    disk_operation: disk_lease.record(),
                    source_operation: source_record,
                    lower: overlay.then(|| image.display().to_string()),
                    lower_identity: if overlay { Some(file_identity(image)?) } else { None },
                    fallback: fallback.map(str::to_string),
                };
                crate::vms::record::update(work, &vm.id, |held| Ok(held.disk_preparation = Some(record)))
            })();
            let outcome = match attempt {
                Ok(()) => Ok(()),
                Err(error) if published => match multiplet_kernel::fs::remove_file(&disk).and_then(|()| fsync_directory(&root)) {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(cleanup),
                },
                Err(error) => Err(error),
            };
            multiplet_kernel::fs::remove_file(&temporary).and(outcome)
        })
    })
}

/// Renew agent-boot on images and on the clone disks of the VMs `vms` while none of them runs.
pub fn renew_guest_boot<H: Peers>(h: &H, work: &Path, vms: &[String], config: &Platform) -> Result<Vec<String>> {
    let records = crate::vms::record::read_all(work, vms.iter().map(String::as_str))?;
    if records.values().any(crate::vms::record::Vm::alive) {
        return Ok(Vec::new());
    }
    let mut changed = Vec::new();
    let mut images = Vec::new();
    if let Ok(entries) = fs::read_dir(work.join("images")) {
        for entry in entries.flatten() {
            let prepared = entry.path().join("prepared.ext4");
            if entry.path().is_dir() && prepared.symlink_metadata().is_ok() {
                images.push(prepared);
            }
        }
    }
    images.sort();
    for image in images {
        if h.renew_guest_boot(&image, config)? {
            changed.push(image.display().to_string());
        }
    }
    for (id, held) in &records {
        let Some(disk) = vm_disk(&work.join("vms").join(id)).filter(|d| d.file_name().and_then(|n| n.to_str()) == Some(CLONE_DISK)) else { continue };
        if held.disk_preparation.as_ref().is_some_and(|d| d.guest_features.contains(REQUIRED_GUEST_FEATURE)) {
            continue;
        }
        if h.renew_guest_boot(&disk, config)? {
            changed.push(disk.display().to_string());
        }
        let features = GuestFeatures(h.guest_features(&disk));
        crate::vms::record::update(work, id, |held| Ok(held.disk_preparation.get_or_insert_with(Default::default).guest_features = features))?;
    }
    Ok(changed)
}

/// `(root device, upper or none, guest features)` for the VM's existing disk.
/// An overlay whose image inode changed is refused: the upper layer was not made against those bytes.
pub fn boot_disks<H: Peers>(h: &H, work: &Path, name: &str, image: &Path) -> Result<(PathBuf, Option<PathBuf>, std::collections::BTreeSet<String>)> {
    let vm_root = work.join("vms").join(vm_component(name)?);
    for disk_name in DISK_FILES {
        let candidate = vm_root.join(disk_name);
        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if !meta.file_type().is_file() {
                return Err(Error::control(format!("VM {name}: disk {} is not a regular file", candidate.display())));
            }
        }
    }
    let Some(disk) = vm_disk(&vm_root) else {
        return Err(Error::control(format!("VM {name} has no disk")));
    };
    let disk_meta = fs::symlink_metadata(&disk).map_err(|e| Error::os(&e, Some(&disk)))?;
    if !disk_meta.file_type().is_file() {
        return Err(Error::control(format!("VM {name}: disk {} is not a regular file", disk.display())));
    }
    let record = crate::vms::record::read(work, name)?.disk_preparation.unwrap_or_default();
    if disk.file_name().and_then(|n| n.to_str()) == Some(CLONE_DISK) {
        return Ok((disk, None, record.guest_features.0));
    }
    let lower = record.lower.filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| image.to_path_buf());
    let lower_meta = match fs::symlink_metadata(&lower) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::control(format!("VM {name}: overlay image {} is missing", lower.display())));
        }
        Err(e) => return Err(Error::os(&e, Some(&lower))),
    };
    if !lower_meta.file_type().is_file() {
        return Err(Error::control(format!("VM {name}: overlay image {} is not a regular file", lower.display())));
    }
    if let Some(recorded) = record.lower_identity.as_ref().map(|identity| identity.inode) {
        let inode = lower_meta.ino();
        if recorded != inode {
            return Err(Error::control(format!("VM {name}: its image {} was replaced after its writable layer was created", lower.display())));
        }
    }
    let features = h.guest_features(&lower);
    if !features.contains("overlay-root") {
        return Err(Error::control(format!("VM {name}: image {} cannot boot an overlay root", lower.display())));
    }
    Ok((lower, Some(disk), features))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::fs::symlink;

    #[derive(Clone)]
    struct OverlayPeers;

    impl Peers for OverlayPeers {
        fn guest_features(&self, _: &Path) -> BTreeSet<String> {
            BTreeSet::from(["overlay-root".to_string()])
        }
        fn renew_guest_boot(&self, _: &Path, _: &Platform) -> Result<bool> { Ok(false) }
        fn tap_ready(&self, _: &Address) -> Result<bool> { Ok(true) }
        fn tap(&self, _: &Address) -> Result<()> { Ok(()) }
        fn shape(&self, _: &Address, _: &crate::vms::model::VmNetwork) -> Result<()> { Ok(()) }
        fn authority_check(&self, _: &Path, _: &str, _: &serde_json::Value, _: Option<&str>) -> Result<()> { Ok(()) }
        fn authority_effect(&self, _: &Path, _: &str, _: &serde_json::Value, _: Option<&str>, body: &mut dyn FnMut() -> Result<()>) -> Result<()> { body() }
        fn authority_admit(&self, _: &Path, _: &str, _: &serde_json::Value, _: Option<&str>, _: crate::vms::peers::Admission) -> Result<()> { Ok(()) }
        fn execution_meter_ensure(&self, _: &Path, _: &VmSpec, _: &serde_json::Value) -> Result<()> { Ok(()) }
        fn stop_requested(&self, _: &Path) -> Result<bool> { Ok(false) }
        fn inherit_off(&self, _: &Path) -> Result<bool> { Ok(false) }
        fn enforce_guest(&self, group: &Path, _: &VmSpec, _: bool) -> Result<PathBuf> { Ok(group.to_path_buf()) }
        fn enforce_cpu(&self, _: &Path, _: &VmSpec) -> Result<()> { Ok(()) }
        fn safe_memory_cap(&self, _: &Path, _: i64) -> Result<()> { Ok(()) }
        fn harness_place(&self, root: &Path, uid: &str) -> Result<(PathBuf, PathBuf)> { Ok((root.to_path_buf(), root.join(uid))) }
        fn harness(&self, _: &Path, _: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)> { Ok((None, None)) }
        fn release_harness(&self, _: &Path, _: &str) -> Result<bool> { Ok(true) }
        fn profile(&self, _: &Platform) -> Result<crate::vms::peers::Profile> { Ok(Default::default()) }
        fn root_cpuset(&self) -> Result<(Vec<i64>, Vec<i64>)> { Ok((vec![0], vec![0])) }
    }

    #[test]
    fn vm_disk_and_boot_disks_reject_symlinks_at_root_upper_and_lower() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        let vm_root = work.join("vms/vm0");
        fs::create_dir_all(&vm_root).unwrap();
        let real_img = dir.path().join("golden.ext4");
        fs::write(&real_img, b"img").unwrap();
        let target = dir.path().join("target.ext4");
        fs::write(&target, b"secret").unwrap();

        // Symlink at root.ext4 is ignored by vm_disk and rejected by boot_disks.
        let root_link = vm_root.join(CLONE_DISK);
        symlink(&target, &root_link).unwrap();
        assert!(vm_disk(&vm_root).is_none());
        let err = boot_disks(&OverlayPeers, &work, "vm0", &real_img).unwrap_err();
        assert!(err.message.contains("not a regular file"), "{err}");
        fs::remove_file(&root_link).unwrap();

        // Symlink at upper.ext4 is ignored by vm_disk and rejected by boot_disks.
        let upper_link = vm_root.join(UPPER_DISK);
        symlink(&target, &upper_link).unwrap();
        assert!(vm_disk(&vm_root).is_none());
        let err = boot_disks(&OverlayPeers, &work, "vm0", &real_img).unwrap_err();
        assert!(err.message.contains("not a regular file"), "{err}");
        fs::remove_file(&upper_link).unwrap();

        // Regular upper.ext4 with symlinked lower is rejected by boot_disks.
        fs::write(vm_root.join(UPPER_DISK), b"upper").unwrap();
        assert_eq!(vm_disk(&vm_root), Some(vm_root.join(UPPER_DISK)));
        let lower_link = dir.path().join("lower-link.ext4");
        symlink(&real_img, &lower_link).unwrap();
        let err = boot_disks(&OverlayPeers, &work, "vm0", &lower_link).unwrap_err();
        assert!(err.message.contains("not a regular file"), "{err}");

        // Regular upper.ext4 + regular lower succeeds.
        let (lower, upper, _) = boot_disks(&OverlayPeers, &work, "vm0", &real_img).unwrap();
        assert_eq!(lower, real_img);
        assert_eq!(upper, Some(vm_root.join(UPPER_DISK)));
    }
}

