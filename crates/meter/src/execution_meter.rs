//! A fleet's physical usage: the pure fold of the node's append-only L2 effects logs.
//!
//! There is one counter per fleet (`u:<uid>`), folded strictly from L2. No JSON meter
//! store, no shadow comparator, no dual paths.

use crate::authority::{self, Permission};
use crate::effects::log as effects_log;
use crate::effects::schema::{serde_opt_bigint, AgentRef, Effect, VmUnit};
use crate::effects::{capture, fleets, fold};
use crate::errors::{Error, Result};
use multiplet_kernel::fs::{locked, normalize};
use crate::usage::{UsageView, TICKS};
use indexmap::IndexMap;
use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, LazyLock};

pub const PREFIX: &str = "u:";

static FOLDERS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<fleets::NodeFold>>>>> = LazyLock::new(Default::default);

static SCOPES: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Default::default);

/// From now on this process folds only `work`'s fleet (and the node's own log) of its
/// node: for a short-lived process that reads one fleet's usage, such as a command relay
/// checking its fleet's allowance. Views of that fleet are unchanged; other fleets read as
/// never metered. A workspace outside a node, or not a fleet's, leaves the fold whole.
pub fn scope_process_to(work: &Path) -> Result<()> {
    let (work, root) = (normalize(work), root_of(work));
    let Some(fleet) = fleets::of_key(&capture::fleet_key(&root, &work)?).map(str::to_owned) else { return Ok(()) };
    SCOPES.lock().unwrap().insert(root.clone(), fleet);
    clear_cache(&root);
    Ok(())
}

/// Drop the in-process fold caches, the node's and each fleet's (used when verifying SR-01 cache rebuilds).
pub fn clear_cache(root: &Path) {
    let root = normalize(root);
    FOLDERS.lock().unwrap().remove(&root);
    FLEET_FOLDS.lock().unwrap().entries.retain(|(of, _), _| *of != root);
    VIEW_CACHE.lock().unwrap().entries.retain(|(of, _, _), _| *of != root);
}

/// Drop one fleet's cached fold entry (called when a fleet is erased).
pub fn forget_fleet(root: &Path, fleet: &str) {
    let root = normalize(root);
    FLEET_FOLDS.lock().unwrap().entries.remove(&(root.clone(), fleet.to_owned()));
    VIEW_CACHE.lock().unwrap().entries.retain(|(of, f, _), _| *of != root || f != fleet);
}

/// The node control root whose effects log meters `work`; a workspace outside
/// one (the driver run on its own) keeps its own log.
pub fn root_of(work: &Path) -> PathBuf {
    capture::control_root(work).unwrap_or_else(|| normalize(work))
}

/// The node's usage fold, caught up with its logs (cached per process and node).
pub fn projection(root: &Path) -> Result<Arc<fold::LiveProjection>> {
    let root = normalize(root);
    // The map's lock finds the fold; the fold's own lock is held while it reads the logs.
    let found = FOLDERS.lock().unwrap().get(&root).cloned();
    let fold = match found {
        Some(fold) => fold,
        None => {
            let scope = SCOPES.lock().unwrap().get(&root).cloned();
            let made = match scope {
                Some(fleet) => fleets::NodeFold::scoped(&root, &fleet)?,
                None => fleets::NodeFold::new(&root)?,
            };
            FOLDERS.lock().unwrap().entry(root.clone()).or_insert_with(|| Arc::new(Mutex::new(made))).clone()
        }
    };
    let caught = fold.lock().unwrap_or_else(|p| p.into_inner()).catch_up();
    caught
}

/// Maximum per-fleet scoped folds kept in memory (LRU; stopped fleets evicted first).
const MAX_FLEET_FOLDS: usize = 256;

struct FleetFoldEntry {
    fold: Arc<Mutex<fleets::NodeFold>>,
    last_used: u64,
    open: bool,
}

#[derive(Default)]
struct FleetFolds {
    entries: HashMap<(PathBuf, String), FleetFoldEntry>,
    tick: u64,
}

impl FleetFolds {
    fn touch(&mut self, key: &(PathBuf, String)) -> Option<Arc<Mutex<fleets::NodeFold>>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.fold.clone())
    }

    fn insert_or_get(&mut self, key: (PathBuf, String), fold: Arc<Mutex<fleets::NodeFold>>) -> Arc<Mutex<fleets::NodeFold>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.last_used = tick;
            return existing.fold.clone();
        }
        self.entries.insert(key.clone(), FleetFoldEntry { fold: fold.clone(), last_used: tick, open: false });
        while self.entries.len() > MAX_FLEET_FOLDS {
            // Prefer evicting stopped fleets (`open == false`) before running ones, LRU within each.
            let victim = self.entries
                .iter()
                .filter(|(k, _)| *k != &key)
                .min_by_key(|(_, v)| (v.open, v.last_used))
                .map(|(k, _)| k.clone());
            match victim {
                Some(v) => { self.entries.remove(&v); }
                None => break,
            }
        }
        fold
    }
}

/// Each fleet's own fold (`NodeFold::scoped`: the node's log and that fleet's log only), by
/// node root and fleet id: what a read of one fleet catches up, so it reads its own log
/// and the node's, never another fleet's, and waits only for another read of the same
/// fleet (the map's lock is held to find the entry, never across a file read).
/// Owner: this process's meter. The logs are the truth and each fold their cache: a fold
/// catches up from its logs on every read (`NodeFold::catch_up`), and its entry is dropped
/// when the fleet's log directory is gone (the fleet erased) or evicted by LRU.
static FLEET_FOLDS: LazyLock<Mutex<FleetFolds>> = LazyLock::new(Default::default);

/// Cached `(UsageView, accounting Value)` keyed by `(root, fleet_name, counter_key)` and
/// validated against the fold snapshot's identity, watermark, boot, ceiling, and open state.
struct CachedViewEntry {
    identity: std::sync::Weak<()>,
    seq: BigInt,
    offset: BigInt,
    boot: String,
    ceiling_bits: Option<u64>,
    running: bool,
    value: Arc<(UsageView, Value)>,
    last_used: u64,
}

#[derive(Default)]
struct ViewCache {
    entries: HashMap<(PathBuf, String, String), CachedViewEntry>,
    tick: u64,
}

static VIEW_CACHE: LazyLock<Mutex<ViewCache>> = LazyLock::new(Default::default);

/// The fold of the fleet whose log key is `key` (`capture::fleet_key`) at node `root`,
/// caught up: the same views of that fleet as the node's whole fold gives, from its own
/// log and the node's. A key that names no fleet, or a process scoped to one fleet
/// (`scope_process_to`), reads the node's fold.
pub fn fleet_projection(root: &Path, key: &str) -> Result<Arc<fold::LiveProjection>> {
    let root = normalize(root);
    let Some(fleet) = fleets::of_key(key).filter(|_| !SCOPES.lock().unwrap().contains_key(&root)).map(str::to_owned) else {
        return projection(&root);
    };
    let entry = (root.clone(), fleet.clone());
    let found = FLEET_FOLDS.lock().unwrap().touch(&entry);
    let fold = match found {
        Some(fold) => fold,
        None => {
            let made = Arc::new(Mutex::new(fleets::NodeFold::scoped(&root, &fleet)?));
            FLEET_FOLDS.lock().unwrap().insert_or_get(entry.clone(), made)
        }
    };
    let caught = fold.lock().unwrap_or_else(|p| p.into_inner()).catch_up()?;
    if !fleets::dir(&root, &fleet).exists() {
        FLEET_FOLDS.lock().unwrap().entries.remove(&entry);
    } else {
        let is_open = caught.snapshot().fleets.values().any(|f| f.open());
        if let Some(slot) = FLEET_FOLDS.lock().unwrap().entries.get_mut(&entry) {
            slot.open = is_open;
        }
    }
    Ok(caught)
}

/// `fleet_projection` of the fleet `work` belongs to.
pub fn work_projection(work: &Path) -> Result<Arc<fold::LiveProjection>> {
    let work = normalize(work);
    let root = root_of(&work);
    let key = capture::fleet_key(&root, &work)?;
    fleet_projection(&root, &key)
}

fn open_now(f: Option<&fold::FleetUsage>, root: &Path) -> Result<bool> {
    match f {
        Some(f) if f.open() => Ok(f.boot == effects_log::boot_id(Some(&capture::log_path(root)))?),
        _ => Ok(false),
    }
}

/// Whether an incarnation of `work` is open in the current boot (None if never ran).
pub fn running(work: &Path) -> Result<Option<bool>> {
    let (work, root) = (normalize(work), root_of(work));
    let fleet = capture::fleet_key(&root, &work)?;
    let p = work_projection(&work)?.snapshot();
    let mut ran = None;
    // The fleet's counters are keyed `<fleet>#<counter>` (`fold::key`): read those, not
    // every fleet's.
    let first = fold::key(&fleet, "");
    let counters = p.fleets.range(first.clone()..).take_while(|(k, _)| k.starts_with(&first)).map(|(_, f)| f);
    for f in counters.filter(|f| f.fleet == fleet) {
        ran = Some(ran == Some(true) || open_now(Some(f), &root)?);
    }
    Ok(ran)
}

type Newest = Arc<HashMap<String, String>>;

static INDEX: LazyLock<Mutex<HashMap<usize, (std::sync::Weak<()>, BigInt, Newest)>>> = LazyLock::new(Default::default);

fn newest(p: &fold::Projection) -> Newest {
    let identity = Arc::as_ptr(&p.identity) as usize;
    if let Some((weak, seq, cached)) = INDEX.lock().unwrap().get(&identity) {
        if weak.strong_count() > 0 && *seq == p.seq {
            return cached.clone();
        }
    }
    let mut newest: HashMap<&str, (&BigInt, &str)> = HashMap::new();
    for (k, f) in p.fleets.iter() {
        if f.counter.starts_with(PREFIX)
            && newest.get(f.fleet.as_str()).map_or_else(|| f.last_seq >= (-1).into(), |n| &f.last_seq >= n.0)
        {
            newest.insert(&f.fleet, (&f.last_seq, k));
        }
    }
    let found: Newest = Arc::new(newest.into_iter().map(|(fleet, (_, k))| (fleet.to_string(), k.to_string())).collect());
    let mut cache = INDEX.lock().unwrap();
    cache.retain(|_, (w, _, _)| w.strong_count() > 0);
    cache.insert(identity, (Arc::downgrade(&p.identity), p.seq.clone(), found.clone()));
    found
}

/// The fleet's counter in `p`: `u:<uid>`, else its newest `u:` counter.
pub fn current<'a>(p: &'a fold::Projection, fleet: &str, uid: Option<&str>) -> (Option<String>, Option<&'a fold::FleetUsage>) {
    if let Some(uid) = uid.filter(|u| !u.is_empty()) {
        let k = fold::key(fleet, &format!("{PREFIX}{uid}"));
        let f = p.fleets.get(&k);
        return (Some(k), f);
    }
    match newest(p).get(fleet) {
        Some(k) => (Some(k.clone()), p.fleets.get(k)),
        None => (None, None),
    }
}

/// A VM of a fleet spec, as far as the meter reads it.
#[derive(Clone, Debug, Deserialize)]
pub struct VmShape {
    pub id: String,
    #[serde(default)]
    pub vcpu: Option<serde_json::Number>,
    #[serde(default, rename = "cpuQuota")]
    pub cpu_quota: Option<serde_json::Number>,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: u64,
}

impl VmShape {
    pub fn unit(&self) -> Result<VmUnit> {
        let cpu = self.cpu_quota.as_ref().or(self.vcpu.as_ref()).map_or("1", serde_json::Number::as_str);
        Ok(VmUnit { id: self.id.clone(), cpu_units: capture::cpu_units(&self.id, cpu)?, memory_mib: self.memory_mib.into() })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgentShape {
    pub id: String,
    /// None: bound to no VM.
    #[serde(default)]
    pub vm: Option<String>,
}

/// The parts of a fleet spec the meter reads.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct FleetShape {
    #[serde(default)]
    pub vms: Vec<VmShape>,
    #[serde(default)]
    pub agents: Vec<AgentShape>,
}

fn agents(shapes: &[AgentShape]) -> Vec<AgentRef> {
    shapes.iter().map(|a| AgentRef::new(&a.id, a.vm.as_deref().unwrap_or_default())).collect()
}

#[allow(clippy::too_many_arguments)]
fn changes(
    fleet: &str,
    counter: &str,
    uid: &Option<String>,
    old_vms: &BTreeMap<String, VmUnit>,
    old_agents: &[AgentRef],
    new_vms: &IndexMap<String, VmUnit>,
    new_agents: &[AgentRef],
    forced: Option<&str>,
) -> Vec<Effect> {
    let (mut exited, mut resized) = (Vec::new(), Vec::new());
    for (vm_id, vm) in old_vms.iter() {
        match new_vms.get(vm_id) {
            None => exited.push(vm_id.clone()),
            Some(new) if new != vm => resized.push(vm_id.clone()),
            Some(_) => {}
        }
    }
    let started: Vec<VmUnit> = new_vms.iter().filter(|(id, vm)| old_vms.get(*id) != Some(vm)).map(|(_, vm)| vm.clone()).collect();
    let (fleet, counter) = (fleet.to_string(), counter.to_string());
    let cause = |otherwise: &str| forced.unwrap_or(otherwise).to_string();
    let mut out = Vec::new();
    if !exited.is_empty() {
        out.push(Effect::VmExited { fleet: fleet.clone(), counter: counter.clone(), vms: exited, cause: cause("stopped") });
    }
    if !resized.is_empty() {
        out.push(Effect::VmExited { fleet: fleet.clone(), counter: counter.clone(), vms: resized, cause: cause("resized") });
    }
    if !old_agents.is_empty() && old_agents != new_agents {
        let otherwise = if new_agents.is_empty() { "stopped" } else { "replaced" };
        out.push(Effect::HarnessExited { fleet: fleet.clone(), counter: counter.clone(), cause: cause(otherwise) });
    }
    if !started.is_empty() {
        out.push(Effect::VmStarted { fleet: fleet.clone(), counter: counter.clone(), vms: started, uid: uid.clone() });
    }
    if !new_agents.is_empty() && new_agents != old_agents {
        out.push(Effect::HarnessStarted { fleet, counter, agents: new_agents.to_vec(), uid: uid.clone() });
    }
    out
}

/// A change of a fleet's metered membership. `Update::from_json` reads the same fields
/// from a JSON object (unknown fields refused).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    #[serde(default)]
    pub spec: Option<FleetShape>,
    #[serde(default)]
    pub vms: Vec<VmShape>,
    #[serde(default)]
    pub remove_vms: Option<Vec<String>>,
    #[serde(default)]
    pub agents: Option<Vec<AgentShape>>,
    #[serde(default)]
    pub running: Option<bool>,
    #[serde(default)]
    pub permission: Option<Permission>,
    #[serde(default)]
    pub ready: bool,
    /// The cause of the exits this update records (default: stopped, resized, replaced).
    #[serde(skip)]
    pub cause: Option<String>,
}

impl Update {
    pub fn from_json(value: Value) -> Result<Self> {
        Ok(serde_json::from_value(value)?)
    }
}

/// What an update replaced, so that `retract` can undo an effect that never ran.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    #[serde(default, with = "serde_opt_bigint")]
    pub seq: Option<BigInt>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub vms: BTreeMap<String, VmUnit>,
    #[serde(default)]
    pub agents: Vec<AgentRef>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Ceiling {
    /// The published authority's ceiling.
    #[default]
    Unset,
    Given(Option<f64>),
}

#[derive(Clone, Debug, Default)]
pub struct View<'a> {
    pub live: bool,
    pub uid: Option<&'a str>,
    pub ceiling: Ceiling,
}

#[derive(Clone, Default)]
pub struct Meter {
    pub on_update: Option<Arc<dyn Fn() + Send + Sync>>,
}

const USAGE_LOCK: &str = "runtime/execution-usage.lock";

/// A ceiling in seconds as nanoseconds, never below what the counter had billed when
/// it was adopted: the control plane refuses a counter that moves backwards.
fn cap_ns(ceiling: f64, f: &fold::FleetUsage) -> Result<BigInt> {
    let ns = BigInt::from_f64((ceiling * 1e9).round_ties_even()).ok_or_else(|| Error::invalid(format!("ceiling {ceiling} is not finite")))?;
    Ok(ns.max(f.opened_billable_ns.clone()))
}

fn seconds(ns: &BigInt) -> f64 {
    ns.to_f64().unwrap_or(f64::INFINITY) / 1e9
}

impl Meter {
    pub fn new() -> Self {
        Meter::default()
    }

    /// The fleet's uid: the permission's, else the published authority's.
    pub fn uid(&self, work: &Path, permission: Option<&Permission>) -> Result<Option<String>> {
        if let Some(p) = permission.filter(|p| !p.uid.is_empty()) {
            return Ok(Some(p.uid.clone()));
        }
        match authority::read(work) {
            Ok(snapshot) => Ok(snapshot.map(|s| s.uid).filter(|u| !u.is_empty())),
            Err(error) if error.is_common() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn update(&self, work: &Path, args: Update) -> Result<Option<UsageView>> {
        self.update_fields(work, args, None)
    }

    /// `update`, returning what it replaced (an empty receipt when it recorded nothing).
    pub fn update_receipted(&self, work: &Path, args: Update) -> Result<Receipt> {
        let mut receipt = Receipt::default();
        self.update_fields(work, args, Some(&mut receipt))?;
        Ok(receipt)
    }

    fn update_fields(&self, work: &Path, args: Update, receipt: Option<&mut Receipt>) -> Result<Option<UsageView>> {
        if let Some(observer) = &self.on_update {
            observer();
        }
        let work = match &args.permission {
            Some(permission) => normalize(&permission.workspace),
            None => normalize(work),
        };
        let root = root_of(&work);
        let fleet = capture::fleet_key(&root, &work)?;
        let early = locked(&work.join(USAGE_LOCK))?.run(|| self.apply_update_locked(&work, &root, &fleet, &args, receipt))?;
        match early {
            Some(result) => Ok(result),
            None => self.view(&work, View::default()),
        }
    }

    /// Apply `args` while `USAGE_LOCK` is held by the caller.
    fn apply_update_locked(
        &self,
        work: &Path,
        root: &Path,
        fleet: &str,
        args: &Update,
        receipt: Option<&mut Receipt>,
    ) -> Result<Option<Option<UsageView>>> {
        let uid = self.uid(work, args.permission.as_ref())?;
        let p = work_projection(work)?.snapshot();
        let (k, f) = current(&p, fleet, uid.as_deref());
        let (counter_name, counter_uid, old_vms, old_agents, was_ready, counter_key) = match (f, &uid) {
            (Some(f), _) => {
                let counted = open_now(Some(f), root)?;
                let vms = if counted { f.vms.clone() } else { BTreeMap::new() };
                let agents = if counted { f.agents.clone() } else { Vec::new() };
                (f.counter.clone(), f.uid.clone(), vms, agents, f.ready, k)
            }
            (None, Some(uid)) => {
                let counter = format!("{PREFIX}{uid}");
                let key = Some(fold::key(fleet, &counter));
                (counter, Some(uid.clone()), BTreeMap::new(), Vec::new(), false, key)
            }
            (None, None) => {
                let only_stops = args.spec.is_none()
                    && args.vms.is_empty()
                    && (args.remove_vms.is_some() || args.agents.as_ref().is_some_and(Vec::is_empty) || args.running == Some(false));
                if only_stops {
                    return self.view(work, View::default()).map(Some);
                }
                return Err(Error::control("execution effects require current permission"));
            }
        };
        let mut new_vms: IndexMap<String, VmUnit> = old_vms.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut new_agents = old_agents.clone();
        if let Some(spec) = &args.spec {
            new_vms = spec.vms.iter().map(|v| Ok((v.id.clone(), v.unit()?))).collect::<Result<_>>()?;
            new_agents = agents(&spec.agents);
        }
        for vm in &args.vms {
            new_vms.insert(vm.id.clone(), vm.unit()?);
        }
        if let Some(remove) = &args.remove_vms {
            new_vms.retain(|id, _| !remove.contains(id));
        }
        if let Some(shapes) = &args.agents {
            new_agents = agents(shapes);
        }
        if args.running == Some(false) {
            new_vms.clear();
            new_agents.clear();
        }
        let mut effects = changes(fleet, &counter_name, &counter_uid, &old_vms, &old_agents, &new_vms, &new_agents, args.cause.as_deref());
        if f.is_none() && effects.is_empty() {
            // Ensure the fleet counter exists in L2 (e.g. guard register before launch).
            effects.push(Effect::Ready { fleet: fleet.to_owned(), counter: counter_name.clone(), ready: false });
        }
        if args.ready && !new_agents.is_empty() && (!effects.is_empty() || !was_ready) && self.effective(work)? {
            effects.push(Effect::Ready { fleet: fleet.to_owned(), counter: counter_name.clone(), ready: true });
        }
        if !effects.is_empty() {
            let seq = fleets::append(root, &effects)?;
            if let Some(receipt) = receipt {
                *receipt = Receipt { seq: Some(seq), key: counter_key, vms: old_vms, agents: old_agents };
            }
        }
        Ok(None)
    }

    fn effective(&self, work: &Path) -> Result<bool> {
        match authority::read(work) {
            Err(error) if error.is_common() => Ok(true),
            Err(error) => Err(error),
            Ok(snapshot) => Ok(!snapshot.is_some_and(|s| s.stopped())),
        }
    }

    /// Meter `vm` (one of the permission's fleet) unless it is metered already as it is.
    pub fn ensure(&self, work: &Path, vm: &VmShape, permission: &Permission) -> Result<()> {
        let workspace = normalize(&permission.workspace);
        let root = root_of(&workspace);
        let p = work_projection(&workspace)?.snapshot();
        let uid = self.uid(work, Some(permission))?;
        let (_, f) = current(&p, &capture::fleet_key(&root, &workspace)?, uid.as_deref());
        let counted = open_now(f, &root)? && f.and_then(|f| f.vms.get(&vm.id)) == Some(&vm.unit()?);
        if !counted {
            self.update(work, Update { vms: vec![vm.clone()], permission: Some(permission.clone()), ..Update::default() })?;
        }
        Ok(())
    }

    /// Undo the update `receipt` recorded, when nothing was recorded since (its VMs never ran).
    pub fn retract(&self, work: &Path, receipt: &Receipt) -> Result<bool> {
        let (Some(seq), Some(key)) = (&receipt.seq, &receipt.key) else { return Ok(false) };
        if *seq == 0.into() {
            return Ok(false);
        }
        let work = normalize(work);
        let root = root_of(&work);
        locked(&work.join(USAGE_LOCK))?.run(|| {
            let p = work_projection(&work)?.snapshot();
            let Some(f) = p.fleets.get(key) else { return Ok(false) };
            if f.last_seq != *seq || !open_now(Some(f), &root)? {
                return Ok(false);
            }
            let previous: IndexMap<String, VmUnit> = receipt.vms.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let effects = changes(&f.fleet, &f.counter, &f.uid, &f.vms, &f.agents, &previous, &receipt.agents, Some("never_ran"));
            if !effects.is_empty() {
                fleets::append(&root, &effects)?;
            }
            Ok(true)
        })
    }

    /// Record that `vms` (and the harness, when `harness`) exited on their own.
    pub fn exited(&self, work: &Path, vms: &[String], harness: bool) -> Result<Option<UsageView>> {
        let work = normalize(work);
        let root = root_of(&work);
        let p = work_projection(&work)?.snapshot();
        let uid = self.uid(&work, None)?;
        let (_, f) = current(&p, &capture::fleet_key(&root, &work)?, uid.as_deref());
        if !open_now(f, &root)? {
            return Ok(None);
        }
        let f = f.expect("an open counter");
        let mut gone: Vec<String> = vms.iter().filter(|id| f.vms.contains_key(*id)).cloned().collect();
        gone.sort();
        gone.dedup();
        let agents = harness && !f.agents.is_empty();
        if gone.is_empty() && !agents {
            return Ok(None);
        }
        self.update(
            &work,
            Update {
                remove_vms: (!gone.is_empty()).then_some(gone),
                agents: agents.then(Vec::new),
                cause: Some("crashed".into()),
                ..Update::default()
            },
        )
    }

    /// Record that `vms` were intentionally put to sleep (pause-to-disk -> 0 compute credits, cause="stopped").
    /// Drops both the sleeping VMs and every agent bound to them so `fold::unit_rate` drops to 0.
    pub fn slept(&self, work: &Path, vms: &[String]) -> Result<Option<UsageView>> {
        let work = normalize(work);
        let root = root_of(&work);
        let fleet = capture::fleet_key(&root, &work)?;
        let applied = locked(&work.join(USAGE_LOCK))?.run(|| {
            let p = work_projection(&work)?.snapshot();
            let uid = self.uid(&work, None)?;
            let (_, f) = current(&p, &fleet, uid.as_deref());
            if !open_now(f, &root)? {
                return Ok(None);
            }
            let f = f.expect("an open counter");
            let mut gone: Vec<String> = vms.iter().filter(|id| f.vms.contains_key(*id)).cloned().collect();
            gone.sort();
            gone.dedup();
            let gone_set: std::collections::HashSet<&str> = gone.iter().map(String::as_str).collect();
            let remaining_agents: Vec<AgentShape> = f
                .agents
                .iter()
                .filter(|a| !gone_set.contains(a.vm.as_str()))
                .map(|a| AgentShape {
                    id: a.id.clone(),
                    vm: (!a.vm.is_empty()).then(|| a.vm.clone()),
                })
                .collect();
            let agents_changed = remaining_agents.len() != f.agents.len();
            if gone.is_empty() && !agents_changed {
                return Ok(None);
            }
            let still_ready = f.ready && !remaining_agents.is_empty();
            if let Some(observer) = &self.on_update {
                observer();
            }
            let update = Update {
                remove_vms: (!gone.is_empty()).then_some(gone),
                agents: agents_changed.then_some(remaining_agents),
                ready: still_ready,
                cause: Some("stopped".into()),
                ..Update::default()
            };
            self.apply_update_locked(&work, &root, &fleet, &update, None).map(Some)
        })?;
        match applied {
            None => Ok(None),
            Some(Some(early)) => Ok(early),
            Some(None) => self.view(&work, View::default()),
        }
    }

    /// Record that `vm` (and its bound `vm_agents`) woke from sleep, resuming compute metering.
    pub fn woke(&self, work: &Path, vm: &VmShape, vm_agents: &[AgentShape], permission: Option<&Permission>) -> Result<Option<UsageView>> {
        let work = match permission {
            Some(p) => normalize(&p.workspace),
            None => normalize(work),
        };
        let root = root_of(&work);
        let fleet = capture::fleet_key(&root, &work)?;
        let early = locked(&work.join(USAGE_LOCK))?.run(|| {
            let p = work_projection(&work)?.snapshot();
            let uid = self.uid(&work, permission)?;
            let (_, f) = current(&p, &fleet, uid.as_deref());
            let mut merged: Vec<AgentShape> = if open_now(f, &root)? {
                f.map(|f| {
                    f.agents
                        .iter()
                        .map(|a| AgentShape {
                            id: a.id.clone(),
                            vm: (!a.vm.is_empty()).then(|| a.vm.clone()),
                        })
                        .collect()
                })
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut seen_agents: std::collections::HashSet<String> = merged.iter().map(|e| e.id.clone()).collect();
            for a in vm_agents {
                if seen_agents.insert(a.id.clone()) {
                    merged.push(a.clone());
                }
            }
            if let Some(observer) = &self.on_update {
                observer();
            }
            let update = Update {
                vms: vec![vm.clone()],
                agents: (!merged.is_empty()).then_some(merged),
                permission: permission.cloned(),
                ready: true,
                ..Update::default()
            };
            self.apply_update_locked(&work, &root, &fleet, &update, None)
        })?;
        match early {
            Some(result) => Ok(result),
            None => self.view(&work, View::default()),
        }
    }

    fn published_ceiling(&self, work: &Path) -> Result<Option<f64>> {
        match multiplet_kernel::fs::read::<Value>(&authority::path(work)?) {
            Ok(value) => Ok(value.as_ref().and_then(|v| v.get("budget")?.get("ceiling_seconds")?.as_f64())),
            Err(error) if error.is_control() || !error.is_common() => Err(error),
            Err(_) => Ok(None),
        }
    }

    fn set_ready(&self, work: &Path, ready: bool, wanted: impl Fn(&fold::FleetUsage) -> bool) -> Result<()> {
        let work = normalize(work);
        let root = root_of(&work);
        let uid = self.uid(&work, None)?;
        let fleet = capture::fleet_key(&root, &work)?;
        {
            let p = work_projection(&work)?.snapshot();
            let (_, f) = current(&p, &fleet, uid.as_deref());
            if !(open_now(f, &root)? && f.is_some_and(&wanted)) {
                return Ok(());
            }
        }
        locked(&work.join(USAGE_LOCK))?.run(|| {
            let p = work_projection(&work)?.snapshot();
            if let (_, Some(f)) = current(&p, &fleet, uid.as_deref()) {
                if wanted(f) && open_now(Some(f), &root)? {
                    fleets::append(&root, &[Effect::Ready { fleet: f.fleet.clone(), counter: f.counter.clone(), ready }])?;
                }
            }
            Ok(())
        })
    }

    pub fn not_ready(&self, work: &Path) -> Result<()> {
        self.set_ready(work, false, |f| f.ready)
    }

    pub fn withheld(&self, work: &Path) -> Result<bool> {
        let work = normalize(work);
        let root = root_of(&work);
        let p = work_projection(&work)?.snapshot();
        let uid = self.uid(&work, None)?;
        let (_, f) = current(&p, &capture::fleet_key(&root, &work)?, uid.as_deref());
        Ok(open_now(f, &root)? && f.is_some_and(|f| !f.agents.is_empty() && !f.ready))
    }

    pub fn ready_again(&self, work: &Path) -> Result<()> {
        self.set_ready(work, true, |f| !f.agents.is_empty() && !f.ready)
    }

    pub fn agents_at_work(&self, work: &Path) -> Result<bool> {
        let root = root_of(work);
        let looked = (|| -> Result<_> {
            let p = work_projection(&work)?.snapshot();
            Ok((p, capture::fleet_key(&root, work)?, self.uid(work, None)?))
        })();
        let (p, fleet, uid) = match looked {
            Ok(found) => found,
            Err(error) if error.is_common() => return Ok(false),
            Err(error) => return Err(error),
        };
        let (_, f) = current(&p, &fleet, uid.as_deref());
        Ok(open_now(f, &root)? && f.is_some_and(|f| !f.agents.is_empty()))
    }

    pub fn never_metered(&self, work: &Path) -> bool {
        never_metered_with(work, |_| work_projection(work))
    }

    /// Full US-23 accounting report for one fleet workspace, derived strictly from L2.
    pub fn usage_report(&self, work: &Path, uid: Option<&str>, agent_filter: Option<&str>) -> Result<Option<Value>> {
        let work = normalize(work);
        let root = root_of(&work);
        let uid = match uid.filter(|u| !u.is_empty()) {
            Some(u) => Some(u.to_string()),
            None => self.uid(&work, None).ok().flatten(),
        };
        let p = work_projection(&work)?.snapshot();
        let fleet = capture::fleet_key(&root, &work)?;
        let (Some(k), Some(f)) = current(&p, &fleet, uid.as_deref()) else {
            return Ok(None);
        };
        let u = fold::usage(&p, &k, &p.boot, fold::clock(&p, &k)).expect("counter in fold");
        Ok(Some(fold::fleet_accounting(&p, f, &u, agent_filter)))
    }

    /// Full US-23 accounting reports for all fleets in a node's L2 effects log.
    pub fn all_usage_reports(&self, root: &Path, fleet_filter: Option<&str>, agent_filter: Option<&str>) -> Result<Vec<Value>> {
        let report_for_fleet = |fleet_key: &str, want_uid: Option<&str>| -> Result<Option<Value>> {
            let p = fleet_projection(root, fleet_key)?.snapshot();
            let first = fold::key(fleet_key, "");
            let mut newest: Option<(&String, &fold::FleetUsage)> = None;
            for (k, f) in p.fleets.range(first.clone()..).take_while(|(k, _)| k.starts_with(&first)) {
                if f.fleet == fleet_key && f.counter.starts_with(PREFIX) && newest.is_none_or(|(_, n)| f.last_seq >= n.last_seq) {
                    newest = Some((k, f));
                }
            }
            if let Some((k, f)) = newest {
                if want_uid.is_none_or(|u| f.uid.as_deref() == Some(u)) {
                    let u = fold::usage(&p, k, &p.boot, fold::clock(&p, k)).expect("counter in fold");
                    return Ok(Some(fold::fleet_accounting(&p, f, &u, agent_filter)));
                }
            }
            Ok(None)
        };

        // A single-fleet query must NEVER fall through to full-node `projection(root)` on miss.
        if let Some(want) = fleet_filter {
            if want.starts_with("projects/") {
                return Ok(report_for_fleet(want, None)?.into_iter().collect());
            }
            fleets::ensure_split(root)?;
            if fleets::valid(want) && fleets::dir(root, want).is_dir() {
                return Ok(report_for_fleet(&format!("projects/{want}"), None)?.into_iter().collect());
            }
            if let Some(hyph) = hyphenated_uuid(want) {
                if fleets::dir(root, &hyph).is_dir() {
                    if let Some(report) = report_for_fleet(&format!("projects/{hyph}"), None)? {
                        return Ok(vec![report]);
                    }
                }
            }
            // Legacy non-UUID workspaces whose directory name differs from their uid.
            for name in fleets::names(root)? {
                if !is_canonical_uuid(&name) {
                    if let Some(report) = report_for_fleet(&format!("projects/{name}"), Some(want))? {
                        return Ok(vec![report]);
                    }
                }
            }
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let p = projection(root)?.snapshot();
        let current = newest(&p);
        // One report per workspace: its current counter (calls and samples are the workspace's).
        for (k, f) in p.fleets.iter().filter(|(k, f)| current.get(&f.fleet) == Some(*k)) {
            let u = fold::usage(&p, k, &p.boot, fold::clock(&p, k)).expect("counter in fold");
            out.push(fold::fleet_accounting(&p, f, &u, agent_filter));
        }
        Ok(out)
    }

    fn build_usage_view(
        &self,
        f: &fold::FleetUsage,
        u: &fold::Usage,
        ceiling: Option<f64>,
        at: f64,
        running: bool,
    ) -> Result<UsageView> {
        let thousand = BigInt::from(1000);
        let (units, mut billed_units) = (u.unit_ns.div_floor(&thousand), u.billable_unit_ns.div_floor(&thousand));
        let per = TICKS * 1_000_000;
        let (mut billable_ns, mut billed_agent_ns, mut multiplet_ns) = (u.billable_ns(), u.billable_agent_ns.clone(), u.multiplet_ns.clone());
        if let Some(cap) = ceiling.map(|c| cap_ns(c, f)).transpose()?.filter(|cap| billable_ns > *cap) {
            let excess = &billable_ns - cap;
            billable_ns -= &excess;
            multiplet_ns += &excess;
            billed_agent_ns = (billed_agent_ns - &excess * f.agents.len()).max(0.into());
            billed_units = (billed_units - (excess * &f.rate).div_floor(&thousand)).max(0.into());
        }
        let unit_seconds = |ticks: &BigInt| ticks.to_f64().unwrap_or(f64::INFINITY) / per as f64;
        Ok(UsageView {
            epoch: Some(if f.epoch.is_empty() { f.counter.clone() } else { f.epoch.clone() }),
            sequence: f.opened_sequence.clone().unwrap_or_default() + u.records.clone(),
            quality: "exact".into(),
            active_seconds: seconds(&u.active_ns),
            agent_seconds: seconds(&u.agent_ns),
            unit_seconds: unit_seconds(&units),
            unit_ticks: units.to_string(),
            ticks_per_unit_second: per,
            billable_seconds: seconds(&billable_ns),
            billable_agent_seconds: seconds(&billed_agent_ns),
            billable_unit_ticks: billed_units.to_string(),
            billable_unit_seconds: unit_seconds(&billed_units),
            multiplet_seconds: seconds(&multiplet_ns),
            at: Some(at),
            running,
        })
    }

    /// Compute both the non-live `UsageView` and full US-23 accounting report from ONE fold
    /// snapshot, caching the result by the fold's identity/watermark, ceiling, and open state.
    /// Returns `(Some(cached), false)` when metered, or `(None, never_metered)` when no counter
    /// matches.
    pub fn view_and_report(&self, work: &Path, uid: Option<&str>) -> Result<(Option<Arc<(UsageView, Value)>>, bool)> {
        let work = normalize(work);
        let root = root_of(&work);
        let looked = (|| -> Result<_> {
            let p = work_projection(&work)?.snapshot();
            let fleet = capture::fleet_key(&root, &work)?;
            let uid = match uid.filter(|u| !u.is_empty()) {
                Some(uid) => Some(uid.to_string()),
                None => self.uid(&work, None)?,
            };
            Ok((p, fleet, uid))
        })();
        let (p, fleet, uid) = match looked {
            Ok(found) => found,
            Err(error) if error.is_common() => return Ok((None, false)),
            Err(error) => return Err(error),
        };
        let (Some(k), Some(f)) = current(&p, &fleet, uid.as_deref()) else {
            let first = fold::key(&fleet, "");
            let never = !p.fleets.range(first.clone()..).take_while(|(k, _)| k.starts_with(&first)).any(|(_, f)| f.fleet == fleet);
            return Ok((None, never));
        };
        let ceiling = self.published_ceiling(&work)?;
        let ceiling_bits = ceiling.map(f64::to_bits);
        let running = open_now(Some(f), &root)?;
        let fleet_name = fleets::of_key(&fleet).unwrap_or(&fleet).to_owned();
        let cache_key = (root.clone(), fleet_name, k.clone());
        {
            let mut cache = VIEW_CACHE.lock().unwrap();
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(entry) = cache.entries.get_mut(&cache_key) {
                let same_snapshot = entry.identity.upgrade().is_some_and(|id| Arc::ptr_eq(&id, &p.identity))
                    && entry.seq == p.seq
                    && entry.offset == p.offset
                    && entry.boot == p.boot
                    && entry.ceiling_bits == ceiling_bits
                    && entry.running == running;
                if same_snapshot {
                    entry.last_used = tick;
                    return Ok((Some(entry.value.clone()), false));
                }
            }
        }
        let u = fold::usage(&p, &k, &p.boot, fold::clock(&p, &k)).expect("the counter is in the fold");
        let view = self.build_usage_view(f, &u, ceiling, p.wall, running)?;
        let acc = fold::fleet_accounting(&p, f, &u, None);
        let built = Arc::new((view, acc));
        {
            let mut cache = VIEW_CACHE.lock().unwrap();
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            cache.entries.insert(
                cache_key.clone(),
                CachedViewEntry {
                    identity: Arc::downgrade(&p.identity),
                    seq: p.seq.clone(),
                    offset: p.offset.clone(),
                    boot: p.boot.clone(),
                    ceiling_bits,
                    running,
                    value: built.clone(),
                    last_used: tick,
                },
            );
            while cache.entries.len() > MAX_FLEET_FOLDS {
                let victim = cache.entries
                    .iter()
                    .filter(|(k, _)| *k != &cache_key)
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone());
                match victim {
                    Some(v) => { cache.entries.remove(&v); }
                    None => break,
                }
            }
        }
        Ok((Some(built), false))
    }

    /// The fleet's usage, from L2 up to the fold (or, `live`, up to now).
    pub fn view(&self, work: &Path, args: View) -> Result<Option<UsageView>> {
        let work = normalize(work);
        let root = root_of(&work);
        let looked = (|| -> Result<_> {
            let p = work_projection(&work)?.snapshot();
            let fleet = capture::fleet_key(&root, &work)?;
            let uid = match args.uid.filter(|u| !u.is_empty()) {
                Some(uid) => Some(uid.to_string()),
                None => self.uid(&work, None)?,
            };
            Ok((p, fleet, uid))
        })();
        let (p, fleet, uid) = match looked {
            Ok(found) => found,
            Err(error) if error.is_common() => return Ok(None),
            Err(error) => return Err(error),
        };
        let (Some(k), Some(f)) = current(&p, &fleet, uid.as_deref()) else {
            return Ok(None);
        };
        let log = capture::log_path(&root);
        let u = if args.live {
            fold::usage(&p, &k, &effects_log::boot_id(Some(&log))?, effects_log::monotonic_ns(Some(&log)))
        } else {
            fold::usage(&p, &k, &p.boot, fold::clock(&p, &k))
        }
        .expect("the counter is in the fold");
        let ceiling = match args.ceiling {
            Ceiling::Unset => self.published_ceiling(&work)?,
            Ceiling::Given(ceiling) => ceiling,
        };
        let at = if args.live { effects_log::wall(Some(&log)) } else { p.wall };
        let running = open_now(Some(f), &root)?;
        self.build_usage_view(f, &u, ceiling, at, running).map(Some)
    }

    /// The fleet's non-live usage view from an already-caught-up node `Projection` (e.g. for
    /// node-wide listings like `overview`), avoiding per-fleet scoped fold opens or thrashing
    /// `FLEET_FOLDS`.
    pub fn view_in_projection(
        &self,
        p: &fold::Projection,
        root: &Path,
        workspace: &str,
        name: &str,
        uid: &str,
        ceiling: Option<f64>,
    ) -> Result<Option<UsageView>> {
        let root = normalize(root);
        let key = if workspace == format!("projects/{name}") {
            workspace.to_string()
        } else {
            let work = root.join(workspace);
            let meter_root = root_of(&work);
            if meter_root != root {
                return self.view(&work, View { live: false, uid: Some(uid), ceiling: Ceiling::Given(ceiling) });
            }
            capture::fleet_key(&meter_root, &work)?
        };
        let uid_opt = (!uid.is_empty()).then_some(uid);
        let (Some(k), Some(f)) = current(p, &key, uid_opt) else {
            return Ok(None);
        };
        let u = fold::usage(p, &k, &p.boot, fold::clock(p, &k)).expect("the counter is in the fold");
        let running = open_now(Some(f), &root)?;
        self.build_usage_view(f, &u, ceiling, p.wall, running).map(Some)
    }
}

fn is_canonical_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter().enumerate().all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn hyphenated_uuid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() != 32 || !b.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some(format!("{}-{}-{}-{}-{}", &s[0..8], &s[8..12], &s[12..16], &s[16..20], &s[20..32]))
}

pub fn never_metered_with(work: &Path, projection: impl Fn(&Path) -> Result<Arc<fold::LiveProjection>>) -> bool {
    let work = normalize(work);
    // A corrupt or unreadable log is doubt, never proof.
    let root = root_of(&work);
    let found = projection(&root).and_then(|p| Ok((p.snapshot(), capture::fleet_key(&root, &work)?)));
    match found {
        Ok((p, fleet)) => { let first = fold::key(&fleet, ""); !p.fleets.range(first.clone()..).take_while(|(k, _)| k.starts_with(&first)).any(|(_, f)| f.fleet == fleet) }
        Err(_) => false,
    }
}

pub fn index_projection(root: &Path) -> Result<Option<Arc<fold::Projection>>> {
    match projection(root) {
        Ok(p) => Ok(Some(p.snapshot())),
        Err(error) if error.is_common() => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn index_usage(
    root: &Path,
    p: Option<Arc<fold::Projection>>,
    workspace: &str,
    name: &str,
    uid: &str,
    ceiling: Option<f64>,
) -> Result<Option<(f64, f64)>> {
    let (mut p, mut key) = (p, workspace.to_string());
    if workspace != format!("projects/{name}") {
        let work = normalize(root).join(workspace);
        let meter_root = root_of(&work);
        if meter_root != normalize(root) {
            p = index_projection(&meter_root)?;
        }
        key = capture::fleet_key(&meter_root, &work)?;
    }
    let Some(p) = p else { return Ok(None) };
    let k = fold::key(&key, &format!("{PREFIX}{uid}"));
    let Some(f) = p.fleets.get(&k) else { return Ok(None) };
    let ns = if f.open() {
        fold::usage(&p, &k, &p.boot, fold::clock(&p, &k)).expect("the counter is in the fold").billable_ns()
    } else {
        &f.active_ns - &f.multiplet_ns
    };
    let ns = match ceiling.map(|c| cap_ns(c, f)).transpose()? {
        Some(cap) => ns.min(cap),
        None => ns,
    };
    Ok(Some((seconds(&ns), p.wall)))
}

#[cfg(test)]
mod published_budget_tests {
    use super::*;

    #[test]
    fn ceiling_reads_only_the_named_budget_field() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects").join("fleet");
        let path = authority::path(&work).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let meter = Meter::new();
        for (text, expected) in [(r#"{"budget":[9]}"#, None),
            (r#"{"budget":{"ceiling_seconds":1,"ceiling_seconds":2,"deadline":[]}}"#, Some(2.0))] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(meter.published_ceiling(&work).unwrap(), expected);
        }
    }

    #[test]
    fn view_and_report_caches_unchanged_fold_and_misses_skip_node_projection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("control.sqlite"), b"").unwrap();
        let work = root.join("projects/0190aaaa-0000-7000-8000-000000000099");
        std::fs::create_dir_all(work.join("runtime")).unwrap();
        let meter = Meter::new();
        let perm = authority::Permission { uid: "u99".into(), workspace: work.clone(), ..Default::default() };
        let spec: FleetShape = serde_json::from_value(serde_json::json!({
            "vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 512}],
            "agents": [{"id": "a1", "vm": "vm-0"}],
        })).unwrap();
        meter.update(&work, Update { spec: Some(spec), permission: Some(perm), running: Some(true), ready: true, ..Default::default() }).unwrap();
        let (first, never1) = meter.view_and_report(&work, Some("u99")).unwrap();
        let (second, never2) = meter.view_and_report(&work, Some("u99")).unwrap();
        assert!(!never1 && !never2);
        assert!(Arc::ptr_eq(first.as_ref().unwrap(), second.as_ref().unwrap()), "unchanged fold must hit VIEW_CACHE");

        // Updating the fold invalidates the cached Arc.
        meter.update(&work, Update { running: Some(false), ..Default::default() }).unwrap();
        let (third, _) = meter.view_and_report(&work, Some("u99")).unwrap();
        assert!(!Arc::ptr_eq(first.as_ref().unwrap(), third.as_ref().unwrap()));

        // A single-fleet usage miss must NOT populate full-node FOLDERS.
        clear_cache(root);
        let missing = meter.all_usage_reports(root, Some("0190aaaa-0000-7000-8000-000000000999"), None).unwrap();
        assert!(missing.is_empty());
        assert!(!FOLDERS.lock().unwrap().contains_key(&normalize(root)));
    }

    #[test]
    fn fleet_folds_lru_bounds_entries_and_evicts_stopped_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = normalize(dir.path());
        std::fs::write(root.join("control.sqlite"), b"").unwrap();
        let mut folds = FleetFolds::default();
        let dummy = || Arc::new(Mutex::new(fleets::NodeFold::scoped(&root, "f0").unwrap()));
        // Insert 10 open fleets first, then > MAX_FLEET_FOLDS stopped fleets.
        for i in 0..10 {
            let k = (root.clone(), format!("open-{i}"));
            folds.insert_or_get(k.clone(), dummy());
            folds.entries.get_mut(&k).unwrap().open = true;
        }
        for i in 0..(MAX_FLEET_FOLDS + 20) {
            let k = (root.clone(), format!("stopped-{i}"));
            folds.insert_or_get(k, dummy());
        }
        assert!(folds.entries.len() <= MAX_FLEET_FOLDS);
        for i in 0..10 {
            assert!(folds.entries.contains_key(&(root.clone(), format!("open-{i}"))), "open fleet {i} evicted before stopped fleets");
        }
    }

    #[test]
    fn slept_and_woke_serialize_under_usage_lock_without_losing_agents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("control.sqlite"), b"").unwrap();
        let work = root.join("projects/0190aaaa-0000-7000-8000-000000000088");
        std::fs::create_dir_all(work.join("runtime")).unwrap();
        let meter = Meter::new();
        let perm = authority::Permission { uid: "u88".into(), workspace: work.clone(), ..Default::default() };
        let spec: FleetShape = serde_json::from_value(serde_json::json!({
            "vms": [
                {"id": "vm-0", "vcpu": 1, "memoryMiB": 512},
                {"id": "vm-1", "vcpu": 1, "memoryMiB": 512},
            ],
            "agents": [
                {"id": "a0", "vm": "vm-0"},
                {"id": "a1", "vm": "vm-1"},
            ],
        })).unwrap();
        meter.update(&work, Update { spec: Some(spec), permission: Some(perm.clone()), running: Some(true), ready: true, ..Default::default() }).unwrap();
        meter.slept(&work, &["vm-0".into(), "vm-1".into()]).unwrap();
        std::thread::scope(|s| {
            let (w0, p0) = (work.clone(), perm.clone());
            let (w1, p1) = (work.clone(), perm.clone());
            s.spawn(move || {
                let vm = VmShape { id: "vm-0".into(), vcpu: Some(1.into()), cpu_quota: None, memory_mib: 512 };
                Meter::new().woke(&w0, &vm, &[AgentShape { id: "a0".into(), vm: Some("vm-0".into()) }], Some(&p0)).unwrap();
            });
            s.spawn(move || {
                let vm = VmShape { id: "vm-1".into(), vcpu: Some(1.into()), cpu_quota: None, memory_mib: 512 };
                Meter::new().woke(&w1, &vm, &[AgentShape { id: "a1".into(), vm: Some("vm-1".into()) }], Some(&p1)).unwrap();
            });
        });
        let p = work_projection(&work).unwrap().snapshot();
        let (_, f) = current(&p, &capture::fleet_key(root, &work).unwrap(), Some("u88"));
        let f = f.unwrap();
        assert_eq!(f.vms.len(), 2, "both woken VMs must be metered: {:?}", f.vms);
        assert_eq!(f.agents.len(), 2, "both woken agents must be metered: {:?}", f.agents);
    }
}
