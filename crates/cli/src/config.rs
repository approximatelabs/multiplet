use crate::*;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};
fn account_home(user: &str) -> Result<PathBuf> {
    use std::ffi::{CStr, CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    let name = CString::new(user).map_err(|_| Error::new("InvalidValue", "embedded null byte"))?;
    let mut buffer = vec![0u8; 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::uninit();
        let mut found = std::ptr::null_mut();
        let rc = unsafe {
            if user.is_empty() {
                libc::getpwuid_r(
                    libc::getuid(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut found,
                )
            } else {
                libc::getpwnam_r(
                    name.as_ptr(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut found,
                )
            }
        };
        if rc == libc::ERANGE {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if rc != 0 || found.is_null() {
            return Err(Error::new(
                "Runtime",
                "Could not determine home directory.",
            ));
        }
        let bytes = unsafe { CStr::from_ptr((*found).pw_dir) }.to_bytes();
        return Ok(PathBuf::from(OsStr::from_bytes(bytes)));
    }
}
/// The configuration directory: $MULTIPLET_CONFIG_DIR, else $XDG_CONFIG_HOME/multiplet, else
/// ~/.config/multiplet.
pub fn directory() -> Result<PathBuf> {
    let set = |v: Option<String>| v.filter(|v| !v.is_empty());
    directory_in(set(std::env::var("MULTIPLET_CONFIG_DIR").ok()), set(std::env::var("XDG_CONFIG_HOME").ok()), std::env::var("HOME").ok())
}
/// `directory` for the given variables; `~` and `~user` expand (an empty HOME is `/`).
pub fn directory_in(config_dir: Option<String>, xdg: Option<String>, home: Option<String>) -> Result<PathBuf> {
    let expand = |path: &str| -> Result<PathBuf> {
        let Some(tilde) = path.strip_prefix('~') else {
            return Ok(path.into());
        };
        let (name, suffix) = tilde.split_once('/').unwrap_or((tilde, ""));
        let home = if name.is_empty() {
            match &home {
                Some(v) if v.is_empty() => PathBuf::from("/"),
                Some(v) => PathBuf::from(v),
                None => account_home("")?,
            }
        } else {
            account_home(name)?
        };
        Ok(if suffix.is_empty() {
            home
        } else {
            home.join(suffix.trim_start_matches('/'))
        })
    };
    if let Some(dir) = config_dir {
        return expand(&dir);
    }
    let base = match xdg {
        Some(dir) => expand(&dir)?,
        None => expand("~")?.join(".config"),
    };
    Ok(base.join("multiplet"))
}
pub fn token_path() -> Result<PathBuf> {
    Ok(directory()?.join("token"))
}
pub fn read_text(p: &Path) -> Result<String> {
    let data = fs::read(p).map_err(|x| Error::io(x, p))?;
    let text = String::from_utf8(data).map_err(|x| Error::new("InvalidUtf8", format!("{} is not UTF-8: {x}", p.display())))?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}
pub fn unlink(p: &Path, missing: bool) -> Result<bool> {
    match fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(x) if missing && x.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(x) => Err(Error::io(x, p)),
    }
}
/// The directory and its missing parents; `mode` is for the directory itself.
pub fn mkdir(p: &Path, mode: Option<u32>) -> Result<()> {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|x| Error::io(x, parent))?;
    }
    match fs::DirBuilder::new().mode(mode.unwrap_or(0o777)).create(p) {
        // A symlink where the directory should be is refused, wherever it points.
        Err(x) if !(x.kind() == std::io::ErrorKind::AlreadyExists && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())) => Err(Error::io(x, p)),
        _ => Ok(()),
    }
}
pub fn replace(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).map_err(|x| {
        let mut error = Error::io(x, from);
        error.message.push_str(&format!(" -> {}", text::repr(to)));
        error
    })
}
#[derive(Default, Deserialize, Serialize)]
pub(crate) struct LoginConfig {
    pub endpoint: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedToken {
    pub origin: String,
    pub token: String,
}

pub(crate) fn load() -> Result<LoginConfig> {
    let p = directory()?.join("config.json");
    match fs::read(&p) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| Error::client(format!("cannot read {}: {err}", p.display()), 2)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(LoginConfig::default()),
        Err(err) => Err(Error::io(err, &p)),
    }
}
/// `text` as the whole file, durably, with exactly `mode`.
pub fn write(p: &Path, text: &str, mode: Option<u32>) -> Result<()> {
    multiplet_kernel::fs::atomic_write_with(&p, mode, |file| file.write_all(text.as_bytes()))
        .map_err(|x| x.errno.map_or_else(|| Error::new("IoError", x.message.clone()), |errno| Error::io(std::io::Error::from_raw_os_error(errno), p)))
}
pub fn save_token(origin: &str, token: &str) -> Result<()> {
    write(
        &token_path()?,
        &(serde_json::to_string(&SavedToken { origin: origin.into(), token: token.into() })
            .map_err(std::io::Error::other)? + "\n"),
        Some(0o600),
    )
}
pub fn save(endpoint: &str, origin: &str, token: &str) -> Result<PathBuf> {
    let root = directory()?;
    mkdir(&root, Some(0o700))?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
        .map_err(|x| Error::io(x, &root))?;
    save_token(origin, token)?;
    write(
        &root.join("config.json"),
        &(serde_json::to_string(&LoginConfig { endpoint: Some(endpoint.into()) })
            .map_err(std::io::Error::other)? + "\n"),
        Some(0o644),
    )?;
    token_path()
}
pub fn forget() -> Result<bool> {
    match unlink(&token_path()?, false) {
        Err(x) if x.class == "NotFound" => Ok(false),
        other => other,
    }
}

/// Resolve existing symlinks even when the final components do not exist yet.
pub fn resolve_missing(path: &Path) -> std::io::Result<PathBuf> {
    resolve_path(path, true)
}
pub(crate) fn resolve_path(path: &Path, strict_existing: bool) -> std::io::Result<PathBuf> {
    use std::path::Component;
    fn resolve(path: &Path, depth: usize, strict_existing: bool) -> std::io::Result<PathBuf> {
        if depth > 40 {
            if !strict_existing {
                return Ok(path.to_owned());
            }
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                part => {
                    out.push(part.as_os_str());
                    match std::fs::read_link(&out) {
                        Ok(link) => {
                            out.pop();
                            out = resolve(&out.join(link), depth + 1, strict_existing)?;
                        }
                        Err(e)
                            if !strict_existing
                                || e.kind() == std::io::ErrorKind::NotFound
                                || e.raw_os_error() == Some(libc::EINVAL) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(out)
    }
    resolve(&std::path::absolute(path)?, 0, strict_existing)
}
