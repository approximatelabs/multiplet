//! Host records, file I/O, and Linux memory measurements.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::memreclaim::errors::{Error, Result};

pub(crate) fn fsync(file: &File) -> std::io::Result<()> {
    file.sync_all()
}

pub(crate) fn host_root(config: &crate::memreclaim::Config) -> Result<PathBuf> {
    let value = config.get("hostRoot").and_then(serde_json::Value::as_str).ok_or_else(|| Error::key("hostRoot"))?;
    Ok(posix_path(Path::new(value)))
}

pub(crate) use hostbase::system::lexical as posix_path;

fn posix_parent(path: &Path) -> &Path {
    let bytes = path.as_os_str().as_bytes();
    if matches!(bytes, b"." | b"/" | b"//") {
        return path;
    }
    let parent: &[u8] = match bytes.iter().rposition(|&b| b == b'/') {
        None => b".",
        Some(0) => b"/",
        Some(1) if bytes.starts_with(b"//") => b"//",
        Some(n) => &bytes[..n],
    };
    Path::new(std::ffi::OsStr::from_bytes(parent))
}

/// The path and all lexical parents as passed to cgroup probes.
pub(crate) fn ancestors(path: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::successors(Some(posix_path(path)), |p| {
        let parent = posix_parent(p);
        (parent.as_os_str() != p.as_os_str()).then(|| parent.to_owned())
    })
}

pub(crate) fn mkdir_all(path: &Path) -> Result<()> {
    fs::create_dir_all(posix_path(path)).map_err(|error| Error::io(&error, Some(path)))
}

pub(crate) struct FileLayout {
    pub size: usize,
    pub buffer_size: usize,
}

pub(crate) fn open_file(path: &Path, options: &OpenOptions) -> Result<(File, FileLayout)> {
    let file = options.open(path).map_err(|error| Error::io(&error, Some(path)))?;
    let info = file.metadata().map_err(|error| Error::io(&error, Some(path)))?;
    if info.is_dir() {
        return Err(Error::io(&std::io::Error::from_raw_os_error(libc::EISDIR), Some(path)));
    }
    let layout = FileLayout {
        size: info.len() as usize,
        buffer_size: (info.blksize() as usize).clamp(128 * 1024, 8 * 1024 * 1024),
    };
    Ok((file, layout))
}

pub(crate) fn append_file(path: &Path) -> Result<(File, FileLayout)> {
    let (mut file, layout) = open_file(path, OpenOptions::new().create(true).append(true))?;
    if let Err(error) = file.seek(SeekFrom::End(0)) {
        if error.raw_os_error() != Some(libc::ESPIPE) {
            return Err(Error::io(&error, Some(path)));
        }
    }
    Ok((file, layout))
}

pub(crate) fn read_all(file: &mut File, size: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve(size).map_err(std::io::Error::other)?;
    match file.read_to_end(&mut bytes) {
        Err(error) if error.kind() != std::io::ErrorKind::WouldBlock || bytes.is_empty() => Err(error),
        _ => Ok(bytes),
    }
}

/// A text file, newlines normalized to \n.
pub fn read_text(path: &Path) -> Result<String> {
    let path = posix_path(path);
    let (mut file, layout) = open_file(&path, OpenOptions::new().read(true))?;
    let data = read_all(&mut file, layout.size).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            Error::os_text("WouldBlock", "Read returned None.")
        } else {
            Error::io(&e, None)
        }
    });
    let data = close(file).and(data)?;
    Ok(crate::memreclaim::errors::decode_utf8(&data)?
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

pub(crate) fn close(file: File) -> Result<()> {
    if unsafe { libc::close(file.into_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(Error::io(&std::io::Error::last_os_error(), None))
    }
}

fn replace(source: &Path, dest: &Path) -> Result<()> {
    fs::rename(source, dest).map_err(|e| {
        let mut error = Error::io(&e, Some(source));
        error.text.push_str(" -> ");
        error.text.push_str(&format!("{dest:?}"));
        error
    })
}

/// Write a record beside the file, fsync, replace it, fsync the directory.
pub fn atomic_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let encoded = serde_json::to_string(value).map_err(|error| Error::value(error.to_string()))?;
    hostbase::system::atomic_line(path, encoded).map_err(Error::from)
}

/// A typed record in a JSON file, None when the file is not there.
/// A file holding `null` reads as absent.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_text(path) {
        Ok(text) if text.trim() == "null" => Ok(None),
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| Error::value(format!("{}: {e}", path.display()))),
        Err(error) if error.errno == Some(libc::ENOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Return the staging sibling path with a `.json.tmp` suffix.
fn with_json_tmp(path: &Path) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let name = path
        .components()
        .next_back()
        .and_then(|part| match part {
            std::path::Component::Normal(name) => Some(name.as_bytes()),
            std::path::Component::ParentDir => Some(b"..".as_slice()),
            _ => None,
        })
        .ok_or_else(|| Error::value(format!("path has no filename: {}", path.display())))?;
    let suffix = name
        .iter()
        .rposition(|b| *b == b'.')
        .filter(|dot| name[..*dot].iter().any(|b| *b != b'.'))
        .unwrap_or(name.len());
    let mut staging = name[..suffix].to_vec();
    staging.extend_from_slice(b".json.tmp");
    Ok(posix_path(
        &posix_parent(path).join(std::ffi::OsString::from_vec(staging)),
    ))
}

/// An atomic replace without fsyncs: readers never see a torn file, and what a
/// crash loses is re-measured on the next pass.
pub fn replace_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let path = posix_path(path);
    let path = path.as_path();
    let temporary = with_json_tmp(path)?;
    let text = serde_json::to_string(value).map_err(|e| Error::value(e.to_string()))? + "\n";
    write_text(&temporary, &text)?;
    replace(&temporary, path)
}

pub(crate) fn write_text(path: &Path, text: &str) -> Result<()> {
    let (mut file, layout) = open_file(
        path,
        OpenOptions::new().create(true).write(true).truncate(true),
    )?;
    let written = buffered_write(&mut file, layout.buffer_size, &[text.as_bytes()]);
    close(file).and(written)
}

/// Write `chunks` through a buffered writer and flush, mapping `WouldBlock` to `EAGAIN`.
pub(crate) fn buffered_write(file: &mut File, capacity: usize, chunks: &[&[u8]]) -> Result<()> {
    let mut writer = std::io::BufWriter::with_capacity(capacity, file);
    chunks
        .iter()
        .try_for_each(|chunk| writer.write_all(chunk))
        .and_then(|_| writer.flush())
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::os(
                    "WouldBlock",
                    libc::EAGAIN,
                    "write could not complete without blocking",
                )
            } else {
                Error::io(&e, None)
            }
        })
}

/// Per-VM VMM overhead charged on top of each guest's guarantee.
pub fn vm_overhead_mib() -> f64 {
    multiplet_config::get().resources.vm_overhead_mib as f64
}

/// oom_score_adj bands: a VM within its guarantee, a bursting VM, a harness.
pub const OOM_SCORE_VM: i64 = 100;
pub const OOM_SCORE_VM_BURSTING: i64 = 600;
pub const OOM_SCORE_HARNESS: i64 = -500;

/// The oom_score_adj for a VM ``over_mib`` above its guarantee (of
/// ``burst_mib`` it may be): OOM_SCORE_VM within it, else OOM_SCORE_VM_BURSTING up to
/// 1000 at its ceiling, in steps of 50 so the score is rewritten only when the use moves.
///
/// The kernel adds score/1000 of the memory it may use to a process's resident size:
/// the 500 between the two bands outweigh half of it, so a VM within its guarantee
/// loses to a bursting one unless it holds half the host more. With one score for
/// every VM the kernel killed a well-behaved 4 GiB VM within its guarantee while two
/// outside processes and the bursting VMs ran on.
pub fn oom_score_vm(over_mib: f64, burst_mib: i64) -> i64 {
    if burst_mib <= 0 || over_mib < 16.0 {
        return OOM_SCORE_VM;
    }
    let share = f64::min(over_mib / burst_mib as f64, 1.0);
    1000.min(OOM_SCORE_VM_BURSTING + 50 * (8.0 * share).round_ties_even() as i64)
}

#[cfg(test)]
mod lenient_tests {
    #[test]
    fn a_null_file_reads_as_absent_and_a_torn_one_is_a_value_error() {
        let dir = std::env::temp_dir().join(format!("memreclaim-read-json-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, "null\n").unwrap();
        assert_eq!(super::read_json::<crate::memreclaim::state::Pressure>(&path).unwrap(), None);
        std::fs::write(&path, "{\"pressure\": tr").unwrap();
        assert!(super::read_json::<crate::memreclaim::state::Pressure>(&path).unwrap_err().kind == crate::memreclaim::errors::ErrorKind::Value);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Wall-clock seconds since the epoch.
pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

#[test]
fn an_out_of_range_number_does_not_enable_a_resource_contract() {
    assert!(!spec::json::truthy(&serde_json::from_str("1e400").unwrap()));
    assert!(spec::json::truthy(&serde_json::json!(-1)));
}
