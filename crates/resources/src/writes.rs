//! Serialize potentially blocking kernel limit writes without stalling the node.
//!
//! A timed-out writer keeps its process until it exits. Later attempts wait for that
//! incarnation; they never replace it. State is host-local under `$XDG_RUNTIME_DIR`
//! (else `/run`): after reboot both the writer and the cgroups are gone.

use multiplet_kernel::fs as kfs;
use crate::error::{Error, Kind, Result};
use crate::host::Forked;
use crate::system;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// Writers this process started and has not reaped, by state folder.
type Writer = Arc<Mutex<Forked>>;
static CHILDREN: Mutex<Option<HashMap<std::ffi::OsString, Writer>>> = Mutex::new(None);

/// No process in or below `group`, and its usage is already within `value`.
/// Allows initial limit writes on idle cgroups to skip spawning a helper process
/// under the fleet's authority lock.
pub fn idle_below(group: &Path, value: &str) -> bool {
    let Ok(limit) = value.trim().parse::<i64>() else { return false };
    let Ok(events) = kfs::read_text(&group.join("cgroup.events")) else { return false };
    let Ok(current) = kfs::read_text(&group.join("memory.current")) else { return false };
    let Ok(current) = current.trim().parse::<i64>() else { return false };
    events.lines().any(|line| line == "populated 0") && current <= limit
}

/// `$XDG_RUNTIME_DIR` (else `/run`) `/multiplet-resource-writes-<uid>`.
pub fn default_state_root() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/run"));
    base.join(format!("multiplet-resource-writes-{}", unsafe { libc::getuid() }))
}

fn mkdir_private(path: &Path, parents: bool) -> Result<()> {
    if let Some(parent) = path.parent().filter(|parent| parents && !parent.as_os_str().is_empty()) {
        kfs::mkdirs(parent)?;
    }
    Ok(kfs::make_dir(path, 0o700)?)
}

/// Write `value` to `path`, in this process when that cannot reclaim, otherwise in a
/// child killed at `timeout`.
pub fn bounded_write(path: &Path, value: &str, state_root: Option<&Path>, timeout: f64) -> Result<()> {
    let normalized = kfs::normalize(path);
    let path = normalized.as_path();
    let root = state_root.map(kfs::normalize).unwrap_or_else(default_state_root);
    mkdir_private(&root, true)?;
    let stat = || std::fs::metadata(&root).map_err(|e| multiplet_kernel::Error::os(&e, Some(&root)));
    if root.is_symlink() || stat()?.uid() != unsafe { libc::getuid() } || stat()?.mode() & 0o077 != 0 {
        return Err(Error::unavailable("unsafe resource writer state directory"));
    }
    let folder = root.join(system::sha256_hex(path.to_str().ok_or_else(|| Error::invalid("path is not UTF-8"))?));
    mkdir_private(&folder, false)?;
    let key = folder.as_os_str().to_owned();
    let fence = std::fs::OpenOptions::new().append(true).create(true).open(folder.join("launch.lock"))
        .map_err(|e| multiplet_kernel::Error::os(&e, Some(&folder.join("launch.lock"))))?;
    let result = (|| {
        if let Err(e) = take_fence(&fence, timeout) {
            if e.is(Kind::WouldBlock) {
                return Err(Error::unavailable("resource limit writer still owns its fence").chain(e));
            }
            return Err(e);
        }
        {
            let mut children = CHILDREN.lock().unwrap();
            let children = children.get_or_insert_with(HashMap::new);
            if children.get_mut(&key).is_some_and(|child| child.lock().unwrap().poll().is_some()) {
                children.remove(&key);
            }
        }
        if system::alive(kfs::read::<serde_json::Value>(&folder.join("process.json"))?.as_ref()) {
            return Err(Error::unavailable("resource limit write still pending; ownership retained"));
        }
        let current = kfs::read_text(path)?.trim().to_string();
        if current == value {
            return Ok(());
        }
        // Raising a numeric limit cannot trigger synchronous reclaim, nor can a limit
        // above the usage of a group no process can charge. Other shrinks, including
        // max -> finite, run outside this process.
        let raises = value == "max"
            || (current != "max" && parse_limit(value)? >= parse_limit(&current)?)
            || idle_below(path.parent().unwrap_or(Path::new("")), value);
        if raises {
            return Ok(std::fs::write(path, value)?);
        }
        let child = spawn_writer(path, value, &fence)?;
        let pid = child.pid();
        let child = Arc::new(Mutex::new(child));
        CHILDREN.lock().unwrap().get_or_insert_with(HashMap::new).insert(key.clone(), child.clone());
        kfs::atomic_json(&folder.join("process.json"), &multiplet_kernel::process::Identity::of(pid))?;
        let Some(status) = child.lock().unwrap().wait(timeout)? else {
            return Err(Error::unavailable("resource limit write pending; ownership retained"));
        };
        CHILDREN.lock().unwrap().as_mut().map(|c| c.remove(&key));
        if status != 0 {
            return Err(Error::unavailable("resource limit writer failed; ownership retained"));
        }
        Ok(())
    })();
    kfs::close_file(fence)?;
    result
}


/// Take the write fence, retrying for up to `timeout` while another description holds it.
/// A writer holds it for its whole life, but so, for a moment, does every process forked
/// anywhere in this one while a fence was open: the child shares the open file (and its
/// flock) until its exec closes it. Retrying briefly avoids false "still owns its fence"
/// errors from transient concurrent forks in the process.
fn take_fence(fence: &std::fs::File, timeout: f64) -> Result<()> {
    let deadline = crate::host::monotonic() + timeout;
    loop {
        match kfs::flock(fence, libc::LOCK_EX | libc::LOCK_NB).map_err(Error::from) {
            Err(e) if e.is(Kind::WouldBlock) && crate::host::monotonic() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

fn parse_limit(text: &str) -> Result<i64> {
    text.trim().parse().map_err(|_| Error::invalid(format!("invalid memory limit {text:?}")))
}

/// Exec the resource-io worker. `fence`, when set, stays open in the child.
pub(crate) fn launch(mode: &str, path: &Path, value: &str, fence: Option<&std::fs::File>) -> Result<Forked> {
    launch_at(&system::resource_worker(), mode, path, value, fence)
}

fn launch_at(program: &Path, mode: &str, path: &Path, value: &str, fence: Option<&std::fs::File>) -> Result<Forked> {
    let mut command = Command::new(program);
    command.args([mode.as_ref(), path.as_os_str(), value.as_ref()])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let pass_fd = fence.map(AsRawFd::as_raw_fd);
    multiplet_kernel::process::child_setup(&mut command, pass_fd, pass_fd.is_some());
    crate::enforce::reap_detached();
    Ok(Forked::from(system::spawn(&mut command)?))
}

pub fn spawn_writer(path: &Path, value: &str, fence: &std::fs::File) -> Result<Forked> {
    launch("write", path, value, Some(fence))
}

impl Error {
    fn chain(mut self, source: Error) -> Self {
        self.source = Some(Box::new(source));
        self
    }
}

#[cfg(test)]
mod spawn_tests {
    use super::*;

    #[test]
    fn reclaim_spawn_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let program = Path::new("./missing-reclaim-worker/worker");
        let error = launch_at(program, "reclaim", tmp.path(), "1", None).err().unwrap();
        assert_eq!(error.errno, Some(libc::ENOENT));
        assert!(error.message.contains(program.to_str().unwrap()));
    }
}
