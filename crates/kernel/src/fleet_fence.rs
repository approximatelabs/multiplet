//! A fleet's deletion fence: `<root>/project-locks/<sha256(name)>.writers`, the one record
//! that says a fleet is being erased or is gone. Its writers hold it shared; the deletion
//! takes it exclusively once they have left and writes its first byte (`F`, later `V`),
//! after which every writer is refused. The inode survives the fleet's erasure.
//! (`nodecore::deletion_fence` seals and reads it; a writer outside nodecore, such as the
//! meter making a fleet's effects folder, enters it here.)
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

fn io(e: std::io::Error, path: &Path) -> Error { Error::os(&e, Some(path)) }

/// The fleet workspace ``work`` belongs to (``<root>/projects/<name>``,
/// through any ``preparations`` levels), or None for one outside the control root.
pub fn workspace(work: &Path) -> Option<PathBuf> {
    let mut work = work.to_path_buf();
    while work.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "preparations") {
        work = work.parent()?.parent()?.to_path_buf();
    }
    if work.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "projects") { Some(work) } else { None }
}

/// ``<root>/project-locks/<sha256(name)>.writers``.
pub fn path(work: &Path) -> PathBuf {
    let name = work.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let hex = format!("{:x}", Sha256::digest(name.as_bytes()));
    work.parent().and_then(|p| p.parent()).unwrap_or(Path::new("")).join("project-locks").join(format!("{hex}.writers"))
}

/// The fence of the fleet workspace ``work`` opened (made if absent, owned by the control
/// root's owner) and locked: shared (waiting at most ``wait``) or exclusive (not waiting:
/// Conflict while writers remain). Returns the file, its path and its directory.
pub fn open(work: &Path, exclusive: bool, wait: std::time::Duration) -> Result<(fs::File, PathBuf, PathBuf)> {
    let root = work.parent().and_then(|p| p.parent()).unwrap_or(Path::new(""));
    let directory = root.join("project-locks");
    match fs::create_dir(&directory) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io(e, &directory)),
    }
    let path = path(work);
    let stream = fs::OpenOptions::new().read(true).append(true).create(true).open(&path).map_err(|e| io(e, &path))?;
    // A privileged host worker can arrive before the controller on an upgraded node:
    // a newly created gate goes to the owner of the control root.
    let owner = fs::metadata(root).map_err(|e| io(e, root))?;
    if unsafe { libc::geteuid() } == 0 && owner.uid() != stream.metadata().map_err(|e| io(e, &path))?.uid() {
        std::os::unix::fs::chown(&directory, Some(owner.uid()), Some(owner.gid())).map_err(|e| io(e, &directory))?;
        std::os::unix::fs::fchown(&stream, Some(owner.uid()), Some(owner.gid())).map_err(|e| io(e, &path))?;
    }
    if !exclusive {
        crate::fs::flock_within(&stream, &path, libc::LOCK_SH, wait)?;
    } else if unsafe { libc::flock(stream.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::WouldBlock { return Err(Error::conflict("fleet writers are still draining")); }
        return Err(io(e, &path));
    }
    Ok((stream, path, directory))
}

/// The message of a writer the fence refused.
pub const REFUSED: &str = "fleet deletion fenced this writer";

/// A writer of the fleet ``work`` belongs to, entered and held by the returned guard (None:
/// ``work`` is outside the control root and nothing is held); Conflict (`REFUSED`) once the
/// fleet's deletion has fenced its writers.
pub fn writer_held(work: &Path, wait: std::time::Duration) -> Result<Option<crate::fs::Locked>> {
    let Some(managed) = workspace(work) else { return Ok(None) };
    let (stream, path, _) = open(&managed, false, wait)?;
    if stream.metadata().map_err(|e| io(e, &path))?.len() > 0 {
        return Err(Error::conflict(REFUSED));
    }
    Ok(Some(crate::fs::Locked::held(stream)))
}

/// Whether `error` is a writer's refusal by a fence.
pub fn refused(error: &Error) -> bool {
    error.kind == crate::Kind::Conflict && error.message == REFUSED
}
