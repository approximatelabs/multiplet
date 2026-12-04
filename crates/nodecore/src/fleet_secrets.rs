//! Secret values a fleet's model endpoints use (node/api/SPEC.md "Secrets").
//!
//! A fleet file names a secret (``key: {secret: NAME}``); the control plane holds the value and
//! sends it sealed to this node's own key, and the node puts it here,
//! ``<controlRoot>/secrets/<fleet>/<NAME>.env``, before the fleet is created. The
//! file is the credential source of that endpoint's binding (``key_file`` + ``key_name``):
//! Affordance reads it at call time. It is outside the fleet's run folder, so
//! it is in no archive, no export and no guest's view. It goes with the fleet's run data when
//! the node releases that (coldstore), and the control plane sends it again when it resumes
//! the fleet, as at its placement.

use kernel::{Error, Result};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const KEY_NAME: &str = "MODEL_ENDPOINT_KEY";

pub fn directory(root: &Path, fleet: &str) -> PathBuf {
    kernel::fs::normalize(root.join("secrets").join(fleet))
}

pub fn path(root: &Path, fleet: &str, name: &str) -> PathBuf {
    directory(root, fleet).join(format!("{name}.env"))
}

pub fn node_key(root: &Path) -> PathBuf {
    kernel::fs::normalize(root.join("secrets/.node.key"))
}

/// A secret's name: a lowercase letter, then up to 62 lowercase letters, digits and hyphens.
pub fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && name.len() <= 63
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A secret's value: one line of 1 to 8192 visible ASCII characters (it is sent as a header).
pub fn valid_value(value: &str) -> bool {
    (1..=8192).contains(&value.len()) && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn mkdir_private(folder: &Path) -> Result<()> {
    if let Some(parent) = folder.parent() {
        kernel::fs::mkdirs(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(folder) {
        Err(_) if folder.is_dir() => Ok(()),
        r => r.map_err(|e| Error::os(&e, Some(folder))),
    }
}

/// The node's public key for sealed secrets (made with its private key on first use).
pub fn public_key(root: &Path) -> Result<String> {
    mkdir_private(&root.join("secrets"))?;
    Ok(crate::sealed::node_public(&node_key(root))?)
}

/// A sealed value opened with the node's key; bound to `<fleet>/<name>`.
pub fn open_sealed(root: &Path, fleet: &str, name: &str, sealed: &[u8]) -> Result<String> {
    let opened = crate::sealed::node_private(&node_key(root))
        .and_then(|key| Ok(multiplet_spec::sealed::open_box(&key, sealed, &format!("{fleet}/{name}"))?));
    opened.map_err(|e| if e.class == "Unsealable" { Error::control(e.to_string()) } else { e.into() })
}

/// Store a fleet's secret: private to root, replaced atomically.
pub fn put(root: &Path, fleet: &str, name: &str, value: &str) -> Result<()> {
    if !valid_name(name) {
        return Err(Error::control("a secret's name is lowercase letters, digits and hyphens, starting with a letter"));
    }
    if !valid_value(value) {
        return Err(Error::control("a secret's value is one line of up to 8192 visible ASCII characters"));
    }
    let folder = directory(root, fleet);
    mkdir_private(&folder)?;
    let parent = folder.parent().unwrap_or(&folder);
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|e| Error::os(&e, Some(parent)))?;
    let target = path(root, fleet, name);
    let tmp = target.with_extension("tmp");
    let mut file = OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp)
        .map_err(|e| Error::os(&e, Some(&tmp)))?;
    file.write_all(format!("{KEY_NAME}={value}\n").as_bytes()).map_err(|e| Error::os(&e, Some(&tmp)))?;
    kernel::fs::sync(&file, false)?;
    kernel::fs::close_file(file)?;
    fs::rename(&tmp, &target).map_err(|e| Error::os(&e, Some(&target)))
}

/// The delivered secret's file, or why the fleet cannot start without it.
pub fn key_file(root: &Path, fleet: &str, name: &str) -> Result<PathBuf> {
    let p = path(root, fleet, name);
    if !p.is_file() {
        return Err(Error::control(format!(
            "secret '{name}' was not delivered to this node for the fleet; set it (multiplet secret set) and start the fleet again"
        )));
    }
    Ok(p)
}

/// Remove the secrets of fleets `keep` refuses once unclaimed for `controller.unclaimed_secret_keep_s`. Only the
/// fleets holding secrets are asked: not every fleet the node ever had.
pub fn prune(root: &Path, keep: &dyn Fn(&str) -> kernel::Result<bool>, now: f64) -> Result<()> {
    let base = root.join("secrets");
    if !base.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&base).map_err(|e| Error::os(&e, Some(&base)))? {
        let entry = entry.map_err(|e| Error::os(&e, Some(&base)))?;
        let p = entry.path();
        if p.is_symlink() || !p.is_dir() {
            continue;
        }
        let aged = p.metadata().is_ok_and(|st| now - (st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9) > multiplet_config::get().controller.unclaimed_secret_keep_s);
        if aged && !keep(&entry.file_name().to_string_lossy())? {
            let _ = fs::remove_dir_all(&p);
        }
    }
    Ok(())
}
