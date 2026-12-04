//! Process identity, signals, and path spelling. Atomic writes, clocks, locks and JSON
//! reads come from the kernel.

pub use kernel::clock::{monotonic, wall_time};
pub use kernel::fs::{atomic_json, path_text as path_str, read as read_json, read_bytes, resolve};

use crate::errors::{io, Error, Kind, Result};
use serde::de::DeserializeOwned;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::io::IntoRawFd;
use std::path::{Path, PathBuf};

pub(crate) fn rounded_seconds(seconds: f64, places: usize) -> f64 {
    format!("{seconds:.places$}").parse().unwrap_or(seconds)
}

pub fn wall_time_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or_else(|e| -(e.duration().as_nanos() as i128), |d| d.as_nanos() as i128)
}

pub fn stderr_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Lexical normalization of a path written into a deployment: `.` dropped, repeated
/// slashes collapsed, a leading `//` kept. Not a symlink resolve.
pub fn normalized_path(path: &Path) -> PathBuf {
    let raw = path.as_os_str().as_bytes();
    let mut result = Vec::new();
    if raw.starts_with(b"/") {
        result.push(b'/');
    }
    if raw.starts_with(b"//") && !raw.starts_with(b"///") {
        result.push(b'/');
    }
    for component in raw.split(|b| *b == b'/').filter(|c| !c.is_empty() && *c != b".") {
        if !result.is_empty() && !result.ends_with(b"/") {
            result.push(b'/');
        }
        result.extend_from_slice(component);
    }
    if result.is_empty() {
        result.push(b'.');
    }
    std::ffi::OsString::from_vec(result).into()
}

pub fn joined(base: &Path, suffix: &str) -> String {
    path_str(&normalized_path(&base.join(suffix)))
}

pub(crate) fn check_path(path: &Path, operation: &str) -> Result<()> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(Error::invalid(format!("{operation}: embedded null in path")));
    }
    Ok(())
}

pub fn read_text(path: &Path) -> Result<String> {
    let bytes = read_bytes(&normalized_path(path))?;
    String::from_utf8(bytes).map_err(|error| Error::invalid(format!("{}: {error}", path.display())))
}

/// A torn status file (rewritten every second) is no sample, not a corrupt fleet.
pub fn read_unsynced<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_json(path) {
        Err(error) if error.kind == Kind::Invalid => Ok(None),
        other => other,
    }
}

pub fn mkdir_parents(path: &Path) -> Result<()> {
    check_path(path, "mkdir")?;
    kernel::fs::mkdirs(&normalized_path(path))
}

pub fn unlink_missing_ok(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(io(&error, path)),
        _ => Ok(()),
    }
}

pub fn write(path: &Path, value: &str) -> Result<()> {
    check_path(path, "write")?;
    fs::write(path, value).map_err(|error| io(&error, path))
}

pub fn with_lock<T>(path: &Path, body: impl FnOnce() -> Result<T>) -> Result<T> {
    kernel::fs::locked(path)?.run(body)
}

pub(crate) fn chmod(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| io(&error, path))
}

pub(crate) fn rename_paths(source: &Path, target: &Path) -> Result<()> {
    fs::rename(source, target).map_err(|error| io(&error, source))
}

pub(crate) fn close_file(file: fs::File) -> Result<()> {
    if unsafe { libc::close(file.into_raw_fd()) } < 0 {
        Err(Error::last_os(None))
    } else {
        Ok(())
    }
}

/// Files under `root` that `is_file()` (a symlink to a file counts). Symlinked directories
/// are not entered. Order is the path's components, which is how the views digest is stable.
pub(crate) fn files_under(root: &Path) -> Result<Vec<PathBuf>> {
    check_path(root, "scandir")?;
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                walk(&path, out);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort_by(|left, right| left.components().cmp(right.components()));
    Ok(out)
}

/// CPUs of a kernel list (`"0-3,8"`).
pub fn cpus(value: &str) -> Result<Vec<i64>> {
    let mut result = Vec::new();
    for part in value.trim().split(',').filter(|part| !part.is_empty()) {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        let low: i64 = lo.parse().map_err(|_| Error::invalid(format!("cpu list: {part} is not an integer")))?;
        let high: i64 = hi.parse().map_err(|_| Error::invalid(format!("cpu list: {part} is not an integer")))?;
        if high < low {
            continue;
        }
        result.extend(low..=high);
    }
    Ok(result)
}

/// `",".join` of the sorted unique CPUs.
pub fn cpulist(values: &[i64]) -> String {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    sorted.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(",")
}

/// Refuse a named pipe. Copy the bytes, then the mode, times, and xattrs the filesystem allows.
pub(crate) fn copy_file(source: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    for path in [source, target] {
        if fs::metadata(path).is_ok_and(|meta| meta.file_type().is_fifo()) {
            return Err(Error::invalid(format!("{} is a named pipe", path.display())));
        }
    }
    let bytes = fs::read(source).map_err(|error| io(&error, source))?;
    fs::write(target, bytes).map_err(|error| io(&error, target))?;
    copy_metadata(source, target)
}

/// Mode, times, and xattrs. Used for a copied file and for a directory created beside it.
pub(crate) fn copy_metadata(source: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let stat = fs::metadata(source).map_err(|error| io(&error, source))?;
    chmod(target, stat.mode() & 0o777)?;
    let times = [
        libc::timespec { tv_sec: stat.atime(), tv_nsec: stat.atime_nsec() },
        libc::timespec { tv_sec: stat.mtime(), tv_nsec: stat.mtime_nsec() },
    ];
    if let Ok(path) = std::ffi::CString::new(target.as_os_str().as_bytes()) {
        if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) } < 0 {
            return Err(io(&std::io::Error::last_os_error(), target));
        }
    }
    if let Ok(names) = xattr::list(source) {
        for name in names {
            if let Ok(Some(value)) = xattr::get(source, &name) {
                let _ = xattr::set(target, &name, &value);
            }
        }
    }
    Ok(())
}

pub fn pnorm(text: &str) -> String {
    let lead = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    let body = parts.join("/");
    if lead.is_empty() && body.is_empty() {
        ".".to_string()
    } else {
        format!("{lead}{body}")
    }
}

pub fn pname(text: &str) -> String {
    let normal = pnorm(text);
    if normal == "." || normal == "/" || normal == "//" {
        return String::new();
    }
    normal.rsplit('/').next().unwrap_or("").to_string()
}

pub fn pparent(text: &str) -> String {
    let normal = pnorm(text);
    match normal.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(1) if normal.starts_with("//") => "//".to_string(),
        Some(at) => normal[..at].to_string(),
    }
}

pub(crate) fn read_file_hash(path: &Path) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path).map_err(|error| io(&error, path))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let size = file.read(&mut buffer).map_err(|error| io(&error, path))?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(hash.finalize().into())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The recorded process still runs.
pub fn alive(identity: Option<&crate::doc::ProcessId>) -> bool {
    identity.is_some_and(crate::doc::ProcessId::alive)
}

/// The CPUs this process may run on.
pub fn sched_getaffinity() -> Result<Vec<i64>> {
    let mut mask = vec![0usize; 16];
    loop {
        let bytes = mask.len() * std::mem::size_of::<usize>();
        let count = unsafe { libc::sched_getaffinity(0, bytes, mask.as_mut_ptr().cast()) };
        if count == 0 {
            return Ok((0..bytes * 8).filter(|index| {
                mask[index / usize::BITS as usize] & (1usize << (index % usize::BITS as usize)) != 0
            }).map(|index| index as i64).collect());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINVAL) {
            return Err(Error::os(&error, None));
        }
        mask.resize(mask.len() * 2, 0);
    }
}

/// The CPUs online.
pub fn cpu_count() -> Option<i64> {
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    (online > 0).then_some(online)
}

/// A process's oom_score_adj; a process that already exited has none to set.
pub fn set_oom_score(pid: i64, score: i64) {
    let _ = write(Path::new(&format!("/proc/{pid}/oom_score_adj")), &score.to_string());
}
