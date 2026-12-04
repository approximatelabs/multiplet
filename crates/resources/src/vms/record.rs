//! A VM's record: what the node has set up for one VM, in one file of its own
//! (`multiplet_kernel::fleet_record`, `fleet-control/<fleet>/vms/<vm>.json`).
//!
//! Who may write it: the host side that changes that VM on the machine (a start, a stop, a
//! recovery), under the VM's lock; the reclaimer only while it holds the fleet's lifecycle
//! lock for a preemption, which is then the one change made to that VM. One writer at a time.
//!
//! Every fact is stated once: whether a VM monitor may be running and which one, its boot,
//! whether that boot is ready, the startup receipt, the launch that is starting it, a
//! preemption in progress, and how its disk was made.
//! Nothing is inferred from a file's presence or age.
//!
//! The order across a crash: the monitor is named here before it is started, and taken
//! out only once it is gone.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::vms::errors::Result;
use crate::vms::model::{Address, PidIdentity};
use crate::vms::records::{DiskPreparation, Incarnation, StartupReceipt};

/// Durable snapshot metadata of a sleeping VM (VMM exited, 0 active RAM reserved).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SleepRecord {
    pub at: f64,
    pub snap_path: String,
    pub mem_path: String,
    pub sparse_bytes: u64,
    pub firecracker: String,
    pub firecracker_sha256: String,
    pub kernel: String,
    pub kernel_sha256: String,
    pub boot_nonce: String,
    pub disk_model: String,
    pub address: Address,
    pub cgroup: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Vm {
    /// The VM monitor that may be running: named before it is started (the jailer's
    /// process until the handoff, then the monitor), dropped once it is gone.
    pub process: Option<PidIdentity>,
    /// The current boot: its group and permission from the launch on, the rest once booted.
    pub incarnation: Option<Incarnation>,
    /// The guest confirmed ready, for the boot it names.
    pub ready: Option<Ready>,
    /// The one-shot startup the guest ran.
    pub startup: Option<StartupReceipt>,
    /// The start that is launching this VM.
    pub launching: Option<PidIdentity>,
    /// A preemption stops and restarts the VM until then: its exit is not a crash.
    pub preempting_until: Option<f64>,
    /// How the VM's disk was made.
    pub disk_preparation: Option<DiskPreparation>,
    /// Snapshot record while the VM is sleeping on local NVMe (0 RAM reserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleeping: Option<SleepRecord>,
    /// Timestamp while a snapshot wake is actively in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waking_since: Option<f64>,
    /// Most recent reason the idle-sleep detector refused to sleep this VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_blocked_reason: Option<String>,
    /// Epoch seconds until which sleep is inhibited via `fleet.internal /self/inhibit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inhibit_until: Option<f64>,
    /// Reason for the active sleep-inhibit lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inhibit_reason: Option<String>,
    /// Remote sandbox liveness for non-local VM substrates (e.g. Kubernetes Pods) that have
    /// no host-local VMM PID. `None` on local Firecracker hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_alive: Option<bool>,
}

impl multiplet_kernel::fleet_record::Section for Vm {
    const KEY: &'static str = "vm";
}

/// The readiness the guest reported, and the boot (its nonce) it belongs to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ready {
    pub boot: String,
    pub document: Map<String, Value>,
}

impl Vm {
    /// A VM monitor (local process or remote sandbox) of this record runs now.
    pub fn alive(&self) -> bool {
        self.process.as_ref().is_some_and(PidIdentity::alive) || self.remote_alive == Some(true)
    }

    /// The recorded boot is the one the guest confirmed ready (whether it still runs is `alive`).
    pub fn confirmed_ready(&self) -> bool {
        let boot = self.incarnation.as_ref().and_then(|i| i.boot.as_ref()).map(|b| b.boot_nonce.as_str());
        boot.is_some_and(|boot| self.ready.as_ref().is_some_and(|ready| ready.boot == boot))
    }

    /// Preempted until a time still to come.
    pub fn preempting(&self, now: f64) -> bool {
        self.preempting_until.is_some_and(|until| until > now)
    }

    /// VM is durably snapshotted to disk with no live VMM process.
    pub fn is_sleeping(&self) -> bool {
        self.sleeping.is_some() && !self.alive()
    }
}

/// VM `vm` of the workspace `work`, as last written (the default for a VM never recorded).
pub fn read(work: &Path, vm: &str) -> Result<Vm> {
    multiplet_kernel::fleet_record::read_vm(work, vm)
}

/// Change VM `vm`'s record under its lock; written only when it changed.
pub fn update<T>(work: &Path, vm: &str, change: impl FnOnce(&mut Vm) -> Result<T>) -> Result<T> {
    multiplet_kernel::fleet_record::update_vm(work, vm, change)
}

/// Record that `owner` (the start's process) is launching the VMs `ids`, or with None that
/// the launch ended. Each VM has its own file, so they are written in parallel.
pub fn set_launching(work: &Path, ids: &[String], owner: Option<&PidIdentity>) -> Result<()> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        let writers: Vec<_> = ids
            .chunks(ids.len().div_ceil(threads).max(1))
            .map(|chunk| scope.spawn(move || chunk.iter().try_for_each(|id| update(work, id, |held| Ok(held.launching = owner.cloned())))))
            .collect();
        writers.into_iter().try_for_each(|writer| writer.join().unwrap_or_else(|_| Err(crate::vms::Error::control("a record writer panicked"))))
    })
}

/// The VMs `ids` of `work` with their records.
pub fn read_all<'a>(work: &Path, ids: impl IntoIterator<Item = &'a str>) -> Result<BTreeMap<String, Vm>> {
    ids.into_iter().map(|id| Ok((id.to_string(), read(work, id)?))).collect()
}
