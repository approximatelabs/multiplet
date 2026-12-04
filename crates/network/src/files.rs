//! File operations of the network modules and the egress logger.

use crate::error::{Error, Result};
pub(crate) use multiplet_disk::exports::system::lexical_path;

pub fn decode_text(bytes: &[u8]) -> Result<String> {
    std::str::from_utf8(bytes)
        .map(|text| text.replace("\r\n", "\n").replace('\r', "\n"))
        .map_err(|error| Error::UnicodeDecode(error.to_string()))
}

pub fn close_file(file: std::fs::File) -> Result<()> {
    use std::os::fd::IntoRawFd;
    if unsafe { libc::close(file.into_raw_fd()) } < 0 {
        return Err(Error::from_io(&std::io::Error::last_os_error(), None));
    }
    Ok(())
}

pub(crate) fn retry_eintr<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

pub fn mkdir_parents(path: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(path).map_err(|error| Error::from_io(&error, Some(path)))
}

pub(crate) fn mkdir_mode(path: &std::path::Path, mode: u32, parents: bool) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if parents {
        if let Some(parent) = path.parent() {
            mkdir_parents(parent)?;
        }
    }
    match std::fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(error) => Err(Error::from_io(&error, Some(path))),
    }
}

pub(crate) fn checked_file(file: std::fs::File, path: &std::path::Path) -> Result<std::fs::File> {
    if file.metadata().is_ok_and(|stat| stat.is_dir()) {
        let error = std::io::Error::from_raw_os_error(libc::EISDIR);
        return Err(Error::from_io(&error, Some(path)));
    }
    Ok(file)
}

pub fn write_text(path: &std::path::Path, text: &str) -> Result<()> {
    std::fs::write(path, text).map_err(|error| Error::from_io(&error, Some(path)))
}

pub fn read_text(path: &std::path::Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|error| Error::from_io(&error, Some(path)))?;
    decode_text(&bytes)
}

pub(crate) fn list_dir(path: &std::path::Path) -> Result<Vec<std::ffi::OsString>> {
    std::fs::read_dir(path)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        })
        .map_err(|error| Error::from_io(&error, Some(path)))
}

/// `base` joined with `rest`, lexically normalized.
pub(crate) fn path(base: &str, rest: &[&str]) -> std::path::PathBuf {
    lexical_path(&rest.iter().fold(std::path::PathBuf::from(base), |path, part| path.join(part)))
}

/// The file's inode number.
pub(crate) fn inode(path: &std::path::Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    crate::error::validate_os_path(path, "stat", "path")?;
    std::fs::metadata(path).map(|m| m.ino()).map_err(|e| Error::from_io(&e, Some(path)))
}

pub(crate) fn sleep(seconds: f64) {
    std::thread::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0)));
}
