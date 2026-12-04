//! SSH to a guest, the pre-stop guest sync, and the one-shot startup script.

use base64::Engine;
use regex::Regex;
use std::fs::File;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::Value;

use crate::vms::cgroups::harness_found;
use crate::vms::errors::{self, Error, Result};
use crate::vms::peers::Peers;
use crate::vms::model::{Address, PidIdentity, VmSpec};
use crate::vms::records::{StartupReceipt, SyncAttempt, SyncStatus};
use crate::vms::system;

pub const SYNC_MARKER: &str = "MULTIPLET_SYNCED";
pub const SYNC_COMMAND: &str = "sync && printf 'MULTIPLET_SYNCED\\n'";
pub const SYNC_STDERR_BYTES: usize = 2048;

pub enum Stdin<'a> {
    Pipe,
    File(&'a File),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshResult {
    pub argv: Vec<String>,
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

/// A child talking to a guest over SSH: its output captured, its stdin a pipe or a file.
pub struct Client {
    child: Option<std::process::Child>,
    argv: Vec<String>,
    pid: i64,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() { system::abandon(child); }
    }
}

impl Client {
    pub fn pid(&self) -> i64 { self.pid }
    pub fn communicate(&mut self, input: Option<&[u8]>, timeout: Option<f64>) -> Result<(i32, String, String)> {
        let child = self.child.take().ok_or_else(|| Error::invalid("process already waited for"))?;
        system::capture(child, &self.argv, input.map(<[u8]>::to_vec), timeout, Some(multiplet_config::get().vm.guest_output_max_bytes as usize))
    }
}

pub fn client(argv: &[String], stdin: Stdin<'_>) -> Result<Client> {
    use std::process::{Command, Stdio};
    let program = argv.first().ok_or_else(|| Error::invalid("missing program"))?;
    system::validate_argv(argv)?;
    let mut command = Command::new(program);
    command.args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
    match stdin {
        Stdin::Pipe => { command.stdin(Stdio::piped()); }
        Stdin::File(source) => {
            use std::os::fd::AsRawFd;
            use std::os::unix::process::CommandExt;
            let saved = if matches!(source.as_raw_fd(), 1 | 2) {
                Some(source.try_clone().map_err(|e| Error::os(&e, None))?)
            } else { None };
            let fd = saved.as_ref().unwrap_or(source).as_raw_fd();
            unsafe { command.pre_exec(move || {
                let installed = if fd == 0 { libc::fcntl(0, libc::F_SETFD, 0) } else { libc::dup2(fd, 0) };
                if installed < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            }); }
        }
    }
    system::close_fds(&mut command);
    let child = command.spawn().map_err(|e| Error::os(&e, Some(Path::new(program))))?;
    Ok(Client { pid: child.id() as i64, child: Some(child), argv: argv.to_vec() })
}

pub fn ssh_argv(address: &Address, key: &Path, known_hosts: &Path) -> Result<Vec<String>> {
    let stem = known_hosts.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if stem.is_empty() {
        return Err(Error::invalid("known hosts path has an empty name"));
    }
    let name = format!("{stem}.{}", address.ip);
    if name.contains('/') {
        return Err(Error::invalid(format!("invalid known hosts name {name}")));
    }
    let known_hosts = known_hosts.with_file_name(&name);
    if let Some(keys_dir) = key.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(meta) = std::fs::symlink_metadata(keys_dir) {
            if !meta.file_type().is_dir() {
                return Err(Error::control(format!("SSH key directory {} is not a real directory", keys_dir.display())));
            }
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(key) {
        if !meta.file_type().is_file() {
            return Err(Error::control(format!("SSH key {} is not a regular file", key.display())));
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&known_hosts) {
        if !meta.file_type().is_file() {
            return Err(Error::control(format!("SSH known_hosts {} is not a regular file", known_hosts.display())));
        }
    }
    Ok(vec![
        "ssh".into(),
        "-F".into(),
        "/dev/null".into(),
        "-T".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "IdentityAgent=none".into(),
        "-o".into(),
        "ConnectTimeout=4".into(),
        "-o".into(),
        "ConnectionAttempts=1".into(),
        "-o".into(),
        "ServerAliveInterval=5".into(),
        "-o".into(),
        "ServerAliveCountMax=2".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", known_hosts.display()),
        "-i".into(),
        key.display().to_string(),
        format!("agent@{}", address.ip),
        "bash -s".into(),
    ])
}

/// Where the node's work on a VM runs: the fleet harness group, else nowhere.
/// SSH clients spawned by the services used to sit on the two control CPUs.
pub fn host_group<H: Peers>(h: &H, work: &Path, vm_id: &str) -> Result<Option<PathBuf>> {
    let Some(incarnation) = crate::vms::record::read(work, vm_id)?.incarnation.filter(|i| !i.cgroup.is_empty()) else {
        return Ok(None);
    };
    let cgroup = incarnation.cgroup.as_str();
    let fleet = Path::new(cgroup).parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    Ok(harness_found(h, fleet)?.0)
}

/// Move a just-spawned child into `group`. A missing group leaves it where it is.
pub fn join(group: Option<&Path>, pid: i64) -> Result<()> {
    if let Some(group) = group {
        if let Err(error) = multiplet_kernel::fs::write(&group.join("cgroup.procs"), &pid.to_string()) {
            if !error.is_os() {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// The command is written to an unlinked temporary file before SSH starts.
pub fn command_file(bytes: &[u8]) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    let directory = if let Some(path) = DIRECTORY.get() {
        path
    } else {
        let mut candidates = ["TMPDIR", "TEMP", "TMP"].into_iter().filter_map(std::env::var_os).filter(|s| !s.is_empty()).map(PathBuf::from).collect::<Vec<_>>();
        candidates.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from));
        candidates.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut selected = None;
        for dir in &candidates {
            if let Ok(file) = tempfile::NamedTempFile::new_in(dir) {
                let (mut handle, path) = file.into_parts();
                let wrote = handle.write_all(b"blat");
                if multiplet_kernel::fs::close_file(handle).is_ok() && wrote.is_ok() && path.close().is_ok() {
                    selected = Some(dir.clone());
                    break;
                }
            }
        }
        let chosen = selected.ok_or_else(|| Error::invalid("No usable temporary directory found"))?;
        DIRECTORY.get_or_init(|| chosen)
    };
    command_file_with(bytes, directory, |path| {
        std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_TMPFILE).mode(0o600).open(path)
    })
}

fn command_file_with(bytes: &[u8], directory: &Path, open: impl FnOnce(&Path) -> std::io::Result<File>) -> Result<File> {
    let mut file = match open(directory) {
        Ok(file) => file,
        Err(_) => {
            let named = tempfile::Builder::new().prefix("tmp").tempfile_in(directory).map_err(|e| Error::os(&e, Some(directory)))?;
            let (file, path) = named.into_parts();
            path.close().map_err(|e| Error::os(&e, Some(directory)))?;
            file
        }
    };
    file.write_all(bytes).map_err(|e| Error::os(&e, None))?;
    file.rewind().map_err(|e| Error::os(&e, None))?;
    Ok(file)
}

/// Run `command` on the guest and return its stdout. Output is bounded by `vm.guest_output_max_bytes`.
#[allow(clippy::too_many_arguments)]
pub fn ssh<H: Peers>(
    h: &H,
    address: &Address,
    key: &Path,
    known_hosts: &Path,
    command: &str,
    timeout: f64,
    check: bool,
    permission: &Value,
    vm_id: Option<&str>,
    group: Option<&Path>,
) -> Result<String> {
    if !permission.is_null() {
        let source = command_file(command.as_bytes())?;
        let captured = (|| {
            let mut process = None;
            let workspace = permission.get("workspace").and_then(Value::as_str).ok_or_else(|| Error::invalid("permission has no workspace"))?;
            h.authority_effect(&PathBuf::from(workspace), "startup", permission, vm_id, &mut || {
                let argv = ssh_argv(address, key, known_hosts)?;
                let child = client(&argv, Stdin::File(&source))?;
                join(group, child.pid())?;
                process = Some(child);
                Ok(())
            })?;
            let mut process = process.ok_or_else(|| Error::control("authority effect did not run its body"))?;
            process.communicate(None, Some(timeout))
        })();
        let (returncode, output, error) = multiplet_kernel::fs::close_file(source).and(captured)?;
        if check && returncode != 0 {
            return Err(Error::control(format!("SSH exited {returncode}: {}", system::tail_chars(&error, 1500))));
        }
        return Ok(output);
    }
    let result = ssh_result(address, key, known_hosts, command, timeout, group)?;
    if check && result.returncode != 0 {
        let source = if result.returncode == 255 || result.returncode < 0 { "SSH client" } else { "guest command" };
        let detail = [system::tail_chars(&result.stderr, 1500), system::tail_chars(&result.stdout, 500)]
            .into_iter()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let detail = if detail.is_empty() { "no diagnostic output".to_string() } else { detail };
        return Err(Error::control(format!("{source} exited {}: {detail}", result.returncode)));
    }
    Ok(result.stdout)
}

pub fn ssh_result(
    address: &Address,
    key: &Path,
    known_hosts: &Path,
    command: &str,
    timeout: f64,
    group: Option<&Path>,
) -> Result<SshResult> {
    let argv = ssh_argv(address, key, known_hosts)?;
    let mut process = client(&argv, Stdin::Pipe)?;
    join(group, process.pid())?;
    let (returncode, stdout, stderr) = process.communicate(Some(command.as_bytes()), Some(timeout))?;
    Ok(SshResult { argv, returncode, stdout, stderr })
}

/// A confirmed sync is a zero exit and a line that is exactly [`SYNC_MARKER`].
/// CRLF is accepted. Any other control character keeps the line from matching.
pub fn sync_marker(stdout: &str) -> bool {
    stdout.split('\n').any(|line| line == SYNC_MARKER || line.strip_suffix('\r') == Some(SYNC_MARKER))
}

/// Diagnostic tail: terminal escapes and non-printing controls removed, last [`SYNC_STDERR_BYTES`].
pub fn sync_stderr(value: &str) -> (String, bool) {
    static OSC: OnceLock<Regex> = OnceLock::new();
    static CSI: OnceLock<Regex> = OnceLock::new();
    let osc = OSC.get_or_init(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap());
    let csi = CSI.get_or_init(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
    let text = osc.replace_all(value, "");
    let text = csi.replace_all(&text, "");
    let text: String = text.chars().filter(|c| *c == '\n' || *c == '\t' || *c == ' ' || (!c.is_control() && !c.is_whitespace())).collect();
    let encoded = text.as_bytes();
    let mut tail = &encoded[encoded.len().saturating_sub(SYNC_STDERR_BYTES)..];
    while let Some(first) = tail.first() {
        if first & 0xC0 != 0x80 {
            break;
        }
        tail = &tail[1..];
    }
    (String::from_utf8_lossy(tail).into_owned(), encoded.len() > SYNC_STDERR_BYTES)
}

fn startup_unit_pattern() -> &'static Regex {
    static UNIT: OnceLock<Regex> = OnceLock::new();
    UNIT.get_or_init(|| Regex::new(r"^multiplet-startup-[a-f0-9]{24}\.service$").unwrap())
}

/// Flush the guest's disk before a stop. The attempt is a bounded record: a timeout's
/// message can contain the command line, so it is not stored.
pub(crate) fn sync_guest<H: Peers>(
    h: &H,
    work: &Path,
    vm_id: &str,
    address: &Address,
    identity: &PidIdentity,
    operation_id: Option<&str>,
) -> Result<SyncAttempt> {
    let started_at = multiplet_kernel::clock::wall_time();
    let begun = multiplet_kernel::clock::monotonic();
    let receipt = crate::vms::record::read(work, vm_id)?.startup;
    let unit = receipt.as_ref().map(|r| r.unit.clone()).unwrap_or_default();
    let same_process = receipt.as_ref().is_some_and(|r| &r.process == identity);
    let has_startup = same_process && startup_unit_pattern().is_match(&unit);
    let timeout = if has_startup { 60 } else { multiplet_config::get().vm.sync_timeout_s as i64 };
    let command = format!("{}{SYNC_COMMAND}", if has_startup { format!("sudo -n systemctl stop {unit} && ") } else { String::new() });
    let mut attempt = SyncAttempt {
        schema_version: 1,
        vm: vm_id.to_string(),
        operation_id: operation_id.into(),
        process: identity.clone(),
        started_at,
        deadline_at: started_at + timeout as f64,
        timeout_seconds: timeout,
        startup_unit_stopped_before_sync: has_startup.then(|| unit.clone()),
        status: SyncStatus::Pending,
        error_class: None,
        errno: None,
        returncode: None,
        marker_exact: false,
        finished_at: started_at,
        duration_seconds: 0.0,
        stderr: String::new(),
        stderr_truncated: false,
    };
    let outcome = host_group(h, work, vm_id).and_then(|group| {
        ssh_result(address, &work.join("keys/id_ed25519"), &work.join("keys/known_hosts"), &command, timeout as f64, group.as_deref())
    });
    attempt.record(outcome)?;
    attempt.finished_at = multiplet_kernel::clock::wall_time();
    attempt.duration_seconds = (multiplet_kernel::clock::monotonic() - begun).max(0.0);
    Ok(attempt)
}

impl SyncAttempt {
    /// Classify what the guest's sync answered. Never keeps an error's message: a
    /// timeout's can contain the command line.
    pub fn record(&mut self, outcome: Result<SshResult>) -> Result<()> {
        let stderr = match outcome {
            Ok(result) => {
                self.returncode = Some(i64::from(result.returncode));
                self.marker_exact = sync_marker(&result.stdout);
                if result.returncode != 0 {
                    self.status = SyncStatus::NonzeroExit;
                    self.error_class = Some("ProcessExit".into());
                } else if !self.marker_exact {
                    self.status = SyncStatus::MissingMarker;
                    self.error_class = Some("MarkerMissing".into());
                } else {
                    self.status = SyncStatus::Confirmed;
                }
                result.stderr
            }
            Err(error) if error.is_os() || error.is_control() || errors::is_timeout(&error) => {
                self.status = if errors::is_timeout(&error) { SyncStatus::Timeout } else { SyncStatus::Error };
                self.error_class = Some(errors::recovery_class(&error).to_string());
                self.errno = error.errno.map(i64::from);
                String::new()
            }
            Err(error) => return Err(error),
        };
        (self.stderr, self.stderr_truncated) = sync_stderr(&stderr);
        Ok(())
    }
}

/// The script [`startup`] sends for `unit`, base64 `encoded`, and `destination`.
pub fn startup_command(unit: &str, encoded: &str, destination: &str) -> String {
    format!(
        "set -eu\n\
unit={unit}\n\
if [ \"$(sudo -n systemctl show \"$unit\" -p LoadState --value 2>/dev/null || true)\" = not-found ]; then\n\
\x20 sudo -n install -d -m 755 /var/lib/multiplet/startup\n\
\x20 printf '%s' '{encoded}' | base64 -d | sudo -n tee {destination} >/dev/null\n\
\x20 sudo -n chmod 644 {destination}\n\
\x20 sudo -n systemd-run --quiet --unit=\"$unit\" --uid=agent --property=RemainAfterExit=yes --property=Restart=no --property=KillMode=mixed --property=TimeoutStopSec=40s --working-directory=/home/agent /bin/bash {destination}\n\
fi\n\
sudo -n systemctl show \"$unit\" -p ActiveState -p SubState -p ExecMainStatus\n"
    )
}

fn asset_name(name: &str) -> Result<&str> {
    if name.is_empty() || name.contains('/') || name.contains('\0') || name == "." || name == ".." {
        return Err(Error::invalid("startup asset name is not a single path component"));
    }
    Ok(name)
}

/// Launch a submitted script after boot. The same incarnation and asset is not replayed.
/// A later boot (a new process identity) launches it again from the persistent disk.
pub fn startup<H: Peers>(h: &H, work: &Path, vm: &VmSpec, address: &Address, permission: &Value) -> Result<Option<StartupReceipt>> {
    let Some(reference) = &vm.startup else {
        return Ok(None);
    };
    let held = crate::vms::record::read(work, &vm.id)?;
    let process = match held.process {
        Some(process) if process.alive() => process,
        _ => return Err(Error::control(format!("VM {} exited before startup", vm.id))),
    };
    if let Some(receipt) = held.startup {
        if receipt.process == process && receipt.asset == reference.asset {
            return Ok(Some(receipt));
        }
    }
    let asset = asset_name(&reference.asset)?.to_string();
    let source = work.join("inputs").join("assets").join(&asset);
    let data = match multiplet_kernel::fs::read_bytes(&source) {
        Ok(data) => data,
        Err(error) if error.is_not_found() => return Err(Error::control("startup asset missing")),
        Err(error) => return Err(error),
    };
    if crate::vms::jail::sha256_hex(&data) != asset {
        return Err(Error::control(format!("VM {} startup asset differs", vm.id)));
    }
    let unit = format!("multiplet-startup-{}.service", asset.chars().take(24).collect::<String>());
    let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
    let destination = format!("/var/lib/multiplet/startup/{asset}.sh");
    let command = startup_command(&unit, &encoded, &destination);
    let output = crate::vms::slots::host_operation()?.with(|_| {
        h.authority_check(work, "startup", permission, Some(&vm.id))?;
        let group = host_group(h, work, &vm.id)?;
        let vm_id = if permission.is_null() { None } else { Some(vm.id.as_str()) };
        ssh(h, address, &work.join("keys/id_ed25519"), &work.join("keys/known_hosts"), &command, 30.0, true, permission, vm_id, group.as_deref())
    })?;
    let mut guest = std::collections::BTreeMap::new();
    for line in output.split('\n') {
        if let Some((key, value)) = line.split_once('=') {
            guest.insert(key.to_string(), value.to_string());
        }
    }
    match guest.get("ActiveState").map(String::as_str) {
        Some("active" | "activating") => {}
        _ => {
            let status = guest.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
            return Err(Error::control(format!("VM {} startup failed: {status}", vm.id)));
        }
    }
    let receipt = StartupReceipt { asset, process, unit, at: multiplet_kernel::clock::wall_time(), guest, application_ready: false };
    crate::vms::record::update(work, &vm.id, |held| Ok(held.startup = Some(receipt.clone())))?;
    Ok(Some(receipt))
}

#[test]
fn named_file_fallback_is_unlinked_and_rewound() {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let mut file = command_file_with("x\r\nπ".as_bytes(), dir.path(), |_| Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))).unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"x\r\n\xcf\x80");
    assert_eq!(file.metadata().unwrap().nlink(), 0);
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn ssh_argv_hardens_flags_and_rejects_symlinked_keys() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let key = keys.join("id_ed25519");
    std::fs::write(&key, b"fake-key").unwrap();
    let known = keys.join("known_hosts");
    let addr: Address = serde_json::from_value(serde_json::json!({
        "ip": "10.0.0.2",
        "gateway": "10.0.0.1",
        "mac": "02:00:00:00:00:01",
        "tap": "tap0"
    }))
    .unwrap();

    let argv = ssh_argv(&addr, &key, &known).unwrap();
    assert!(argv.windows(2).any(|w| w == ["-F", "/dev/null"]), "{argv:?}");
    assert!(argv.windows(2).any(|w| w == ["-o", "IdentitiesOnly=yes"]), "{argv:?}");
    assert!(argv.windows(2).any(|w| w == ["-o", "IdentityAgent=none"]), "{argv:?}");

    // Symlinked key file must be rejected.
    let target = dir.path().join("other_key");
    std::fs::write(&target, b"secret").unwrap();
    let key_link = keys.join("link_key");
    symlink(&target, &key_link).unwrap();
    let err = ssh_argv(&addr, &key_link, &known).unwrap_err();
    assert!(err.message.contains("not a regular file"), "{err}");

    // Symlinked keys directory must be rejected.
    let dir_link = dir.path().join("keys-link");
    symlink(&keys, &dir_link).unwrap();
    let err = ssh_argv(&addr, &dir_link.join("id_ed25519"), &known).unwrap_err();
    assert!(err.message.contains("not a real directory"), "{err}");
}
