//! Giving the control root's owner what the root host service made of L2.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::fs;
use std::path::{Path, PathBuf};

use multiplet_kernel::{Error, Result};

/// Files the root host service makes in the control root (the effects log, its locks,
/// the fold's cache) get the control root's owner, so the node service (its owner,
/// unprivileged) can append to and lock them too.
pub fn share(path: &Path, control_root: &Path) {
    use std::os::unix::fs::MetadataExt;
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let (Ok(owner), Ok(st)) = (fs::metadata(control_root), fs::symlink_metadata(path)) else { return };
    if (st.uid(), st.gid()) != (owner.uid(), owner.gid()) {
        let _ = std::os::unix::fs::lchown(path, Some(owner.uid()), Some(owner.gid()));
    }
}

fn give(file: &File, owner: &fs::Metadata, path: &Path) -> Result<()> {
    use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};
    let st = file.metadata().map_err(|e| Error::os(&e, Some(path)))?;
    if !(st.is_dir() || (st.is_file() && st.nlink() == 1)) || (st.uid() != 0 && st.uid() != owner.uid()) {
        return Ok(());
    }
    if (st.uid(), st.gid()) != (owner.uid(), owner.gid()) {
        fchown(file, Some(owner.uid()), Some(owner.gid())).map_err(|e| Error::os(&e, Some(path)))?;
    }
    // Writable by its owner; a root file's set-id bits never pass to the account.
    let mode = (st.mode() & 0o777) | if st.is_dir() { 0o700 } else { 0o600 };
    if mode != st.mode() & 0o7777 {
        file.set_permissions(fs::Permissions::from_mode(mode)).map_err(|e| Error::os(&e, Some(path)))?;
    }
    Ok(())
}

/// Hand the drained node's shared meter state and harness control directories to the
/// control owner. The console replaces pause.json in agents/control and takes the same
/// execution-usage.lock as the root host. Open children relative to directory handles
/// without following links, so the root-run switch stays inside the node.
pub fn hand_over(control_root: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let root = File::open(control_root).map_err(|e| Error::os(&e, Some(control_root)))?;
    let owner = root.metadata().map_err(|e| Error::os(&e, Some(control_root)))?;
    for name in ["effects", "projections"] {
        let path = fd_path(&root).join(name);
        if let Some(dir) = open_child(&path, true)? {
            give(&dir, &owner, &path)?;
            for entry in fs::read_dir(fd_path(&dir)).map_err(|e| Error::os(&e, Some(&path)))? {
                let entry = entry.map_err(|e| Error::os(&e, Some(&path)))?;
                if entry.file_type().is_ok_and(|t| t.is_file()) {
                    if let Some(file) = open_child(&entry.path(), false)? {
                        give(&file, &owner, &path.join(entry.file_name()))?;
                    }
                }
            }
        }
    }
    visit_projects(&root, |work| {
        if let Some(agents) = open_child(&fd_path(work).join("agents"), true)? {
            let path = fd_path(&agents).join("control");
            match fs::DirBuilder::new().mode(0o755).create(&path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(Error::os(&e, Some(&path))),
            }
            if let Some(control) = open_child(&path, true)? {
                give(&control, &owner, &path)?;
                let pause = fd_path(&control).join("pause.json");
                if let Some(file) = open_child(&pause, false)? {
                    give(&file, &owner, &pause)?;
                }
            }
        }
        let path = fd_path(work).join("runtime");
        let Some(runtime) = open_child(&path, true)? else { return Ok(()) };
        let lock = fd_path(&runtime).join("execution-usage.lock");
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let file = match OpenOptions::new().read(true).custom_flags(flags).open(&lock) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
                OpenOptions::new().write(true).create_new(true).mode(0o644).custom_flags(flags).open(&lock),
            other => other,
        };
        match file {
            Ok(file) => give(&file, &owner, &lock),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(()),
            Err(e) => Err(Error::os(&e, Some(&lock))),
        }
    })
}

fn visit_projects(root: &File, mut visit: impl FnMut(&File) -> Result<()>) -> Result<()> {
    if let Some(projects) = open_child(&fd_path(root).join("projects"), true)? {
        let path = fd_path(&projects);
        for entry in fs::read_dir(&path).map_err(|e| Error::os(&e, Some(&path)))? {
            let entry = entry.map_err(|e| Error::os(&e, Some(&path)))?;
            if let Some(work) = open_child(&entry.path(), true)? {
                visit(&work)?;
            }
        }
    }
    Ok(())
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_child(path: &Path, directory: bool) -> Result<Option<File>> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 };
    match OpenOptions::new().read(true).custom_flags(flags).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)) => Ok(None),
        Err(e) => Err(Error::os(&e, Some(path))),
    }
}

