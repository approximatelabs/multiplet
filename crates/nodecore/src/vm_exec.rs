//! Affordance command executor: explicit agent-to-VM lookup and a hard 60s limit.

// executions/KEPT/<agent hash>: the keys of the agent's newest outputs over
// EXECUTION_TAIL_BYTES, oldest first; each such record also has TAIL, its trimmed form.
pub const KEPT: &str = "kept";

pub const TAIL: &str = "tail.json";


// The SSH session follows this wrapper's stdout and stderr. The command gets a
// guest-local pipe instead, so its descendants cannot hold the session open.
// The status pipe reports when timeout has reaped the foreground shell. At
// that point only output already queued needs to be read. A separate blocking
// reader discards later writes, keeping background jobs from getting SIGPIPE.
const GUEST_EXEC: &str = r#"
dir=$(mktemp -d) || exit 125
trap 'rm -rf -- "$dir"' EXIT
mkfifo "$dir/output" "$dir/status" || exit 125
# 3 opens both ends while the two independent readers and writer are opened.
exec 3<>"$dir/output" 4<"$dir/output" 6<"$dir/output" 7>"$dir/output" 5<>"$dir/status" || exit 125
rm -rf -- "$dir" || exit 125
trap - EXIT
exec 3>&-
(
    status=0
    timeout -k 2 -s TERM "$1" bash -s 5>&- || status=$?
    printf ".%s\n" "$status" >&5
) <&0 >&7 2>&1 4<&- 6<&- 7>&- &

# Keep the writer open while relaying so an early stdout close cannot cause
# an EOF busy loop. Drain in bursts so noisy jobs cannot starve the status fd.
while :; do
    # A timed read can consume part of a line. Wait for one byte, then read
    # the status line without a timeout.
    read -r -N 1 -t 0.01 -u 5 ready || :
    [[ -n "$ready" ]] && break
    while ! read -t 0 -u 5 && read -t 0 -u 4; do
        dd iflag=nonblock bs=64K count=16 status=none <&4 2>/dev/null || :
    done
done
read -r -u 5 status
# One nonblocking read of the capture limit plus one byte preserves all
# remaining foreground bytes within the limit and the truncation signal.
dd iflag=nonblock bs="$2" count=1 status=none <&4 2>/dev/null || :
exec 7>&-
cat <&6 >/dev/null 2>&1 4<&- 5<&- 6<&- &
exit "$status"
"#;

// The harness starts once every VM is launched, before each guest is ready, so an
// agent's first command can reach a VM that is still booting: it waits until the
// VM is confirmed ready instead of relying on a short fixed retry window.
// Connection-level failures (exit 255 before the remote shell ran) are
// then retried for vm.exec_connect_wait_s.

pub const NOT_CONNECTED: &[&str] = &[
    "Connection refused",
    "No route to host",
    "Connection timed out",
    "banner exchange",
    "kex_exchange_identification",
    "Connection reset",
    "Connection closed",
    "Host is unreachable",
    "ControlSocket",
    "mux_client",
    "Broken pipe",
];
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    process::Child,
    time::Instant,
};

/// The result of a command: what the harness reads back and the executor keeps on disk.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Outcome {
    pub output: String,
    pub exit: i64,
    pub timed_out: bool,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    /// The command may have run but its result was lost (interrupted executor).
    #[serde(skip_serializing_if = "is_false")]
    pub uncertain: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub command_window_closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_before: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_after: Option<f64>,
    #[serde(skip_serializing_if = "is_false")]
    pub recovery_required: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub execution_blocked: bool,
    /// The image validation receipt of a ``view_image_v1`` capture (image_validation).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_validation: Option<Json>,
}

fn is_false(b: &bool) -> bool {
    !b
}

impl Outcome {
    /// A refusal before anything ran (exit 125).
    fn refused(output: &str) -> Outcome {
        Outcome { output: output.into(), exit: 125, ..Default::default() }
    }
    fn uncertain() -> Outcome {
        Outcome { uncertain: true, ..Outcome::refused("Execution outcome is unknown after interruption. The command may have run. Inspect your VM before explicitly retrying.") }
    }
}

/// A finished command: its output bytes as they were captured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub exit: i64,
    pub timed_out: bool,
    pub truncated: bool,
    pub seconds: f64,
    pub output: Vec<u8>,
}

impl Run {
    pub fn outcome(&self) -> Outcome {
        Outcome {
            output: String::from_utf8_lossy(&self.output).into_owned(),
            exit: self.exit,
            timed_out: self.timed_out,
            truncated: self.truncated,
            seconds: Some(self.seconds),
            ..Default::default()
        }
    }
}

fn advise(file: &File, len: i64) -> Result<()> {
    loop {
        match unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, len, libc::POSIX_FADV_DONTNEED) } {
            0 => return Ok(()),
            libc::EINTR => continue,
            err => return Err(Error::errno(err, None)),
        }
    }
}

/// ``value`` written to ``path`` atomically and durably, its pages dropped from the
/// page cache (an output can be 16 MiB; the executor writes many).
pub fn save(path: &Path, value: &Outcome) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    kernel::fs::mkdirs(parent)?;
    let tmp = kernel::fs::sibling(path, ".tmp");
    let file = File::create(&tmp).map_err(|e| Error::os(&e, Some(&tmp)))?;
    let mut out = BufWriter::new(file);
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    let file = out.into_inner().map_err(|e| Error::os(e.error(), Some(&tmp)))?;
    kernel::fs::sync(&file, false)?;
    advise(&file, 0)?;
    kernel::fs::close_file(file)?;
    fs::rename(&tmp, path).map_err(|e| Error::os(&e, Some(&tmp)))?;
    kernel::fs::fsync_dir(parent)
}

fn load(path: &Path) -> Result<Outcome> {
    Ok(serde_json::from_slice(&kernel::fs::read_bytes(path)?)?)
}

/// The file's bytes to ``out``, dropping them from the page cache as they go.
fn stream_file(path: &Path, out: &mut dyn Write) -> Result<()> {
    let mut f = File::open(path).map_err(|e| Error::os(&e, Some(path)))?;
    let mut buffer = vec![0; 1 << 20];
    let mut sent = 0;
    loop {
        let n = match f.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        out.write_all(&buffer[..n])?;
        sent += n as i64;
        advise(&f, sent)?;
    }
    out.flush()?;
    Ok(())
}

/// Wait until VM ``vm_id`` of ``work`` is confirmed ready, or is not running and no launch
/// is starting it.
fn alive(process: &impl Serialize) -> Result<bool> {
    Ok(hostbase::system::alive(&hostbase::system::RealKernel, &serde_json::to_value(process)?))
}

fn resolve_host_socket(work: &Path) -> Option<PathBuf> {
    let control_root = work.parent()?.parent()?;
    if let Ok(text) = fs::read_to_string(control_root.join("host-socket")) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }
    for candidate in [
        control_root.parent().map(|p| p.join("host/control.sock")),
        Some(control_root.join("host/control.sock")),
    ]
    .into_iter()
    .flatten()
    {
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

pub fn await_vm(work: &Path, vm_id: &str, poll_s: f64) -> Result<()> {
    let mut wake_sent = false;
    let wake_wait_s = multiplet_config::get().vm.exec_wake_wait_s;
    let rpc_timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
    let wake_deadline = Instant::now() + std::time::Duration::from_secs_f64(wake_wait_s);
    loop {
        let held = resources::vms::record::read(work, vm_id)?;
        if held.remote_alive == Some(true) || alive(&held.process)? {
            if held.confirmed_ready() {
                return Ok(());
            }
        } else if held.is_sleeping() || held.waking_since.is_some() {
            if !wake_sent {
                wake_sent = true;
                let Some(sock) = resolve_host_socket(work) else {
                    return Ok(());
                };
                let req = serde_json::to_vec(&hostbase::hostops::Request::VmWake(hostbase::hostops::VmWake {
                    workspace: work.to_path_buf(),
                    uid: String::new(),
                    vm_id: Some(vm_id.to_owned()),
                    vm_ids: Vec::new(),
                }))?;
                let deadline = Instant::now() + std::time::Duration::from_secs_f64(rpc_timeout_s);
                let _ = crate::guest_files::command(&sock, &req, deadline);
                continue;
            }
            if Instant::now() >= wake_deadline {
                return Ok(());
            }
        } else if !alive(&held.launching)? {
            return Ok(()); // no launch is starting it, or its start is gone
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(poll_s));
    }
}

/// Verify (or safely create) a per-UID control socket directory: must be a real directory
/// (never a symlink), owned by `expected_uid`, with mode `0700`.
fn ensure_safe_ctl_dir(dir: &Path, expected_uid: u32) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let is_safe = |path: &Path| -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        meta.file_type().is_dir()
            && meta.uid() == expected_uid
            && (meta.permissions().mode() & 0o7777) == 0o700
    };
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = fs::DirBuilder::new().mode(0o700).create(dir);
        }
        Err(_) => return false,
        Ok(meta) => {
            if !meta.file_type().is_dir() || meta.uid() != expected_uid {
                return false;
            }
        }
    }
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !meta.file_type().is_dir() || meta.uid() != expected_uid {
        return false;
    }
    if (meta.permissions().mode() & 0o7777) != 0o700 {
        let Ok(fd) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)
        else {
            return false;
        };
        let Ok(fd_meta) = fd.metadata() else {
            return false;
        };
        if !fd_meta.is_dir() || fd_meta.uid() != expected_uid {
            return false;
        }
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
            return false;
        }
    }
    is_safe(dir)
}

fn ssh_control_path_in(tmp_root: &Path, runtime: &Path, target: &str) -> Option<PathBuf> {
    let hash = format!("{:x}", Sha256::digest(target.as_bytes()));
    let candidate = runtime.join(format!("s-{}.ctl", &hash[..12]));
    if candidate.as_os_str().len() <= 80 {
        return Some(candidate);
    }
    let mut h = Sha256::new();
    h.update(runtime.to_string_lossy().as_bytes());
    h.update(b"\0");
    h.update(target.as_bytes());
    let scoped = format!("{:x}", h.finalize());
    let uid = unsafe { libc::geteuid() };
    let dir = tmp_root.join(format!("mp-ctl-{uid}"));
    if !ensure_safe_ctl_dir(&dir, uid) {
        return None;
    }
    Some(dir.join(format!("s-{}.ctl", &scoped[..16])))
}

/// Short, fleet-scoped SSH ControlMaster socket path.
/// OpenSSH appends a 17-byte random suffix during `muxserver_listen()`, so the path must
/// stay <= 80 bytes (80 + 17 = 97 < 108 UNIX_PATH_MAX). When `<runtime>/s-<hash12>.ctl`
/// would exceed 80 bytes (as under `/data/multiplet/control/projects/<uuid>/runtime`),
/// fall back to a per-UID `/tmp/mp-ctl-<uid>/s-<hash16>.ctl` directory (mode 0700).
pub fn ssh_control_path(runtime: &Path, target: &str) -> Option<PathBuf> {
    ssh_control_path_in(Path::new("/tmp"), runtime, target)
}

/// RAII marker recording an in-flight `vm_exec` command so the idle-sleep detector
/// never puts a VM to sleep while a command is executing on it.
struct ActiveExecGuard(Option<PathBuf>);

impl ActiveExecGuard {
    fn acquire(runtime: &Path, vm_id: Option<&str>) -> Self {
        let Some(vm_id) = vm_id else {
            return Self(None);
        };
        let dir = runtime.join("exec-active");
        if fs::create_dir_all(&dir).is_err() {
            return Self(None);
        }
        let path = dir.join(format!("{vm_id}.{}.pid", std::process::id()));
        let content = resources::vms::model::PidIdentity::of(std::process::id() as i64)
            .and_then(|id| serde_json::to_string(&id).ok())
            .unwrap_or_else(|| std::process::id().to_string());
        if fs::write(&path, format!("{content}\n")).is_ok() {
            Self(Some(path))
        } else {
            Self(None)
        }
    }
}

impl Drop for ActiveExecGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Return true if any live `vm_exec` process is currently executing on `vm_id`.
/// Verifies process start-time via `PidIdentity` so PID reuse after a crash never blocks sleep.
pub fn has_active_exec(work: &Path, vm_id: &str) -> bool {
    let dir = work.join("runtime").join("exec-active");
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    let prefix = format!("{vm_id}.");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if !name_str.starts_with(&prefix) || !name_str.ends_with(".pid") {
            continue;
        }
        let alive_now = if let Ok(text) = fs::read_to_string(entry.path()) {
            if let Ok(id) = serde_json::from_str::<resources::vms::model::PidIdentity>(text.trim()) {
                id.alive()
            } else {
                let pid_str = &name_str[prefix.len()..name_str.len() - 4];
                pid_str.parse::<i32>().is_ok_and(|pid| pid > 0 && Path::new("/proc").join(pid.to_string()).exists())
            }
        } else {
            false
        };
        if alive_now {
            return true;
        }
        // Stale marker from a crashed executor: clean up opportunistically.
        let _ = fs::remove_file(entry.path());
    }
    false
}

/// Serializes initial SSH ControlMaster socket creation (when `!ctl.exists()`) without
/// spawning an extra `ssh` process: the first caller holds `<ctl>.init` and runs with
/// `ControlMaster=auto`; concurrent callers wait briefly until `ctl` exists, release the
/// flock immediately, and run in parallel with `ControlMaster=no` (zero mux race warnings).
struct ControlInitGuard(Option<File>);

impl ControlInitGuard {
    fn acquire_if_needed(ctl: &Path) -> (Self, bool) {
        if ctl.exists() {
            return (Self(None), false);
        }
        let init_path = PathBuf::from(format!("{}.init", ctl.display()));
        let Ok(file) = OpenOptions::new().create(true).write(true).open(&init_path) else {
            return (Self(None), true);
        };
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX); }
        if ctl.exists() {
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN); }
            (Self(None), false)
        } else {
            (Self(Some(file)), true)
        }
    }
}

impl Drop for ControlInitGuard {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN); }
        }
    }
}

fn drop_ssh_control_socket_in(tmp_root: &Path, runtime: &Path, target: &str) {
    use std::os::unix::fs::FileTypeExt;
    let is_safe_dir = |p: &Path| {
        fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir())
    };
    let safe_ctl_meta = |p: &Path| {
        fs::symlink_metadata(p)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && (m.file_type().is_socket() || m.file_type().is_file()))
    };
    let mut candidates = Vec::new();
    if let Some(ctl) = ssh_control_path_in(tmp_root, runtime, target) {
        candidates.push(ctl);
    }
    let mut h = Sha256::new();
    h.update(runtime.to_string_lossy().as_bytes());
    h.update(b"\0");
    h.update(target.as_bytes());
    let scoped = format!("s-{}.ctl", &format!("{:x}", h.finalize())[..16]);
    if let Ok(entries) = fs::read_dir(tmp_root) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("mp-ctl-") {
                    let dir_path = entry.path();
                    if !is_safe_dir(&dir_path) {
                        continue;
                    }
                    let p = dir_path.join(&scoped);
                    let init = PathBuf::from(format!("{}.init", p.display()));
                    if (safe_ctl_meta(&p).is_some() || safe_ctl_meta(&init).is_some())
                        && !candidates.contains(&p)
                    {
                        candidates.push(p);
                    }
                }
            }
        }
    }
    for ctl in candidates {
        if !ctl.parent().is_some_and(&is_safe_dir) {
            continue;
        }
        if let Some(meta) = safe_ctl_meta(&ctl) {
            if meta.file_type().is_socket() {
                let _ = std::process::Command::new("ssh")
                    .args(["-O", "exit", "-S"])
                    .arg(&ctl)
                    .arg("--")
                    .arg(target)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            let _ = fs::remove_file(&ctl);
        }
        let init = PathBuf::from(format!("{}.init", ctl.display()));
        if safe_ctl_meta(&init).is_some() {
            let _ = fs::remove_file(&init);
        }
    }
}

/// Drop any cached SSH ControlMaster socket for `target` (terminating its background
/// `ControlPersist` master cleanly via `ssh -O exit` and unlinking both `.ctl` and `.ctl.init`
/// across UID directories).
pub fn drop_ssh_control_socket(runtime: &Path, target: &str) {
    drop_ssh_control_socket_in(Path::new("/tmp"), runtime, target);
}

/// Clean up all cached SSH ControlMaster sockets (`.ctl` and `.ctl.init`) associated with
/// a fleet workspace when the fleet stops, resizes, or is forgotten.
pub fn cleanup_fleet_control_sockets(work: &Path) {
    let runtime = work.join("runtime");
    if let Ok(net) = network::record::read(work) {
        for addr in net.addresses.values() {
            if let Some(ip) = addr.ip {
                drop_ssh_control_socket(&runtime, &format!("agent@{ip}"));
            }
        }
    }
    // Also clean any short-path control sockets/init markers left directly in `<work>/runtime`.
    if let Ok(entries) = fs::read_dir(&runtime) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("s-") && (name.ends_with(".ctl") || name.ends_with(".ctl.init")) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// ``execute`` again while SSH fails to connect (exit 255 naming a connection failure),
/// for ``wait_s``.
pub fn until_connected(mut execute: impl FnMut() -> Result<Attempt>, wait_s: f64) -> Result<Attempt> {
    let deadline = kernel::clock::monotonic() + wait_s;
    loop {
        let attempt = execute()?;
        let failed = matches!(&attempt, Attempt::Ran(run) if run.exit == 255
            && NOT_CONNECTED.iter().any(|n| run.output.windows(n.len()).any(|w| w == n.as_bytes())));
        if !failed || kernel::clock::monotonic() >= deadline {
            return Ok(attempt);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// What one attempt came to: a run, or a refusal before anything ran.
#[derive(Clone, Debug, PartialEq)]
pub enum Attempt {
    Ran(Run),
    Refused(Outcome),
}

impl Attempt {
    fn outcome(&self) -> Outcome {
        match self {
            Attempt::Ran(run) => run.outcome(),
            Attempt::Refused(o) => o.clone(),
        }
    }
}

pub struct Bounds {
    pub execution_tail_bytes: usize,
    pub executions_kept_whole: usize,
}

/// A long output: ``tail.json`` keeps its newest bytes, and only the newest
/// ``executions_kept_whole`` long outputs of an agent keep their whole ``result.json``
/// (the older ones are replaced by their tail).
pub fn keep_whole(root: &Path, agent: &str, key: &str, outcome: &Outcome, raw: &[u8], bounds: &Bounds) -> Result<()> {
    let (tail, count) = (bounds.execution_tail_bytes, bounds.executions_kept_whole);
    let mut retained = format!(
        "[multiplet: the first {} bytes of this output were dropped; the newest {count} long outputs of each agent are kept whole]\n",
        raw.len() - tail
    ).into_bytes();
    retained.extend_from_slice(if tail == 0 { raw } else { &raw[raw.len().saturating_sub(tail)..] });
    let record = Outcome { output: String::from_utf8_lossy(&retained).into_owned(), truncated: true, ..outcome.clone() };
    save(&root.join(key).join(TAIL), &record)?;
    let hash = format!("{:x}", Sha256::digest(agent.as_bytes()));
    let listing = root.join(KEPT).join(&hash[..32]);
    kernel::fs::mkdirs(listing.parent().unwrap())?;
    let lock_default = listing.with_extension("lock");
    let lock_path = kernel::fs::local_lock_path(&lock_default)?;
    let (local_guard, held_guard, mut f) = if lock_path != lock_default {
        let lf = OpenOptions::new().read(true).append(true).create(true).open(&lock_path).map_err(|e| Error::os(&e, Some(&lock_path)))?;
        let lg = kernel::fs::flocked(lf, libc::LOCK_EX)?;
        let file = OpenOptions::new().read(true).write(true).create(true).open(&listing).map_err(|e| Error::os(&e, Some(&listing)))?;
        (Some(lg), None, file)
    } else {
        let file = OpenOptions::new().read(true).append(true).create(true).open(&listing).map_err(|e| Error::os(&e, Some(&listing)))?;
        let held = kernel::fs::flocked(file, libc::LOCK_EX)?;
        let file = held.file().try_clone().map_err(|e| Error::os(&e, Some(&listing)))?;
        (None, Some(held), file)
    };
    let mut text = String::new();
    f.read_to_string(&mut text)?;
    let mut kept: Vec<&str> = text.split_whitespace().filter(|k| *k != key).collect();
    kept.push(key);
    let split = if count == 0 { 0 } else { kept.len().saturating_sub(count) };
    for old in &kept[..split] {
        let (src, dest) = (root.join(old).join(TAIL), root.join(old).join("result.json"));
        match fs::rename(&src, &dest) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::os(&e, Some(&src))),
            _ => (),
        }
    }
    f.set_len(0)?;
    f.seek(SeekFrom::Start(0))?;
    writeln!(f, "{}", kept[split..].join("\n"))?;
    drop(f);
    if let Some(held) = held_guard {
        held.finish()?;
    }
    if let Some(lg) = local_guard {
        lg.finish()?;
    }
    Ok(())
}

/// Where a recorded command's result is.
#[derive(Debug, PartialEq)]
pub enum Recorded {
    /// ``result.json``.
    Saved(PathBuf),
    /// The command started before and its result was lost: it is not run again.
    Uncertain,
}

impl Recorded {
    pub fn outcome(&self) -> Result<Outcome> {
        match self {
            Recorded::Saved(path) => load(path),
            Recorded::Uncertain => Ok(Outcome::uncertain()),
        }
    }
    /// Its JSON and a newline to ``out``.
    pub fn emit(&self, out: &mut dyn Write) -> Result<()> {
        match self {
            Recorded::Saved(path) => stream_file(path, out),
            Recorded::Uncertain => emit(out, &Outcome::uncertain()),
        }
    }
}

fn emit(out: &mut dyn Write, outcome: &Outcome) -> Result<()> {
    serde_json::to_writer(&mut *out, outcome)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

/// What a recorded command was asked (``started.json``).
#[derive(Serialize)]
struct Started<'a> {
    agent: &'a str,
    task: u64,
    args: &'a Json,
    at: f64,
}

/// Run ``agent``'s ``task`` at most once: under ``root/<execution_key>``, a result already
/// recorded is answered again and a command that started but has no result is never
/// repeated. ``finalize`` (image captures) validates the captured outcome, which is kept
/// (``capture.json``) so a crash while validating never runs the command again.
#[allow(clippy::too_many_arguments)]
pub fn recorded_execution(
    root: &Path,
    agent: &str,
    task: u64,
    args: &Json,
    execute: impl FnOnce() -> Result<Attempt>,
    mut finalize: Option<&mut dyn FnMut(Outcome) -> Result<Outcome>>,
    at: f64,
    bounds: &Bounds,
) -> Result<Recorded> {
    let key = execution_key(agent, task);
    let directory = root.join(&key);
    kernel::fs::mkdirs(&directory)?;
    let lock_path = kernel::fs::local_lock_path(&directory.join("lock"))?;
    let lock = OpenOptions::new().read(true).create(true).append(true).open(&lock_path).map_err(|e| Error::os(&e, Some(&lock_path)))?;
    let _lock = kernel::fs::flocked(lock, libc::LOCK_EX)?;
    let result = directory.join("result.json");
    if result.exists() {
        return Ok(Recorded::Saved(result));
    }
    let started = directory.join("started.json");
    let capture = directory.join("capture.json");
    if let Some(validate) = finalize.as_mut() {
        if capture.exists() {
            save(&result, &validate(load(&capture)?)?)?;
            return Ok(Recorded::Saved(result));
        }
    }
    if started.exists() {
        return Ok(Recorded::Uncertain);
    }
    kernel::fs::atomic_json(&started, &Started { agent, task, args, at })?;
    let attempt = execute()?;
    match (attempt, finalize) {
        (attempt, Some(validate)) => {
            let outcome = attempt.outcome();
            save(&capture, &outcome)?;
            save(&result, &validate(outcome)?)?;
        }
        (Attempt::Ran(run), None) => {
            let outcome = run.outcome();
            save(&result, &outcome)?;
            if run.output.len() > bounds.execution_tail_bytes {
                keep_whole(root, agent, &key, &outcome, &run.output, bounds)?;
            }
        }
        (Attempt::Refused(outcome), None) => save(&result, &outcome)?,
    }
    Ok(Recorded::Saved(result))
}

/// The operator's command window (``runtime/command-window.json``,
/// ``{"not_before": t0, "not_after": t1}`` in UTC epoch seconds), if one is set.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    not_before: f64,
    not_after: f64,
}

/// How long a command may run now (at most ``timeout``), or the refusal when the
/// operator's command window is closed. A window that is not an operator-owned regular
/// file with a valid window refuses every command.
pub fn command_window(runtime: &Path, timeout: f64, now: f64) -> Result<std::result::Result<f64, Outcome>> {
    let path = runtime.join("command-window.json");
    match path.symlink_metadata() {
        Ok(info) if !info.is_file() => return Err(Error::invalid("command-window.json must be an operator-owned regular file")),
        Ok(_) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Ok(timeout)),
        Err(e) => return Err(Error::os(&e, Some(&path))),
    }
    let shape = || Error::invalid("command-window.json requires not_before and not_after UTC epoch seconds");
    let window: Window = serde_json::from_str(&kernel::fs::read_text(&path)?).map_err(|_| shape())?;
    let (start, end) = (window.not_before, window.not_after);
    if !(start.is_finite() && end.is_finite() && 0.0 <= start && start < end) {
        return Err(Error::invalid("command-window.json requires finite 0 <= not_before < not_after"));
    }
    if !(start <= now && now < end) {
        return Ok(Err(Outcome {
            command_window_closed: true,
            not_before: Some(start),
            not_after: Some(end),
            ..Outcome::refused("The operator's command window is closed. Wait until not_before; no commands may start at or after not_after.")
        }));
    }
    Ok(Ok((end - now).min(timeout)))
}

fn owned_fd(fd: i32) -> Result<OwnedFd> {
    if fd < 0 {
        Err(Error::last_os(None))
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn poll_read(fd: i32, timeout: f64) -> Result<bool> {
    let mut pollfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let start = Instant::now();
    loop {
        let remaining = (timeout - start.elapsed().as_secs_f64()).max(0.);
        let ms = (remaining * 1000.).ceil().min(i32::MAX as f64) as i32;
        let ready = unsafe { libc::poll(&mut pollfd, 1, ms) };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let e = Error::last_os(None);
        if e.errno != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

pub(crate) fn returncode(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

/// The child's exit status (negative: its signal) once it exits within ``timeout``.
pub(crate) fn wait_bounded(child: &mut Child, timeout: f64) -> Result<Option<i32>> {
    if let Some(code) = child.try_wait()? {
        return Ok(Some(returncode(code)));
    }
    // Wait for the process's exit through its pidfd, including when SSH closed stdout
    // before exiting. Completion is never inferred from the pipe's EOF.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) as i32 };
    if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return Ok(Some(returncode(child.wait()?)));
    }
    let fd = owned_fd(fd)?;
    if !poll_read(fd.as_raw_fd(), timeout)? {
        return Ok(None);
    }
    Ok(Some(returncode(child.wait()?)))
}

fn kill_child(child: &mut Child, own_group: bool) -> Result<()> {
    // A child started in its own group (and session) is killed with its whole group,
    // through the guarded signal helper (the signal-guard test confines signal calls).
    if own_group {
        let pid = serde_json::Value::from(child.id());
        hostbase::system::signal_child_group(&hostbase::system::RealKernel, &pid, None, libc::SIGKILL)?;
        return Ok(());
    }
    match child.kill() {
        Err(e) if e.raw_os_error() != Some(libc::ESRCH) && e.kind() != std::io::ErrorKind::InvalidInput => Err(e.into()),
        _ => Ok(()),
    }
}

/// ``argv`` run with ``input`` on its stdin for at most ``timeout`` seconds, keeping at most
/// ``limit`` bytes of its stdout and stderr (together).
pub fn run_limited(argv: &[String], input: &str, timeout: f64, limit: usize, own_group: bool,
                   admission: Option<&ExecuteGate>) -> Result<Run> {
    let started = Instant::now();
    let mut output = Vec::new();
    let (mut truncated, mut timed_out) = (false, false);
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(input.as_bytes())?;
    stdin.seek(SeekFrom::Start(0))?;
    let mut pipe = None;
    let mut spawn = || -> Result<Child> {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(Error::last_os(None));
        }
        let read = unsafe { File::from_raw_fd(fds[0]) };
        let out = unsafe { File::from_raw_fd(fds[1]) };
        pipe = Some(read);
        let argv: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
        Ok(crate::subprocess::spawn(&argv, [stdin.try_clone()?.into(), out.try_clone()?.into(), out.into()], None, own_group)?)
    };
    let mut child = match admission {
        Some(adm) => adm.spawn(&mut spawn)?,
        None => spawn()?,
    };
    let mut pipe = pipe.expect("spawned with a pipe");
    let run = (|| {
        let epoll = owned_fd(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
        let mut event = libc::epoll_event { events: libc::EPOLLIN as u32, u64: 0 };
        if unsafe { libc::epoll_ctl(epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, pipe.as_raw_fd(), &mut event) } < 0 {
            return Err(Error::last_os(None));
        }
        let mut block = [0; 65536];
        loop {
            let remaining = timeout - started.elapsed().as_secs_f64();
            if remaining <= 0. {
                timed_out = true;
                kill_child(&mut child, own_group)?;
                break;
            }
            let millis = (remaining * 1000.).ceil().min(f64::from(i32::MAX)) as i32;
            let found = unsafe { libc::epoll_wait(epoll.as_raw_fd(), &mut event, 1, millis) };
            if found < 0 {
                let e = Error::last_os(None);
                if e.errno == Some(libc::EINTR) {
                    continue;
                }
                return Err(e);
            }
            if found == 0 {
                continue;
            }
            let n = pipe.read(&mut block)?;
            if n == 0 {
                break;
            }
            let kept = n.min(limit.saturating_sub(output.len()));
            truncated |= kept < n;
            output.extend_from_slice(&block[..kept]);
        }
        drop(epoll);
        if let Some(code) = wait_bounded(&mut child, (timeout - started.elapsed().as_secs_f64()).max(0.001))? {
            return Ok(code);
        }
        timed_out = true;
        kill_child(&mut child, own_group)?;
        Ok(returncode(child.wait()?))
    })();
    drop(pipe);
    let _ = child.wait();
    let code = run?;
    // A leading NUL could turn guest text into a forged runtime blob reference.
    if output.first() == Some(&0) {
        output.splice(..1, "\u{fffd}".bytes());
    }
    if timed_out {
        output.extend_from_slice(b"\nSSH transport cancelled at the wall-time limit; remote side effects may have occurred.")
    }
    Ok(Run {
        exit: if timed_out { 124 } else { i64::from(code) },
        timed_out: timed_out || matches!(code, 124 | 137),
        truncated,
        seconds: started.elapsed().as_secs_f64(),
        output,
    })
}

/// An agent's VM as the harness bound it (``runtime/bindings.json``).
#[derive(Debug, Deserialize)]
pub struct Binding {
    #[serde(default)]
    pub target: Option<String>,
    pub key: String,
    pub known_hosts: String,
    #[serde(default)]
    pub vm_id: Option<String>,
    /// The authority permission for the VM (authority's record).
    #[serde(default)]
    pub permission: Json,
}

/// A command call from the harness (stdin): `{client: {id, name}, call, env, args}`; the
/// agent is the calling instance's name, `task` the call's number within it (the same when
/// a restore sends the call again).
#[derive(Debug, Deserialize)]
#[serde(from = "WireCall")]
pub struct Call {
    pub agent: String,
    #[serde(default)]
    pub task: Option<u64>,
    #[serde(default)]
    pub args: Json,
}

#[derive(Deserialize)]
struct WireClient {
    name: String,
}

#[derive(Deserialize)]
struct WireCall {
    client: WireClient,
    #[serde(default)]
    call: Option<u64>,
    #[serde(default)]
    args: Json,
}

impl From<WireCall> for Call {
    fn from(wire: WireCall) -> Call {
        Call { agent: wire.client.name, task: wire.call, args: wire.args }
    }
}

/// The authority's admission of one command, held around its spawn only.
pub struct ExecuteGate<'a> {
    host: &'a NodeExecutor,
    work: &'a Path,
    binding: &'a Binding,
    agent: &'a str,
}
impl ExecuteGate<'_> {
    pub fn spawn(&self, spawn: &mut dyn FnMut() -> Result<Child>) -> Result<Child> {
        self.host.authority_spawn(self.work, &self.binding.permission, self.binding.vm_id.as_deref(), self.agent, spawn)
    }
}

/// A relay meters one fleet, the one whose ``runtime/`` holds ``bindings_path``: its
/// allowance check folds only that fleet's usage. The whole node's fold (every fleet's
/// saved fold) cost each relay 60-160 MiB of heap, charged to the fleet's harness.
pub fn scope_meter(bindings_path: &Path) {
    let runtime = bindings_path.parent().unwrap_or(Path::new("."));
    let work = runtime.parent().unwrap_or(Path::new("."));
    // Unscoped, the relay still works: it folds the whole node.
    let _ = meter::execution_meter::scope_process_to(work);
}

/// The executor: one call from ``stdin`` (``{agent, task?, args: {cmd, timeout_s?,
/// result_kind?}}``) run on the agent's VM over SSH, its outcome as one JSON line on
/// ``stdout``. A call with a task is recorded (run at most once).
pub fn main(host: &NodeExecutor, bindings_path: &Path, stdin: &mut dyn Read, stdout: &mut dyn Write, bounds: &Bounds) -> Result<()> {
    let bindings: serde_json::Map<String, Json> = serde_json::from_str(&kernel::fs::read_text(bindings_path)?)?;
    let mut input = String::new();
    stdin.read_to_string(&mut input)?;
    let call: Call = serde_json::from_str(&input)?;
    let runtime = bindings_path.parent().unwrap_or(Path::new("."));
    let work = runtime.parent().unwrap_or(Path::new("."));
    if host.blocked(work, &call.agent)? {
        return emit(stdout, &Outcome {
            recovery_required: true,
            ..Outcome::refused("This VM exhausted automatic recovery. Its files and journals are preserved. The operator must retry recovery before VM commands can run.")
        });
    }
    let mut binding: Binding = bindings.get(&call.agent).cloned().map(serde_json::from_value).transpose()?
        .filter(|b: &Binding| b.target.as_deref().is_some_and(|t| !t.is_empty()))
        .ok_or_else(|| Error::invalid("agent has no VM binding"))?;
    let args = &call.args;
    let validate = match args["result_kind"].as_str() {
        Some("view_image_v1") => true,
        None if args["result_kind"].is_null() => false,
        _ => return Err(Error::invalid("unsupported machine result_kind")),
    };
    let cmd = args.get("cmd").unwrap_or(&args["command"]).as_str().ok_or_else(|| Error::invalid("exec requires cmd text"))?;
    let timeout = match args.get("timeout_s") {
        None => 60.0,
        Some(t) => t.as_f64().filter(|t| t.is_finite() && !t.is_nan()).ok_or_else(|| Error::invalid("timeout_s must be numeric"))?,
    }
    .trunc()
    .clamp(1.0, 60.0);
    let _active_guard = ActiveExecGuard::acquire(runtime, binding.vm_id.as_deref());
    if let Some(vm) = &binding.vm_id {
        await_vm(work, vm, 0.05)?;
        // Reload binding after wake in case the backend assigned a fresh VM/Pod IP and known_hosts.
        if let Ok(raw) = kernel::fs::read_text(bindings_path) {
            if let Ok(fresh) = serde_json::from_str::<serde_json::Map<String, Json>>(&raw) {
                if let Some(Ok(updated)) = fresh.get(&call.agent).cloned().map(serde_json::from_value::<Binding>) {
                    if updated.target.as_deref().is_some_and(|t| !t.is_empty()) {
                        binding = updated;
                    }
                }
            }
        }
    }
    let target_str = binding.target.clone().unwrap_or_default();
    let ctl_path = ssh_control_path(runtime, &target_str);
    let attempt = || -> Result<Attempt> {
        let allowed = match command_window(runtime, timeout, host.time())? {
            Ok(allowed) => allowed,
            Err(closed) => return Ok(Attempt::Refused(closed)),
        };
        match host.authority_check(work, &binding.permission, binding.vm_id.as_deref(), &call.agent) {
            Err(e) if matches!(e.kind, kernel::Kind::Refused | kernel::Kind::Stale | kernel::Kind::Preempted) => {
                return Ok(Attempt::Refused(Outcome { execution_blocked: true, ..Outcome::refused(&e.message) }))
            }
            other => other?,
        }
        let (_init_guard, should_create_master) = match &ctl_path {
            Some(ctl) => ControlInitGuard::acquire_if_needed(ctl),
            None => (ControlInitGuard(None), false),
        };
        let mut argv: Vec<String> = [
            "ssh", "-T", "-o", "BatchMode=yes", "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=10",
            "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=accept-new", "-o",
        ]
        .map(String::from)
        .to_vec();
        argv.push(format!("UserKnownHostsFile={}", binding.known_hosts));
        if let Some(ctl) = &ctl_path {
            let vm_cfg = &multiplet_config::get().vm;
            let persist = if vm_cfg.exec_control_persist_s == 0 {
                "no".to_owned()
            } else {
                vm_cfg.exec_control_persist_s.to_string()
            };
            let alive_int = format!("ServerAliveInterval={}", vm_cfg.exec_server_alive_interval_s);
            let alive_cnt = format!("ServerAliveCountMax={}", vm_cfg.exec_server_alive_count_max);
            if should_create_master {
                argv.extend([
                    "-o".into(), "ControlMaster=auto".into(),
                    "-o".into(), format!("ControlPath={}", ctl.display()),
                    "-o".into(), format!("ControlPersist={persist}"),
                    "-o".into(), alive_int,
                    "-o".into(), alive_cnt,
                ]);
            } else {
                argv.extend([
                    "-o".into(), "ControlMaster=no".into(),
                    "-o".into(), format!("ControlPath={}", ctl.display()),
                    "-o".into(), alive_int,
                    "-o".into(), alive_cnt,
                ]);
            }
        }
        argv.extend(["-i".into(), binding.key.clone(), "--".into(), target_str.clone()]);
        let gate = ExecuteGate { host, work, binding: &binding, agent: &call.agent };
        let script = GUEST_EXEC.replace('\'', "'\\''");
        argv.push(format!("exec bash -c '{script}' multiplet-exec {allowed} {}", multiplet_config::get().vm.exec_output_max_bytes + 1));
        let run = run_limited(&argv, cmd, allowed, multiplet_config::get().vm.exec_output_max_bytes as usize, false, Some(&gate))?;
        if run.exit == 255
            && NOT_CONNECTED.iter().any(|n| run.output.windows(n.len()).any(|w| w == n.as_bytes()))
        {
            if let Some(ctl) = &ctl_path {
                let _ = fs::remove_file(ctl);
            }
        }
        Ok(Attempt::Ran(run))
    };
    let execute = || until_connected(attempt, multiplet_config::get().vm.exec_connect_wait_s);
    let slots = work.parent().and_then(Path::parent).unwrap_or(Path::new(".")).join("image-validation");
    let mut finalize = |v| host.validate_result(v, &slots);
    match call.task {
        Some(task) => recorded_execution(&work.join("executions"), &call.agent, task, args, execute,
                                         if validate { Some(&mut finalize) } else { None }, host.time(), bounds)?
            .emit(stdout),
        None => {
            let outcome = execute()?.outcome();
            emit(stdout, &if validate { finalize(outcome)? } else { outcome })
        }
    }
}

/// The node's executor: authority admission under the same flock that protects a
/// controller publishing new authority, and the native image validation worker.
pub struct NodeExecutor {
    pub authority: Box<dyn crate::authority::Host>,
    pub image_worker: crate::image_validation::NativeWorker,
}

impl NodeExecutor {
    fn scope(vm: Option<&str>, agent: &str) -> crate::authority::Scope {
        crate::authority::Scope { vm: vm.map(str::to_owned), agent: Some(agent.to_owned()), ..Default::default() }
    }
}

impl NodeExecutor {
    /// The host's wall clock.
    fn time(&self) -> f64 {
        self.authority.time().unwrap_or_else(|_| kernel::clock::wall_time())
    }

    /// Whether ``agent``'s VM exhausted automatic recovery (its commands are refused).
    fn blocked(&self, work: &Path, agent: &str) -> Result<bool> {
        Ok(crate::recovery::read_gates(work)?.blocked_agents.iter().any(|b| b == agent))
    }
    fn authority_check(&self, work: &Path, permission: &Json, vm: Option<&str>, agent: &str) -> Result<()> {
        crate::authority::check(&*self.authority, work, "exec", crate::control::Permission::of(permission)?.as_ref(), &Self::scope(vm, agent))?;
        Ok(())
    }
    fn authority_spawn(&self, work: &Path, permission: &Json, vm: Option<&str>, agent: &str,
                       spawn: &mut dyn FnMut() -> Result<Child>) -> Result<Child> {
        Ok(crate::authority::effect(&*self.authority, work, "exec", crate::control::Permission::of(permission)?.as_ref(), &Self::scope(vm, agent), true,
                                    |_| Ok(spawn()?))?)
    }
    fn validate_result(&self, value: Outcome, slots: &Path) -> Result<Outcome> {
        self.image_worker.validate_result(value, slots)
    }
}

/// The folder of ``agent``'s ``task`` under ``executions/``: the sha256 of
/// ``["<agent>",<task>]`` (compact JSON, non-ASCII escaped), as existing nodes have them.
pub fn execution_key(agent: &str, task: u64) -> String {
    let mut text = String::from("[");
    for c in serde_json::to_string(agent).expect("a string").chars() {
        if c.is_ascii() {
            text.push(c)
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                text.push_str(&format!("\\u{unit:04x}"))
            }
        }
    }
    text.push_str(&format!(",{task}]"));
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn ssh_control_path_stays_within_unix_sun_path_budget() {
        let short_rt = Path::new("/tmp/mp-short");
        let short_ctl = ssh_control_path(short_rt, "agent@10.0.0.2").unwrap();
        assert!(short_ctl.starts_with(short_rt), "{}", short_ctl.display());
        assert!(short_ctl.as_os_str().len() <= 80);

        let long_rt = Path::new("/data/multiplet/control/projects/01900000-0000-7000-8000-000000000001/runtime");
        let long_ctl = ssh_control_path(long_rt, "agent@10.0.0.2").unwrap();
        assert!(long_ctl.to_string_lossy().starts_with("/tmp/mp-ctl-"), "{}", long_ctl.display());
        assert!(long_ctl.as_os_str().len() <= 80);
    }

    #[test]
    fn active_exec_guard_tracks_live_process_and_prunes_stale_markers() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let runtime = work.join("runtime");
        fs::create_dir_all(runtime.join("exec-active")).unwrap();
        assert!(!has_active_exec(work, "vm-0"));

        // Write a stale marker for an impossible PID + bogus start_time.
        let stale = runtime.join("exec-active/vm-0.9999999.pid");
        fs::write(&stale, r#"{"pid":9999999,"start_time":1}"#).unwrap();
        assert!(!has_active_exec(work, "vm-0"));
        assert!(!stale.exists(), "stale marker should be cleaned up opportunistically");

        // Live RAII guard keeps has_active_exec true until dropped.
        let guard = ActiveExecGuard::acquire(&runtime, Some("vm-0"));
        assert!(has_active_exec(work, "vm-0"));
        drop(guard);
        assert!(!has_active_exec(work, "vm-0"));
    }

    #[test]
    fn drop_ssh_control_socket_removes_ctl_and_init_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("r");
        fs::create_dir_all(&runtime).unwrap();
        let target = "agent@10.99.0.5";
        let ctl = ssh_control_path(&runtime, target).unwrap();
        let init = PathBuf::from(format!("{}.init", ctl.display()));
        fs::write(&ctl, b"").unwrap();
        fs::write(&init, b"").unwrap();
        assert!(ctl.exists() && init.exists());
        drop_ssh_control_socket(&runtime, target);
        assert!(!ctl.exists(), "ctl file should be removed");
        assert!(!init.exists(), "init lock sidecar should be removed");
    }

    #[test]
    fn symlinked_mp_ctl_dir_and_sockets_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let fake_tmp = dir.path().join("tmp");
        let victim = dir.path().join("victim");
        fs::create_dir_all(&fake_tmp).unwrap();
        fs::create_dir_all(&victim).unwrap();

        let uid = unsafe { libc::geteuid() };
        let long_rt = Path::new("/data/multiplet/control/projects/01900000-0000-7000-8000-000000000001/runtime");
        let target = "agent@10.99.0.6";

        // 1) Symlink at /tmp/mp-ctl-<uid> must be refused by ssh_control_path_in.
        let ctl_dir_link = fake_tmp.join(format!("mp-ctl-{uid}"));
        std::os::unix::fs::symlink(&victim, &ctl_dir_link).unwrap();
        assert!(
            ssh_control_path_in(&fake_tmp, long_rt, target).is_none(),
            "symlinked mp-ctl-<uid> directory must be refused"
        );

        // 2) Symlinked /tmp/mp-ctl-* directory must NOT be traversed by drop_ssh_control_socket_in.
        let mut h = Sha256::new();
        h.update(long_rt.to_string_lossy().as_bytes());
        h.update(b"\0");
        h.update(target.as_bytes());
        let scoped = format!("s-{}.ctl", &format!("{:x}", h.finalize())[..16]);
        let victim_file = victim.join(&scoped);
        let victim_init = victim.join(format!("{scoped}.init"));
        fs::write(&victim_file, b"keep").unwrap();
        fs::write(&victim_init, b"keep").unwrap();

        drop_ssh_control_socket_in(&fake_tmp, long_rt, target);
        assert!(victim_file.exists(), "file inside symlinked mp-ctl-* must NOT be deleted");
        assert!(victim_init.exists(), "init inside symlinked mp-ctl-* must NOT be deleted");

        // 3) Symlinked socket / init entries inside a real mp-ctl-* directory must NOT be removed or followed.
        let real_ctl_dir = fake_tmp.join("mp-ctl-99999");
        fs::create_dir_all(&real_ctl_dir).unwrap();
        let ctl_link = real_ctl_dir.join(&scoped);
        let init_link = real_ctl_dir.join(format!("{scoped}.init"));
        std::os::unix::fs::symlink(&victim_file, &ctl_link).unwrap();
        std::os::unix::fs::symlink(&victim_init, &init_link).unwrap();

        drop_ssh_control_socket_in(&fake_tmp, long_rt, target);
        assert!(ctl_link.symlink_metadata().is_ok(), "symlinked .ctl must not be removed");
        assert!(init_link.symlink_metadata().is_ok(), "symlinked .ctl.init must not be removed");
        assert!(victim_file.exists(), "symlink target must remain intact");
        assert!(victim_init.exists(), "symlink target init must remain intact");
    }
}
