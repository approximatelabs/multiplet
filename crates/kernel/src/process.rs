//! Processes this node started: the identity recorded for one incarnation, and the only
//! way the node signals one. A bare pid is never enough (a record of `{"pid": 1}` could
//! match init and signal every process via `kill(-1)`), so a record carries the process
//! start time from `/proc` and the boot it ran in.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One process incarnation as it is recorded on disk.
///
/// `start_ticks` is field 22 of `/proc/PID/stat`. An older record may hold it as a JSON
/// number; a record without it reads as empty and is never alive. `boot_id` is absent on
/// records written before reboot fencing; a new identity always carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    #[serde(deserialize_with = "crate::lenient::int")]
    pub pid: i64,
    #[serde(default, deserialize_with = "start_ticks")]
    pub start_ticks: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

fn start_ticks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<String, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text),
        Value::Number(number) => Ok(number.to_string()),
        other => Err(serde::de::Error::custom(format!("start_ticks must be a string, found {other}"))),
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", serde_json::to_string(self).unwrap_or_default())
    }
}

impl Identity {
    /// An identity as a record holds it: an unknown fact or an explicit null boot_id
    /// matches no process (None); an unknown null field is an absent fact.
    pub fn from_record(record: &Value) -> Option<Identity> {
        for (key, value) in record.as_object()? {
            match key.as_str() {
                "pid" | "start_ticks" => {}
                "boot_id" if !value.is_null() => {}
                "boot_id" => return None,
                _ if !value.is_null() => return None,
                _ => {}
            }
        }
        Identity::deserialize(record).ok()
    }

    /// The identity of `pid` if it runs now (a zombie does not).
    pub fn of(pid: i64) -> Option<Identity> {
        Self::of_in(Path::new("/proc"), pid)
    }

    /// `of` against another proc root (a test's fake `/proc`).
    pub fn of_in(proc_root: &Path, pid: i64) -> Option<Identity> {
        let raw = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
        // The command name in parentheses may hold spaces and ')'; fields follow the last ')'.
        let mut fields = raw.get(raw.rfind(')')? + 1..)?.split_whitespace();
        if matches!(fields.next()?, "Z" | "X") {
            return None;
        }
        let start_ticks = fields.nth(18)?.to_owned();
        let boot = std::fs::read_to_string(proc_root.join("sys/kernel/random/boot_id")).ok()?;
        Some(Identity { pid, start_ticks, boot_id: Some(boot.trim().to_owned()) })
    }

    /// The recorded incarnation is `current`: same pid and start time, and the same boot
    /// when the record names one.
    pub fn matches(&self, current: &Identity) -> bool {
        self.pid > 1
            && !self.start_ticks.is_empty()
            && self.pid == current.pid
            && self.start_ticks == current.start_ticks
            && self.boot_id.as_ref().map_or(true, |boot| current.boot_id.as_ref() == Some(boot))
    }

    /// The recorded incarnation still runs.
    pub fn alive(&self) -> bool {
        self.alive_in(Path::new("/proc"))
    }

    pub fn alive_in(&self, proc_root: &Path) -> bool {
        self.pid > 1 && Self::of_in(proc_root, self.pid).is_some_and(|current| self.matches(&current))
    }

    /// Signal this incarnation through a pid descriptor, never a reused pid: the
    /// descriptor pins the process, and the identity is checked after opening it. False
    /// when it has exited or the record has no start time. Refuses pid 0, 1, a negative
    /// one and our own.
    pub fn signal(&self, signum: i32) -> Result<bool> {
        self.signal_checked(signum, Identity::alive)
    }

    /// `signal` with the identity check after opening the descriptor supplied by the caller.
    pub fn signal_checked(&self, signum: i32, alive: impl Fn(&Identity) -> bool) -> Result<bool> {
        if !valid_pid(self.pid) {
            return Err(refuse_signal("record", &self.pid.to_string()));
        }
        if self.start_ticks.is_empty() {
            return Ok(false);
        }
        let descriptor = match pidfd_open(self.pid)? {
            Some(descriptor) => descriptor,
            None => return Ok(false),
        };
        let sent = if alive(self) { pidfd_send(&descriptor, signum) } else { Ok(false) };
        crate::fs::close_file(descriptor).and(sent)
    }
}

/// A pid that names one other process: above 1 (0, 1 and negative values mean a process
/// group, init or every process to kill(2)), never this process.
pub fn valid_pid(pid: i64) -> bool {
    pid > 1 && pid != i64::from(std::process::id())
}

pub fn refuse_signal(what: &str, target: &str) -> Error {
    Error::control(format!(
        "refusing to signal {what} {target}: not one process this node started (pid 0, 1, negative, our own, or no start-time identity)"
    ))
}

/// A pid descriptor of `pid`; None when it is gone.
pub fn pidfd_open(pid: i64) -> Result<Option<std::fs::File>> {
    use std::os::fd::FromRawFd;
    let pid = libc::pid_t::try_from(pid).map_err(|_| Error::invalid(format!("pid {pid} does not fit")))?;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd >= 0 {
        return Ok(Some(unsafe { std::fs::File::from_raw_fd(fd as i32) }));
    }
    match std::io::Error::last_os_error() {
        e if e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        e => Err(Error::os(&e, None)),
    }
}

/// Send `signum` through a pid descriptor; false when the process has exited.
pub fn pidfd_send(descriptor: &std::fs::File, signum: i32) -> Result<bool> {
    use std::os::fd::AsRawFd;
    let sent = unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, descriptor.as_raw_fd(), signum, std::ptr::null::<libc::siginfo_t>(), 0)
    };
    if sent == 0 {
        return Ok(true);
    }
    match std::io::Error::last_os_error() {
        e if e.raw_os_error() == Some(libc::ESRCH) => Ok(false),
        e => Err(Error::os(&e, None)),
    }
}

/// The cgroup v2 directory of `pid` under /sys/fs/cgroup; None when it is gone.
pub fn cgroup_of(pid: i64) -> Option<PathBuf> {
    cgroup_in(&PathBuf::from(format!("/proc/{pid}/cgroup")))
}

/// The cgroup v2 directory named in a `/proc/PID/cgroup` file.
pub fn cgroup_in(file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let line = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(crate::fs::normalize(format!("/sys/fs/cgroup{}", line.trim())))
}

/// Configure child process signal and descriptor inheritance before exec: the child keeps
/// this process's signal mask, restores the default SIGPIPE and SIGXFSZ actions, sets
/// close-on-exec on every descriptor above stderr except `keep`, and starts a new session
/// when `session` is true.
pub fn child_setup(command: &mut std::process::Command, keep: Option<i32>, session: bool) {
    use std::os::unix::process::CommandExt;
    let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    unsafe {
        let mut mask = std::mem::zeroed();
        let mask_error = libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
        command.pre_exec(move || {
            if mask_error != 0 { return Err(std::io::Error::from_raw_os_error(mask_error)); }
            let error = libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
            if error != 0 { return Err(std::io::Error::from_raw_os_error(error)); }
            for signal in [libc::SIGPIPE, libc::SIGXFSZ] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR { return Err(std::io::Error::last_os_error()); }
            }
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
                let err = std::io::Error::last_os_error();
                if !matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) || max_fd < 0 {
                    return Err(err);
                }
                for fd in 3..max_fd {
                    if libc::fcntl(fd as i32, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() != Some(libc::EBADF) { return Err(err); }
                    }
                }
            }
            if let Some(fd) = keep {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 { return Err(std::io::Error::last_os_error()); }
            }
            if session && libc::setsid() < 0 { return Err(std::io::Error::last_os_error()); }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_process_is_alive_and_a_reused_pid_is_not() {
        let me = Identity::of(i64::from(std::process::id())).unwrap();
        assert!(me.boot_id.is_some());
        assert!(me.alive());
        let reused = Identity { start_ticks: "1".into(), ..me.clone() };
        assert!(!reused.alive());
        let other_boot = Identity { boot_id: Some("another-boot".into()), ..me.clone() };
        assert!(!other_boot.alive());
        let older_record = Identity { boot_id: None, ..me.clone() };
        assert!(older_record.alive());
        let bare = Identity { start_ticks: String::new(), ..me };
        assert!(!bare.alive());
    }

    #[test]
    fn init_our_own_pid_and_groups_are_never_signalled() {
        for pid in [-1, 0, 1, i64::from(std::process::id())] {
            let record = Identity { pid, start_ticks: "1".into(), boot_id: None };
            let error = record.signal(libc::SIGTERM).unwrap_err();
            assert!(error.message.contains("not one process this node started"), "{error}");
        }
    }

    #[test]
    fn a_child_is_signalled_once_and_then_is_gone() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let identity = Identity::of(i64::from(child.id())).unwrap();
        assert!(identity.signal(libc::SIGKILL).unwrap());
        child.wait().unwrap();
        assert!(!identity.alive());
        assert!(!identity.signal(libc::SIGKILL).unwrap());
        let without_start = Identity { start_ticks: String::new(), ..identity };
        assert!(!without_start.signal(libc::SIGKILL).unwrap());
    }

    #[test]
    fn init_and_partial_records_are_never_alive() {
        let mine = i64::from(std::process::id());
        let record = |pid: i64, ticks: &str| Identity { pid, start_ticks: ticks.to_string(), boot_id: None };
        for bad in [record(1, ""), record(0, ""), record(-1, ""), record(mine, ""), record(1, "1"), record(4242, "")] {
            assert!(!bad.alive(), "{bad}");
        }
        if let Some(init) = Identity::of(1) {
            assert!(!init.alive(), "{init}");
        }
        assert!(!record(4242, "").signal(0).unwrap());
    }

    #[test]
    fn a_reused_pid_is_never_signalled() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::process::Command::new("cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let identity = Identity::of(i64::from(child.id())).unwrap();
        let reused = Identity { start_ticks: (identity.start_ticks.parse::<u64>().unwrap() - 1).to_string(), ..identity.clone() };
        assert!(!reused.signal(libc::SIGKILL).unwrap());
        assert!(child.try_wait().unwrap().is_none());
        assert!(identity.signal(libc::SIGKILL).unwrap());
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn records_read_older_shapes() {
        let numeric: Identity = serde_json::from_str(r#"{"pid": 42, "start_ticks": 1234}"#).unwrap();
        assert_eq!((numeric.pid, numeric.start_ticks.as_str(), numeric.boot_id), (42, "1234", None));
        let bare: Identity = serde_json::from_str(r#"{"pid": 42}"#).unwrap();
        assert!(bare.start_ticks.is_empty() && !bare.alive());
    }

    #[test]
    fn cgroup_reads_the_unified_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cgroup");
        std::fs::write(&file, "1:name=systemd:/x\n0::/multiplet/fleet-a/vm-1\n").unwrap();
        assert_eq!(cgroup_in(&file), Some(PathBuf::from("/sys/fs/cgroup/multiplet/fleet-a/vm-1")));
        assert_eq!(cgroup_in(&dir.path().join("missing")), None);
        assert!(cgroup_of(i64::from(std::process::id())).is_some());
    }
}
