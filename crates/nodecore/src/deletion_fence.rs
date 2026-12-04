//! Cross-process writer fence. A fleet's lock inode survives forget and restart; a
//! non-empty fence revokes its writers, and its first byte says whether the deletion was
//! verified.
use kernel::{Error, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn io(e: std::io::Error, path: &Path) -> Error { Error::os(&e, Some(path)) }

/// The fleet workspace ``work`` belongs to (``<root>/projects/<name>``,
/// The fleet workspace ``work`` belongs to (``<root>/projects/<name>``,
/// through any ``preparations`` levels), or None for one outside the control root.
pub fn workspace(work: &Path) -> Option<PathBuf> {
    kernel::fleet_fence::workspace(work)
}

/// ``<root>/project-locks/<sha256(name)>.writers``.
pub fn fence_path(work: &Path) -> PathBuf {
    kernel::fleet_fence::path(work)
}

pub fn closed(work: &Path) -> Result<bool> {
    match fs::metadata(fence_path(work)) {
        Ok(m) => Ok(m.len() > 0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io(e, &fence_path(work))),
    }
}

/// An exclusive lock on the fence inode, held before the revocation byte is written.
/// Dropping without calling `seal` leaves the fence open (used so a failed delete commit
/// never bricks a live fleet).
pub struct PendingFence {
    stream: kernel::fs::Locked,
    path: PathBuf,
    directory: PathBuf,
}

impl PendingFence {
    /// Write the revocation byte and make it durable while still holding the exclusive lock.
    pub fn seal(self) -> Result<()> {
        let mut stream = self.stream.file();
        if stream.metadata().map_err(|e| io(e, &self.path))?.len() == 0 {
            stream.write_all(b"F").map_err(|e| io(e, &self.path))?;
            stream.flush().map_err(|e| io(e, &self.path))?;
            stream.sync_all().map_err(|e| io(e, &self.path))?;
            fs::File::open(&self.directory)
                .and_then(|d| d.sync_all())
                .map_err(|e| io(e, &self.directory))?;
        }
        Ok(())
    }
}


fn open_locked(work: &Path, exclusive: bool) -> Result<(fs::File, PathBuf, PathBuf)> {
    kernel::fleet_fence::open(work, exclusive, multiplet_config::lock_wait())
}
/// Acquire the fence exclusively without sealing it yet; call `seal` only after the
/// deletion record has committed.
pub fn lock_exclusive(work: &Path) -> Result<PendingFence> {
    let (stream, path, directory) = open_locked(work, true)?;
    Ok(PendingFence { stream: kernel::fs::Locked::held(stream), path, directory })
}

/// Run ``body`` as a writer of the fleet ``work`` belongs to; Conflict
/// once its deletion has fenced writers. Nothing is held outside the control root.
pub fn writer<T, E: From<Error>>(work: &Path, body: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
    let _held = writer_held(work)?;
    body()
}

/// A writer entered and held by the returned guard (None: ``work`` is outside
/// the control root and nothing is held), for a caller that keeps the fence across
/// its own lock (authority.gate).
pub fn writer_held(work: &Path) -> Result<Option<kernel::fs::Locked>> {
    kernel::fleet_fence::writer_held(work, multiplet_config::lock_wait())
}

/// Revoke the fleet's writers (exclusive, once every writer has left).
pub fn close(work: &Path) -> Result<()> {
    lock_exclusive(work)?.seal()
}

/// ``path`` opened with each ancestor pinned (O_DIRECTORY|O_NOFOLLOW),
/// so a swapped directory or symlink cannot redirect a read.
pub(crate) fn pinned_directory(path: &Path) -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let path = if path.is_absolute() { path.to_path_buf() } else {
        std::env::current_dir().map_err(|e| io(e, path))?.join(path)
    };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let open = |dir: libc::c_int, name: &std::ffi::OsStr| -> Result<OwnedFd> {
        let c = std::ffi::CString::new(name.as_bytes()).map_err(|_| Error::invalid("embedded null byte"))?;
        // SAFETY: dir is open (or AT_FDCWD), c is a valid C string.
        let fd = unsafe { libc::openat(dir, c.as_ptr(), flags) };
        if fd < 0 { return Err(io(std::io::Error::last_os_error(), path.as_path())); }
        // SAFETY: fd is fresh and owned from here.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };
    let mut fd = open(libc::AT_FDCWD, std::ffi::OsStr::new("/"))?;
    for part in path.components().skip(1) {
        use std::os::fd::AsRawFd;
        fd = open(fd.as_raw_fd(), part.as_os_str())?;
    }
    Ok(fd)
}

/// The fence file opened for reading through its pinned folder, and
/// only if it is a regular file.
fn reader(work: &Path) -> Result<fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let path = fence_path(work);
    let parent = pinned_directory(path.parent().unwrap_or(Path::new("/")))?;
    let name = std::ffi::CString::new(path.file_name().unwrap_or_default().as_bytes()).map_err(|_| Error::invalid("embedded null byte"))?;
    // SAFETY: parent is open, name is a valid C string.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io(std::io::Error::last_os_error(), &path));
    }
    // SAFETY: fd is fresh and owned by the File from here.
    let stream = unsafe { fs::File::from_raw_fd(fd) };
    if !stream.metadata().map_err(|e| io(e, &path))?.file_type().is_file() {
        return Err(Error::new(kernel::Kind::Io, "expected a regular verification fence"));
    }
    Ok(stream)
}

/// The fence's first byte (b"" when there is none): ``F`` revoked,
/// ``1`` (a former form) or ``V`` verified.
pub fn status(work: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    match reader(work) {
        Ok(mut stream) => {
            let mut b = [0u8; 1];
            let n = stream.read(&mut b).map_err(|e| io(e, &fence_path(work)))?;
            Ok(b[..n].to_vec())
        }
        Err(e) if e.is_not_found() => Ok(vec![]),
        Err(e) => Err(e),
    }
}

/// The clean check remembered (both F and V revoke writers).
pub fn mark_verified(work: &Path) -> Result<()> {
    let path = fence_path(work);
    let mut stream = fs::OpenOptions::new().read(true).write(true).open(&path).map_err(|e| io(e, &path))?;
    stream.write_all(b"V").map_err(|e| io(e, &path))?;
    stream.flush().map_err(|e| io(e, &path))?;
    stream.sync_all().map_err(|e| io(e, &path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_fence_refuses_writers_and_a_fresh_one_admits_them() {
        let root = std::env::temp_dir().join(format!("fence-test-{}", std::process::id()));
        let work = root.join("projects").join("fleet-a");
        fs::create_dir_all(&work).unwrap();
        assert!(!closed(&work).unwrap());
        assert_eq!(writer(&work, || Ok::<_, Error>(7)).unwrap(), 7);
        close(&work).unwrap();
        assert!(closed(&work).unwrap());
        let refused = writer(&work, || Ok::<_, Error>(())).unwrap_err();
        assert_eq!(refused.kind, kernel::Kind::Conflict);
        // A preparation of the fleet is fenced with it; a path outside the root is not.
        assert!(writer(&work.join("preparations").join("p1"), || Ok::<_, Error>(())).is_err());
        assert!(writer(&root.join("elsewhere"), || Ok::<_, Error>(())).is_ok());
        assert_eq!(fence_path(&work).file_name().unwrap().len(), 64 + ".writers".len());
        fs::remove_dir_all(&root).unwrap();
    }
}
