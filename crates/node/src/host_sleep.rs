//! Privileged VM sleep/wake coordinator and 7-signal fail-safe idle detector.
//!
//! Runs inside `multiplet-host` (root):
//! - Serves `vm_sleep` and `vm_wake` requests over `<hostRoot>/control.sock` with
//!   per-`(work, vm_id)` coalescing mutexes so concurrent ingress/SSH wakes share one restore.
//! - Runs a background 5-second idle watcher for VMs with `sleep.mode == "idle"`, enforcing
//!   all 7 fail-safe checks (inhibit lease, active vm_exec, recent ingress, recent agent
//!   activity, cgroup CPU, TAP network I/O, and guest TCP/NFS-lock pre-sleep probe).
//! - Emits `execution_meter::Meter::exited` on sleep so sleeping VMs incur 0 compute credits;
//!   `snapshot::wake_vm` re-emits `VmStarted` on wake.

use driver::errors::{Error, Result};
use driver::memreclaim::runtime::peers::Node as VmNode;
use driver::system;
use hostmisc::sleep_common::{
    self, active_inhibit_reason, recent_agent_activity, recent_ingress_activity,
    select_sleep_targets, select_wake_targets, set_blocked_reason, SpecCache, VmLocks,
};
pub use hostmisc::sleep_common::{
    clear_inhibit_lease, touch_ingress_activity, write_inhibit_lease,
};
use multiplet_meter::execution_meter::Meter;
use multiplet_spec::fleet::SleepPolicy;
use resources::vms::{lifecycle::StartOptions, model::{Platform, VmSpec}, record, slots, snapshot};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hostbase::hostops::{
    Request as HostRequest, SkippedVm, VmInhibit as InhibitRequest, VmSleep as SleepRequest,
    VmSleepAnswer as SleepReply, VmWake as WakeRequest, VmWakeAnswer as WakeReply,
};

pub const OP_SLEEP: &str = "vm_sleep";
pub const OP_WAKE: &str = "vm_wake";
pub const OP_INHIBIT: &str = "vm_inhibit";

#[derive(Deserialize)]
struct OpTag {
    #[serde(default)]
    operation: String,
}

pub(crate) use multiplet_spec::normalized::{
    NormalizedFleet as FleetSpecBody, NormalizedFleetDoc as FleetSpecDoc, VmSpec as SpecVmEntry,
};

#[derive(Default)]
struct IdleSample {
    idle_since: Option<f64>,
    last_cpu: Option<(f64, u64)>,
    last_net: Option<(f64, u64)>,
}

pub struct HostSleep {
    vm_locks: VmLocks,
    idle_state: Mutex<HashMap<(PathBuf, String), IdleSample>>,
    spec_cache: SpecCache,
}

impl Default for HostSleep {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_safe_segment(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.starts_with('.')
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
    {
        return Err(Error::control(format!("invalid {label}: {value:?}")));
    }
    Ok(())
}

/// Confine a sleep/wake/inhibit RPC workspace path strictly to `<control_root>/projects/<name>`,
/// rejecting traversal (`..`), out-of-root paths, nested subdirectories, and symlinks.
fn confine_workspace(control_root: &Path, workspace: &Path) -> Result<PathBuf> {
    let projects_lex = system::lexical(&control_root.join("projects"));
    let work_lex = system::lexical(workspace);
    if !work_lex.is_absolute() {
        return Err(Error::control("workspace outside project root"));
    }
    let rel = work_lex
        .strip_prefix(&projects_lex)
        .map_err(|_| Error::control("workspace outside project root"))?;
    let mut comps = rel.components();
    let Some(std::path::Component::Normal(seg)) = comps.next() else {
        return Err(Error::control("workspace outside project root"));
    };
    if comps.next().is_some() {
        return Err(Error::control("workspace must be a direct child of projects"));
    }
    let seg_str = seg
        .to_str()
        .ok_or_else(|| Error::control("invalid workspace name"))?;
    validate_safe_segment(seg_str, "workspace")?;
    if let Ok(meta) = fs::symlink_metadata(&work_lex) {
        if meta.file_type().is_symlink() {
            return Err(Error::control("workspace must not be a symlink"));
        }
    }
    let expected = system::resolve(&projects_lex)?.join(seg);
    if system::resolve(&work_lex)? != expected {
        return Err(Error::control("workspace resolves outside project root"));
    }
    Ok(work_lex)
}

impl HostSleep {
    pub fn new() -> Self {
        Self {
            vm_locks: VmLocks::new(),
            idle_state: Mutex::new(HashMap::new()),
            spec_cache: SpecCache::new(),
        }
    }

    fn cached_idle_spec(&self, work: &Path) -> Option<Arc<FleetSpecBody>> {
        self.spec_cache.cached_idle_spec(work)
    }

    fn lock_for(&self, work: &Path, vm_id: &str) -> Arc<Mutex<()>> {
        self.vm_locks.lock_for(work, vm_id)
    }

    /// Handle `vm_sleep`, `vm_wake`, or `vm_inhibit` requests on `multiplet-host`'s Unix socket.
    /// Returns `None` if `request` is another operation.
    pub fn serve_bytes(
        &self,
        raw: &[u8],
        platform_path: &Path,
        control_root: &Path,
    ) -> Option<Result<Vec<u8>>> {
        let tag: OpTag = serde_json::from_slice(raw).ok()?;
        match tag.operation.as_str() {
            OP_SLEEP => Some(self.handle_sleep(raw, platform_path, control_root)),
            OP_WAKE => Some(self.handle_wake(raw, platform_path, control_root)),
            OP_INHIBIT => Some(self.handle_inhibit(raw, control_root)),
            _ => None,
        }
    }

    fn handle_inhibit(&self, raw: &[u8], control_root: &Path) -> Result<Vec<u8>> {
        let mut req: InhibitRequest = serde_json::from_slice(raw)
            .map_err(|e| Error::value(format!("invalid vm_inhibit request: {e}")))?;
        req.workspace = confine_workspace(control_root, &req.workspace)?;
        validate_safe_segment(&req.vm_id, "vm_id")?;
        let reply = sleep_common::handle_inhibit(&req)?;
        serde_json::to_vec(&reply).map_err(|e| Error::value(e.to_string()))
    }

    fn handle_sleep(&self, raw: &[u8], platform_path: &Path, control_root: &Path) -> Result<Vec<u8>> {
        let req: SleepRequest = serde_json::from_slice(raw)
            .map_err(|e| Error::value(format!("invalid vm_sleep request: {e}")))?;
        let work = confine_workspace(control_root, &req.workspace)?;
        if !req.uid.is_empty() {
            validate_safe_segment(&req.uid, "uid")?;
        }
        if let Some(vm_id) = &req.vm_id {
            validate_safe_segment(vm_id, "vm_id")?;
        }
        let config_val = system::read_platform(platform_path)?
            .ok_or_else(|| Error::value("missing platform file"))?;
        let platform = Platform::parse(&config_val).map_err(driver::driver::vms_error)?;
        let spec = sleep_common::read_fleet_spec(&work)?;
        let targets = select_sleep_targets(&spec, &req)?;
        let mut slept = Vec::new();
        let mut skipped = Vec::new();
        for entry in targets {
            match self.sleep_one(&work, entry, &platform, req.force) {
                Ok(true) => slept.push(entry.id.clone()),
                Ok(false) => skipped.push(SkippedVm {
                    vm: entry.id.clone(),
                    reason: "already_sleeping_or_not_running".into(),
                }),
                Err(err) => skipped.push(SkippedVm {
                    vm: entry.id.clone(),
                    reason: err.to_string(),
                }),
            }
        }
        serde_json::to_vec(&SleepReply { ok: true, slept, skipped })
            .map_err(|e| Error::value(e.to_string()))
    }

    fn handle_wake(&self, raw: &[u8], platform_path: &Path, control_root: &Path) -> Result<Vec<u8>> {
        let started = std::time::Instant::now();
        let req: WakeRequest = serde_json::from_slice(raw)
            .map_err(|e| Error::value(format!("invalid vm_wake request: {e}")))?;
        let work = confine_workspace(control_root, &req.workspace)?;
        if !req.uid.is_empty() {
            validate_safe_segment(&req.uid, "uid")?;
        }
        if let Some(vm_id) = &req.vm_id {
            validate_safe_segment(vm_id, "vm_id")?;
        }
        for vm_id in &req.vm_ids {
            validate_safe_segment(vm_id, "vm_id")?;
        }
        let config_val = system::read_platform(platform_path)?
            .ok_or_else(|| Error::value("missing platform file"))?;
        let platform = Platform::parse(&config_val).map_err(driver::driver::vms_error)?;
        let spec = sleep_common::read_fleet_spec(&work)?;
        let uid = if req.uid.is_empty() {
            sleep_common::read_fleet_uid(&work).unwrap_or_default()
        } else {
            req.uid.clone()
        };
        if !uid.is_empty() {
            validate_safe_segment(&uid, "uid")?;
        }
        let targets = select_wake_targets(&spec, &req)?;
        let mut woke = Vec::new();
        for entry in targets {
            if self.wake_one(&work, &uid, entry, &spec, &platform)? {
                woke.push(entry.id.clone());
            }
        }
        serde_json::to_vec(&WakeReply {
            ok: true,
            woke,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
        .map_err(|e| Error::value(e.to_string()))
    }

    /// Sleep a single VM (under its coalescing lock + fleet lifecycle.lock). Returns `Ok(true)` if snapshotted.
    fn sleep_one(
        &self,
        work: &Path,
        entry: &SpecVmEntry,
        platform: &Platform,
        force: bool,
    ) -> Result<bool> {
        let vm_lock = self.lock_for(work, &entry.id);
        let _guard = vm_lock.lock().unwrap();
        let lifecycle_lock = work.join("runtime/lifecycle.lock");
        let _fl = if lifecycle_lock.parent().is_some_and(Path::is_dir) {
            Some(kernel::fs::locked(&lifecycle_lock)?)
        } else {
            None
        };
        let do_sleep = || -> Result<bool> {
            let held = record::read(work, &entry.id).map_err(driver::driver::vms_error)?;
            if !held.alive() {
                return Ok(false);
            }
            if !force {
                if entry.sleep.is_none() {
                    return Err(Error::control("sleep_disabled"));
                }
                if let Some(reason) = active_inhibit_reason(work, &entry.id) {
                    set_blocked_reason(work, &entry.id, Some(reason.clone()));
                    return Err(Error::control(reason));
                }
                if nodecore::vm_exec::has_active_exec(work, &entry.id) {
                    set_blocked_reason(work, &entry.id, Some("active_vm_exec".into()));
                    return Err(Error::control("active_vm_exec"));
                }
                if let Some(boot) = held.incarnation.as_ref().and_then(|i| i.boot.as_ref()) {
                    let vm_root = work.join("vms").join(&entry.id);
                    let vsock = resources::vms::jail::paths(&vm_root, platform, &boot.jail.id)
                        .ok()
                        .filter(|place| Path::new(&boot.jail.chroot) == place.chroot)
                        .map(|place| place.chroot.join(resources::vms::jail::VSOCK))
                        .unwrap_or_default();
                    match snapshot::probe_guest_sleep_safety(&vsock, work, &boot.address) {
                        Ok(None) => {}
                        Ok(Some(reason)) => {
                            set_blocked_reason(work, &entry.id, Some(reason.clone()));
                            return Err(Error::control(reason));
                        }
                        Err(err) => {
                            let msg = format!("probe_failed: {err}");
                            set_blocked_reason(work, &entry.id, Some(msg.clone()));
                            return Err(Error::control(msg));
                        }
                    }
                }
            }
            // Drop cached SSH ControlMaster socket cleanly before snapshotting.
            if let Some(boot) = held.incarnation.as_ref().and_then(|i| i.boot.as_ref()) {
                let target = format!("agent@{}", boot.address.ip);
                nodecore::vm_exec::drop_ssh_control_socket(&work.join("runtime"), &target);
            }
            let vm_spec = to_vm_spec(entry);
            snapshot::sleep_vm(&VmNode, work, &vm_spec, platform).map_err(driver::driver::vms_error)?;
            // Emit intentional VmExited ("stopped") + remove VM's bound agents in continuous
            // metering so sleeping VMs incur 0 compute credits!
            if let Err(err) = Meter::new().slept(work, std::slice::from_ref(&entry.id)) {
                eprintln!("host_sleep: Meter::slept failed for {} ({}): {err}; retrying once", entry.id, work.display());
                if let Err(err2) = Meter::new().slept(work, std::slice::from_ref(&entry.id)) {
                    return Err(Error::control(format!("meter sync failed after sleep for {}: {err2}", entry.id)));
                }
            }
            self.idle_state.lock().unwrap().remove(&(work.to_path_buf(), entry.id.clone()));
            Ok(true)
        };
        if let Some(fl) = _fl {
            fl.run(do_sleep)
        } else {
            do_sleep()
        }
    }

    /// Wake a single sleeping VM (under its coalescing lock + fleet lifecycle.lock) with memory headroom admission.
    fn wake_one(
        &self,
        work: &Path,
        uid: &str,
        entry: &SpecVmEntry,
        spec: &FleetSpecBody,
        platform: &Platform,
    ) -> Result<bool> {
        let vm_lock = self.lock_for(work, &entry.id);
        let _guard = vm_lock.lock().unwrap();

        // Fast pre-check before blocking on memory admission.
        let initial = record::read(work, &entry.id).map_err(driver::driver::vms_error)?;
        if initial.alive() || initial.sleeping.is_none() {
            return Ok(false);
        }

        // Contended-node memory admission check MUST run BEFORE acquiring runtime/lifecycle.lock
        // so slow memory waits never block urgent fleet stops or memreclaim preemptions.
        let need_mib = entry.memory_mib_i64().max(128) as u64;
        let cfg = multiplet_config::get();
        wait_for_memory_headroom(
            need_mib,
            cfg.sleep.wake_headroom_mib,
            cfg.sleep.wake_admission_wait_s,
        )?;

        let lifecycle_lock = work.join("runtime/lifecycle.lock");
        let _fl = if lifecycle_lock.parent().is_some_and(Path::is_dir) {
            Some(kernel::fs::locked(&lifecycle_lock)?)
        } else {
            None
        };
        let do_wake = || -> Result<bool> {
            // Re-check fleet stop state and VM record now that lifecycle.lock is held.
            if driver::driver::explicit_stop_requested(work).unwrap_or(false) {
                return Ok(false);
            }
            let held = record::read(work, &entry.id).map_err(driver::driver::vms_error)?;
            if held.alive() {
                return Ok(false);
            }
            let Some(snap) = held.sleeping.clone() else {
                return Ok(false);
            };

            let image_path = resolve_image_path(work, &held, spec, entry, platform)?;
            let vm_spec = placed_vm_spec(platform, uid, entry, &snap);
            let address = snap.address.clone();
            let permission = held
                .incarnation
                .as_ref()
                .map(|i| i.permission.clone())
                .unwrap_or_default();
            // Compute initial balloon inflation for burst VMs so cold-boot fallback preserves
            // the burst memory contract (`memoryLimitMiB - memoryMiB`).
            let balloon_mib = vm_spec
                .memory_limit_mib
                .filter(|&lim| lim > vm_spec.memory_mib)
                .map(|lim| lim - vm_spec.memory_mib);
            let options = StartOptions {
                tap_prepared: false,
                balloon_mib,
                disk_model: Some(snap.disk_model.clone()),
                permission: permission.clone(),
            };
            let slot = slots::host_operation().map_err(driver::driver::vms_error)?;
            slot.with(|lease| {
                snapshot::wake_vm(&VmNode, uid, work, &vm_spec, &address, platform, &image_path, lease, &options)
            })
            .map_err(driver::driver::vms_error)?;

            // Re-arm continuous metering for the woken VM AND its bound agents!
            let vm_shape = multiplet_meter::execution_meter::VmShape {
                id: entry.id.clone(),
                vcpu: Some(entry.vcpu.clone()),
                cpu_quota: entry.cpu_quota.clone(),
                memory_mib: entry.memory_mib_i64().max(1) as u64,
            };
            let vm_agents: Vec<multiplet_meter::execution_meter::AgentShape> = spec
                .agents
                .iter()
                .filter(|a| a.vm.as_deref() == Some(entry.id.as_str()))
                .map(|a| multiplet_meter::execution_meter::AgentShape {
                    id: a.id.clone(),
                    vm: a.vm.clone(),
                })
                .collect();
            let perm_opt: Option<multiplet_meter::authority::Permission> =
                (!permission.is_null()).then(|| serde_json::from_value(permission).ok()).flatten();
            if let Err(err) = Meter::new().woke(work, &vm_shape, &vm_agents, perm_opt.as_ref()) {
                eprintln!("host_sleep: Meter::woke failed for {} ({}): {err}; retrying once", entry.id, work.display());
                if let Err(err2) = Meter::new().woke(work, &vm_shape, &vm_agents, perm_opt.as_ref()) {
                    return Err(Error::control(format!("meter sync failed after wake for {}: {err2}", entry.id)));
                }
            }
            self.idle_state.lock().unwrap().remove(&(work.to_path_buf(), entry.id.clone()));
            Ok(true)
        };
        if let Some(fl) = _fl {
            fl.run(do_wake)
        } else {
            do_wake()
        }
    }

    /// One tick of the 7-signal fail-safe idle detector across active fleets.
    /// Reads currently allocated workspaces directly from the resource ledger (`resources.sqlite`)
    /// instead of scanning every stopped fleet under `<control_root>/projects`, and caches parsed
    /// specs by mtime so steady-state ticks do zero JSON parsing.
    pub fn tick_idle_watcher(&self, control_root: &Path, platform_path: &Path) {
        let Ok(Some(config_val)) = system::read_platform(platform_path) else {
            return;
        };
        let Ok(platform) = Platform::parse(&config_val) else {
            return;
        };
        let workspaces: Vec<PathBuf> = platform
            .host_root
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|root| resources::ledger::active_workspaces(Path::new(root)).ok().flatten())
            .unwrap_or_else(|| {
                fs::read_dir(control_root.join("projects"))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            });
        // Prune process-lifetime maps for workspaces that are no longer active/present.
        let active_set: std::collections::HashSet<&Path> = workspaces.iter().map(PathBuf::as_path).collect();
        self.vm_locks.retain_active_or_dir(&active_set);
        self.idle_state.lock().unwrap().retain(|(w, _), _| active_set.contains(w.as_path()));
        self.spec_cache.retain_active(&active_set);

        let now = kernel::clock::wall_time();
        for work in workspaces {
            if !work.is_dir() {
                continue;
            }
            let Some(spec) = self.cached_idle_spec(&work) else {
                continue;
            };
            // Skip fleets that are stopped or stopping using the canonical execution-authority check.
            if driver::driver::explicit_stop_requested(&work).unwrap_or(false) {
                continue;
            }
            for entry in &spec.vms {
                let Some(policy) = entry.sleep.as_ref().filter(|s| s.mode == "idle") else {
                    continue;
                };
                self.evaluate_idle_vm(&work, entry, &spec, policy, &platform, now);
            }
        }
    }

    fn evaluate_idle_vm(
        &self,
        work: &Path,
        entry: &SpecVmEntry,
        spec: &FleetSpecBody,
        policy: &SleepPolicy,
        platform: &Platform,
        now: f64,
    ) {
        let Ok(held) = record::read(work, &entry.id) else {
            return;
        };
        if !held.alive() || !held.confirmed_ready() || held.waking_since.is_some() {
            return;
        }
        let key = (work.to_path_buf(), entry.id.clone());

        // Signal 1: Inhibit lease
        if let Some(reason) = active_inhibit_reason(work, &entry.id) {
            self.reset_idle(&key);
            set_blocked_reason(work, &entry.id, Some(reason));
            return;
        }
        // Signal 2: Active vm_exec
        if nodecore::vm_exec::has_active_exec(work, &entry.id) {
            self.reset_idle(&key);
            set_blocked_reason(work, &entry.id, Some("active_vm_exec".into()));
            return;
        }
        // Signal 3: Recent ingress traffic
        if recent_ingress_activity(work, &entry.id, policy.after_seconds as f64) {
            self.reset_idle(&key);
            set_blocked_reason(work, &entry.id, Some("recent_ingress".into()));
            return;
        }
        // Signal 4: Recent agent activity for agents homed on this VM
        if recent_agent_activity(work, &entry.id, &spec.agents, policy.after_seconds as f64) {
            self.reset_idle(&key);
            set_blocked_reason(work, &entry.id, Some("agent_active".into()));
            return;
        }
        // Signal 5 & 6: Host cgroup CPU & TAP network bytes
        let cgroup_path = held
            .incarnation
            .as_ref()
            .and_then(|i| snapshot::validated_sleep_cgroup(&i.cgroup))
            .map(PathBuf::from);
        let cpu_us = cgroup_path.as_deref().and_then(read_cgroup_cpu_us);
        let net_bytes = held
            .process
            .as_ref()
            .and_then(|p| read_vmm_net_bytes(p.pid));

        let ready_to_sleep = {
            let mut map = self.idle_state.lock().unwrap();
            let sample = map.entry(key.clone()).or_default();
            // Fail-safe: missing CPU or network counters reset the idle window instead of passing.
            let (Some(curr_cpu), Some(curr_net)) = (cpu_us, net_bytes) else {
                sample.idle_since = None;
                drop(map);
                set_blocked_reason(work, &entry.id, Some("metrics_unavailable".into()));
                return;
            };
            let Some(prev_cpu) = sample.last_cpu else {
                sample.last_cpu = Some((now, curr_cpu));
                sample.last_net = Some((now, curr_net));
                sample.idle_since = None;
                drop(map);
                set_blocked_reason(work, &entry.id, Some("sampling_baseline".into()));
                return;
            };
            let dt_cpu = (now - prev_cpu.0).max(0.1);
            let pct = (curr_cpu.saturating_sub(prev_cpu.1) as f64 / (dt_cpu * 1_000_000.0)) * 100.0;
            sample.last_cpu = Some((now, curr_cpu));
            if pct > policy.cpu_threshold_pct {
                sample.idle_since = None;
                sample.last_net = Some((now, curr_net));
                drop(map);
                set_blocked_reason(work, &entry.id, Some(format!("cpu_busy ({pct:.1}%)")));
                return;
            }
            if let Some(prev_net) = sample.last_net {
                let dt_net = (now - prev_net.0).max(0.1);
                let rate = curr_net.saturating_sub(prev_net.1) as f64 / dt_net;
                sample.last_net = Some((now, curr_net));
                if rate > multiplet_config::get().sleep.net_idle_bytes_per_s {
                    sample.idle_since = None;
                    drop(map);
                    set_blocked_reason(work, &entry.id, Some("network_active".into()));
                    return;
                }
            } else {
                sample.last_net = Some((now, curr_net));
            }
            let since = *sample.idle_since.get_or_insert(now);
            (now - since) >= policy.after_seconds as f64
        };

        if !ready_to_sleep {
            set_blocked_reason(work, &entry.id, Some("waiting_idle_window".into()));
            return;
        }
        // Signal 7 (guest TCP + NFS lock probe) runs inside `sleep_one(..., force=false)`!
        if let Err(err) = self.sleep_one(work, entry, platform, false) {
            self.reset_idle(&key);
            eprintln!("idle-sleep skipped VM {} ({}): {err}", entry.id, work.display());
        } else {
            eprintln!("idle-sleep: snapshotted VM {} ({})", entry.id, work.display());
        }
    }

    fn reset_idle(&self, key: &(PathBuf, String)) {
        if let Some(s) = self.idle_state.lock().unwrap().get_mut(key) {
            s.idle_since = None;
        }
    }
}

fn read_cgroup_cpu_us(group: &Path) -> Option<u64> {
    let text = fs::read_to_string(group.join("cpu.stat")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("usage_usec ") {
            return rest.trim().parse().ok();
        }
    }
    None
}

fn read_vmm_net_bytes(pid: i64) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/net/dev")).ok()?;
    let mut total = 0u64;
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else { continue };
        if iface.trim() == "lo" {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() >= 9 {
            let rx: u64 = cols[0].parse().unwrap_or(0);
            let tx: u64 = cols[8].parse().unwrap_or(0);
            total = total.saturating_add(rx).saturating_add(tx);
        }
    }
    Some(total)
}

fn mem_available_mib() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

fn wait_for_memory_headroom(need_mib: u64, headroom_mib: u64, wait_s: f64) -> Result<()> {
    wait_for_memory_headroom_with(need_mib, headroom_mib, wait_s, mem_available_mib)
}

fn wait_for_memory_headroom_with(
    need_mib: u64,
    headroom_mib: u64,
    wait_s: f64,
    mut read_avail: impl FnMut() -> Option<u64>,
) -> Result<()> {
    let deadline = kernel::clock::monotonic() + wait_s;
    let required = need_mib.saturating_add(headroom_mib);
    loop {
        match read_avail() {
            Some(avail) if avail >= required => return Ok(()),
            None => return Ok(()),
            Some(avail) if kernel::clock::monotonic() >= deadline => {
                return Err(Error::capacity(format!(
                    "node memory contended while waking VM (need {need_mib} MiB + {headroom_mib} MiB headroom, {avail} MiB available)"
                )));
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn is_safe_image_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag != "."
        && tag != ".."
        && !tag.contains("..")
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn canonical_regular_file_in_dir(candidate: &Path, dir: &Path) -> Option<PathBuf> {
    let dir_meta = fs::symlink_metadata(dir).ok()?;
    if !dir_meta.file_type().is_dir() {
        return None;
    }
    let meta = fs::symlink_metadata(candidate).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let dir_canon = fs::canonicalize(dir).ok()?;
    let file_canon = fs::canonicalize(candidate).ok()?;
    (file_canon.parent() == Some(dir_canon.as_path()) && file_canon.starts_with(&dir_canon))
        .then_some(file_canon)
}

fn allowed_lower_image(work: &Path, candidate: &Path, platform: &Platform) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(candidate).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let canon = fs::canonicalize(candidate).ok()?;
    if let Some(golden) = platform
        .rest
        .get("goldenImage")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        if let Ok(golden_canon) = fs::canonicalize(golden) {
            if canon == golden_canon {
                return Some(canon);
            }
        }
    }
    if let Some(root) = platform.host_root.as_deref().filter(|s| !s.is_empty()) {
        if let Some(confined) = canonical_regular_file_in_dir(candidate, &Path::new(root).join("images")) {
            return Some(confined);
        }
    }
    // Per-fleet prepared image under `<work>/images/<name>/prepared.ext4` (regular file, no symlinks).
    let work_images = work.join("images");
    if candidate.file_name().and_then(|n| n.to_str()) == Some("prepared.ext4")
        && fs::symlink_metadata(&work_images).is_ok_and(|m| m.file_type().is_dir())
    {
        if let Some(img_dir) = candidate.parent() {
            if let Some(img_name) = img_dir.file_name().and_then(|n| n.to_str()) {
                if is_safe_image_tag(img_name)
                    && fs::symlink_metadata(img_dir).is_ok_and(|m| m.file_type().is_dir())
                {
                    if let Ok(work_images_canon) = fs::canonicalize(&work_images) {
                        if canon == work_images_canon.join(img_name).join("prepared.ext4") {
                            return Some(canon);
                        }
                    }
                }
            }
        }
    }
    None
}

fn resolve_image_path(work: &Path, held: &record::Vm, spec: &FleetSpecBody, entry: &SpecVmEntry, platform: &Platform) -> Result<PathBuf> {
    if let Some(lower) = held
        .disk_preparation
        .as_ref()
        .and_then(|d| d.lower.as_deref())
        .filter(|s| !s.is_empty())
    {
        let p = Path::new(lower);
        match fs::symlink_metadata(p) {
            Ok(_) => {
                if let Some(confined) = allowed_lower_image(work, p, platform) {
                    return Ok(confined);
                }
                return Err(Error::control(format!(
                    "untrusted lower image path outside platform images: {}",
                    p.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::control(format!(
                    "cannot inspect lower image {}: {e}",
                    p.display()
                )));
            }
        }
    }
    let img_name = if entry.image.is_empty() { "golden" } else { entry.image.as_str() };
    if let Some(img) = spec.images.get(img_name) {
        if let Some(tag) = img.prebuilt_tag() {
            if !is_safe_image_tag(tag) {
                return Err(Error::control(format!("invalid prebuilt image tag: {tag:?}")));
            }
            if let Some(root) = platform.host_root.as_deref().filter(|s| !s.is_empty()) {
                let images_dir = Path::new(root).join("images");
                let built = images_dir.join(format!("{tag}.ext4"));
                match fs::symlink_metadata(&built) {
                    Ok(_) => {
                        if let Some(confined) = canonical_regular_file_in_dir(&built, &images_dir) {
                            return Ok(confined);
                        }
                        return Err(Error::control(format!(
                            "image {} is not a regular file inside {}",
                            built.display(),
                            images_dir.display()
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(Error::control(format!(
                            "cannot inspect image {}: {e}",
                            built.display()
                        )));
                    }
                }
            }
        }
    }
    let golden = platform
        .rest
        .get("goldenImage")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::control("platform goldenImage is not set"))?;
    Ok(PathBuf::from(golden))
}

#[derive(Deserialize)]
struct LedgerAllocation {
    #[serde(default)]
    vms: Vec<VmSpec>,
}

fn placed_vm_spec(platform: &Platform, uid: &str, entry: &SpecVmEntry, snap: &record::SleepRecord) -> VmSpec {
    if let Some(host_root) = platform.host_root.as_deref().filter(|s| !s.is_empty()) {
        if let Ok(allocs) = resources::ledger::allocations(Path::new(host_root)) {
            if let Some(row) = allocs.get(uid) {
                if let Ok(bytes) = serde_json::to_vec(row) {
                    if let Ok(alloc) = serde_json::from_slice::<LedgerAllocation>(&bytes) {
                        if let Some(mut placed) = alloc.vms.into_iter().find(|v| v.id == entry.id) {
                            placed.sleep = entry.sleep.clone();
                            if placed.network.is_none() {
                                placed.network = to_resources_network(&entry.network);
                            }
                            if placed.cgroup.is_none() {
                                placed.cgroup = snapshot::validated_sleep_cgroup(&snap.cgroup);
                            }
                            return placed;
                        }
                    }
                }
            }
        }
    }
    let mut vm_spec = to_vm_spec(entry);
    vm_spec.cgroup = snapshot::validated_sleep_cgroup(&snap.cgroup);
    if vm_spec.memory_nodes.is_empty() {
        vm_spec.memory_nodes = vec![0];
    }
    vm_spec
}

fn to_resources_network(net: &multiplet_spec::normalized::VmNetwork) -> Option<resources::vms::model::VmNetwork> {
    serde_json::to_value(net).ok().and_then(|v| serde_json::from_value(v).ok())
}

fn to_vm_spec(entry: &SpecVmEntry) -> VmSpec {
    VmSpec {
        id: entry.id.clone(),
        memory_mib: entry.memory_mib_i64(),
        memory_limit_mib: entry.memory_limit_mib_i64(),
        vcpu: Some(entry.vcpu_i64()),
        cpu_limit: entry.cpu_limit_f64(),
        cpu_quota: entry.cpu_quota.as_ref().and_then(serde_json::Number::as_f64),
        network: to_resources_network(&entry.network),
        cgroup: None,
        memory_policy: None,
        memory_nodes: Vec::new(),
        resource_contract: Some(1),
        startup: None,
        memory_grant_mib: None,
        sleep: entry.sleep.clone(),
        rest: Default::default(),
    }
}

/// Resolve `<hostRoot>/control.sock` from a node's platform configuration.
pub fn host_socket_from_node(node: &crate::api::Node) -> Option<PathBuf> {
    let platform = node.platform().ok()?;
    let root = platform.get("hostRoot").and_then(|v| v.as_str()).filter(|s| !s.is_empty())?;
    Some(PathBuf::from(root).join("control.sock"))
}

/// Call `multiplet-host`'s Unix socket to wake a sleeping VM (or multiple/all sleeping VMs in `work`).
pub fn request_wake(socket: &Path, work: &Path, uid: &str, vm_id: Option<&str>, timeout_s: f64) -> Result<Vec<u8>> {
    request_wake_many(socket, work, uid, vm_id, &[], timeout_s)
}

#[derive(Deserialize)]
struct HostErrorCheck {
    #[serde(default)]
    error: Option<String>,
}

pub fn request_wake_many(
    socket: &Path,
    work: &Path,
    uid: &str,
    vm_id: Option<&str>,
    vm_ids: &[String],
    timeout_s: f64,
) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(&HostRequest::VmWake(WakeRequest {
        workspace: work.to_path_buf(),
        uid: uid.to_owned(),
        vm_id: vm_id.map(str::to_owned),
        vm_ids: vm_ids.to_vec(),
    }))
    .map_err(|e| Error::value(e.to_string()))?;
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_s);
    let reply = nodecore::guest_files::command_bytes(socket, &payload, deadline)
        .map_err(|e| Error::control(e.to_string()))?;
    if let Ok(chk) = serde_json::from_slice::<HostErrorCheck>(&reply) {
        if let Some(err) = chk.error.filter(|s| !s.is_empty()) {
            if err.contains("contended") || err.contains("Capacity") {
                return Err(Error::capacity(err));
            }
            return Err(Error::control(err));
        }
    }
    Ok(reply)
}

/// Call `multiplet-host`'s Unix socket to set (`ttl_s > 0`) or clear (`ttl_s == 0`) an inhibit lease.
pub fn request_inhibit(
    socket: &Path,
    work: &Path,
    vm_id: &str,
    ttl_s: u64,
    reason: &str,
    timeout_s: f64,
) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(&HostRequest::VmInhibit(InhibitRequest {
        workspace: work.to_path_buf(),
        vm_id: vm_id.to_owned(),
        ttl_s,
        reason: reason.to_owned(),
    }))
    .map_err(|e| Error::value(e.to_string()))?;
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_s);
    let reply = nodecore::guest_files::command_bytes(socket, &payload, deadline)
        .map_err(|e| Error::control(e.to_string()))?;
    if let Ok(chk) = serde_json::from_slice::<HostErrorCheck>(&reply) {
        if let Some(err) = chk.error.filter(|s| !s.is_empty()) {
            return Err(Error::control(err));
        }
    }
    Ok(reply)
}

/// Call `multiplet-host`'s Unix socket to sleep a VM (or all sleep-enabled VMs in `work`).
pub fn request_sleep(socket: &Path, work: &Path, uid: &str, vm_id: Option<&str>, force: bool, timeout_s: f64) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(&HostRequest::VmSleep(SleepRequest {
        workspace: work.to_path_buf(),
        uid: uid.to_owned(),
        vm_id: vm_id.map(str::to_owned),
        force,
    }))
    .map_err(|e| Error::value(e.to_string()))?;
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_s);
    let reply = nodecore::guest_files::command_bytes(socket, &payload, deadline)
        .map_err(|e| Error::control(e.to_string()))?;
    if let Ok(chk) = serde_json::from_slice::<HostErrorCheck>(&reply) {
        if let Some(err) = chk.error.filter(|s| !s.is_empty()) {
            return Err(Error::control(err));
        }
    }
    Ok(reply)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiWakeBody {
    #[serde(default)]
    vm: Option<String>,
    #[serde(default)]
    vms: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    request_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiSleepBody {
    #[serde(default)]
    vm: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    #[allow(dead_code)]
    request_id: Option<String>,
}

#[derive(Serialize)]
struct RouteErr<'a> {
    error: RouteErrInner<'a>,
}

#[derive(Serialize)]
struct RouteErrInner<'a> {
    code: &'a str,
    message: &'a str,
}

fn wire_err(status: u16, code: &str, message: &str) -> crate::handlers::Wire {
    let body = serde_json::to_vec(&RouteErr {
        error: RouteErrInner { code, message },
    })
    .unwrap_or_default();
    (status, crate::handlers::headers(), body)
}

/// Node API handler for `POST /node/v1/fleets/:id/wake` and `POST /node/v1/fleets/:id/sleep`.
pub fn route(root: &Path, method: &str, path: &str, body: &[u8]) -> Option<crate::handlers::Wire> {
    let stripped = path
        .strip_prefix(crate::handlers::PREFIX)
        .or_else(|| path.strip_prefix("/v1"))?;
    let rest = stripped.strip_prefix("/fleets/")?;
    let (id, action) = rest
        .strip_suffix("/wake")
        .map(|id| (id, "wake"))
        .or_else(|| rest.strip_suffix("/sleep").map(|id| (id, "sleep")))?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    if method != "POST" {
        return Some(wire_err(405, "method_not_allowed", &format!("{method} is not allowed on {path}")));
    }
    let node = match crate::api::open(root) {
        Ok(n) => n,
        Err(e) => return Some(wire_err(500, "internal", e.message())),
    };
    let name = match crate::handlers::resolve_name(&node, id) {
        Ok(n) => n,
        Err(_) => return Some(wire_err(404, "not_found", "fleet not found")),
    };
    let fleet = match node.get(&name) {
        Ok(f) => f,
        Err(_) => return Some(wire_err(404, "not_found", "fleet not found")),
    };
    if fleet.phase != ::store::phases::Phase::Running {
        return Some(wire_err(
            409,
            "conflict",
            &format!("fleet is {}", fleet.phase.as_str()),
        ));
    }
    let Some(sock) = host_socket_from_node(&node) else {
        return Some(wire_err(503, "unavailable", "host service socket not configured"));
    };
    let work = node.c.workspace(&fleet.workspace);
    let fenced = |run: Box<dyn FnOnce() -> crate::handlers::Wire>| -> Option<crate::handlers::Wire> {
        match node.deletion_writer(Some(&work), || Ok(run())) {
            Ok(wire) => Some(wire),
            Err(crate::handlers::Error::Conflict(msg)) => Some(wire_err(409, "conflict", &msg)),
            Err(e) => Some(wire_err(500, "internal", e.message())),
        }
    };
    match action {
        "wake" => {
            let parsed: ApiWakeBody = if body.is_empty() {
                ApiWakeBody::default()
            } else {
                match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return Some(wire_err(400, "bad_request", &format!("invalid JSON body: {e}"))),
                }
            };
            let timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
            let work_c = work.clone();
            fenced(Box::new(move || {
                match request_wake_many(&sock, &work_c, &fleet.uid, parsed.vm.as_deref(), &parsed.vms, timeout_s) {
                    Ok(bytes) => (200, crate::handlers::headers(), bytes),
                    Err(e) if e.kind() == kernel::Kind::Capacity => wire_err(503, "capacity", &e.to_string()),
                    Err(e) => wire_err(500, "wake_failed", &e.to_string()),
                }
            }))
        }
        "sleep" => {
            let parsed: ApiSleepBody = if body.is_empty() {
                ApiSleepBody::default()
            } else {
                match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return Some(wire_err(400, "bad_request", &format!("invalid JSON body: {e}"))),
                }
            };
            let timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
            let work_c = work.clone();
            fenced(Box::new(move || {
                match request_sleep(&sock, &work_c, &fleet.uid, parsed.vm.as_deref(), parsed.force, timeout_s) {
                    Ok(bytes) => (200, crate::handlers::headers(), bytes),
                    Err(e) => wire_err(409, "sleep_refused", &e.to_string()),
                }
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inhibit_lease_blocks_until_cleared_or_expired() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/demo");
        fs::create_dir_all(&work).unwrap();
        assert!(active_inhibit_reason(&work, "w1").is_none());
        write_inhibit_lease(&work, "w1", 60, "running migration").unwrap();
        let reason = active_inhibit_reason(&work, "w1").unwrap();
        assert!(reason.contains("running migration"), "{reason}");
        clear_inhibit_lease(&work, "w1");
        assert!(active_inhibit_reason(&work, "w1").is_none());
    }

    #[test]
    fn ingress_activity_marker_detected_within_window() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        assert!(!recent_ingress_activity(work, "web", 30.0));
        touch_ingress_activity(work, "web");
        assert!(recent_ingress_activity(work, "web", 30.0));
    }

    #[test]
    fn wait_for_memory_headroom_checks_available_and_fails_with_capacity() {
        // Sufficient memory passes immediately.
        assert!(wait_for_memory_headroom_with(512, 512, 0.2, || Some(2048)).is_ok());
        // Missing meminfo fails open (cannot inspect).
        assert!(wait_for_memory_headroom_with(512, 512, 0.2, || None).is_ok());
        // Insufficient memory returns Capacity error after deadline.
        let err = wait_for_memory_headroom_with(1024, 512, 0.05, || Some(800)).unwrap_err();
        assert_eq!(err.kind(), kernel::Kind::Capacity, "expected Capacity, got: {err}");
        assert!(err.to_string().contains("contended"), "{err}");
    }

    #[test]
    fn cached_idle_spec_caches_negative_and_reloads_when_idle_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/demo");
        fs::create_dir_all(work.join("runtime")).unwrap();
        let spec_path = work.join("runtime/applied-spec.json");

        // Non-idle fleet is negatively cached (`None`).
        fs::write(&spec_path, r#"{"vms":[{"id":"w1","memoryMiB":512}]}"#).unwrap();
        let hs = HostSleep::new();
        assert!(hs.cached_idle_spec(&work).is_none());
        assert_eq!(hs.spec_cache.len(), 1);

        // Rewriting the spec with a newer mtime and `sleep.mode == "idle"` reloads it.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(
            &spec_path,
            r#"{"vms":[{"id":"w1","memoryMiB":512,"sleep":{"mode":"idle","afterSeconds":60,"cpuThresholdPct":5.0}}]}"#,
        )
        .unwrap();
        let loaded = hs.cached_idle_spec(&work).expect("expected idle spec reload");
        assert_eq!(loaded.vms.len(), 1);
        assert_eq!(loaded.vms[0].id, "w1");
    }

    #[test]
    fn route_validates_method_and_unknown_fleet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Wrong HTTP method -> 405
        let (st, _, _) = route(root, "GET", "/node/v1/fleets/demo/wake", b"").unwrap();
        assert_eq!(st, 405);
        // Non-matching path -> None
        assert!(route(root, "POST", "/node/v1/fleets/demo/other", b"").is_none());
        // Valid path on missing store -> 500 or 404 (never panics)
        let (st, _, _) = route(root, "POST", "/node/v1/fleets/missing/sleep", b"{}").unwrap();
        assert!(st == 404 || st == 500, "unexpected status {st}");
    }

    #[test]
    fn sleep_wake_and_inhibit_reject_out_of_root_and_symlink_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("control");
        let projects = control.join("projects");
        let valid_work = projects.join("demo");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&valid_work).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let symlink_work = projects.join("escape-link");
        std::os::unix::fs::symlink(&outside, &symlink_work).unwrap();
        let platform = dir.path().join("platform.json");
        fs::write(&platform, "{}").unwrap();

        let hs = HostSleep::new();
        let bad_workspaces: Vec<PathBuf> = vec![
            PathBuf::from("/tmp/projects/x"),
            PathBuf::from("../escape"),
            projects.join("../outside"),
            projects.join("demo/nested"),
            projects.clone(),
            symlink_work,
        ];

        for bad in &bad_workspaces {
            let sleep_raw = serde_json::to_vec(&HostRequest::VmSleep(SleepRequest {
                workspace: bad.clone(),
                uid: "u1".into(),
                vm_id: Some("w1".into()),
                force: false,
            }))
            .unwrap();
            let err = hs
                .serve_bytes(&sleep_raw, &platform, &control)
                .expect("vm_sleep handled")
                .unwrap_err();
            assert!(
                err.to_string().contains("workspace"),
                "vm_sleep should reject {}: {err}",
                bad.display()
            );

            let wake_raw = serde_json::to_vec(&HostRequest::VmWake(WakeRequest {
                workspace: bad.clone(),
                uid: "u1".into(),
                vm_id: Some("w1".into()),
                vm_ids: vec![],
            }))
            .unwrap();
            let err = hs
                .serve_bytes(&wake_raw, &platform, &control)
                .expect("vm_wake handled")
                .unwrap_err();
            assert!(
                err.to_string().contains("workspace"),
                "vm_wake should reject {}: {err}",
                bad.display()
            );

            let inhibit_raw = serde_json::to_vec(&HostRequest::VmInhibit(InhibitRequest {
                workspace: bad.clone(),
                vm_id: "w1".into(),
                ttl_s: 30,
                reason: "test".into(),
            }))
            .unwrap();
            let err = hs
                .serve_bytes(&inhibit_raw, &platform, &control)
                .expect("vm_inhibit handled")
                .unwrap_err();
            assert!(
                err.to_string().contains("workspace"),
                "vm_inhibit should reject {}: {err}",
                bad.display()
            );
        }

        // Bad vm_id / uid values are rejected even under a valid workspace.
        for bad_id in ["../evil", "a/b", ".hidden", ""] {
            let inhibit_raw = serde_json::to_vec(&HostRequest::VmInhibit(InhibitRequest {
                workspace: valid_work.clone(),
                vm_id: bad_id.into(),
                ttl_s: 30,
                reason: "test".into(),
            }))
            .unwrap();
            assert!(
                hs.serve_bytes(&inhibit_raw, &platform, &control)
                    .unwrap()
                    .is_err(),
                "vm_inhibit should reject vm_id {bad_id:?}"
            );
        }
        let bad_uid_wake = serde_json::to_vec(&HostRequest::VmWake(WakeRequest {
            workspace: valid_work.clone(),
            uid: "../escape".into(),
            vm_id: Some("w1".into()),
            vm_ids: vec![],
        }))
        .unwrap();
        assert!(
            hs.serve_bytes(&bad_uid_wake, &platform, &control)
                .unwrap()
                .is_err()
        );

        // Valid workspace + valid vm_id succeeds for vm_inhibit.
        let ok_inhibit = serde_json::to_vec(&HostRequest::VmInhibit(InhibitRequest {
            workspace: valid_work.clone(),
            vm_id: "w1".into(),
            ttl_s: 30,
            reason: "valid".into(),
        }))
        .unwrap();
        hs.serve_bytes(&ok_inhibit, &platform, &control)
            .unwrap()
            .expect("valid vm_inhibit should succeed");
        clear_inhibit_lease(&valid_work, "w1");
    }

    #[test]
    fn resolve_image_path_confines_lower_and_validates_tags() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let host_root = dir.path().join("host");
        let images_dir = host_root.join("images");
        let nested_dir = images_dir.join("sub");
        let platform_dir = dir.path().join("platform");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(&platform_dir).unwrap();

        let golden = platform_dir.join("golden.ext4");
        let allowed_img = images_dir.join("py312.ext4");
        let nested_img = nested_dir.join("nested.ext4");
        let outside = dir.path().join("outside.ext4");
        fs::write(&golden, b"golden").unwrap();
        fs::write(&allowed_img, b"py312").unwrap();
        fs::write(&nested_img, b"nested").unwrap();
        fs::write(&outside, b"secret").unwrap();

        let sym_in_images = images_dir.join("evil.ext4");
        symlink(&outside, &sym_in_images).unwrap();

        let mut platform = Platform {
            host_root: Some(host_root.display().to_string()),
            ..Default::default()
        };
        platform
            .rest
            .insert("goldenImage".into(), serde_json::Value::String(golden.display().to_string()));

        let spec: FleetSpecBody = serde_json::from_value(serde_json::json!({
            "vms": [{"id": "w1", "memoryMiB": 512}]
        }))
        .unwrap();
        let entry = &spec.vms[0];

        let vm_with_lower = |lower: &Path| -> record::Vm {
            let mut vm = record::Vm::default();
            vm.disk_preparation = Some(resources::vms::records::DiskPreparation {
                lower: Some(lower.display().to_string()),
                ..Default::default()
            });
            vm
        };

        let work = dir.path().join("work");
        let work_prepared_dir = work.join("images/golden");
        fs::create_dir_all(&work_prepared_dir).unwrap();
        let work_prepared = work_prepared_dir.join("prepared.ext4");
        fs::write(&work_prepared, b"prepared").unwrap();
        let work_symlink_dir = work.join("images/evil");
        fs::create_dir_all(&work_symlink_dir).unwrap();
        let work_symlink = work_symlink_dir.join("prepared.ext4");
        symlink(&outside, &work_symlink).unwrap();

        // Arbitrary outside lower path -> rejected.
        let err = resolve_image_path(&work, &vm_with_lower(&outside), &spec, entry, &platform).unwrap_err();
        assert!(err.to_string().contains("untrusted lower"), "{err}");

        // Symlink inside <hostRoot>/images/ -> rejected.
        let err = resolve_image_path(&work, &vm_with_lower(&sym_in_images), &spec, entry, &platform).unwrap_err();
        assert!(err.to_string().contains("untrusted lower"), "{err}");

        // Symlink at <work>/images/evil/prepared.ext4 -> rejected.
        let err = resolve_image_path(&work, &vm_with_lower(&work_symlink), &spec, entry, &platform).unwrap_err();
        assert!(err.to_string().contains("untrusted lower"), "{err}");

        // Nested subdirectory inside <hostRoot>/images/ -> rejected.
        let err = resolve_image_path(&work, &vm_with_lower(&nested_img), &spec, entry, &platform).unwrap_err();
        assert!(err.to_string().contains("untrusted lower"), "{err}");

        // Canonical goldenImage -> accepted.
        assert_eq!(
            resolve_image_path(&work, &vm_with_lower(&golden), &spec, entry, &platform).unwrap(),
            fs::canonicalize(&golden).unwrap()
        );

        // Direct regular child of <hostRoot>/images/ -> accepted.
        assert_eq!(
            resolve_image_path(&work, &vm_with_lower(&allowed_img), &spec, entry, &platform).unwrap(),
            fs::canonicalize(&allowed_img).unwrap()
        );

        // Regular per-fleet prepared image at <work>/images/<name>/prepared.ext4 -> accepted.
        assert_eq!(
            resolve_image_path(&work, &vm_with_lower(&work_prepared), &spec, entry, &platform).unwrap(),
            fs::canonicalize(&work_prepared).unwrap()
        );

        // Invalid prebuilt tags rejected.
        for bad_tag in ["", ".", "..", "../outside", "a/b", "a\\b", "foo\0bar", "a..b"] {
            assert!(!is_safe_image_tag(bad_tag), "expected {bad_tag:?} to be rejected");
            let bad_spec: FleetSpecBody = serde_json::from_value(serde_json::json!({
                "images": {"custom": {"image": bad_tag}},
                "vms": [{"id": "w1", "memoryMiB": 512, "image": "custom"}]
            }))
            .unwrap();
            let err = resolve_image_path(&work, &record::Vm::default(), &bad_spec, &bad_spec.vms[0], &platform)
                .unwrap_err();
            assert!(err.to_string().contains("invalid prebuilt image tag"), "{bad_tag:?}: {err}");
        }

        // Safe tag pointing at a symlink in <hostRoot>/images/ -> rejected.
        let sym_spec: FleetSpecBody = serde_json::from_value(serde_json::json!({
            "images": {"custom": {"image": "evil"}},
            "vms": [{"id": "w1", "memoryMiB": 512, "image": "custom"}]
        }))
        .unwrap();
        let err = resolve_image_path(&work, &record::Vm::default(), &sym_spec, &sym_spec.vms[0], &platform)
            .unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");

        // Safe tag pointing at regular file in <hostRoot>/images/ -> accepted.
        let ok_spec: FleetSpecBody = serde_json::from_value(serde_json::json!({
            "images": {"custom": {"image": "py312"}},
            "vms": [{"id": "w1", "memoryMiB": 512, "image": "custom"}]
        }))
        .unwrap();
        assert_eq!(
            resolve_image_path(&work, &record::Vm::default(), &ok_spec, &ok_spec.vms[0], &platform).unwrap(),
            fs::canonicalize(&allowed_img).unwrap()
        );
    }

    #[test]
    fn placed_vm_spec_validates_snap_cgroup() {
        let spec: FleetSpecBody = serde_json::from_value(serde_json::json!({
            "vms": [{"id": "w1", "memoryMiB": 512}]
        }))
        .unwrap();
        let entry = &spec.vms[0];
        let platform = Platform::default();
        let make_snap = |cg: &str| record::SleepRecord {
            at: 1.0,
            snap_path: "/snap".into(),
            mem_path: "/mem".into(),
            sparse_bytes: 0,
            firecracker: "/fc".into(),
            firecracker_sha256: "a".into(),
            kernel: "/vmlinux".into(),
            kernel_sha256: "b".into(),
            boot_nonce: "n1".into(),
            disk_model: "overlay".into(),
            address: serde_json::from_value(serde_json::json!({
                "tap": "tap0", "ip": "10.0.0.2", "gateway": "10.0.0.1", "mac": "02:00:00:00:00:01"
            }))
            .unwrap(),
            cgroup: cg.into(),
        };

        // Escaped cgroup is cleared to None.
        let bad = placed_vm_spec(&platform, "u1", entry, &make_snap("/sys/fs/cgroup/system.slice/evil"));
        assert_eq!(bad.cgroup, None);

        // Valid cgroup beneath node VM pool root is preserved.
        let valid_cg = resources::vms::cgroups::cg()
            .join("u1")
            .join("w1")
            .display()
            .to_string();
        let ok = placed_vm_spec(&platform, "u1", entry, &make_snap(&valid_cg));
        assert_eq!(ok.cgroup, Some(valid_cg));
    }
}
