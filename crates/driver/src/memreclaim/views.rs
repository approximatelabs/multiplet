//! Settings (the config store's ``reclaim`` keys), views (what a pass measured) and
//! actions (what it does).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::memreclaim::errors::Result;

pub const MIB: i64 = 1024 * 1024;
/// A balloon within this of its target counts as there.
pub const TOLERANCE_MIB: i64 = 8;

/// The reclaim settings: the config store's ``reclaim`` keys, under their platform.json
/// names (``memoryReclaim``) when serialized, with the floor and hysteresis resolved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub enabled: bool,
    pub interval_s: f64,
    #[serde(rename = "floorMiB")]
    pub floor_mib: f64,
    #[serde(rename = "hysteresisMiB")]
    pub hysteresis_mib: f64,
    pub deadline_s: f64,
    pub restart_limit: i64,
    pub stats_interval_s: f64,
    pub free_page_reporting: bool,
}

/// The RAM the host keeps free, ``reclaim.floor_mib``, by default half the host reserve
/// (at least 2 GiB). Admission keeps it free and the reclaimer defends it.
pub fn host_floor_mib() -> u64 {
    floor_mib(&multiplet_config::get())
}

fn floor_mib(config: &multiplet_config::Config) -> u64 {
    let half = (config.resources.host_reserve_mib / 2).max(2048);
    config.reclaim.floor_mib.unwrap_or(half)
}

/// The config store's ``reclaim`` keys, with the floor and the hysteresis (default a
/// quarter of the floor, at least 1 GiB) resolved.
pub fn settings() -> Result<Settings> {
    let config = multiplet_config::get();
    let r = &config.reclaim;
    let floor = floor_mib(&config);
    Ok(Settings {
        enabled: r.enabled,
        interval_s: r.interval_s as f64,
        floor_mib: floor as f64,
        hysteresis_mib: r.hysteresis_mib.unwrap_or_else(|| (floor >> 2).max(1024)) as f64,
        deadline_s: r.deadline_s as f64,
        restart_limit: r.restart_limit as i64,
        stats_interval_s: r.stats_interval_s as f64,
        free_page_reporting: r.free_page_reporting,
    })
}

/// The host as one pass measured it.
#[derive(Clone, Debug, PartialEq)]
pub struct HostView {
    /// The host's MemAvailable less the page cache memory.min protects ...
    pub available_mib: f64,
    /// ... which is this much, taken out of it once.
    pub protected_mib: f64,
    /// Room for non-reclaimable memory under the VM pool's own memory.max, and under the
    /// tightest of its capped ancestors (multiplet.slice: VMs, harnesses and services);
    /// None: uncapped.
    pub pool_mib: Option<f64>,
    pub outer_mib: Option<f64>,
}

impl HostView {
    pub fn new(available_mib: f64) -> HostView {
        HostView { available_mib, protected_mib: 0.0, pool_mib: None, outer_mib: None }
    }

    /// Each limit free memory is judged against: (cause, room, floor). The host's
    /// MemAvailable and multiplet.slice keep the floor free; the VM pool's own cap,
    /// which holds only VMs, keeps half the hysteresis.
    pub fn bounds(&self, s: &Settings) -> Vec<(&'static str, f64, f64)> {
        let mut found = vec![("host", self.available_mib, s.floor_mib)];
        if let Some(outer) = self.outer_mib {
            found.push(("pool", outer, s.floor_mib));
        }
        if let Some(pool) = self.pool_mib {
            found.push(("pool", pool, s.hysteresis_mib / 2.0));
        }
        found
    }

    /// ``(cause, MiB)`` to free now: for the bound furthest below its floor, what brings
    /// it back to floor + hysteresis. ``("host", 0)`` when no bound is below its floor.
    pub fn shortfall(&self, s: &Settings) -> (&'static str, f64) {
        let mut worst = ("host", 0.0);
        for (cause, room, floor) in self.bounds(s) {
            let short = if room < floor { floor + s.hysteresis_mib - room } else { 0.0 };
            if short > worst.1 {
                worst = (cause, short);
            }
        }
        worst
    }

    /// What every bound has above floor + hysteresis (negative: below it).
    pub fn spare_mib(&self, s: &Settings) -> f64 {
        self.bounds(s).iter().map(|(_, room, floor)| room - floor - s.hysteresis_mib).fold(f64::INFINITY, f64::min)
    }
}

pub type Key = (String, String);

/// One VM as one pass measured it.
#[derive(Clone, Debug, PartialEq)]
pub struct VMView {
    pub uid: String,
    pub vm_id: String,
    pub guarantee_mib: i64,
    pub limit_mib: i64,
    pub overhead_mib: f64,
    /// Non-reclaimable memory its cgroup holds (guest RAM and VMM overhead).
    pub resident_mib: Option<f64>,
    pub alive: bool,
    /// Fleet phase is running (not starting or stopping), and recovery is not exhausted.
    pub running: bool,
    pub balloon_target_mib: Option<i64>,
    pub balloon_actual_mib: Option<i64>,
    pub guest_available_mib: Option<f64>,
    pub guest_total_mib: Option<f64>,
    pub guest_oom_kills: Option<i64>,
    /// The balloon statistics read failed (timeout, socket error), which is not the same
    /// as a VM without a balloon.
    pub stats_failed: bool,
    pub agents: Vec<String>,
    pub state: crate::memreclaim::state::VmState,
    pub process_identity: Option<kernel::process::Identity>,
    pub work: Option<PathBuf>,
    pub socket: Option<PathBuf>,
    pub address: Option<resources::vms::Address>,
    pub plan: Option<resources::vms::VmSpec>,
    pub cgroup: Option<PathBuf>,
}

impl VMView {
    pub fn new(uid: &str, vm_id: &str, guarantee_mib: i64, limit_mib: i64) -> VMView {
        VMView {
            uid: uid.to_string(),
            vm_id: vm_id.to_string(),
            guarantee_mib,
            limit_mib,
            overhead_mib: 0.0,
            resident_mib: None,
            alive: true,
            running: true,
            balloon_target_mib: None,
            balloon_actual_mib: None,
            guest_available_mib: None,
            guest_total_mib: None,
            guest_oom_kills: None,
            stats_failed: false,
            agents: Vec::new(),
            state: Default::default(),
            process_identity: None,
            work: None,
            socket: None,
            address: None,
            plan: None,
            cgroup: None,
        }
    }

    pub fn key(&self) -> Key {
        (self.uid.clone(), self.vm_id.clone())
    }

    pub fn burst_mib(&self) -> i64 {
        0.max(self.limit_mib - self.guarantee_mib)
    }

    /// May burst: only these are ever lent to or reclaimed from.
    pub fn preemptible(&self) -> bool {
        self.limit_mib > self.guarantee_mib
    }

    /// The balloon target: the VMM's when it answered, else the one last set.
    pub fn target(&self) -> i64 {
        self.balloon_target_mib.or(self.state.balloon_target_mib).unwrap_or(0)
    }

    pub fn actual(&self) -> i64 {
        self.balloon_actual_mib.unwrap_or(0)
    }

    /// What the guest may use now: its RAM less the balloon's target.
    pub fn grant_mib(&self) -> i64 {
        self.limit_mib - self.target()
    }

    /// What the guest holds: resident memory less VMM overhead. Unmeasured: its grant.
    pub fn used_mib(&self) -> f64 {
        match self.resident_mib {
            Some(resident) => f64::max(0.0, resident - self.overhead_mib),
            None => self.grant_mib() as f64,
        }
    }

    /// Resident memory above the guarantee (and VMM overhead).
    pub fn over_mib(&self) -> f64 {
        f64::max(0.0, self.used_mib() - self.guarantee_mib as f64).min(self.burst_mib() as f64)
    }

    /// The balloon reached ``target``, or the guest holds no more than it leaves.
    pub fn reached(&self, target: i64) -> bool {
        if self.balloon_actual_mib.is_some_and(|actual| actual >= target - TOLERANCE_MIB) {
            return true;
        }
        self.resident_mib.is_some() && self.used_mib() <= (self.limit_mib - target + TOLERANCE_MIB) as f64
    }
}

/// A view as the reclaimer shares it: one object the pass, its actions and whoever
/// measured it all see.
#[derive(Clone, Debug)]
pub struct ViewRef(Arc<Mutex<VMView>>);

impl ViewRef {
    pub fn new(view: VMView) -> ViewRef {
        ViewRef(Arc::new(Mutex::new(view)))
    }
    pub fn get(&self) -> MutexGuard<'_, VMView> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    pub fn snapshot(&self) -> VMView {
        self.get().clone()
    }
    pub fn key(&self) -> Key {
        self.get().key()
    }
}

impl From<VMView> for ViewRef {
    fn from(view: VMView) -> ViewRef {
        ViewRef::new(view)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Inflate,
    Deflate,
    Hold,
    Preempt,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inflate => "inflate",
            Self::Deflate => "deflate",
            Self::Hold => "hold",
            Self::Preempt => "preempt",
        }
    }
}

/// What a pass does to one VM.
#[derive(Clone, Debug)]
pub struct Action {
    /// ``inflate`` (take memory back), ``deflate`` (lend), ``hold`` (stop asking, keep
    /// what came back) or ``preempt`` (kill and restart at the guarantee).
    pub kind: ActionKind,
    pub vm: ViewRef,
    /// The balloon target.
    pub target_mib: i64,
    /// What the agents are told the node ran short of (``notices::CAUSES``).
    pub cause: String,
}
