//! Where the node's cgroups are. Admission and enforcement read and write the files
//! below these roots; `protect` sets the memory floor of the two systemd units above
//! the pools.
use multiplet_kernel::fs as kfs;
use crate::error::{Error, Kind, Result};
use crate::system;
use std::path::{Path, PathBuf};

pub const CGROUP_FS: &str = "/sys/fs/cgroup";

/// The cgroup layout: the cgroup filesystem and the service holding the pools.
#[derive(Clone, Debug, PartialEq)]
pub struct Host {
    pub cgroup_fs: PathBuf,
    /// multiplet.slice/multiplet-host.service.
    pub vms_root: PathBuf,
    /// The VM pool.
    pub cg: PathBuf,
    /// The harness pool.
    pub harness_cg: PathBuf,
    /// The kernel's memory figures (/proc/meminfo).
    pub meminfo: PathBuf,
}

impl Default for Host {
    fn default() -> Host {
        Host::under(Path::new(CGROUP_FS), Path::new("/proc/meminfo"))
    }
}

impl Host {
    /// The node's layout below ``cgroup_fs``.
    pub fn under(cgroup_fs: &Path, meminfo: &Path) -> Host {
        let vms_root = cgroup_fs.join("multiplet.slice/multiplet-host.service");
        Host {
            cg: vms_root.join("vm-pool"),
            harness_cg: vms_root.join("harness"),
            vms_root,
            cgroup_fs: cgroup_fs.to_path_buf(),
            meminfo: meminfo.to_path_buf(),
        }
    }

    pub fn vms_root(&self) -> PathBuf { self.vms_root.clone() }
    pub fn cg(&self) -> PathBuf { self.cg.clone() }
    pub fn harness_cg(&self) -> PathBuf { self.harness_cg.clone() }

    /// The CPUs the cgroup root may use.
    pub fn effective_cpus(&self) -> Result<Vec<i32>> {
        system::cpus(&kfs::read_text(&self.cgroup_fs.join("cpuset.cpus.effective"))?)
    }

    /// The host's RAM.
    pub fn host_memory_mib(&self) -> Result<f64> {
        crate::observe::host_memory_mib(&self.meminfo)
    }

    /// memory.min of multiplet.slice and the host service. systemd owns those units under
    /// the node's cgroup filesystem, so they are set through it there; below any other
    /// root the files are written directly.
    pub fn protect(&self, minimum_mib: i64) -> Result<()> {
        let root = self.vms_root();
        let parent = root.parent().unwrap_or(&root).to_path_buf();
        let target = minimum_mib.checked_mul(1024 * 1024).ok_or_else(|| Error::invalid("memory minimum is out of range"))?;
        for group in [&parent, &root] {
            let current = match kfs::read_text(&group.join("memory.min")).map_err(Error::from) {
                Ok(text) => text.trim().parse::<i64>().ok(),
                Err(error) if error.is(Kind::Io) || error.kind == Kind::Invalid => None,
                Err(error) => return Err(error),
            };
            if current == Some(target) {
                continue;
            }
            if self.cgroup_fs != Path::new(CGROUP_FS) {
                std::fs::write(&group.join("memory.min"), &target.to_string())?;
                continue;
            }
            let unit = multiplet_disk::exports::text::fsdecode(Path::new(group.file_name().unwrap_or_default()).as_os_str());
            let args = vec!["systemctl".into(), "set-property".into(), "--runtime".into(), unit.clone(), format!("MemoryMin={target}")];
            let (code, _, stderr) = run_protection(&args)?;
            if code != 0 {
                return Err(Error::unavailable(format!("resource enforcement unavailable: {unit} MemoryMin: {}", stderr.trim())));
            }
        }
        Ok(())
    }
}

fn run_protection(args: &[String]) -> Result<(i32, String, String)> {
    crate::vms::system::run_status(args, 30.0, true).map_err(|error| {
        if let Some(errno) = error.errno {
            let mut mapped = Error::from(std::io::Error::from_raw_os_error(errno));
            mapped.message = error.to_string();
            return mapped;
        }
        let kind = match (crate::vms::recovery_class(&error), error.kind) {
            ("CommandTimeout", _) => Kind::Unavailable,
            (_, multiplet_kernel::Kind::Invalid) => Kind::Invalid,
            (_, multiplet_kernel::Kind::Control) => Kind::Control,
            _ => Kind::Other,
        };
        Error::new(kind, error.to_string())
    })
}

/// The reclaim worker's command line (its receipts and drains are appended).
pub fn reclaim_worker() -> Vec<String> {
    vec![multiplet_disk::exports::text::fsdecode(system::resource_worker().as_os_str()), "retire".into()]
}

/// CLOCK_MONOTONIC, in seconds.
pub fn monotonic() -> f64 { multiplet_kernel::clock::monotonic() }
/// A child tracked by pid after exec (`enforce::reclaim`, `writes::spawn_writer`).
pub struct Forked { pub pid: libc::pid_t, status: Option<i32>, owned: Option<std::process::Child>, }
impl Forked { pub fn new(pid: libc::pid_t) -> Self { Forked { pid, status: None, owned: None } } }
impl From<std::process::Child> for Forked { fn from(child: std::process::Child) -> Self { Forked { pid: child.id() as i32, status: None, owned: Some(child) } } }
impl Drop for Forked {
    fn drop(&mut self) {
        // An unreaped child is retained so the next launch can poll it.
        if self.status.is_none() { if let Some(child) = self.owned.take() { crate::enforce::retain_detached(child); } }
    }
}
fn waitpid(pid: i32, raw: &mut i32, flags: i32) -> std::io::Result<i32> { let done = unsafe { libc::waitpid(pid, raw, flags) }; if done < 0 { Err(std::io::Error::last_os_error()) } else { Ok(done) } }
impl Forked {
    pub fn pid(&self) -> i64 { self.pid as i64 }
    pub fn poll(&mut self) -> Option<i32> { self.poll_with(|pid, raw| waitpid(pid, raw, libc::WNOHANG)) }
    /// Exit status, or None when `timeout` elapses first.
    pub fn wait(&mut self, timeout: f64) -> Result<Option<i32>> {
        // Growing delay, at most 50 ms, until the deadline.
        let deadline = monotonic() + timeout; let mut delay = 0.0005; loop {
            let flags = if timeout == f64::INFINITY { 0 } else { libc::WNOHANG }; if let Some(status) = self.try_wait_with(|pid, raw| waitpid(pid, raw, flags))? { return Ok(Some(status)); }
            let left = deadline - monotonic(); if left <= 0.0 { return Ok(None); }
            delay = f64::min(f64::min(delay * 2.0, left), 0.05); std::thread::sleep(std::time::Duration::from_secs_f64(delay));
        }
    }
    pub fn kill(&mut self) -> Result<()> {
        self.kill_with(|pid| {
            if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        })
    }
}
impl Forked {
    fn kill_with(&mut self, signal: impl FnOnce(i32) -> std::io::Result<()>) -> Result<()> {
        if self.poll().is_none() {
            match signal(self.pid) {
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => (),
                result => result?,
            }
        }
        Ok(())
    }
    fn poll_with(&mut self, waitpid: impl FnMut(i32, &mut i32) -> std::io::Result<i32>) -> Option<i32> { self.try_wait_with(waitpid).ok().flatten() }
    fn try_wait_with(&mut self, mut waitpid: impl FnMut(i32, &mut i32) -> std::io::Result<i32>) -> Result<Option<i32>> {
        if self.status.is_some() { return Ok(self.status); }
        let mut raw = 0; loop {
            match waitpid(self.pid, &mut raw) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => self.status = Some(0),
                Ok(done) if done == self.pid => { self.status = Some(if libc::WIFEXITED(raw) { libc::WEXITSTATUS(raw) } else { -libc::WTERMSIG(raw) }); }
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            return Ok(self.status);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::Forked;
    #[test]
    fn reclaim_kill_skips_a_reaped_child_and_returns_eperm() {
        use std::process::{Command, Stdio}; for reaped in [true, false] {
            let mut process = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap(); let mut child = Forked::new(process.id() as i32); assert_eq!(child.wait(0.0).unwrap(), None); if reaped { process.wait().unwrap(); }
            let mut sent = 0; let result = child.kill_with(|_| {
                sent += 1; Err(std::io::Error::from_raw_os_error(libc::EPERM))
            }); process.wait().unwrap(); if reaped { assert!(result.is_ok()); assert_eq!(sent, 0); } else { assert_eq!(result.unwrap_err().errno, Some(libc::EPERM)); assert_eq!(sent, 1); }
        }
    }
    #[test]
    fn waitpid_eperm_is_an_error() { let mut child = Forked::new(107); let error = child.try_wait_with(|_, _| Err(std::io::Error::from_raw_os_error(libc::EPERM))).unwrap_err(); assert_eq!(error.errno, Some(libc::EPERM)); }
    #[test]
    fn interrupted_wait_is_retried() {
        let mut child = Forked::new(107); let mut calls = 0; let got = child.poll_with(|pid, raw| {
            calls += 1; if calls == 1 { return Err(std::io::Error::from_raw_os_error(libc::EINTR)); }
            *raw = 7 << 8; Ok(pid)
        }); assert_eq!(got, Some(7)); assert_eq!(calls, 2);
    }
}
