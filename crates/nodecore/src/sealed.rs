//! The node's X25519 key file. The sealed-box format itself is the contract's
//! (`multiplet_spec::sealed`).
use crate::{Error, Result};
use multiplet_spec::sealed;
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};
fn bad(s: &str) -> Error {
    Error::new("Unsealable", s)
}
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(e, Some(path))),
    }
}
/// The file's bytes; a missing file is created once with ``make()``, mode 0600, synced, and
/// published without replacing a file another process wrote first.
pub fn key_file(path: &Path, make: impl FnOnce() -> Result<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    let path = hostbase::system::lexical(path);
    let path = path.as_path();
    if let Some(v) = read_optional(path)? {
        return Ok(Some(v));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| Error::io(e, Some(parent)))?;
    }
    let data = make()?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = Path::new(&tmp);
    let written = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        match fs::hard_link(tmp, path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            r => r,
        }
    })()
    .map_err(|e| Error::io(e, Some(tmp)));
    let removed = fs::remove_file(tmp).map_err(|e| Error::io(e, Some(tmp)));
    hostbase::errors::finally(written, removed)?;
    read_optional(path)
}
/// The node's raw X25519 private key, created on first use.
pub fn node_private(path: &Path) -> Result<Vec<u8>> {
    node_private_with(path, || Ok(sealed::new_private_key()?))
}
pub fn node_private_with(path: &Path, make: impl FnOnce() -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    let raw = key_file(path, make)?.ok_or_else(|| bad("the node's secrets key file vanished"))?;
    sealed::public_key(&raw)?;
    Ok(raw)
}
pub fn node_public(path: &Path) -> Result<String> {
    node_public_with(path, || Ok(sealed::new_private_key()?))
}
pub fn node_public_with(path: &Path, make: impl FnOnce() -> Result<Vec<u8>>) -> Result<String> {
    Ok(sealed::public_key(&node_private_with(path, make)?)?)
}
