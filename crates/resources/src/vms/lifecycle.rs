//! Launch one jailed VMM, wait until the guest is ready, and tear it down.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};

use crate::vms::cgroups::{self, OOM_SCORE_VM};
use crate::vms::config::{firecracker_config, readiness_mode};
use crate::vms::errors::{self, Error, Result};
use crate::vms::guest::{self, host_group};
use crate::vms::peers::Peers;
use crate::vms::model::{Address, BalloonStats, PidIdentity, Platform, VmSpec};
use crate::vms::peers::{self, memory_limit_of, memory_shape_error, min_guarantee_mib};
use crate::vms::record::{self, Ready as Confirmed};
use crate::vms::records::{AlreadyStopped, Boot, Incarnation, IncarnationJail, StopRecord, StopReport};
use crate::vms::slots::Lease;
use crate::vms::system;
use crate::vms::jail;

pub struct Spawned {
    child: Option<std::process::Child>,
    code: Option<i32>,
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if self.code.is_none() {
            if let Some(child) = self.child.take() {
                system::abandon(child);
            }
        }
    }
}

impl Spawned {
    pub fn pid(&self) -> i64 {
        self.child.as_ref().map(|child| i64::from(child.id())).unwrap_or(0)
    }
    pub fn returncode(&self) -> Option<i32> {
        self.code
    }
    pub fn wait(&mut self, timeout: Option<f64>) -> Result<Option<i32>> {
        self.code = system::wait_child(self.child.as_mut().unwrap(), timeout)?;
        Ok(self.code)
    }
}

/// Run `argv` in `group`. The shell waits for "go", sent only after `record(pid)`
/// and the move into the group, so the VMM never runs outside it.
pub fn spawn_in(group: &Path, argv: &[String], log: &File, record: &mut dyn FnMut(i64) -> Result<()>) -> Result<Spawned> {
    system::validate_argv(argv)?;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "read go && exec \"$@\"", "vmm"]).args(argv);
    command.stdin(Stdio::piped());
    let saved = if log.as_raw_fd() == 0 { Some(log.try_clone().map_err(|e| Error::os(&e, None))?) } else { None };
    let fd = saved.as_ref().unwrap_or(log).as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            for stream in [1, 2] {
                let rc = if fd == stream { libc::fcntl(stream, libc::F_SETFD, 0) } else { libc::dup2(fd, stream) };
                if rc < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    system::close_fds(&mut command);
    let mut child = command.spawn().map_err(|e| Error::os(&e, None))?;
    let mut stdin = child.stdin.take();
    let pid = i64::from(child.id());
    let go = (|| -> Result<()> {
        record(pid)?;
        multiplet_kernel::fs::write(&group.join("cgroup.procs"), &pid.to_string())?;
        if let Some(stdin) = stdin.as_mut() {
            stdin.write_all(b"go\n").map_err(|e| Error::os(&e, None))?;
        }
        Ok(())
    })();
    drop(stdin.take());
    if let Err(error) = go {
        system::abandon(child);
        return Err(error);
    }
    Ok(Spawned { child: Some(child), code: None })
}

#[derive(Debug, Clone)]
pub struct StartOptions {
    pub tap_prepared: bool,
    pub balloon_mib: Option<i64>,
    pub disk_model: Option<String>,
    pub permission: Value,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self { tap_prepared: false, balloon_mib: None, disk_model: None, permission: Value::Null }
    }
}

pub fn start<H: Peers>(h: &H, uid: &str, work: &Path, vm: &VmSpec, address: &Address, config: &Platform, image: &Path, options: &StartOptions) -> Result<PidIdentity> {
    let slot = crate::vms::slots::host_operation()?;
    slot.with(|lease| start_one(h, uid, work, vm, address, config, image, lease, options))
}

/// Start one VM reusing a host-operation slot lease the caller already holds
/// (e.g., `snapshot::wake_vm` falling back to cold boot without nesting a second slot).
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_with_lease<H: Peers>(
    h: &H,
    uid: &str,
    work: &Path,
    vm: &VmSpec,
    address: &Address,
    config: &Platform,
    image: &Path,
    lease: &Lease,
    options: &StartOptions,
) -> Result<PidIdentity> {
    start_one(h, uid, work, vm, address, config, image, lease, options)
}

#[allow(clippy::too_many_arguments)]
pub fn start_one<H: Peers>(
    h: &H,
    uid: &str,
    work: &Path,
    vm: &VmSpec,
    address: &Address,
    config: &Platform,
    image: &Path,
    lease: &Lease,
    options: &StartOptions,
) -> Result<PidIdentity> {
    let permission = &options.permission;
    h.authority_check(work, "start", permission, Some(&vm.id))?;
    let begun = multiplet_kernel::clock::monotonic();
    let mut timings = BTreeMap::new();
    let root = work.join("vms").join(&vm.id);
    multiplet_kernel::fs::mkdirs(&root)?;
    if let Some(identity) = running_identity(work, &vm.id)? {
        if !permission.is_null() {
            h.authority_effect(work, "start", permission, Some(&vm.id), &mut || {
                record::update(work, &vm.id, |held| match held.incarnation.as_mut() {
                    Some(incarnation) => Ok(incarnation.permission = permission.clone()),
                    None => Err(Error::invalid(format!("VM {} runs without a recorded boot", vm.id))),
                })
            })?;
        }
        return Ok(identity);
    }
    jail::jailer(config)?;
    crate::vms::disks::prepare_one(h, work, vm, address, image, lease, config, options.disk_model.as_deref())?;
    let (disk, upper, features) = crate::vms::disks::boot_disks(h, work, &vm.id, image)?;
    let readiness = if readiness_mode(config)? == "auto" && features.contains("ready-marker") { "console" } else { "ssh" };
    timings.insert("disk".into(), multiplet_kernel::clock::monotonic() - begun);
    if options.tap_prepared {
        if !h.tap_ready(address)? {
            return Err(Error::control(format!("VM {} tap is not ready", vm.id)));
        }
    } else {
        h.tap(address)?;
    }
    let jail_uid = jail::lease(&address.tap, config)?;
    let netns = peers::netns_path(address);
    if !jail::own_tap(&netns, jail_uid, jail_uid, 30.0)? {
        return Err(Error::control(format!("VM {} tap is still held by an exited VMM", vm.id)));
    }
    h.shape(address, &vm.network())?;
    timings.insert("network".into(), multiplet_kernel::clock::monotonic() - begun);
    let registry = registry_path(work, address, &vm.id);
    let volumes = peers::volume_mounts(work)?;
    let mut fc = firecracker_config(uid, vm, address, config, &disk, options.balloon_mib, upper.as_deref(), registry.as_deref(), &volumes, &features)?;
    let nonce = system::random_hex(8)?;
    fc.boot_source.boot_args = format!("{} boot_nonce={nonce}", fc.boot_source.boot_args);
    timings.insert("vmm_config".into(), multiplet_kernel::clock::monotonic() - begun);
    let jid = jail::jail_id(uid, &vm.id);
    let expected_group = peers::vm_handle(&cgroups::cg(), uid, vm)?;
    let place = jail::prepare(h, &root, &jid, config, &fc, jail_uid, jail_uid, &expected_group, &netns)?;
    let sock = place.socket.clone();
    timings.insert("config".into(), multiplet_kernel::clock::monotonic() - begun);
    let nodes = memory_nodes(vm)?;
    let numa = vec![
        "numactl".to_string(),
        format!("{}{}", if vm.memory_policy.as_deref() == Some("preferred") { "--preferred=" } else { "--interleave=" }, system::cpulist(&nodes)),
    ];
    let console = root.join("console.log");
    let mut log = OpenOptions::new().append(true).create(true).open(&console).map_err(|e| Error::os(&e, Some(&console)))?;
    let console_offset = log.seek(SeekFrom::End(0)).map_err(|e| Error::os(&e, Some(&console)))?;
    let log = Arc::new(log);
    let (sender, receiver) = mpsc::sync_channel(1);
    let host = h.clone();
    let launch = {
        let log = Arc::clone(&log);
        let (uid, vm_id, jid) = (uid.to_string(), vm.id.clone(), jid.clone());
        let (vm, config, permission) = (vm.clone(), config.clone(), permission.clone());
        let (base, netns, work) = (place.base.clone(), netns.clone(), work.to_path_buf());
        let expected_group = expected_group.clone();
        Box::new(move |_: &Value| -> Result<()> {
            let h = &host;
            let group = cgroups::guest_group(h, &uid, &vm)?;
            if group != expected_group {
                return Err(Error::control(format!("VM {vm_id} group {} is not the jail's {}", group.display(), expected_group.display())));
            }
            let cgroup_elapsed = multiplet_kernel::clock::monotonic() - begun;
            if !permission.is_null() {
                record::update(&work, &vm_id, |held| {
                    let boot = Incarnation { permission: permission.clone(), cgroup: group.display().to_string(), resource_contract: 1, boot: None };
                    Ok(held.incarnation = Some(boot))
                })?;
                h.execution_meter_ensure(&work, &vm, &permission)?;
            }
            let mut argv = numa.clone();
            argv.extend(jail::argv(&config, &jid, jail_uid, jail_uid, &base, &group, &netns)?);
            let process = spawn_in(&group, &argv, &log, &mut |pid| {
                let Some(identity) = PidIdentity::of(pid) else {
                    return Err(Error::control(format!("VM {vm_id} jailer has no process identity")));
                };
                record::update(&work, &vm_id, |held| Ok(held.process = Some(identity)))
            })?;
            sender.send((group, process, cgroup_elapsed)).map_err(|_| Error::control("authority lost the launch"))
        })
    };
    let admitted = h.authority_admit(work, "start", permission, Some(&vm.id), launch);
    if let Some(log) = Arc::into_inner(log) {
        multiplet_kernel::fs::close_file(log)?;
    }
    admitted?;
    let (group, mut process, cgroup_elapsed) = receiver.recv().map_err(|_| Error::control("authority admit did not run the launch"))?;
    timings.insert("cgroup".into(), cgroup_elapsed);
    timings.insert("jailer_spawned".into(), multiplet_kernel::clock::monotonic() - begun);
    let identity = match jail::handoff(&mut process, &place, jail_uid, &group, None) {
        Ok(identity) => identity,
        Err(error) if error.is_control() => {
            return Err(Error::control(format!("VM {} failed to launch: {error}; see {}", vm.id, root.join("console.log").display())));
        }
        Err(error) => return Err(error),
    };
    cgroups::set_oom_score(identity.pid, OOM_SCORE_VM);
    timings.insert("process".into(), multiplet_kernel::clock::monotonic() - begun);
    let boot = Boot {
        at: multiplet_kernel::clock::wall_time(),
        socket: sock.display().to_string(),
        jail: IncarnationJail { id: jid, uid: jail_uid, chroot: place.chroot.display().to_string(), netns: netns.display().to_string() },
        address: address.clone(),
        console_offset,
        disk_model: if upper.is_some() { "overlay" } else { "clone" }.into(),
        readiness: readiness.into(),
        boot_nonce: nonce,
        launch_seconds_cumulative: timings,
        host_operation: lease.record(),
        balloon_start_mib: fc.balloon.as_ref().map(|balloon| balloon.amount_mib),
        memory_events_at_start: memory_events(Some(&group))?,
    };
    let incarnation = Incarnation { permission: permission.clone(), cgroup: group.display().to_string(), resource_contract: 1, boot: Some(boot) };
    record::update(work, &vm.id, |held| {
        held.process = Some(identity.clone());
        held.sleeping = None;
        held.waking_since = None;
        held.sleep_blocked_reason = None;
        Ok(held.incarnation = Some(incarnation))
    })?;
    Ok(identity)
}

fn memory_nodes(vm: &VmSpec) -> Result<Vec<i64>> {
    let mut nodes = vm.memory_nodes.clone();
    nodes.sort_unstable();
    nodes.dedup();
    if nodes.is_empty() {
        return Err(Error::control(format!("VM {} has no memory nodes", vm.id)));
    }
    Ok(nodes)
}

fn registry_path(work: &Path, address: &Address, vm_id: &str) -> Option<String> {
    let directory = match address.share_name() {
        Some(share) => work.join("fleet").join(share),
        None => work.join("fleet"),
    };
    directory.is_dir().then(|| if address.share_name().is_some() { format!("/fleet/{vm_id}") } else { "/fleet".into() })
}

fn running_identity(work: &Path, vm_id: &str) -> Result<Option<PidIdentity>> {
    if let Some(identity) = record::read(work, vm_id)?.process.filter(PidIdentity::alive) {
        return Ok(Some(identity));
    }
    adopt(work, vm_id)
}

/// The VM monitor its jail names, when one runs that the record does not: recorded.
pub fn adopt(work: &Path, vm_id: &str) -> Result<Option<PidIdentity>> {
    let adopted = jail::adopt(&work.join("vms").join(vm_id))?;
    if let Some(identity) = &adopted {
        record::update(work, vm_id, |held| Ok(held.process = Some(identity.clone())))?;
    }
    Ok(adopted)
}

pub fn memory_events(group: Option<&Path>) -> Result<BTreeMap<String, i64>> {
    let Some(group) = group else { return Ok(BTreeMap::new()) };
    let Ok(text) = multiplet_kernel::fs::read_text(&group.join("memory.events")) else { return Ok(BTreeMap::new()) };
    let mut events = BTreeMap::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else { continue };
        let Some(count) = words.next().and_then(|word| word.parse::<i64>().ok()) else { continue };
        events.insert(name.to_string(), count);
    }
    Ok(events)
}

pub const READY_MARKER: &[u8] = b"MULTIPLET_READY ";
pub const CONSOLE_READ: usize = 1 << 20;

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn read_console(path: &Path, offset: u64, most: usize) -> Result<Option<Vec<u8>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::os(&error, Some(path))),
    };
    file.seek(SeekFrom::Start(offset)).map_err(|e| Error::os(&e, Some(path)))?;
    let mut buf = vec![0u8; most];
    let n = file.read(&mut buf).map_err(|e| Error::os(&e, Some(path)))?;
    buf.truncate(n);
    multiplet_kernel::fs::close_file(file)?;
    Ok(Some(buf))
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let space = |b: &u8| matches!(*b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let start = bytes.iter().position(|b| !space(b)).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|b| !space(b)).map(|i| i + 1).unwrap_or(start);
    &bytes[start..end]
}

/// The finished console lines in `data`, and the bytes of `data` they cover: up to where a
/// line that has not ended yet begins. The console holds the guest's output alone: the VM
/// monitor logs to its own file (`jail::LOG`).
fn guest_lines(data: &[u8]) -> (Vec<&[u8]>, usize) {
    let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
    (data[..complete].split(|b| *b == b'\n').filter(|line| !line.is_empty()).collect(), complete)
}

pub fn scan_console(path: &Path, offset: u64, vm_id: &str) -> Result<(Option<Map<String, Value>>, u64)> {
    let Some(data) = read_console(path, offset, CONSOLE_READ)? else { return Ok((None, offset)) };
    let (lines, complete) = match guest_lines(&data) {
        (_, 0) if data.len() == CONSOLE_READ => (Vec::new(), data.len()),
        found => found,
    };
    for line in &lines {
        let Some(at) = find(line, READY_MARKER) else { continue };
        let Ok(fields) = serde_json::from_slice::<Map<String, Value>>(trim_ascii(&line[at + READY_MARKER.len()..])) else { continue };
        if fields.get("metadata").and_then(|m| m.get("vm")).and_then(Value::as_str) == Some(vm_id) {
            return Ok((Some(fields), offset + complete as u64));
        }
    }
    Ok((None, offset + complete as u64))
}

fn pressure_total(text: &str) -> f64 {
    text.split_once("total=").and_then(|(_, rest)| rest.split_whitespace().next()).and_then(|word| word.parse::<f64>().ok()).map(|n| n / 1e6).unwrap_or(0.0)
}

pub fn cpu_stalled(group: Option<&Path>) -> Result<f64> {
    Ok(group.and_then(|group| multiplet_kernel::fs::read_text(&group.join("cpu.pressure")).ok()).map(|text| pressure_total(&text)).unwrap_or(0.0))
}

pub fn memory_stalled(group: Option<&Path>) -> Result<f64> {
    let text = group.and_then(|group| multiplet_kernel::fs::read_text(&group.join("memory.pressure")).ok()).unwrap_or_default();
    Ok(text.lines().find(|line| line.starts_with("full ")).map(pressure_total).unwrap_or(0.0))
}

pub fn boot_memory_error(vm_id: &str, vm: &VmSpec, what: &str) -> Error {
    let ceiling = memory_limit_of(vm);
    let shape = format!(" (memoryMiB {}, memoryLimitMiB {ceiling})", vm.memory_mib);
    let advice = if memory_shape_error(vm.memory_mib, ceiling).is_some() {
        format!("the kernel's overhead for its ceiling comes out of its guarantee: guarantee at least {} MiB or lower memoryLimitMiB", min_guarantee_mib(ceiling))
    } else {
        "raise memoryMiB".into()
    };
    errors::boot_memory(format!("memory: VM {vm_id} cannot boot in its memory{shape}: {what}; {advice} (not retried)"))
}

fn seconds_text(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15_f64 {
        format!("{}", value as i64)
    } else {
        let text = format!("{value:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub struct Patience<'a> {
    pub console: PathBuf,
    pub group: Option<PathBuf>,
    pub timeout: f64,
    pub stop: Box<dyn Fn() -> Result<bool> + 'a>,
    pub size: Option<u64>,
    pub changed: Option<f64>,
    pub begun: f64,
    pub stalled: f64,
    pub starved: f64,
    pub partial: Vec<u8>,
    pub vm: VmSpec,
    pub events_at_start: Option<BTreeMap<String, i64>>,
    pub memory_at_start: Option<f64>,
}

impl<'a> Patience<'a> {
    pub fn new(
        console: PathBuf,
        group: Option<PathBuf>,
        timeout: f64,
        stop: Box<dyn Fn() -> Result<bool> + 'a>,
        offset: Option<u64>,
        vm: VmSpec,
        events_at_start: Option<BTreeMap<String, i64>>,
    ) -> Self {
        Self {
            console,
            group: group.filter(|path| !path.as_os_str().is_empty()),
            timeout,
            stop,
            size: offset,
            changed: None,
            begun: 0.0,
            stalled: 0.0,
            starved: 0.0,
            partial: Vec::new(),
            vm,
            events_at_start,
            memory_at_start: None,
        }
    }

    pub fn call(&mut self) -> Result<f64> {
        if (self.stop)()? {
            return Err(errors::stop_preempted("a stop won before the VM was ready"));
        }
        let stalled = cpu_stalled(self.group.as_deref())?;
        if self.changed.is_none() {
            if self.size.is_none() {
                self.size = Some(std::fs::metadata(&self.console).map_or(0, |meta| meta.len()));
            }
            self.begun = multiplet_kernel::clock::monotonic();
            self.changed = Some(self.begun);
            self.stalled = stalled;
            self.guest_wrote()?;
        } else if self.guest_wrote()? {
            self.changed = Some(multiplet_kernel::clock::monotonic());
            self.stalled = stalled;
        }
        self.starved = stalled - self.stalled;
        self.check_memory()?;
        let idle = self.changed.unwrap_or(self.begun) + self.timeout + self.starved;
        let cap = self.begun + multiplet_config::get().vm.ready_limit_s;
        Ok(idle.min(cap))
    }

    pub fn vm_id(&self) -> &str {
        &self.vm.id
    }

    pub fn oom_kills(&self) -> i64 {
        let Some(baseline) = &self.events_at_start else { return 0 };
        let Some(group) = self.group.as_deref() else { return 0 };
        let now = memory_events(Some(group)).unwrap_or_default();
        let previous = baseline.get("oom_kill").copied().unwrap_or(0);
        now.get("oom_kill").copied().unwrap_or(0) - previous
    }

    pub fn at_own_limit(&self) -> bool {
        let Some(baseline) = &self.events_at_start else { return false };
        let Some(group) = self.group.as_deref() else { return false };
        let now = memory_events(Some(group)).unwrap_or_default();
        ["high", "max"].into_iter().any(|key| now.get(key).copied().unwrap_or(0) > baseline.get(key).copied().unwrap_or(0))
    }

    pub fn check_memory(&mut self) -> Result<()> {
        if self.group.is_none() {
            return Ok(());
        }
        let kills = self.oom_kills();
        if kills > 0 {
            return Err(boot_memory_error(self.vm_id(), &self.vm, &format!("it was killed for memory during boot ({kills} OOM kill(s) in its group)")));
        }
        let stalled = memory_stalled(self.group.as_deref())?;
        match self.memory_at_start {
            None => self.memory_at_start = Some(stalled),
            Some(at_start) if stalled - at_start >= multiplet_config::get().vm.boot_memory_stall_s && self.at_own_limit() => {
                return Err(boot_memory_error(
                    self.vm_id(),
                    &self.vm,
                    &format!("its guest stalled at its memory limit for {} s of its boot", seconds_text(stalled - at_start)),
                ));
            }
            Some(_) => {}
        }
        Ok(())
    }

    pub fn exited(&self, vm_id: &str) -> Error {
        let kills = self.oom_kills();
        if kills > 0 {
            return boot_memory_error(vm_id, &self.vm, &format!("its VMM was killed for memory during boot ({kills} OOM kill(s) in its group)"));
        }
        Error::control(format!("VM {vm_id} exited during boot"))
    }

    pub fn guest_wrote(&mut self) -> Result<bool> {
        let offset = self.size.unwrap_or(0);
        let Some(data) = read_console(&self.console, offset, CONSOLE_READ)? else { return Ok(false) };
        self.size = Some(offset + data.len() as u64);
        let mut joined = std::mem::take(&mut self.partial);
        joined.extend_from_slice(&data);
        let mut lines: Vec<&[u8]> = joined.split(|b| *b == b'\n').collect();
        let partial = lines.pop().unwrap_or(&[]);
        self.partial = partial[partial.len().saturating_sub(4096)..].to_vec();
        if lines.iter().any(|line| find(line, b"systemd[1]: Freezing execution").is_some()) {
            return Err(Error::control(format!(
                "VM {} did not become ready: its systemd froze at boot (\"Freezing execution\"); see {}",
                self.vm_id(),
                self.console.display()
            )));
        }
        Ok(lines.iter().any(|line| !trim_ascii(line).is_empty()))
    }

    pub fn describe(&self) -> String {
        let idle = self.changed.map(|changed| multiplet_kernel::clock::monotonic() - changed).unwrap_or(0.0);
        format!("console idle {} s at {} bytes, {} s of it waiting for a CPU", seconds_text(idle), self.size.unwrap_or(0), seconds_text(self.starved))
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct ConsoleMarker {
    pub seen: bool,
    pub wait_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    guest: Option<Map<String, Value>>,
}

#[derive(Debug, Clone)]
struct Ready {
    guest: Value,
    host_operation: Option<crate::vms::records::HostOperation>,
    ssh_attempts: i64,
    marker: Option<ConsoleMarker>,
}

pub fn ready<H: Peers>(h: &H, work: &Path, vm: &VmSpec, address: &Address, timeout: f64) -> Result<Value> {
    let root = work.join("vms").join(&vm.id);
    let incarnation = record::read(work, &vm.id)?.incarnation;
    let boot = incarnation.as_ref().and_then(|i| i.boot.as_ref());
    let offset = boot.map(|b| b.console_offset);
    let events = boot.map(|b| b.memory_events_at_start.clone());
    let group = incarnation.as_ref().filter(|i| !i.cgroup.is_empty()).map(|i| PathBuf::from(&i.cgroup));
    let mut deadline = Patience::new(root.join("console.log"), group, timeout, Box::new(|| h.stop_requested(work)), offset, vm.clone(), events);
    let waited = (|| {
        let nonce = boot.filter(|b| b.readiness == "console").map(|b| b.boot_nonce.as_str());
        let ready = confirmed(work, vm, nonce, &mut deadline, |deadline, marker| {
            crate::vms::slots::host_operation()?.with(|lease| ready_one(h, work, vm, address, deadline, lease, marker))
        })?;
        let balloon = wait_balloon(work, vm, boot, &mut deadline)?;
        Ok((ready, balloon))
    })();
    let (ready, balloon) = match waited {
        Ok(found) => found,
        Err(error) if errors::recovery_class(&error) == "BootMemory" => {
            if let Err(stop_error) = stop(h, work, &vm.id, address, "kill", &Value::Null) {
                if !(stop_error.is_control() || stop_error.is_os()) {
                    return Err(stop_error);
                }
                eprintln!("VM {}: stopping after a boot without memory failed: {stop_error}", vm.id);
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let mut document = Map::new();
    document.insert("at".into(), serde_json::json!(multiplet_kernel::clock::wall_time()));
    document.insert("metadata".into(), ready.guest.clone());
    if let Some(operation) = ready.host_operation {
        document.insert("host_operation".into(), serde_json::to_value(operation)?);
    }
    document.insert("readiness".into(), (if ready.marker.is_some() { "console" } else { "ssh" }).into());
    document.insert("ssh_attempts".into(), ready.ssh_attempts.into());
    if let Some(marker) = ready.marker { document.insert("marker".into(), serde_json::to_value(marker)?); }
    if let Some(balloon) = balloon { document.insert("balloon".into(), balloon); }
    let boot = boot.map(|b| b.boot_nonce.clone()).unwrap_or_default();
    record::update(work, &vm.id, |held| Ok(held.ready = Some(Confirmed { boot, document })))?;
    Ok(ready.guest)
}

fn wait_marker(work: &Path, vm: &VmSpec, deadline: &mut Patience, grace_s: Option<f64>) -> Result<(Option<Map<String, Value>>, f64)> {
    let grace_s = grace_s.unwrap_or_else(|| multiplet_config::get().vm.ready_marker_grace_s);
    let begun = multiplet_kernel::clock::monotonic();
    let root = work.join("vms").join(&vm.id);
    let mut offset = record::read(work, &vm.id)?.incarnation.and_then(|i| i.boot).map_or(0, |b| b.console_offset);
    loop {
        let (record, next) = scan_console(&root.join("console.log"), offset, &vm.id)?;
        offset = next;
        if record.is_some() {
            return Ok((record, multiplet_kernel::clock::monotonic() - begun));
        }
        if !record::read(work, &vm.id)?.alive() {
            return Err(deadline.exited(&vm.id));
        }
        let now = multiplet_kernel::clock::monotonic();
        let limit = deadline.call()?;
        let grace = deadline.changed.unwrap_or(f64::NAN) + grace_s;
        if now >= grace.min(limit) {
            return Ok((None, multiplet_kernel::clock::monotonic() - begun));
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(multiplet_config::get().vm.ready_marker_poll_s.max(0.0)));
    }
}

fn confirmed(work: &Path, vm: &VmSpec, nonce: Option<&str>, deadline: &mut Patience,
             ssh: impl FnOnce(&mut Patience, Option<&ConsoleMarker>) -> Result<Ready>) -> Result<Ready> {
    let Some(nonce) = nonce else { return ssh(deadline, None) };
    let (mut record, waited) = wait_marker(work, vm, deadline, None)?;
    let metadata = record.as_mut().and_then(|fields| fields.shift_remove("metadata"));
    let matches = !nonce.is_empty() && record.as_ref().and_then(|fields| fields.get("boot")?.as_str()) == Some(nonce);
    let marker = ConsoleMarker { seen: record.is_some(), wait_seconds: waited, guest: record };
    if let Some(guest) = metadata.filter(|_| matches) {
        return Ok(Ready { guest, host_operation: None, ssh_attempts: 0, marker: Some(marker) });
    }
    ssh(deadline, Some(&marker))
}

fn wait_balloon(work: &Path, vm: &VmSpec, boot: Option<&Boot>, deadline: &mut Patience) -> Result<Option<Value>> {
    let Some(boot) = boot.filter(|b| !b.socket.is_empty()) else { return Ok(None) };
    let Some(start_mib) = boot.balloon_start_mib.filter(|n| *n > 0) else { return Ok(None) };
    let sock = Path::new(&boot.socket);
    let begun = multiplet_kernel::clock::monotonic();
    let mut progressed = begun;
    let mut best: Option<i64> = None;
    let mut goal = start_mib;
    loop {
        if !record::read(work, &vm.id)?.alive() {
            return Err(deadline.exited(&vm.id));
        }
        deadline.check_memory()?;
        if (deadline.stop)()? {
            return Err(errors::stop_preempted("a stop won before the VM was ready"));
        }
        let stats = match jail::balloon_stats(sock) {
            Ok(stats) => stats,
            Err(error) if error.is_os() || error.is_control() || error.kind == errors::Kind::Invalid => BalloonStats::default(),
            Err(error) => return Err(error),
        };
        let now = multiplet_kernel::clock::monotonic();
        if let Some(actual) = stats.actual_mib {
            if let Some(target) = stats.target_mib.filter(|target| *target < start_mib) {
                goal = target;
            } else {
                goal = start_mib;
            }
            if actual >= goal {
                return Ok(Some(serde_json::json!({"target_mib": goal, "actual_mib": actual, "wait_seconds": now - begun})));
            }
            if best.is_none_or(|held| actual > held) {
                best = Some(actual);
                progressed = now;
            }
        }
        if now - progressed >= deadline.timeout || now - begun >= multiplet_config::get().vm.ready_limit_s {
            let held = best.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into());
            return Err(Error::control(format!(
                "VM {} did not become ready: its balloon holds {held} of its initial {goal} MiB after {} s, {} s without progress",
                vm.id,
                seconds_text(now - begun),
                seconds_text(now - progressed)
            )));
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(multiplet_config::get().vm.balloon_poll_s.max(0.0)));
    }
}

fn ready_one<H: Peers>(h: &H, work: &Path, vm: &VmSpec, address: &Address, deadline: &mut Patience, lease: &Lease, marker: Option<&ConsoleMarker>) -> Result<Ready> {
    let mut error = String::new();
    let seen = marker.is_some_and(|marker| marker.seen);
    let mut attempts = 0i64;
    loop {
        if multiplet_kernel::clock::monotonic() >= deadline.call()? {
            break;
        }
        if !record::read(work, &vm.id)?.alive() {
            return Err(deadline.exited(&vm.id));
        }
        attempts += 1;
        match ssh_ready(h, work, vm, address, attempts, lease, marker) {
            Ok(ready) => return Ok(ready),
            Err(exc) if errors::is_timeout(&exc) => {
                error = "SSH readiness probe timed out after 8 s".into();
                std::thread::sleep(std::time::Duration::from_secs_f64(if seen { 0.25 } else { 1.0 }));
            }
            Err(exc) if exc.is_control() || exc.is_os() || exc.kind == errors::Kind::Invalid => {
                error = exc.message.trim().to_string();
                std::thread::sleep(std::time::Duration::from_secs_f64(if seen { 0.25 } else { 1.0 }));
            }
            Err(exc) => return Err(exc),
        }
    }
    let mut parts = Vec::new();
    if let Some(marker) = marker.filter(|marker| !marker.seen) {
        parts.push(format!("no ready marker in {} s", seconds_text(marker.wait_seconds)));
    }
    if lease.wait_seconds >= 1.0 {
        parts.push(format!("{} s waiting for a host slot", seconds_text(lease.wait_seconds)));
    }
    parts.push(format!("{attempts} SSH attempts{}", if error.is_empty() { String::new() } else { format!(", last: {error}") }));
    parts.push(deadline.describe());
    Err(Error::control(format!("VM {} did not become ready: {}", vm.id, parts.join("; "))))
}

fn ssh_ready<H: Peers>(h: &H, work: &Path, vm: &VmSpec, address: &Address, attempts: i64, lease: &Lease, marker: Option<&ConsoleMarker>) -> Result<Ready> {
    let mut command = String::new();
    for volume in peers::volume_mounts(work)? {
        command.push_str(&format!("mountpoint -- {} >&2 || exit $?\n", shlex_quote(&volume.mount)));
    }
    command.push_str("test -f /etc/multiplet-vm.json || { echo 'guest identity file missing' >&2; exit 1; }\ncat /etc/multiplet-vm.json");
    let group = host_group(h, work, &vm.id)?;
    let result = guest::ssh(h, address, &work.join("keys/id_ed25519"), &work.join("keys/known_hosts"), &command, 8.0, true, &Value::Null, None, group.as_deref())?;
    let line = result.lines().rev().find(|line| line.starts_with('{')).ok_or_else(|| Error::control("guest identity file missing"))?;
    let value: Value = serde_json::from_str(line).map_err(|_| Error::control("guest identity file is not json"))?;
    if value.get("vm").and_then(Value::as_str) != Some(vm.id.as_str()) {
        return Err(Error::control("guest identity mismatch"));
    }
    Ok(Ready { guest: value, host_operation: Some(lease.record()), ssh_attempts: attempts, marker: marker.cloned() })
}

fn remove_vm_cgroup(incarnation: Option<&Incarnation>) -> Result<()> {
    match incarnation {
        Some(i) if i.resource_contract != 1 => {
            if let Some(validated) = crate::vms::snapshot::validated_sleep_cgroup(&i.cgroup) {
                cgroups::remove_cgroup(Path::new(&validated)).map(|_| ())
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

fn verify_stop_target(
    vm_id: &str,
    identity: &PidIdentity,
    incarnation: Option<&Incarnation>,
    is_root: bool,
) -> Result<()> {
    if let Some(inc) = incarnation {
        if let Some(boot) = inc.boot.as_ref() {
            if is_root || boot.jail.uid >= 65_536 {
                if boot.jail.uid < 65_536 {
                    return Err(Error::control(format!(
                        "VM {vm_id} refuses to kill process (pid {}) with non-jail uid {}",
                        identity.pid, boot.jail.uid
                    )));
                }
                let Some(validated_cg) = crate::vms::snapshot::validated_sleep_cgroup(&inc.cgroup) else {
                    return Err(Error::control(format!(
                        "VM {vm_id} refuses to kill process (pid {}): cgroup {:?} is outside VM cgroup root",
                        identity.pid, inc.cgroup
                    )));
                };
                let ok = jail::verified(identity.pid, boot.jail.uid, Some(Path::new(&validated_cg)))?
                    .is_some_and(|verified| verified == *identity);
                if !ok {
                    return Err(Error::control(format!(
                        "VM {vm_id} refuses to kill unverified process (pid {})",
                        identity.pid
                    )));
                }
                return Ok(());
            }
        }
    }
    if is_root {
        let actual_cg = multiplet_kernel::process::cgroup_of(identity.pid);
        let in_vm_pool = actual_cg
            .as_deref()
            .and_then(|p| p.to_str())
            .and_then(crate::vms::snapshot::validated_sleep_cgroup)
            .is_some();
        if !in_vm_pool {
            return Err(Error::control(format!(
                "VM {vm_id} refuses to kill process (pid {}) outside VM cgroup root",
                identity.pid
            )));
        }
    }
    Ok(())
}

pub fn stop<H: Peers>(h: &H, work: &Path, vm_id: &str, address: &Address, mode: &str, operation_id: &Value) -> Result<StopReport> {
    let sync = match mode {
        "sync" => true,
        "kill" => false,
        _ => return Err(Error::invalid(format!("unknown stop mode {mode}"))),
    };
    let root = work.join("vms").join(vm_id);
    let held = record::read(work, vm_id)?;
    let mut identity = held.process.clone().filter(PidIdentity::alive);
    if identity.is_none() {
        match adopt(work, vm_id)? {
            None => {
                crate::vms::snapshot::remove_snapshot(work, vm_id);
                jail::cleanup(&root)?;
                remove_vm_cgroup(held.incarnation.as_ref())?;
                record::update(work, vm_id, |held| {
                    held.process = None;
                    held.sleeping = None;
                    held.waking_since = None;
                    held.inhibit_until = None;
                    held.inhibit_reason = None;
                    held.sleep_blocked_reason = None;
                    Ok(())
                })?;
                return Ok(StopReport::Already(AlreadyStopped { vm: vm_id.to_string(), already_stopped: true, identity: serde_json::to_value(held.process)? }));
            }
            Some(adopted) => identity = Some(adopted),
        }
    }
    let identity = identity.unwrap();
    let is_root = unsafe { libc::geteuid() } == 0;
    verify_stop_target(vm_id, &identity, held.incarnation.as_ref(), is_root)?;
    let mut synced = false;
    let mut sync_attempt = None;
    if sync {
        let operation = match operation_id {
            Value::Null => None,
            Value::String(id) => Some(id.as_str()),
            _ => return Err(Error::invalid("stop operation ID must be text")),
        };
        let attempt = guest::sync_guest(h, work, vm_id, address, &identity, operation)?;
        synced = attempt.status == crate::vms::records::SyncStatus::Confirmed;
        sync_attempt = Some(attempt);
    }
    verify_stop_target(vm_id, &identity, held.incarnation.as_ref(), is_root)?;
    identity.signal(libc::SIGKILL)?;
    let deadline = multiplet_kernel::clock::monotonic() + multiplet_config::get().vm.stop_kill_wait_s;
    while identity.alive() && multiplet_kernel::clock::monotonic() < deadline {
        std::thread::sleep(std::time::Duration::from_secs_f64(0.1));
    }
    if identity.alive() {
        return Err(Error::control(format!("VM {vm_id} is still alive after SIGKILL; retain its allocation and inspect host cleanup")));
    }
    system::waitpid_nohang(identity.pid)?;
    crate::vms::snapshot::remove_snapshot(work, vm_id);
    jail::cleanup(&root)?;
    remove_vm_cgroup(held.incarnation.as_ref())?;
    record::update(work, vm_id, |held| {
        held.process = None;
        held.sleeping = None;
        held.waking_since = None;
        held.inhibit_until = None;
        held.inhibit_reason = None;
        held.sleep_blocked_reason = None;
        Ok(())
    })?;
    let result = StopReport::Stopped(StopRecord {
        vm: vm_id.to_string(),
        identity,
        sync_confirmed: synced,
        stop_mode: mode.to_string(),
        at: multiplet_kernel::clock::wall_time(),
        sync_attempt,
    });
    Ok(result)
}

pub fn shlex_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".into();
    }
    if text.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod wait_tests {
    #[test]
    fn handoff_wait_backoff() {
        let expected: &[&[f64]] = &[&[0.001], &[0.001, 0.002, 0.004, 0.008, 0.016, 0.032, 0.05, 0.022]];
        for (i, timeout) in [0.001, 0.135].into_iter().enumerate() {
            let (mut elapsed, mut delay) = (0.0, 0.0005);
            let mut delays = Vec::new();
            while elapsed < timeout {
                delay = crate::vms::system::wait_delay(delay, timeout - elapsed);
                elapsed += delay;
                delays.push(delay);
            }
            assert_eq!(delays.len(), expected[i].len());
            for (got, want) in delays.iter().zip(expected[i]) {
                assert!((got - want).abs() < 1e-12, "{got} != {want}");
            }
        }
    }

    #[test]
    fn verify_stop_target_blocks_unverified_pids_for_root_and_jailed_uids() {
        use super::*;
        let me = PidIdentity::of(i64::from(std::process::id())).unwrap();
        let make_inc = |uid: i64, cgroup: &str| -> Incarnation {
            let boot: Boot = serde_json::from_value(serde_json::json!({
                "at": 1.0,
                "socket": "/s",
                "jail": {"id": "mp-000000000000000000000000", "uid": uid, "chroot": "/c", "netns": "/n"},
                "address": {"ip": "10.1.0.2", "gateway": "10.1.0.1", "mac": "06:00:00:00:00:01", "tap": "tap0"},
                "console_offset": 0,
                "disk_model": "clone",
                "readiness": "ssh",
                "boot_nonce": "n1",
                "launch_seconds_cumulative": {},
                "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0},
                "memory_events_at_start": {},
            }))
            .unwrap();
            Incarnation {
                permission: Value::Null,
                cgroup: cgroup.to_string(),
                resource_contract: 1,
                boot: Some(boot),
            }
        };
        let valid_cg = cgroups::cg().join("f1").join("vm0").display().to_string();

        // Root refuses non-jail uid (e.g. forged uid=0 or uid=1).
        let err = verify_stop_target("vm0", &me, Some(&make_inc(0, &valid_cg)), true).unwrap_err();
        assert!(err.message.contains("non-jail uid"), "{err}");
        let err = verify_stop_target("vm0", &me, Some(&make_inc(1, &valid_cg)), true).unwrap_err();
        assert!(err.message.contains("non-jail uid"), "{err}");

        // Root refuses invalid/escaped cgroup.
        let err = verify_stop_target("vm0", &me, Some(&make_inc(1_900_000_001, "/sys/fs/cgroup/system.slice/sshd.service")), true).unwrap_err();
        assert!(err.message.contains("outside VM cgroup root"), "{err}");

        // Root and non-root refuse real jail uid when process fails jail::verified.
        let err = verify_stop_target("vm0", &me, Some(&make_inc(1_900_000_001, &valid_cg)), true).unwrap_err();
        assert!(err.message.contains("unverified process"), "{err}");
        let err = verify_stop_target("vm0", &me, Some(&make_inc(1_900_000_001, &valid_cg)), false).unwrap_err();
        assert!(err.message.contains("unverified process"), "{err}");

        // Root refuses killing a PID with no boot record if the PID is outside VM cgroup root.
        let err = verify_stop_target("vm0", &me, None, true).unwrap_err();
        assert!(err.message.contains("outside VM cgroup root"), "{err}");

        // Non-root hermetic test fixture with uid=1 still passes.
        verify_stop_target("vm0", &me, Some(&make_inc(1, "")), false).unwrap();
    }
}

#[cfg(test)]
#[path = "../../tests/vms_unit/console_readiness.rs"]
mod console_readiness;
