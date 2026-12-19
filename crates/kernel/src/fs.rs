//! Files: locks, JSON reads, the durable atomic writer.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};

use serde::{de::DeserializeOwned, Serialize};

use crate::error::{Error, Result};

/// A path without `.` components or trailing slashes (not resolved): the key of the
/// per-log clocks and caches, however a caller spelled the path.
pub fn normalize(path: impl AsRef<Path>) -> PathBuf {
    let out: PathBuf = path.as_ref().components().filter(|c| *c != Component::CurDir).collect();
    if out.as_os_str().is_empty() { PathBuf::from(".") } else { out }
}

pub fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Absolute, symlinks followed (however deep the chain); parts that do not exist yet
/// are kept as given.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    fn push_parts(path: &Path, pending: &mut Vec<std::ffi::OsString>) {
        let parts: Vec<_> = path.components().filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        }).collect();
        pending.extend(parts.into_iter().rev());
    }
    let mut pending = Vec::new();
    push_parts(&std::path::absolute(path).map_err(|e| Error::os(&e, Some(path)))?, &mut pending);
    let (mut out, mut hops) = (PathBuf::from("/"), 0);
    while let Some(part) = pending.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&part);
        match fs::read_link(&next) {
            Ok(target) if hops < 4096 => {
                hops += 1;
                if target.is_absolute() {
                    out = PathBuf::from("/");
                }
                push_parts(&target, &mut pending);
            }
            _ => out = next,
        }
    }
    Ok(out)
}

/// `path` with `ending` appended to its file name.
pub fn sibling(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(ending);
    path.with_file_name(name)
}

pub fn flock(file: &File, operation: i32) -> Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(Error::os(&error, None));
        }
    }
}

/// `flock(file, operation)` (LOCK_EX or LOCK_SH) waited for at most `wait`: one
/// non-blocking attempt, then polls until the deadline. Expired, a `Kind::Timeout` error
/// names `path` and, when /proc shows it, the holder. A wait over 20 s is recorded.
pub fn flock_within(file: &File, path: &Path, operation: i32, wait: std::time::Duration) -> Result<()> {
    let begun = std::time::Instant::now();
    let mut pause = std::time::Duration::from_millis(1);
    loop {
        match flock(file, operation | libc::LOCK_NB) {
            Err(e) if e.is_blocking() && begun.elapsed() < wait => {
                std::thread::sleep(pause.min(wait.saturating_sub(begun.elapsed())));
                pause = (pause * 2).min(std::time::Duration::from_millis(100));
            }
            Err(e) if e.is_blocking() => return Err(lock_timeout(file, path, wait.as_secs_f64())),
            other => {
                crate::clock::slow(&format!("wait for lock {}", path.display()), begun.elapsed().as_secs_f64());
                return other;
            }
        }
    }
}

/// The error of a lock on `path` still held after `waited` seconds, naming the holder when
/// /proc/locks shows it.
pub fn lock_timeout(file: &File, path: &Path, waited: f64) -> Error {
    let holder = lock_holder(file).map(|(pid, command)| format!("; held by pid {pid} ({command})")).unwrap_or_default();
    Error::new(crate::Kind::Timeout, format!("lock {} still held after {waited:.0} s{holder}", path.display()))
}

/// Who holds a lock on `file`'s inode, from /proc/locks: a pid and its command.
fn lock_holder(file: &File) -> Option<(u32, String)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    let inode = format!("{:02x}:{:02x}:{}", libc::major(meta.dev()), libc::minor(meta.dev()), meta.ino());
    let locks = fs::read_to_string("/proc/locks").ok()?;
    let pid: u32 = locks.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // "1: FLOCK  ADVISORY  WRITE 1234 08:02:131 0 EOF"; a waiter's line has "->" first.
        (fields.get(1) != Some(&"->") && fields.get(5) == Some(&inode.as_str())).then(|| fields.get(4)?.parse().ok()).flatten()
    })?;
    let command = fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| c.trim().to_owned()).unwrap_or_else(|_| "?".into());
    Some((pid, command))
}

/// A held flock: released when dropped, or `finish`ed (which reports the close). Released
/// by an unlock before the close: a child forked meanwhile shares the open file description
/// until it execs, and a close alone would leave the lock held by that child until then.
#[derive(Debug)]
pub struct Locked {
    file: Option<File>,
}

impl Locked {
    /// `file`, already locked: held from now on.
    pub fn held(file: File) -> Locked {
        Locked { file: Some(file) }
    }
    pub fn file(&self) -> &File {
        self.file.as_ref().expect("held until finished")
    }
    /// Unlock, then close; a failure of either is the error.
    pub fn finish(mut self) -> Result<()> {
        release(self.file.take().expect("held until finished"))
    }
    /// Run `body`, then release the lock. A close error wins over the body's result.
    pub fn run<T, E: From<Error>>(self, body: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
        let result = body();
        self.finish()?;
        result
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = release(file);
        }
    }
}

/// Unlock `file`'s flock (its open file description's, shared with any child forked since),
/// then close it.
pub fn release(file: File) -> Result<()> {
    let unlocked = flock(&file, libc::LOCK_UN);
    close_file(file).and(unlocked)
}

/// Unlock `file`'s flock before its close, for a lock file closed by its owner's own means.
pub fn unlock(file: &File) {
    let _ = flock(file, libc::LOCK_UN);
}

pub fn open_append(path: &Path) -> Result<File> {
    OpenOptions::new().append(true).create(true).mode(0o666).open(path).map_err(|e| Error::os(&e, Some(path)))
}

/// On Linux NFSv4 (which ignores `local_lock=all` and forces network `LOCK`/`LOCKU` RPCs),
/// map an advisory lock file path located on an NFS mount (`NFS_SUPER_MAGIC`) to a deterministic
/// local path under `/tmp/multiplet-locks/` so per-pod `vm_exec` locks stay local (<1 us) and
/// never generate NFSv4 lock state storms. On local filesystems (ext4/XFS/tmpfs), returns `path`
/// unchanged.
pub fn local_lock_path(path: &Path) -> Result<PathBuf> {
    if !is_nfs_path(path) {
        return Ok(path.to_path_buf());
    }
    local_lock_path_in(Path::new("/tmp/multiplet-locks"), path)
}

#[cfg(target_os = "linux")]
fn is_nfs_path(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let probe = if path.exists() {
        path
    } else {
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
    };
    let Ok(cpath) = CString::new(probe.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    stat.f_type == libc::NFS_SUPER_MAGIC
}

#[cfg(not(target_os = "linux"))]
fn is_nfs_path(_path: &Path) -> bool {
    false
}

fn local_lock_path_in(dir: &Path, path: &Path) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    mkdirs(dir)?;
    let hex = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
    Ok(dir.join(format!("{hex}.lock")))
}

pub fn mkdirs(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| Error::os(&e, Some(path)))
}

/// Create the one directory `path` with `mode` (under the umask); a directory already
/// there is fine, a missing parent is not.
pub fn make_dir(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(mode).create(path) {
        Err(_) if path.is_dir() => Ok(()),
        other => other.map_err(|e| Error::os(&e, Some(path))),
    }
}

/// An exclusive flock on `path` (made with its directory), waited for.
pub fn locked(path: &Path) -> Result<Locked> {
    locked_with(path, libc::LOCK_EX)
}

fn locked_with(path: &Path, operation: i32) -> Result<Locked> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        mkdirs(parent)?;
    }
    // A lock another service made (the root host and the unprivileged console take the same
    // ones) may not be writable here: a read-only descriptor locks it just as well.
    let file = match open_append(path) {
        Err(e) if e.errno == Some(libc::EACCES) => fs::File::open(path).map_err(|_| e)?,
        other => other?,
    };
    flocked(file, operation)
}

/// `locked(path)` if no one else holds it now; `None` while another holder has it.
pub fn try_locked(path: &Path) -> Result<Option<Locked>> {
    match locked_with(path, libc::LOCK_EX | libc::LOCK_NB) {
        Err(e) if e.is_blocking() => Ok(None),
        other => other.map(Some),
    }
}

/// `flock(file, operation)`, then held by the returned guard; the file is closed on failure.
pub fn flocked(file: File, operation: i32) -> Result<Locked> {
    match flock(&file, operation) {
        Ok(()) => Ok(Locked::held(file)),
        Err(e) => close_file(file).and(Err(e)),
    }
}

/// Replace the contents of `path` in place (created if missing; not atomic: for kernel
/// control files and scratch files, see `atomic_write` for records).
pub fn write(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    fs::write(path, contents).map_err(|e| Error::os(&e, Some(path)))
}

/// Remove the file `path`; one already gone is fine.
pub fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::os(&e, Some(path))),
        _ => Ok(()),
    }
}

pub fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|e| Error::os(&e, Some(path)))
}

pub fn read_text(path: &Path) -> Result<String> {
    String::from_utf8(read_bytes(path)?).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))
}

/// The file's JSON as `T`; None when the file is not there.
pub fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_text(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn close_file(file: File) -> Result<()> {
    use std::os::fd::IntoRawFd;
    if unsafe { libc::close(file.into_raw_fd()) } < 0 { Err(Error::last_os(None)) } else { Ok(()) }
}

pub fn sync(file: &File, data_only: bool) -> Result<()> {
    loop {
        let result = if data_only { file.sync_data() } else { file.sync_all() };
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other.map_err(|e| Error::os(&e, None)),
        }
    }
}

pub fn fsync_dir(path: &Path) -> Result<()> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
        .map_err(|e| Error::os(&e, Some(path)))?;
    let synced = sync(&directory, false);
    close_file(directory).and(synced)
}

/// The value's JSON and a newline, durably (`atomic_write`).
pub fn atomic_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_vec(value)?;
    text.push(b'\n');
    atomic_write(path, &text)
}

/// Durably replace `path` with `bytes`. Readers always see a complete file.
/// A new file gets the process's umask permissions.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_with(path, None, |file| file.write_all(bytes))
}

/// Durably create a file, returning `EEXIST` if another writer already owns the name.
pub fn atomic_create(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    atomic_write_file(path, Some(mode), false, |file| file.write_all(bytes))
}

/// The one durable writer: `write` fills a temporary file beside the target
/// (`<name>.<random>.tmp`), which is fsynced, renamed over the target, and the directory
/// fsynced. A directory sync error after publication means durability is uncertain.
/// `mode` sets exact permission bits and `None` uses 0o666 under the umask.
pub fn atomic_write_with<T>(path: &Path, mode: Option<u32>, write: impl FnOnce(&mut File) -> std::io::Result<T>) -> Result<T> {
    atomic_write_file(path, mode, true, write)
}

fn atomic_write_file<T>(path: &Path, mode: Option<u32>, replace: bool, write: impl FnOnce(&mut File) -> std::io::Result<T>) -> Result<T> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    mkdirs(parent)?;
    let failed = |e: std::io::Error| Error::os(&e, Some(path));
    let mut prefix = path.file_name().unwrap_or_default().to_owned();
    prefix.push(".");
    let mut staged = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".tmp")
        .permissions(fs::Permissions::from_mode(mode.unwrap_or(0o666)))
        .tempfile_in(parent)
        .map_err(failed)?;
    if let Some(mode) = mode {
        staged.as_file().set_permissions(fs::Permissions::from_mode(mode)).map_err(failed)?;
    }
    let result = write(staged.as_file_mut()).map_err(failed)?;
    sync(staged.as_file(), false)?;
    if replace { staged.persist(path) } else { staged.persist_noclobber(path) }
        .map_err(|e| failed(e.error))?;
    fsync_dir(parent)?;
    Ok(result)
}

#[cfg(test)]
mod atomic_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_write_replaces_the_whole_file_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("made/state.json");
        atomic_json(&path, &serde_json::json!({"a": 1})).unwrap();
        atomic_json(&path, &serde_json::json!({"b": 2})).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"b\":2}\n");
        assert_eq!(names(path.parent().unwrap()), ["state.json"]);
        atomic_write(&path, b"raw").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"raw");
    }

    #[test]
    fn a_failed_write_keeps_the_old_file_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        atomic_write(&path, b"old").unwrap();
        let error = atomic_write_with(&path, None, |file| -> std::io::Result<()> {
            file.write_all(b"half")?;
            Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
        })
        .unwrap_err();
        assert_eq!(error.errno, Some(libc::ENOSPC));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(dir.path()), ["state"]);
    }

    #[test]
    fn a_mode_is_exact_and_the_default_follows_the_umask() {
        let dir = tempfile::tempdir().unwrap();
        let (secret, plain) = (dir.path().join("secret"), dir.path().join("plain"));
        atomic_write_with(&secret, Some(0o600), |file| file.write_all(b"s")).unwrap();
        atomic_write(&plain, b"p").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&secret), 0o600);
        let umask = unsafe { libc::umask(0) };
        unsafe { libc::umask(umask) };
        assert_eq!(mode(&plain), 0o666 & !(umask as u32));
    }

    #[test]
    fn writer_closure_runs_on_staged_file_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("import.json");
        atomic_write_with(&path, None, |file| {
            assert!(!path.exists(), "target must not exist before closure finishes");
            file.write_all(b"{}\n")?;
            file.set_permissions(fs::Permissions::from_mode(0o640))
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(names(dir.path()), ["import.json"]);
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_held_lock_is_given_up_after_the_deadline_naming_the_path_and_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate.lock");
        let held = open_append(&path).unwrap();
        flock_within(&held, &path, libc::LOCK_EX, Duration::from_secs(1)).unwrap();
        let other = open_append(&path).unwrap();
        let begun = Instant::now();
        let error = flock_within(&other, &path, libc::LOCK_EX, Duration::from_millis(300)).unwrap_err();
        let waited = begun.elapsed();
        assert!(waited >= Duration::from_millis(300) && waited < Duration::from_secs(5), "{waited:?}");
        assert_eq!(error.kind, crate::Kind::Timeout);
        assert!(error.message.contains(&path.display().to_string()), "{}", error.message);
        assert!(error.message.contains(&format!("held by pid {}", std::process::id())), "{}", error.message);
        drop(held);
        flock_within(&other, &path, libc::LOCK_EX, Duration::from_millis(300)).unwrap();
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    /// A child forked by another thread while `path` was locked, stopped before its exec
    /// until the returned pipe end is dropped: it shares the lock's open file description.
    fn forked_while_held(_held: &Locked) -> (std::thread::JoinHandle<()>, std::fs::File) {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;
        let (mut ready, mut go) = ([0; 2], [0; 2]);
        assert_eq!(unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        assert_eq!(unsafe { libc::pipe2(go.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (ready_r, ready_w, go_r, go_w) = (ready[0], ready[1], go[0], go[1]);
        let child = std::thread::spawn(move || {
            let mut command = std::process::Command::new("true");
            unsafe {
                command.pre_exec(move || {
                    libc::close(go_w);
                    let byte = [0u8];
                    libc::write(ready_w, byte.as_ptr().cast(), 1);
                    let mut end = [0u8];
                    libc::read(go_r, end.as_mut_ptr().cast(), 1); // returns when the test drops `go`
                    Ok(())
                });
            }
            assert!(command.status().unwrap().success());
        });
        let mut ready_r = unsafe { std::fs::File::from_raw_fd(ready_r) };
        let mut byte = [0u8];
        ready_r.read_exact(&mut byte).unwrap();
        unsafe { libc::close(ready_w) };
        unsafe { libc::close(go_r) };
        (child, unsafe { std::fs::File::from_raw_fd(go_w) })
    }

    fn free(path: &Path) -> bool {
        flock(&open_append(path).unwrap(), libc::LOCK_EX | libc::LOCK_NB).is_ok()
    }

    #[test]
    fn a_released_lock_is_free_while_a_child_forked_during_the_hold_has_not_exec_d() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate.lock");
        for finish in [false, true] {
            let held = locked(&path).unwrap();
            let (child, go) = forked_while_held(&held);
            if finish { held.finish().unwrap() } else { drop(held) }
            assert!(free(&path), "released (finished: {finish}), the lock still looked held");
            drop(go);
            child.join().unwrap();
        }
    }

    #[test]
    fn local_lock_path_maps_distinct_paths_deterministically_into_local_dir() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = Path::new("/data/multiplet/control/fleet-control/f1/execution-authority.lock");
        let p2 = Path::new("/data/multiplet/control/projects/f1/executions/abc/lock");
        let m1a = local_lock_path_in(dir.path(), p1).unwrap();
        let m1b = local_lock_path_in(dir.path(), p1).unwrap();
        let m2 = local_lock_path_in(dir.path(), p2).unwrap();
        assert_eq!(m1a, m1b);
        assert_ne!(m1a, m2);
        assert!(m1a.starts_with(dir.path()));
        assert!(m2.starts_with(dir.path()));
    }
}
