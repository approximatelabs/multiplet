//! Node file I/O and durable credential writes.
use crate::{Error, Result};
use std::{
    fs::File,
    os::unix::ffi::OsStrExt,
    path::Path,
};

/// Reject embedded NUL bytes as InvalidValue before issuing filesystem calls.
pub(crate) fn check_os_path(path: &Path, operation: &str) -> Result<()> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(Error::value(format!(
            "{operation}: embedded null character in path"
        )));
    }
    Ok(())
}

pub(crate) fn open(path: &Path) -> Result<File> {
    open_with(path, File::options().read(true))
}
pub(crate) fn open_with(path: &Path, options: &std::fs::OpenOptions) -> Result<File> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(Error::value("embedded null byte"));
    }
    let file = options.open(path).map_err(|e| Error::io(e, Some(path)))?;
    if file.metadata().is_ok_and(|m| m.is_dir()) {
        return Err(Error::os(libc::EISDIR, Some(path)));
    }
    Ok(file)
}

pub(crate) fn read_text(path: &Path) -> Result<String> {
    Ok(kernel::fs::read_text(path)?)
}
pub(crate) fn chmod(path: &Path, mode: libc::mode_t) -> Result<()> {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::value("embedded null byte"))?;
    if unsafe { libc::chmod(name.as_ptr(), mode) } < 0 {
        Err(Error::last_os(Some(path)))
    } else {
        Ok(())
    }
}

pub(crate) fn utime(path: &Path) -> Result<()> {
    crate::fileio::check_os_path(path, "utime")?;
    use std::os::unix::ffi::OsStrExt;
    let p = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::value("embedded null byte"))?;
    if unsafe { libc::utimensat(libc::AT_FDCWD, p.as_ptr(), std::ptr::null(), 0) } < 0 {
        return Err(Error::last_os(Some(path)));
    }
    Ok(())
}
pub(crate) fn touch(path: &Path) -> Result<()> {
    match utime(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.is_os() => (),
        Err(e) => return Err(e),
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| Error::io(e, Some(path)))?;
    Ok(kernel::fs::close_file(file)?)
}
