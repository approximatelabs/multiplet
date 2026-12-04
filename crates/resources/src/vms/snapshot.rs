//! Jailed Firecracker VM snapshot sleep and sub-50ms cold wake.
//!
//! Snapshots stay on local NVMe beside the VM (`vms/<id>/snapshot/{vm.snap,vm.mem}`),
//! hole-punched via `FALLOC_FL_PUNCH_HOLE` so unused RAM occupies 0 disk blocks while
//! staying directly `mmap`-able by Firecracker's `PUT /snapshot/load`.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crate::vms::cgroups;
use crate::vms::config::firecracker_config;
use crate::vms::errors::{Error, Result};
use crate::vms::jail;
use crate::vms::lifecycle::{self, StartOptions};
use crate::vms::model::{Address, PidIdentity, Platform, VmSpec};
use crate::vms::peers::{self, Peers};
use crate::vms::record::{self, SleepRecord};
use crate::vms::records::{Boot, Incarnation, IncarnationJail};
use crate::vms::slots::Lease;
use crate::vms::system;

const SNAP_DIR: &str = "snapshot";

fn vsock_control_port() -> u32 {
    multiplet_config::get().sleep.vsock_control_port as u32
}

fn snapshot_dir(work: &Path, vm_id: &str) -> PathBuf {
    work.join("vms").join(vm_id).join(SNAP_DIR)
}

fn validate_safe_component(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
    {
        return Err(Error::control(format!("invalid {label}: {value:?}")));
    }
    Ok(())
}

fn validate_jail_id(jid: &str) -> Result<()> {
    validate_safe_component(jid, "jail id")?;
    if jid.len() > 64 || !jid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return Err(Error::control(format!("invalid jail id: {jid:?}")));
    }
    Ok(())
}

fn has_dot_components(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
}

fn verify_real_dir(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| Error::control(format!("{label} {} unavailable: {e}", path.display())))?;
    if !meta.file_type().is_dir() {
        return Err(Error::control(format!("{label} {} is not a regular directory", path.display())));
    }
    Ok(())
}

fn verify_dir_chain(base: &Path, leaf: &Path, label: &str) -> Result<()> {
    verify_real_dir(base, label)?;
    let rel = leaf
        .strip_prefix(base)
        .map_err(|_| Error::control(format!("{label} {} escapes {}", leaf.display(), base.display())))?;
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                cur.push(seg);
                verify_real_dir(&cur, label)?;
            }
            _ => {
                return Err(Error::control(format!("{label} {} contains invalid path component", leaf.display())));
            }
        }
    }
    Ok(())
}

/// Remove any saved snapshot artifacts for `vm_id`.
pub fn remove_snapshot(work: &Path, vm_id: &str) {
    if validate_safe_component(vm_id, "vm id").is_err() {
        return;
    }
    let dir = snapshot_dir(work, vm_id);
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Pause a running VM, snapshot its state + sparse RAM to local NVMe, kill the VMM,
/// and mark `record::Vm::sleeping` (releasing active RAM/CPU reservations).
///
/// If snapshotting fails after pausing, the VM is resumed before returning the error
/// so the VM is never left wedged in `Paused` state.
pub fn sleep_vm<H: Peers>(
    _h: &H,
    work: &Path,
    vm: &VmSpec,
    config: &Platform,
) -> Result<SleepRecord> {
    validate_safe_component(&vm.id, "vm id")?;
    let held = record::read(work, &vm.id)?;
    let Some(pid_id) = held.process.as_ref().filter(|p| p.alive()).cloned() else {
        return Err(Error::control(format!("VM {} is not running", vm.id)));
    };
    if !held.confirmed_ready() {
        return Err(Error::control(format!("VM {} is not confirmed ready", vm.id)));
    }
    let Some(inc) = held.incarnation.as_ref() else {
        return Err(Error::control(format!("VM {} has no incarnation record", vm.id)));
    };
    let Some(boot) = inc.boot.as_ref() else {
        return Err(Error::control(format!("VM {} has no boot record", vm.id)));
    };

    // Never trust `boot.socket`, `boot.jail.chroot`, `boot.jail.uid`, or `inc.cgroup` from
    // `multiplet`-writable `vm.json`: derive canonical jail paths and UID lease and verify.
    validate_jail_id(&boot.jail.id)?;
    validate_safe_component(&boot.address.tap, "tap")?;
    let validated_cg = validated_sleep_cgroup(&inc.cgroup).ok_or_else(|| {
        Error::control(format!("VM {} cgroup {:?} escapes node cgroup root", vm.id, inc.cgroup))
    })?;

    let vms_dir = work.join("vms");
    verify_real_dir(&vms_dir, "vms directory")?;
    let root = vms_dir.join(&vm.id);
    verify_real_dir(&root, "VM directory")?;

    let expected_place = jail::paths(&root, config, &boot.jail.id)?;
    let recorded_chroot = Path::new(&boot.jail.chroot);
    if has_dot_components(recorded_chroot) || recorded_chroot != expected_place.chroot {
        return Err(Error::control(format!(
            "VM {} chroot {:?} does not match canonical {}",
            vm.id,
            boot.jail.chroot,
            expected_place.chroot.display()
        )));
    }
    let recorded_socket = Path::new(&boot.socket);
    if has_dot_components(recorded_socket) || recorded_socket != expected_place.socket {
        return Err(Error::control(format!(
            "VM {} socket {:?} does not match canonical {}",
            vm.id,
            boot.socket,
            expected_place.socket.display()
        )));
    }
    verify_dir_chain(&expected_place.base, &expected_place.chroot, "jail chroot")?;
    let chroot = expected_place.chroot;
    let sock = expected_place.socket;

    let (uid_base, uid_count) = jail::id_range(config)?;
    let jail_uid = jail::lease(&boot.address.tap, config)?;
    if jail_uid < uid_base || jail_uid >= uid_base + uid_count || boot.jail.uid != jail_uid {
        return Err(Error::control(format!(
            "VM {} jail uid {} does not match canonical lease {}",
            vm.id, boot.jail.uid, jail_uid
        )));
    }

    // Verify the target PID is actually our jailed Firecracker VMM before touching it.
    if jail::verified(pid_id.pid, jail_uid, Some(Path::new(&validated_cg)))?
        .filter(|v| v == &pid_id)
        .is_none()
    {
        return Err(Error::control(format!(
            "VM {} process (pid {}) failed jail verification",
            vm.id, pid_id.pid
        )));
    }

    let fc_path = config
        .firecracker
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::control("platform firecracker is not set"))?;
    let kernel_path = config
        .kernel
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::control("platform kernel is not set"))?;
    let fc_resolved = system::resolve(Path::new(fc_path))?;
    let kernel_resolved = system::resolve(Path::new(kernel_path))?;
    let firecracker_sha256 = jail::file_sha256(&fc_resolved)?;
    let kernel_sha256 = jail::file_sha256(&kernel_resolved)?;

    let out_dir = snapshot_dir(work, &vm.id);
    match fs::symlink_metadata(&out_dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            fs::remove_dir_all(&out_dir).map_err(|e| Error::os(&e, Some(&out_dir)))?;
        }
        Ok(_) => {
            return Err(Error::control(format!(
                "snapshot directory {} is not a regular directory",
                out_dir.display()
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::os(&e, Some(&out_dir))),
    }
    multiplet_kernel::fs::mkdirs(&out_dir)?;
    verify_real_dir(&out_dir, "snapshot directory")?;

    jail::pause_vm(&sock)?;
    let created = jail::snapshot_create(&sock, &chroot, &out_dir, jail_uid, jail_uid, false);
    let (snap_dst, mem_dst) = match created {
        Ok(pair) => pair,
        Err(err) => {
            remove_snapshot(work, &vm.id);
            let _ = jail::resume_vm(&sock);
            return Err(err);
        }
    };

    // Snapshot is durably stored in `out_dir` (inheriting the fleet's XFS quota). Re-verify
    // the VMM PID right before SIGKILL, then confirm exit before releasing `r.process` or
    // cleaning the jail (`record.rs` invariant).
    let verified_pid = jail::verified(pid_id.pid, jail_uid, Some(Path::new(&validated_cg)))?
        .filter(|v| v == &pid_id)
        .ok_or_else(|| {
            Error::control(format!(
                "VM {} Firecracker process (pid {}) failed jail verification before SIGKILL",
                vm.id, pid_id.pid
            ))
        })?;
    let _ = verified_pid.signal(libc::SIGKILL);
    let deadline = multiplet_kernel::clock::monotonic() + 5.0;
    while verified_pid.alive() && multiplet_kernel::clock::monotonic() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = system::waitpid_nohang(verified_pid.pid);
    if verified_pid.alive() {
        return Err(Error::control(format!(
            "VM {} Firecracker process (pid {}) did not exit within 5s after SIGKILL; keeping process ownership",
            vm.id, verified_pid.pid
        )));
    }
    let _ = jail::cleanup(&root);

    // Hole-punch zero pages so a 2 GiB guest takes ~150-250 MiB sparse on NVMe while
    // staying directly mmap-able on wake.
    let sparse_bytes = jail::dig_holes(&mem_dst).unwrap_or_else(|_| {
        fs::metadata(&mem_dst).map(|m| m.len()).unwrap_or(0)
    });

    let sleep_rec = SleepRecord {
        at: multiplet_kernel::clock::wall_time(),
        snap_path: snap_dst.display().to_string(),
        mem_path: mem_dst.display().to_string(),
        sparse_bytes,
        firecracker: fc_resolved.display().to_string(),
        firecracker_sha256,
        kernel: kernel_resolved.display().to_string(),
        kernel_sha256,
        boot_nonce: boot.boot_nonce.clone(),
        disk_model: boot.disk_model.clone(),
        address: boot.address.clone(),
        cgroup: validated_cg,
    };

    record::update(work, &vm.id, |r| {
        r.process = None;
        r.waking_since = None;
        r.sleep_blocked_reason = None;
        r.sleeping = Some(sleep_rec.clone());
        Ok(())
    })?;
    Ok(sleep_rec)
}

/// Whether a snapshot-restore error is an authority, preemption, or admission refusal
/// rather than a broken snapshot. Such errors must preserve the saved snapshot intact
/// instead of deleting it and falling back to a cold boot.
fn preserves_snapshot(err: &Error) -> bool {
    matches!(
        err.kind,
        multiplet_kernel::Kind::Refused
            | multiplet_kernel::Kind::Stale
            | multiplet_kernel::Kind::Preempted
            | multiplet_kernel::Kind::NotAuthority
            | multiplet_kernel::Kind::Busy
            | multiplet_kernel::Kind::Capacity
    ) || matches!(
        crate::vms::errors::recovery_class(err),
        "PermissionStale" | "StopPreempted" | "GateRefused" | "NotAuthority" | "Capacity"
    )
}

/// Validate a cgroup path recorded in `SleepRecord`: must be an absolute, canonical-component
/// path strictly beneath the node's VM cgroup root (`cgroups::cg()`), with no `..`, `.`, or NUL.
pub fn validated_sleep_cgroup(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.as_bytes().contains(&0) {
        return None;
    }
    let path = Path::new(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
    {
        return None;
    }
    let root = cgroups::cg();
    if !system::is_relative_to(path, &root) || path == root {
        return None;
    }
    Some(raw.to_owned())
}

fn require_regular_file(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| Error::control(format!("snapshot {label} missing")))?;
    if !meta.file_type().is_file() {
        return Err(Error::control(format!("snapshot {label} is not a regular file")));
    }
    Ok(())
}

fn effective_wake_vm(vm: &VmSpec, snap: &SleepRecord) -> VmSpec {
    let mut vm_eff = vm.clone();
    if vm_eff
        .cgroup
        .as_deref()
        .is_some_and(|cg| validated_sleep_cgroup(cg).is_none())
    {
        vm_eff.cgroup = None;
    }
    if vm_eff.cgroup.is_none() {
        vm_eff.cgroup = validated_sleep_cgroup(&snap.cgroup);
    }
    if vm_eff.memory_nodes.is_empty() {
        vm_eff.memory_nodes = vec![0];
    }
    vm_eff
}

/// Wake a sleeping VM from its jailed snapshot, syncing its wall clock immediately.
///
/// If the snapshot is missing, version-mismatched (Firecracker or kernel SHA changed),
/// or fails to load, cleans up the stale snapshot and falls back transparently to a
/// fresh `lifecycle::start_with_lease` cold boot from the intact `upper.ext4` overlay disk.
/// Authority, preemption, and admission errors preserve the saved snapshot intact.
#[allow(clippy::too_many_arguments)]
pub fn wake_vm<H: Peers>(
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
    let held = record::read(work, &vm.id)?;
    if let Some(pid) = held.process.as_ref().filter(|p| p.alive()).cloned() {
        return Ok(pid);
    }
    let Some(snap) = held.sleeping.clone() else {
        return lifecycle::start_with_lease(h, uid, work, vm, address, config, image, lease, options);
    };

    let now = multiplet_kernel::clock::wall_time();
    let _ = record::update(work, &vm.id, |r| {
        r.waking_since = Some(now);
        Ok(())
    });

    let vm_eff = effective_wake_vm(vm, &snap);

    match restore_from_snapshot(h, uid, work, &vm_eff, address, config, image, lease, options, &snap) {
        Ok(id) => Ok(id),
        Err(err) if preserves_snapshot(&err) => {
            let _ = record::update(work, &vm.id, |r| {
                r.waking_since = None;
                Ok(())
            });
            Err(err)
        }
        Err(err) => {
            eprintln!("snapshot wake for VM {} failed ({err}); falling back to cold boot", vm.id);
            remove_snapshot(work, &vm.id);
            let _ = record::update(work, &vm.id, |r| {
                r.sleeping = None;
                r.waking_since = None;
                Ok(())
            });
            let id = lifecycle::start_with_lease(h, uid, work, &vm_eff, address, config, image, lease, options)?;
            lifecycle::ready(h, work, &vm_eff, address, 60.0)?;
            Ok(id)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn restore_from_snapshot<H: Peers>(
    h: &H,
    uid: &str,
    work: &Path,
    vm: &VmSpec,
    address: &Address,
    config: &Platform,
    image: &Path,
    lease: &Lease,
    options: &StartOptions,
    snap: &SleepRecord,
) -> Result<PidIdentity> {
    if !snap.cgroup.is_empty() && validated_sleep_cgroup(&snap.cgroup).is_none() {
        return Err(Error::control("snapshot cgroup escapes node cgroup root"));
    }

    // Never trust self-attested paths from SleepRecord: derive snapshot artifact paths from
    // the canonical VM directory and verify neither the directory nor its files are symlinks.
    let dir = snapshot_dir(work, &vm.id);
    let dir_meta = fs::symlink_metadata(&dir)
        .map_err(|_| Error::control("snapshot directory missing"))?;
    if !dir_meta.file_type().is_dir() {
        return Err(Error::control("snapshot directory is not a regular directory"));
    }
    let snap_path = dir.join("vm.snap");
    let mem_path = dir.join("vm.mem");
    require_regular_file(&snap_path, "state file")?;
    require_regular_file(&mem_path, "memory file")?;

    // Resolve Firecracker and kernel strictly from root-owned Platform config (never snap.*),
    // then verify exact SHA-256 match against the saved SleepRecord.
    let fc_cfg = config
        .firecracker
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::control("platform firecracker is not set"))?;
    let fc_path = system::resolve(Path::new(fc_cfg))?;
    let kernel_cfg = config
        .kernel
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::control("platform kernel is not set"))?;
    let kernel_path = system::resolve(Path::new(kernel_cfg))?;
    if jail::file_sha256(&fc_path)? != snap.firecracker_sha256 {
        return Err(Error::control("firecracker binary digest mismatch"));
    }
    if jail::file_sha256(&kernel_path)? != snap.kernel_sha256 {
        return Err(Error::control("kernel digest mismatch"));
    }

    let permission = &options.permission;
    h.authority_check(work, "start", permission, Some(&vm.id))?;
    jail::jailer(config)?;

    let (disk, upper, features) = crate::vms::disks::boot_disks(h, work, &vm.id, image)?;
    if !h.tap_ready(address)? {
        h.tap(address)?;
    }
    let jail_uid = jail::lease(&address.tap, config)?;
    let netns = peers::netns_path(address);
    if !jail::own_tap(&netns, jail_uid, jail_uid, 10.0)? {
        return Err(Error::control(format!("VM {} tap is still held by an exited VMM", vm.id)));
    }
    h.shape(address, &vm.network())?;

    let volumes = peers::volume_mounts(work)?;
    let fc = firecracker_config(
        uid,
        vm,
        address,
        config,
        &disk,
        options.balloon_mib,
        upper.as_deref(),
        None,
        &volumes,
        &features,
    )?;

    let root = work.join("vms").join(&vm.id);
    let jid = jail::jail_id(uid, &vm.id);
    let expected_group = peers::vm_handle(&cgroups::cg(), uid, vm)?;
    let place = jail::prepare_restore(
        h,
        &root,
        &jid,
        config,
        Some(&fc_path),
        Some(&kernel_path),
        &fc.drives,
        &snap_path,
        &mem_path,
        jail_uid,
        jail_uid,
        &expected_group,
        &netns,
    )?;
    let sock = place.socket.clone();

    let console = root.join("console.log");
    let mut log = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&console)
        .map_err(|e| Error::os(&e, Some(&console)))?;
    let console_offset = log.seek(SeekFrom::End(0)).map_err(|e| Error::os(&e, Some(&console)))?;
    let log = Arc::new(log);

    let numa: Vec<String> = if vm.memory_nodes.is_empty() {
        Vec::new()
    } else {
        vec![
            "numactl".to_string(),
            format!(
                "{}{}",
                if vm.memory_policy.as_deref() == Some("preferred") {
                    "--preferred="
                } else {
                    "--interleave="
                },
                system::cpulist(&vm.memory_nodes)
            ),
        ]
    };

    let (sender, receiver) = mpsc::sync_channel(1);
    let host = h.clone();
    let launch: peers::Admission = {
        let log = Arc::clone(&log);
        let (uid, vm_id, jid) = (uid.to_string(), vm.id.clone(), jid.clone());
        let (vm, config, permission) = (vm.clone(), config.clone(), permission.clone());
        let (base, netns, work) = (place.base.clone(), netns.clone(), work.to_path_buf());
        let expected_group = expected_group.clone();
        let fc_path = fc_path.clone();
        let numa = numa.clone();
        Box::new(move |_| -> Result<()> {
            let h = &host;
            let group = cgroups::guest_group(h, &uid, &vm)?;
            if group != expected_group {
                return Err(Error::control(format!("VM {vm_id} group mismatch")));
            }
            if !permission.is_null() {
                h.execution_meter_ensure(&work, &vm, &permission)?;
            }
            let mut argv = numa.clone();
            argv.extend(jail::argv_restore(
                &config,
                Some(&fc_path),
                &jid,
                jail_uid,
                jail_uid,
                &base,
                &group,
                &netns,
            )?);
            let process = lifecycle::spawn_in(&group, &argv, &log, &mut |pid| {
                let Some(identity) = PidIdentity::of(pid) else {
                    return Err(Error::control(format!("VM {vm_id} jailer has no process identity")));
                };
                record::update(&work, &vm_id, |r| Ok(r.process = Some(identity)))
            })?;
            sender
                .send((group, process))
                .map_err(|_| Error::control("authority lost snapshot wake launch"))
        })
    };
    let admitted = h.authority_admit(work, "start", permission, Some(&vm.id), launch);
    if let Some(log) = Arc::into_inner(log) {
        multiplet_kernel::fs::close_file(log)?;
    }
    admitted?;
    let (group, mut process) = receiver
        .recv()
        .map_err(|_| Error::control("authority admit did not run snapshot wake"))?;

    let identity = match jail::handoff(&mut process, &place, jail_uid, &group, Some(10.0)) {
        Ok(identity) => identity,
        Err(err) => {
            if process.returncode().is_none() {
                let _ = system::signal_child_group(process.pid(), process.returncode(), libc::SIGKILL);
                let _ = process.wait(Some(3.0));
            }
            let mut live_targets: Vec<PidIdentity> = Vec::new();
            if let Ok(Some(vmm_pid)) = jail::read_pid(&place.pid_file) {
                if let Ok(Some(vmm_id)) = jail::verified(vmm_pid, jail_uid, Some(&group)) {
                    live_targets.push(vmm_id);
                }
            }
            if let Ok(held_now) = record::read(work, &vm.id) {
                if let Some(rec_id) = held_now.process.filter(PidIdentity::alive) {
                    if !live_targets.contains(&rec_id) {
                        live_targets.push(rec_id);
                    }
                }
            }
            if live_targets.is_empty() {
                let _ = jail::cleanup(&root);
                let _ = record::update(work, &vm.id, |r| {
                    r.process = None;
                    Ok(())
                });
                return Err(err);
            }
            let mut final_err = err;
            for target in &live_targets {
                final_err = terminate_restore_vmm(work, &vm.id, &root, target, 3.0, final_err);
                if preserves_snapshot(&final_err) {
                    return Err(final_err);
                }
            }
            return Err(final_err);
        }
    };
    let _ = record::update(work, &vm.id, |r| {
        r.process = Some(identity.clone());
        Ok(())
    });
    cgroups::set_oom_score(identity.pid, cgroups::OOM_SCORE_VM);

    // Wait briefly for API socket, then load snapshot & resume vCPUs!
    let sock_deadline = multiplet_kernel::clock::monotonic() + 5.0;
    while !sock.exists() && multiplet_kernel::clock::monotonic() < sock_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    if let Err(err) = jail::snapshot_load(&sock, true) {
        // Crucial: terminate the freshly-spawned unconfigured Firecracker VMM and confirm
        // exit before cleaning up its jail or clearing `r.process`; if it stays alive, refuse
        // cold-boot fallback so a second VMM is never spawned on top of a live VMM.
        return Err(terminate_restore_vmm(work, &vm.id, &root, &identity, 3.0, err));
    }
    // Settle CPU cgroup from booting burst back to steady-state quota immediately after resume.
    let _ = cgroups::settle_cpu(h, uid, vm);

    // Sync guest wall clock (try fast virtio-vsock first, fall back to SSH).
    let vsock_uds = place.chroot.join(jail::VSOCK);
    let _ = sync_guest_clock(&vsock_uds, work, address);

    let boot = Boot {
        at: multiplet_kernel::clock::wall_time(),
        socket: sock.display().to_string(),
        jail: IncarnationJail {
            id: jid,
            uid: jail_uid,
            chroot: place.chroot.display().to_string(),
            netns: netns.display().to_string(),
        },
        address: address.clone(),
        console_offset,
        disk_model: snap.disk_model.clone(),
        readiness: "snapshot".into(),
        boot_nonce: snap.boot_nonce.clone(),
        launch_seconds_cumulative: Default::default(),
        host_operation: lease.record(),
        balloon_start_mib: fc.balloon.as_ref().map(|b| b.amount_mib),
        memory_events_at_start: lifecycle::memory_events(Some(&group))?,
    };
    let incarnation = Incarnation {
        permission: permission.clone(),
        cgroup: group.display().to_string(),
        resource_contract: 1,
        boot: Some(boot),
    };
    record::update(work, &vm.id, |r| {
        r.process = Some(identity.clone());
        r.incarnation = Some(incarnation);
        r.sleeping = None;
        r.waking_since = None;
        r.sleep_blocked_reason = None;
        Ok(())
    })?;

    // Free local NVMe snapshot files once the VMM has loaded and resumed.
    remove_snapshot(work, &vm.id);
    Ok(identity)
}

/// Terminate a restore VMM after a failed handoff or `snapshot_load`, waiting up to `wait_s`
/// for exit. Only if the process is confirmed dead does this clean up the jail and clear
/// `r.process = None`. If the process remains alive, process ownership and jail are preserved
/// and a `Kind::Busy` error is returned so `wake_vm` refuses cold-boot fallback.
fn terminate_restore_vmm(
    work: &Path,
    vm_id: &str,
    root: &Path,
    identity: &PidIdentity,
    wait_s: f64,
    cause: Error,
) -> Error {
    terminate_restore_vmm_with(
        work,
        vm_id,
        root,
        identity,
        wait_s,
        cause,
        |id| id.signal(libc::SIGKILL).map(|_| ()),
        PidIdentity::alive,
    )
}

#[allow(clippy::too_many_arguments)]
fn terminate_restore_vmm_with(
    work: &Path,
    vm_id: &str,
    root: &Path,
    identity: &PidIdentity,
    wait_s: f64,
    cause: Error,
    mut send_kill: impl FnMut(&PidIdentity) -> Result<()>,
    mut is_alive: impl FnMut(&PidIdentity) -> bool,
) -> Error {
    let _ = send_kill(identity);
    let kill_deadline = multiplet_kernel::clock::monotonic() + wait_s;
    while is_alive(identity) && multiplet_kernel::clock::monotonic() < kill_deadline {
        let _ = system::waitpid_nohang(identity.pid);
        if !is_alive(identity) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = system::waitpid_nohang(identity.pid);
    if is_alive(identity) {
        let _ = record::update(work, vm_id, |r| {
            r.process = Some(identity.clone());
            Ok(())
        });
        return Error::new(
            multiplet_kernel::Kind::Busy,
            format!(
                "VM {vm_id} restore VMM (pid {}) stayed alive after SIGKILL ({cause}); keeping process ownership and refusing cold-boot fallback",
                identity.pid
            ),
        );
    }
    let _ = jail::cleanup(root);
    let _ = record::update(work, vm_id, |r| {
        r.process = None;
        Ok(())
    });
    cause
}

const SSH_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const SSH_MAX_STDOUT_BYTES: usize = 4096;

fn verified_ssh_key(work: &Path) -> std::result::Result<(PathBuf, PathBuf), String> {
    let keys_dir = work.join("keys");
    let dir_meta = fs::symlink_metadata(&keys_dir)
        .map_err(|_| "guest SSH keys directory unavailable".to_string())?;
    if !dir_meta.file_type().is_dir() {
        return Err("guest SSH keys directory is not a real directory".into());
    }
    let key = keys_dir.join("id_ed25519");
    let key_meta = fs::symlink_metadata(&key)
        .map_err(|_| "guest SSH key unavailable".to_string())?;
    if !key_meta.file_type().is_file() {
        return Err("guest SSH key is not a regular file".into());
    }
    let known = keys_dir.join("known_hosts");
    if let Ok(known_meta) = fs::symlink_metadata(&known) {
        if !known_meta.file_type().is_file() {
            return Err("guest SSH known_hosts is not a regular file".into());
        }
    }
    Ok((key, known))
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn run_bounded_command(
    cmd: &mut std::process::Command,
    timeout: Duration,
    max_stdout: usize,
) -> std::result::Result<(std::process::ExitStatus, Vec<u8>), String> {
    use std::os::fd::AsRawFd;
    use std::process::Stdio;
    use std::time::Instant;

    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    if max_stdout > 0 {
        cmd.stdout(Stdio::piped());
    } else {
        cmd.stdout(Stdio::null());
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let mut stdout_opt = child.stdout.take();
    if let Some(ref stdout) = stdout_opt {
        if let Err(e) = set_nonblocking(stdout.as_raw_fd()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("fcntl nonblock failed: {e}"));
        }
    }

    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut scratch = [0u8; 4096];

    loop {
        let now = Instant::now();
        if now >= deadline {
            drop(stdout_opt);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("command timed out after {:.1}s", timeout.as_secs_f64()));
        }
        let remaining = deadline.saturating_duration_since(now);

        if let Some(ref mut stdout) = stdout_opt {
            let poll_ms = remaining
                .min(Duration::from_millis(50))
                .as_millis()
                .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, poll_ms.max(1)) };
            if ready > 0 {
                for _ in 0..16 {
                    if Instant::now() >= deadline {
                        break;
                    }
                    match stdout.read(&mut scratch) {
                        Ok(0) => {
                            stdout_opt = None;
                            break;
                        }
                        Ok(n) => {
                            if out.len() < max_stdout {
                                let take = (max_stdout - out.len()).min(n);
                                out.extend_from_slice(&scratch[..take]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            stdout_opt = None;
                            break;
                        }
                    }
                }
            }
        } else {
            match child.try_wait() {
                Ok(Some(status)) => return Ok((status, out)),
                Ok(None) => {
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("wait failed: {e}"));
                }
            }
        }
    }
}

fn guest_ssh_command(key: &Path, known: &Path, ip: &str, remote_cmd: &str) -> std::process::Command {
    let target = format!("agent@{ip}");
    let mut cmd = std::process::Command::new("ssh");
    cmd.args([
        "-F", "/dev/null",
        "-T",
        "-o", "BatchMode=yes",
        "-o", "IdentitiesOnly=yes",
        "-o", "IdentityAgent=none",
        "-o", "ConnectTimeout=2",
        "-o", "StrictHostKeyChecking=accept-new",
        "-o", &format!("UserKnownHostsFile={}", known.display()),
        "-i", &key.display().to_string(),
        "--",
        &target,
        remote_cmd,
    ]);
    cmd
}

/// Send a one-line Firecracker vsock request (`CONNECT <port>\n` + payload) and read reply.
pub fn vsock_request(uds_path: &Path, port: u32, payload: &str, timeout: Duration) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    let meta = fs::symlink_metadata(uds_path).ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    let mut stream = UnixStream::connect(uds_path).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream.write_all(format!("CONNECT {port}\n").as_bytes()).ok()?;
    let mut hdr = Vec::with_capacity(32);
    let mut b = [0u8; 1];
    while hdr.len() < 64 {
        if stream.read(&mut b).ok()? == 0 {
            return None;
        }
        hdr.push(b[0]);
        if b[0] == b'\n' {
            break;
        }
    }
    if !hdr.starts_with(b"OK ") {
        return None;
    }
    stream.write_all(payload.as_bytes()).ok()?;
    let mut out = String::new();
    let _ = stream.take(4096).read_to_string(&mut out);
    Some(out)
}

/// Sync the guest wall clock after a snapshot wake: fast virtio-vsock first (<15 ms),
/// else bounded direct SSH `sudo -n date -u -s @<epoch>` (~20–200 ms).
fn sync_guest_clock(vsock_uds: &Path, work: &Path, address: &Address) -> bool {
    let now = multiplet_kernel::clock::wall_time();
    if let Some(reply) = vsock_request(
        vsock_uds,
        vsock_control_port(),
        &format!("clock {now:.6}\n"),
        Duration::from_millis(500),
    ) {
        if reply.trim().starts_with("ok") {
            return true;
        }
    }
    let Ok((key, known)) = verified_ssh_key(work) else {
        return false;
    };
    let mut cmd = guest_ssh_command(
        &key,
        &known,
        &address.ip,
        &format!("sudo -n date -u -s @{now:.6} >/dev/null 2>&1 || true"),
    );
    run_bounded_command(&mut cmd, SSH_CMD_TIMEOUT, 0).is_ok_and(|(s, _)| s.success())
}

/// Ask the guest whether it is safe to sleep (zero active non-loopback ESTABLISHED TCP
/// sockets and zero held POSIX/FLOCK locks on NFS mounts).
///
/// Returns `Ok(None)` when safe to sleep, `Ok(Some(reason))` when blocked, or `Err` if
/// the guest could not be probed (fail-safe: caller refuses sleep on probe error!).
pub fn probe_guest_sleep_safety(vsock_uds: &Path, work: &Path, address: &Address) -> std::result::Result<Option<String>, String> {
    if let Some(reply) = vsock_request(vsock_uds, vsock_control_port(), "sleep_check\n", Duration::from_millis(500)) {
        let trimmed = reply.trim();
        if trimmed == "ok" {
            return Ok(None);
        }
        if let Some(reason) = trimmed.strip_prefix("busy:") {
            return Ok(Some(reason.trim().to_owned()));
        }
    }
    let (key, known) = verified_ssh_key(work)?;
    // Check /proc/locks (excluding local root/tmpfs locks; check shared NFS locks via mountinfo)
    // and /proc/net/tcp{,6} for ESTABLISHED (state 01) sockets other than loopback, SSH (0016),
    // and NFS (0801). Pure POSIX awk works on mawk/gawk and avoids any guest Python dependency.
    let script = r#"
files=""
for f in /proc/net/tcp /proc/net/tcp6 /proc/self/mountinfo /proc/locks; do
    [ -r "$f" ] && files="$files $f"
done
awk '
function hex2dec(h,    i, c, v) {
    h = tolower(h); v = 0
    for (i = 1; i <= length(h); i++) {
        c = index("0123456789abcdef", substr(h, i, 1)) - 1
        if (c < 0) return -1
        v = v * 16 + c
    }
    return v
}
BEGIN { est = 0; nfs_lock = 0 }
FILENAME ~ /^\/proc\/net\/tcp6?$/ {
    if (FNR == 1 || $4 != "01") next
    split($2, loc, ":")
    split($3, rem, ":")
    if (loc[1] ~ /0100007F$/ || rem[1] ~ /0100007F$/) next
    if (loc[1] == "00000000000000000000000001000000" || rem[1] == "00000000000000000000000001000000") next
    if (loc[2] == "0016" || rem[2] == "0801") next
    est++
    next
}
FILENAME == "/proc/self/mountinfo" {
    if (index($0, " - nfs4 ") > 0) nfs[$3] = 1
    next
}
FILENAME == "/proc/locks" {
    if (NF >= 6) {
        split($6, dev, ":")
        if (length(dev) >= 2) {
            maj = hex2dec(dev[1]); min = hex2dec(dev[2])
            if (maj >= 0 && min >= 0 && ((maj ":" min) in nfs)) { nfs_lock = 1 }
        }
    }
}
END {
    if (est > 0) {
        printf "busy:active_tcp_connections=%d\n", est
    } else if (nfs_lock) {
        print "busy:active_nfs_lock"
    } else {
        print "ok"
    }
}
' $files
"#;
    let mut cmd = guest_ssh_command(&key, &known, &address.ip, script);
    let (status, stdout) = run_bounded_command(&mut cmd, SSH_CMD_TIMEOUT, SSH_MAX_STDOUT_BYTES)
        .map_err(|e| format!("probe failed: {e}"))?;
    if !status.success() {
        return Err(format!("probe exit {status}"));
    }
    let text = String::from_utf8_lossy(&stdout);
    let line = text.lines().last().unwrap_or("").trim();
    if line == "ok" {
        Ok(None)
    } else if let Some(reason) = line.strip_prefix("busy:") {
        Ok(Some(reason.trim().to_owned()))
    } else {
        Err(format!("unexpected probe output: {line}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vms::model::VmNetwork;
    use std::collections::BTreeSet;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct FakePeers {
        authority_err: Arc<Mutex<Option<Error>>>,
        authority_calls: Arc<Mutex<usize>>,
    }

    impl FakePeers {
        fn new(err: Option<Error>) -> Self {
            Self {
                authority_err: Arc::new(Mutex::new(err)),
                authority_calls: Arc::new(Mutex::new(0)),
            }
        }
        fn calls(&self) -> usize {
            *self.authority_calls.lock().unwrap()
        }
    }

    impl Peers for FakePeers {
        fn guest_features(&self, _: &Path) -> BTreeSet<String> { BTreeSet::new() }
        fn renew_guest_boot(&self, _: &Path, _: &Platform) -> Result<bool> { Ok(false) }
        fn tap_ready(&self, _: &Address) -> Result<bool> { Ok(true) }
        fn tap(&self, _: &Address) -> Result<()> { Ok(()) }
        fn shape(&self, _: &Address, _: &VmNetwork) -> Result<()> { Ok(()) }
        fn authority_check(&self, _: &Path, _: &str, _: &serde_json::Value, _: Option<&str>) -> Result<()> {
            *self.authority_calls.lock().unwrap() += 1;
            if let Some(err) = self.authority_err.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(())
        }
        fn authority_effect(&self, _: &Path, _: &str, _: &serde_json::Value, _: Option<&str>, body: &mut dyn FnMut() -> Result<()>) -> Result<()> {
            body()
        }
        fn authority_admit(&self, _: &Path, _: &str, _: &serde_json::Value, _: Option<&str>, _: peers::Admission) -> Result<()> {
            Err(Error::control("not implemented in test"))
        }
        fn execution_meter_ensure(&self, _: &Path, _: &VmSpec, _: &serde_json::Value) -> Result<()> { Ok(()) }
        fn stop_requested(&self, _: &Path) -> Result<bool> { Ok(false) }
        fn inherit_off(&self, _: &Path) -> Result<bool> { Ok(false) }
        fn enforce_guest(&self, group: &Path, _: &VmSpec, _: bool) -> Result<PathBuf> { Ok(group.to_path_buf()) }
        fn enforce_cpu(&self, _: &Path, _: &VmSpec) -> Result<()> { Ok(()) }
        fn safe_memory_cap(&self, _: &Path, _: i64) -> Result<()> { Ok(()) }
        fn harness_place(&self, root: &Path, uid: &str) -> Result<(PathBuf, PathBuf)> { Ok((root.to_path_buf(), root.join(uid))) }
        fn harness(&self, _: &Path, _: &str) -> Result<(Option<PathBuf>, Option<PathBuf>)> { Ok((None, None)) }
        fn release_harness(&self, _: &Path, _: &str) -> Result<bool> { Ok(true) }
        fn profile(&self, _: &Platform) -> Result<peers::Profile> { Ok(peers::Profile::default()) }
        fn root_cpuset(&self) -> Result<(Vec<i64>, Vec<i64>)> { Ok((vec![0], vec![0])) }
    }

    fn test_vm() -> VmSpec {
        serde_json::from_value(serde_json::json!({
            "id": "vm0",
            "memoryMiB": 512,
            "vcpu": 1
        }))
        .unwrap()
    }

    fn test_address() -> Address {
        serde_json::from_value(serde_json::json!({
            "tap": "tap0",
            "ip": "10.0.0.2",
            "gateway": "10.0.0.1",
            "mac": "02:00:00:00:00:01"
        }))
        .unwrap()
    }

    fn test_lease() -> Lease {
        Lease { index: 0, limit: 1, wait_seconds: 0.0 }
    }

    fn write_sleep_fixture(
        work: &Path,
        fc_bin: &Path,
        kernel_bin: &Path,
        override_snap_fc: Option<&Path>,
        override_snap_path: Option<&Path>,
        cgroup: &str,
    ) -> SleepRecord {
        let dir = snapshot_dir(work, "vm0");
        fs::create_dir_all(&dir).unwrap();
        let snap_file = dir.join("vm.snap");
        let mem_file = dir.join("vm.mem");
        fs::write(&snap_file, b"snap-bytes").unwrap();
        fs::write(&mem_file, b"mem-bytes").unwrap();
        let rec = SleepRecord {
            at: 100.0,
            snap_path: override_snap_path.unwrap_or(&snap_file).display().to_string(),
            mem_path: mem_file.display().to_string(),
            sparse_bytes: 9,
            firecracker: override_snap_fc.unwrap_or(fc_bin).display().to_string(),
            firecracker_sha256: jail::file_sha256(override_snap_fc.unwrap_or(fc_bin)).unwrap(),
            kernel: kernel_bin.display().to_string(),
            kernel_sha256: jail::file_sha256(kernel_bin).unwrap(),
            boot_nonce: "nonce1".into(),
            disk_model: "overlay".into(),
            address: test_address(),
            cgroup: cgroup.into(),
        };
        record::update(work, "vm0", |r| {
            r.sleeping = Some(rec.clone());
            Ok(())
        })
        .unwrap();
        rec
    }

    #[test]
    fn dig_holes_punches_zero_blocks_and_preserves_nonzero_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.bin");
        let mut data = vec![0u8; 4 * 1024 * 1024]; // 4 MiB mostly zero
        data[0..16].copy_from_slice(b"HEADER_BYTES_123");
        data[3 * 1024 * 1024..3 * 1024 * 1024 + 16].copy_from_slice(b"TAIL_MARKER_9876");
        fs::write(&path, &data).unwrap();

        let sparse = jail::dig_holes(&path).unwrap();
        let read_back = fs::read(&path).unwrap();
        assert_eq!(read_back.len(), data.len());
        assert_eq!(&read_back[0..16], b"HEADER_BYTES_123");
        assert_eq!(&read_back[3 * 1024 * 1024..3 * 1024 * 1024 + 16], b"TAIL_MARKER_9876");
        assert!(read_back[64 * 1024..2 * 1024 * 1024].iter().all(|&b| b == 0));
        // Sparse allocation should be well under the 4 MiB apparent size on ext4/xfs/tmpfs.
        assert!(sparse < 2 * 1024 * 1024, "expected sparse < 2 MiB, got {sparse}");
    }

    #[test]
    fn validated_sleep_cgroup_rejects_traversal_and_outside_roots() {
        let root = cgroups::cg();
        let valid = root.join("fleet-uid").join("vm0");
        assert_eq!(
            validated_sleep_cgroup(&valid.display().to_string()),
            Some(valid.display().to_string())
        );
        assert_eq!(validated_sleep_cgroup(""), None);
        assert_eq!(validated_sleep_cgroup(&root.display().to_string()), None);
        assert_eq!(
            validated_sleep_cgroup(&format!("{}/../escape", root.display())),
            None
        );
        assert_eq!(validated_sleep_cgroup("/etc/passwd"), None);
        assert_eq!(validated_sleep_cgroup("relative/vm0"), None);
        assert_eq!(
            validated_sleep_cgroup(&format!("{}/uid\0/vm0", root.display())),
            None
        );
    }

    #[test]
    fn wake_vm_preserves_snapshot_on_authority_and_preemption_errors() {
        for err in [
            Error::new(multiplet_kernel::Kind::Stale, "stale permission"),
            Error::new(multiplet_kernel::Kind::Refused, "gate refused"),
            crate::vms::errors::stop_preempted("stop won"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path().join("projects/f1");
            fs::create_dir_all(&work).unwrap();
            let fc = dir.path().join("firecracker");
            let kernel = dir.path().join("vmlinux");
            fs::write(&fc, b"real-firecracker").unwrap();
            fs::write(&kernel, b"real-kernel").unwrap();
            let cgroup = cgroups::cg().join("uid1").join("vm0").display().to_string();
            write_sleep_fixture(&work, &fc, &kernel, None, None, &cgroup);

            let platform = Platform {
                firecracker: Some(fc.display().to_string()),
                kernel: Some(kernel.display().to_string()),
                ..Default::default()
            };
            let peers = FakePeers::new(Some(err.clone()));
            let got = wake_vm(
                &peers,
                "uid1",
                &work,
                &test_vm(),
                &test_address(),
                &platform,
                &dir.path().join("img.ext4"),
                &test_lease(),
                &StartOptions::default(),
            )
            .unwrap_err();
            assert_eq!(got.kind, err.kind);
            assert_eq!(peers.calls(), 1, "must not fall back to cold boot");
            let after = record::read(&work, "vm0").unwrap();
            assert!(after.sleeping.is_some(), "snapshot record must remain intact");
            assert!(after.waking_since.is_none(), "waking_since must be cleared");
            assert!(snapshot_dir(&work, "vm0").join("vm.snap").is_file());
            assert!(snapshot_dir(&work, "vm0").join("vm.mem").is_file());
        }
    }

    #[test]
    fn restore_rejects_self_attested_binary_and_symlinked_snapshot_files() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        fs::create_dir_all(&work).unwrap();
        let real_fc = dir.path().join("real-fc");
        let attacker_fc = dir.path().join("attacker-fc");
        let kernel = dir.path().join("vmlinux");
        fs::write(&real_fc, b"root-owned-firecracker").unwrap();
        fs::write(&attacker_fc, b"attacker-firecracker").unwrap();
        fs::write(&kernel, b"root-owned-kernel").unwrap();
        let cgroup = cgroups::cg().join("uid1").join("vm0").display().to_string();

        // Case 1: SleepRecord claims attacker-fc with matching sha256; restore must hash
        // root-owned Platform.firecracker instead and fail digest verification (not run attacker-fc).
        let snap = write_sleep_fixture(&work, &real_fc, &kernel, Some(&attacker_fc), None, &cgroup);
        let platform = Platform {
            firecracker: Some(real_fc.display().to_string()),
            kernel: Some(kernel.display().to_string()),
            ..Default::default()
        };
        let peers = FakePeers::new(None);
        let err = restore_from_snapshot(
            &peers,
            "uid1",
            &work,
            &test_vm(),
            &test_address(),
            &platform,
            &dir.path().join("img.ext4"),
            &test_lease(),
            &StartOptions::default(),
            &snap,
        )
        .unwrap_err();
        assert!(err.message.contains("firecracker binary digest mismatch"), "got: {err}");
        assert_eq!(peers.calls(), 0, "must fail before authority_check");

        // Case 2: vm.snap replaced by a symlink must be rejected.
        let snap = write_sleep_fixture(&work, &real_fc, &kernel, None, None, &cgroup);
        let snap_file = snapshot_dir(&work, "vm0").join("vm.snap");
        let target = dir.path().join("secret");
        fs::write(&target, b"secret").unwrap();
        fs::remove_file(&snap_file).unwrap();
        symlink(&target, &snap_file).unwrap();
        let err = restore_from_snapshot(
            &peers,
            "uid1",
            &work,
            &test_vm(),
            &test_address(),
            &platform,
            &dir.path().join("img.ext4"),
            &test_lease(),
            &StartOptions::default(),
            &snap,
        )
        .unwrap_err();
        assert!(err.message.contains("not a regular file"), "got: {err}");
    }

    #[test]
    fn wake_vm_fallback_reuses_lease_without_acquiring_nested_slot() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        fs::create_dir_all(&work).unwrap();
        let fc = dir.path().join("fc");
        let kernel = dir.path().join("vmlinux");
        fs::write(&fc, b"fc").unwrap();
        fs::write(&kernel, b"kernel").unwrap();
        let cgroup = cgroups::cg().join("uid1").join("vm0").display().to_string();
        write_sleep_fixture(&work, &fc, &kernel, None, None, &cgroup);
        // Corrupt the snapshot so restore_from_snapshot fails with a non-authority error,
        // triggering fallback to lifecycle::start_with_lease.
        fs::remove_file(snapshot_dir(&work, "vm0").join("vm.snap")).unwrap();

        let platform = Platform {
            firecracker: Some(fc.display().to_string()),
            kernel: Some(kernel.display().to_string()),
            ..Default::default()
        };
        // Have authority_check fail with a sentinel error inside lifecycle::start_one so we
        // verify start_with_lease ran directly (without touching host_operation() slot files).
        let peers = FakePeers::new(Some(Error::control("reached-start-one")));
        let err = wake_vm(
            &peers,
            "uid1",
            &work,
            &test_vm(),
            &test_address(),
            &platform,
            &dir.path().join("img.ext4"),
            &test_lease(),
            &StartOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.message, "reached-start-one");
        assert_eq!(peers.calls(), 1);
        let after = record::read(&work, "vm0").unwrap();
        assert!(after.sleeping.is_none());
        assert!(after.waking_since.is_none());
    }

    #[test]
    fn sleep_vm_rejects_spoofed_chroot_socket_cgroup_and_symlink_paths() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        let vm_root = work.join("vms/vm0");
        fs::create_dir_all(&vm_root).unwrap();
        let fc = dir.path().join("firecracker");
        let kernel = dir.path().join("vmlinux");
        fs::write(&fc, b"fc").unwrap();
        fs::write(&kernel, b"kernel").unwrap();
        let platform = Platform {
            firecracker: Some(fc.display().to_string()),
            kernel: Some(kernel.display().to_string()),
            ..Default::default()
        };
        let jid = jail::jail_id("uid1", "vm0");
        let canonical = jail::paths(&vm_root, &platform, &jid).unwrap();
        fs::create_dir_all(&canonical.chroot).unwrap();
        let valid_cg = cgroups::cg().join("uid1").join("vm0").display().to_string();
        let me = PidIdentity::of(i64::from(std::process::id())).unwrap();
        let write_running = |chroot: &str, socket: &str, cgroup: &str, jail_id: &str| {
            let boot: Boot = serde_json::from_value(serde_json::json!({
                "at": 1.0,
                "socket": socket,
                "jail": {"id": jail_id, "uid": 1_900_000_001, "chroot": chroot, "netns": "/run/netns/t"},
                "address": test_address(),
                "console_offset": 0,
                "disk_model": "overlay",
                "readiness": "console",
                "boot_nonce": "nonce1",
                "launch_seconds_cumulative": {},
                "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0},
                "memory_events_at_start": {},
            }))
            .unwrap();
            record::update(&work, "vm0", |r| {
                r.process = Some(me.clone());
                r.incarnation = Some(Incarnation {
                    permission: serde_json::Value::Null,
                    cgroup: cgroup.to_string(),
                    resource_contract: 1,
                    boot: Some(boot),
                });
                r.ready = Some(record::Ready {
                    boot: "nonce1".into(),
                    document: Default::default(),
                });
                Ok(())
            })
            .unwrap();
        };

        let peers = FakePeers::new(None);

        // Spoofed chroot outside VM jail dir.
        write_running("/etc", &canonical.socket.display().to_string(), &valid_cg, &jid);
        let err = sleep_vm(&peers, &work, &test_vm(), &platform).unwrap_err();
        assert!(err.message.contains("chroot"), "got: {err}");

        // Spoofed socket pointing outside chroot.
        write_running(&canonical.chroot.display().to_string(), "/var/run/docker.sock", &valid_cg, &jid);
        let err = sleep_vm(&peers, &work, &test_vm(), &platform).unwrap_err();
        assert!(err.message.contains("socket"), "got: {err}");

        // Escaped cgroup.
        write_running(
            &canonical.chroot.display().to_string(),
            &canonical.socket.display().to_string(),
            "/sys/fs/cgroup/system.slice/sshd.service",
            &jid,
        );
        let err = sleep_vm(&peers, &work, &test_vm(), &platform).unwrap_err();
        assert!(err.message.contains("cgroup"), "got: {err}");

        // Traversal jail id.
        write_running(
            &canonical.chroot.display().to_string(),
            &canonical.socket.display().to_string(),
            &valid_cg,
            "../evil",
        );
        let err = sleep_vm(&peers, &work, &test_vm(), &platform).unwrap_err();
        assert!(err.message.contains("jail id"), "got: {err}");

        // Symlinked jail directory along chroot chain.
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::remove_dir_all(&canonical.chroot).unwrap();
        symlink(&outside, &canonical.chroot).unwrap();
        write_running(
            &canonical.chroot.display().to_string(),
            &canonical.socket.display().to_string(),
            &valid_cg,
            &jid,
        );
        let err = sleep_vm(&peers, &work, &test_vm(), &platform).unwrap_err();
        assert!(err.message.contains("not a regular directory"), "got: {err}");
    }

    #[test]
    fn guest_ssh_helpers_enforce_key_safety_flags_timeout_and_output_cap() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        let keys = work.join("keys");
        fs::create_dir_all(&keys).unwrap();
        let real_key = dir.path().join("outside_key");
        fs::write(&real_key, b"key").unwrap();

        // Symlinked key file must be rejected.
        symlink(&real_key, keys.join("id_ed25519")).unwrap();
        assert!(verified_ssh_key(&work).unwrap_err().contains("not a regular file"));
        fs::remove_file(keys.join("id_ed25519")).unwrap();

        // Symlinked keys directory must be rejected.
        let outside_keys = dir.path().join("outside_keys");
        fs::create_dir(&outside_keys).unwrap();
        fs::write(outside_keys.join("id_ed25519"), b"key").unwrap();
        fs::remove_dir(&keys).unwrap();
        symlink(&outside_keys, &keys).unwrap();
        assert!(verified_ssh_key(&work).unwrap_err().contains("not a real directory"));
        fs::remove_file(&keys).unwrap();

        // Valid regular directory + regular key file passes, and command has hardened flags.
        fs::create_dir(&keys).unwrap();
        fs::write(keys.join("id_ed25519"), b"key").unwrap();
        let (k, kh) = verified_ssh_key(&work).unwrap();
        let cmd = guest_ssh_command(&k, &kh, "10.0.0.2", "echo ok");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["-F", "/dev/null"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-o", "IdentitiesOnly=yes"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-o", "IdentityAgent=none"]), "{args:?}");

        // Bounded command kills hanging child on wall-clock timeout.
        let mut hang = std::process::Command::new("/bin/sleep");
        hang.arg("30");
        let begun = std::time::Instant::now();
        let err = run_bounded_command(&mut hang, Duration::from_millis(120), 4096).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(begun.elapsed() < Duration::from_secs(2));

        // Bounded command caps stdout at max_stdout bytes.
        let mut noisy = std::process::Command::new("/bin/sh");
        noisy.args(["-c", "dd if=/dev/zero bs=1024 count=32 2>/dev/null | tr '\\0' 'a'"]);
        let (status, out) = run_bounded_command(&mut noisy, Duration::from_secs(5), 4096).unwrap();
        assert!(status.success());
        assert_eq!(out.len(), 4096);
    }

    #[test]
    fn terminate_restore_vmm_preserves_ownership_and_refuses_fallback_when_alive() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        let root = work.join("vms/vm0");
        let jail_dir = root.join("jail/fc/mp-x/root");
        fs::create_dir_all(&jail_dir).unwrap();
        let me = PidIdentity::of(i64::from(std::process::id())).unwrap();
        record::update(&work, "vm0", |r| {
            r.process = Some(me.clone());
            Ok(())
        })
        .unwrap();

        // Case 1: VMM stays alive after SIGKILL -> jail NOT cleaned, r.process preserved, Busy error (no fallback).
        let mut killed = false;
        let err = terminate_restore_vmm_with(
            &work,
            "vm0",
            &root,
            &me,
            0.03,
            Error::control("snapshot load failed"),
            |_| {
                killed = true;
                Ok(())
            },
            |_| true,
        );
        assert!(killed);
        assert_eq!(err.kind, multiplet_kernel::Kind::Busy);
        assert!(preserves_snapshot(&err), "must prevent cold-boot fallback");
        assert!(jail_dir.is_dir(), "jail must not be cleaned while VMM is still alive");
        assert_eq!(record::read(&work, "vm0").unwrap().process, Some(me.clone()));

        // Case 2: VMM exits after SIGKILL -> jail cleaned, r.process cleared, original error returned.
        let alive = std::sync::atomic::AtomicBool::new(true);
        let err = terminate_restore_vmm_with(
            &work,
            "vm0",
            &root,
            &me,
            0.2,
            Error::control("snapshot load failed"),
            |_| {
                alive.store(false, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
            |_| alive.load(std::sync::atomic::Ordering::SeqCst),
        );
        assert_eq!(err.message, "snapshot load failed");
        assert!(!preserves_snapshot(&err));
        assert!(!root.join("jail").exists(), "jail should be cleaned once VMM is dead");
        assert_eq!(record::read(&work, "vm0").unwrap().process, None);
    }

    #[test]
    fn wake_vm_sanitizes_invalid_vm_and_snap_cgroup_before_cold_boot_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f1");
        fs::create_dir_all(&work).unwrap();
        let fc = dir.path().join("fc");
        let kernel = dir.path().join("vmlinux");
        fs::write(&fc, b"fc").unwrap();
        fs::write(&kernel, b"kernel").unwrap();
        let snap = write_sleep_fixture(&work, &fc, &kernel, None, None, "/sys/fs/cgroup/system.slice/evil");

        let platform = Platform {
            firecracker: Some(fc.display().to_string()),
            kernel: Some(kernel.display().to_string()),
            ..Default::default()
        };
        let mut vm = test_vm();
        vm.cgroup = Some("/sys/fs/cgroup/system.slice/also-evil".into());
        assert_eq!(effective_wake_vm(&vm, &snap).cgroup, None);

        // If snap.cgroup is valid while vm.cgroup is invalid, effective_wake_vm replaces it with snap.cgroup.
        let valid_cg = cgroups::cg().join("uid1").join("vm0").display().to_string();
        let mut snap_valid = snap.clone();
        snap_valid.cgroup = valid_cg.clone();
        assert_eq!(effective_wake_vm(&vm, &snap_valid).cgroup, Some(valid_cg));

        // Use a custom Peers that verifies start_one was reached after restore rejected the
        // invalid snap.cgroup (and verify vm_eff.cgroup was cleared so vm_handle never receives
        // an escaped cgroup).
        let peers = FakePeers::new(Some(Error::control("reached-fallback")));
        let err = wake_vm(
            &peers,
            "uid1",
            &work,
            &vm,
            &test_address(),
            &platform,
            &dir.path().join("img.ext4"),
            &test_lease(),
            &StartOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.message, "reached-fallback");
        assert_eq!(peers.calls(), 1);
    }
}
