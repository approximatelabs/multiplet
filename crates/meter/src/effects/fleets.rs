//! Per-fleet effects logs. Each fleet's records live in `effects/fleets/<id>/`: its log
//! (with its lock and quarantine) and its saved fold. Erasing a fleet folds its log, keeps
//! its content-free totals in `effects/retained.jsonl` and removes that directory; no other
//! fleet's bytes are read or written. `effects/effects.log` keeps the node's own records
//! (boots) and any record that names no fleet. See docs/deletion.md.
//!
//! A node whose single shared log predates this layout has it split once (`ensure_split`),
//! by the drained upgrade or by the first process that touches the node's effects.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, LazyLock};

use num_bigint::BigInt;
use serde::{Deserialize, Serialize};

use super::capture::{fleet_key, log_path, LOG_DIR};
use super::fold::{self, Folder, LiveProjection, Projection};
use super::log::{self as effects_log, encode_line, EffectsLog};
use super::schema::{serde_bigint, Effect, FleetTicks, Frame, VmResourceSample};
use crate::errors::{Error, Result};
use crate::system;
use multiplet_kernel::fs::normalize;

pub const FLEETS: &str = "fleets";
pub const RETAINED: &str = "retained.jsonl";
const FOLD: &str = "fold.json";
/// The node log's saved fold.
pub const NODE_FOLD: &str = "projections/usage-fold.json";
const STAGING: &str = "fleets.split";
const NODE_STAGING: &str = "effects.log.split";
/// In `fleets/` until the split has replaced the shared log: `<ino> <length>` of it.
const SPLIT_FROM: &str = ".split-from";
/// Fleet logs the split keeps open at once (below the usual soft limit of 1024 files).
const OPEN_WRITERS: usize = 900;

pub fn fleets_dir(root: &Path) -> PathBuf {
    normalize(root).join(LOG_DIR).join(FLEETS)
}

/// Everything of `fleet`'s usage records: one directory.
pub fn dir(root: &Path, fleet: &str) -> PathBuf {
    fleets_dir(root).join(fleet)
}

pub fn log_of(root: &Path, fleet: &str) -> PathBuf {
    dir(root, fleet).join(super::capture::LOG_NAME)
}

fn fold_of(root: &Path, fleet: &str) -> PathBuf {
    dir(root, fleet).join(FOLD)
}

/// A fleet id usable as a directory name: a UUID or a DNS label.
pub fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.starts_with('-')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The fleet a log key (`projects/<id>`, or a path below it) names.
pub fn of_key(key: &str) -> Option<&str> {
    let mut parts = key.split('/');
    (parts.next() == Some("projects")).then(|| parts.next()).flatten().filter(|id| valid(id))
}

/// The fleet a workspace path of the node at `root` belongs to.
pub fn of_work(root: &Path, work: &Path) -> Option<String> {
    fleet_key(root, work).ok().and_then(|key| of_key(&key).map(str::to_owned))
}

/// The fleet a record belongs to; None for the node's own records (boot, heartbeat) and
/// for a release (it names a uid only: `route` callers that know its fleet say so).
fn owner(root: &Path, effect: &Effect) -> Option<String> {
    match effect {
        Effect::Reserved(r) => r.work.as_deref().and_then(|work| of_work(root, Path::new(work))),
        other => other.fleet_counter().map(|(fleet, _)| fleet).or(other.workspace()).and_then(of_key).map(str::to_owned),
    }
}

/// `effects` grouped by the log each goes to (None: the node's), in order within each
/// group. A sample batch is split between fleets, each part with its fleets' ticks.
pub fn route(root: &Path, effects: &[Effect]) -> Vec<(Option<String>, Vec<Effect>)> {
    let mut groups = indexmap::IndexMap::<_, Vec<Effect>>::new();
    for effect in effects {
        let Effect::ResourceSampleBatch { samples, ticks } = effect else {
            groups.entry(owner(root, effect)).or_default().push(effect.clone());
            continue;
        };
        let mut parts = indexmap::IndexMap::<_, (Vec<VmResourceSample>, Vec<FleetTicks>)>::new();
        for sample in samples {
            parts.entry(of_key(&sample.fleet)).or_default().0.push(sample.clone());
        }
        for tick in ticks {
            parts.entry(of_key(&tick.fleet)).or_default().1.push(tick.clone());
        }
        for (fleet, (samples, ticks)) in parts {
            groups.entry(fleet.map(str::to_owned)).or_default().push(Effect::ResourceSampleBatch { samples, ticks });
        }
    }
    groups.into_iter().collect()
}

/// Make `fleet`'s folder and its log's lock, as a writer of the fleet: under its deletion
/// fence (`multiplet_kernel::fleet_fence`), refused (Conflict) once the fleet's deletion has
/// fenced its writers. The one place a fleet's folder is made; `erase`, after the fence, the
/// one that removes it. Every other writer opens files only in a folder that is there.
pub fn make_dir(root: &Path, fleet: &str) -> Result<()> {
    let root = normalize(root);
    let _writer = multiplet_kernel::fleet_fence::writer_held(&root.join("projects").join(fleet), multiplet_config::lock_wait())?;
    ensure_split(&root)?;
    let dir = dir(&root, fleet);
    match fs::create_dir(&dir) {
        Ok(()) => system::share(&dir, &root),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(Error::os(&err, Some(&dir))),
    }
    let lock = multiplet_kernel::fs::sibling(&log_of(&root, fleet), ".lock");
    multiplet_kernel::fs::close_file(multiplet_kernel::fs::open_append(&lock)?)?;
    system::share(&lock, &root);
    Ok(())
}

/// The log `fleet`'s records go to (None: the node's own).
pub fn log_for(root: &Path, fleet: Option<&str>) -> Result<PathBuf> {
    ensure_split(root)?;
    Ok(match fleet.filter(|id| valid(id)) {
        Some(id) => log_of(root, id),
        None => log_path(root),
    })
}

/// Append `effects` to the logs they belong to, one frame per log; the sequence number of
/// the last frame written (each log numbers its own frames).
pub fn append(root: &Path, effects: &[Effect]) -> Result<BigInt> {
    let mut seq = BigInt::from(0);
    for (fleet, group) in route(root, effects) {
        seq = append_for(root, fleet.as_deref(), &group)?;
    }
    Ok(seq)
}

/// Append `effects` to `fleet`'s log as one frame (None: the node's log).
pub fn append_for(root: &Path, fleet: Option<&str>, effects: &[Effect]) -> Result<BigInt> {
    let seq = EffectsLog::for_path(&log_for(root, fleet)?, true).append(effects)?;
    if let Some(fleet) = fleet {
        moved(root, fleet);
    }
    Ok(seq)
}

/// Every writer of a fleet's log says so after it appends (or erases it): this process's
/// fold reads it at its next read, and every other process's fold finds the fleet named
/// in the node's list of moved logs (`<effects>/fleets.moved`). A fold reads that list
/// from where it last stopped, so a read on an idle node looks at no fleet's log.
pub fn moved(root: &Path, fleet: &str) {
    let root = normalize(root);
    WRITTEN.lock().unwrap().insert((root.clone(), fleet.to_owned()));
    let path = moved_list(&root);
    // Best effort: a fold that missed it reads the log at its next sweep (`SWEEP`).
    if let Ok(mut file) = fs::OpenOptions::new().append(true).create(true).open(&path) {
        // One write of a short line: appends of several processes do not interleave.
        let _ = file.write_all(format!("{fleet}\n").as_bytes());
        system::share(&path, &root);
    }
}

fn moved_list(root: &Path) -> PathBuf {
    fleets_dir(root).with_file_name("fleets.moved")
}

/// The list of moved logs is started again past this size (each fold then sweeps once).
const MOVED_MAX: u64 = 1 << 20;

/// Where a fold has read the list of moved logs to: the file (device, inode) and offset.
type MovedAt = (u64, u64, u64);

/// The fleets named in the list of moved logs since `at`, and `at` moved past them. None
/// when the fold must look at every log: the first read, or the list started again. An
/// unchanged list costs one `stat`: every view of every fleet catches the fold up, and a
/// pass over thousands of fleets opened the list once per fleet (900 opens a second).
fn read_moved(root: &Path, at: &mut Option<MovedAt>) -> Option<Vec<String>> {
    use std::io::{Read, Seek};
    let path = moved_list(root);
    let st = match fs::metadata(&path) {
        Ok(st) => st,
        Err(_) => {
            let first = at.is_none();
            *at = Some((0, 0, 0));
            return if first { None } else { Some(vec![]) };
        }
    };
    let (dev, ino, len) = (st.dev(), st.ino(), st.len());
    let from = match *at {
        Some((d, i, offset)) if (d, i) == (dev, ino) && offset == len => return Some(vec![]),
        Some((d, i, offset)) if (d, i) == (dev, ino) && offset < len => offset,
        _ => {
            *at = Some((dev, ino, len));
            return None;
        }
    };
    let mut bytes = Vec::with_capacity((len - from) as usize);
    // Opened after the `stat`: replaced meanwhile, the inode differs and the next read
    // looks at every log.
    let Ok(mut file) = File::open(&path) else { *at = None; return None };
    if !file.metadata().is_ok_and(|now| (now.dev(), now.ino()) == (dev, ino))
        || file.seek(std::io::SeekFrom::Start(from)).is_err()
        || file.take(len - from).read_to_end(&mut bytes).is_err()
    {
        *at = None;
        return None;
    }
    // Only whole lines: one being written is read next time.
    let whole = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let names: Vec<String> = String::from_utf8_lossy(&bytes[..whole]).lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
    *at = Some((dev, ino, from + whole as u64));
    if len > MOVED_MAX {
        // Start it again (atomically): a writer still appending to the old one wrote its log
        // first, which the sweep every fold now makes reads.
        let fresh = multiplet_kernel::fs::sibling(&path, ".new");
        if File::create(&fresh).is_ok() {
            system::share(&fresh, root);
            let _ = fs::rename(&fresh, &path);
        }
    }
    Some(names)
}

/// The fleet logs this process appended to since its fold last looked: the fold reads
/// them at once, so a process always sees what it wrote.
static WRITTEN: LazyLock<Mutex<HashSet<(PathBuf, String)>>> = LazyLock::new(Default::default);

/// How long after a fleet's log last moved the fold looks at it on every read.
const WARM: std::time::Duration = std::time::Duration::from_secs(60);
/// How often the fold looks at every fleet's log anyway: writers name the logs they move
/// (`moved`), so this only bounds what a writer that could not say so leaves unread.
const SWEEP: std::time::Duration = std::time::Duration::from_secs(600);

/// The fleets with a log directory.
pub fn names(root: &Path) -> Result<BTreeSet<String>> {
    let entries = match fs::read_dir(fleets_dir(root)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(err) => return Err(Error::os(&err, Some(&fleets_dir(root)))),
    };
    let mut out = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|err| Error::os(&err, Some(&fleets_dir(root))))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if valid(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            out.insert(name);
        }
    }
    Ok(out)
}

// ---- the node's fold: the union of the per-log folds ----

/// The node's usage fold: each log (the node's and every fleet's) folded on its own and
/// saved beside it, and their union. The logs are disjoint (no counter, workspace or
/// reservation is in two), so the union is the fold of the shared log they replace. A
/// fleet whose log last saw an earlier boot is closed at its last frame, as the shared
/// log's next boot record closed it.
pub struct NodeFold {
    root: PathBuf,
    node: Folder,
    fleets: BTreeMap<String, Folder>,
    merged: Arc<LiveProjection>,
    /// The boot the union was built at.
    folded: Option<String>,
    /// The fleets whose log moved lately (`WARM`), and when.
    warm: BTreeMap<String, std::time::Instant>,
    /// When every fleet's log was last looked at (`SWEEP`).
    swept: Option<std::time::Instant>,
    /// Where this fold has read the list of moved logs to (`read_moved`).
    moved_at: Option<MovedAt>,
    /// What each log (None: the node's) gave the union (`contribution`).
    contributed: BTreeMap<Option<String>, Arc<Projection>>,
    /// Fold only this fleet's log beside the node's (`scoped`).
    only: Option<String>,
}

impl NodeFold {
    pub fn new(root: &Path) -> Result<Self> {
        let root = normalize(root);
        ensure_split(&root)?;
        let node = Folder::new(&log_path(&root), Some(&root.join(NODE_FOLD)))?;
        Ok(NodeFold { root, node, fleets: BTreeMap::new(), merged: Arc::default(), folded: None, warm: BTreeMap::new(), swept: None, moved_at: None, contributed: BTreeMap::new(), only: None })
    }

    /// The node's fold restricted to `fleet`: the node log and that fleet's log only. The
    /// logs are disjoint, so every view of `fleet` reads the same as in the whole fold, and
    /// a short-lived process that meters one fleet (a command relay) does not load every
    /// fleet's saved fold (377 folds, about 150 MiB of heap per process on one node).
    pub fn scoped(root: &Path, fleet: &str) -> Result<Self> {
        let mut fold = NodeFold::new(root)?;
        fold.only = Some(fleet.to_owned());
        Ok(fold)
    }

    fn wanted(&self, fleet: &str) -> bool {
        self.only.as_deref().is_none_or(|only| only == fleet)
    }

    /// Catch every log up and return the union. The union changes by the logs that moved:
    /// a node keeps thousands of fleets' folds, and rebuilding it from all of them on every
    /// read after a running fleet's write cost a read time in proportion to the node's
    /// history.
    pub fn catch_up(&mut self) -> Result<Arc<LiveProjection>> {
        ensure_split(&self.root)?;
        // The logs that moved (None: the node's own).
        let mut changed: Vec<Option<String>> = vec![];
        let mut removed = false;
        if catch(&mut self.node)? {
            changed.push(None);
        }
        let now = std::time::Instant::now();
        // Read before the logs: a log a writer moves meanwhile is named for the next read.
        let listed = read_moved(&self.root, &mut self.moved_at);
        let mut written: Vec<String> = {
            let mut all = WRITTEN.lock().unwrap();
            let mine: Vec<(PathBuf, String)> = all.iter().filter(|(root, _)| *root == self.root).cloned().collect();
            // A fold of one fleet (`scoped`) reads the mark and leaves it for the node's fold.
            mine.into_iter().filter(|(_, fleet)| self.wanted(fleet))
                .filter_map(|key| if self.only.is_some() { Some(key) } else { all.take(&key) }).map(|(_, fleet)| fleet).collect()
        };
        written.extend(listed.iter().flatten().filter(|fleet| self.wanted(fleet)).cloned());
        written.sort();
        written.dedup();
        let unknown = written.iter().any(|fleet| !self.fleets.contains_key(fleet) || !dir(&self.root, fleet).exists());
        self.warm.extend(written.into_iter().map(|fleet| (fleet, now)));
        if unknown || listed.is_none() || self.swept.map_or(true, |at| now.duration_since(at) >= SWEEP) {
            let names: BTreeSet<String> = match &self.only {
                Some(fleet) => dir(&self.root, fleet).is_dir().then(|| fleet.clone()).into_iter().collect(),
                None => names(&self.root)?.into_iter().filter(|name| self.wanted(name)).collect(),
            };
            let before = self.fleets.len();
            self.fleets.retain(|name, _| names.contains(name));
            removed = self.fleets.len() != before;
            // A log first seen now is read up from its saved fold: that is not activity, and a
            // node with thousands of fleets would otherwise look at every one on every read
            // for a minute after the first.
            let mut found = std::collections::BTreeSet::new();
            for name in names {
                if let std::collections::btree_map::Entry::Vacant(entry) = self.fleets.entry(name) {
                    found.insert(entry.key().clone());
                    let mut folder = Folder::new(&log_of(&self.root, entry.key()), Some(&fold_of(&self.root, entry.key())))?;
                    // A fleet erased meanwhile must not get its directory back from a save.
                    folder.make_cache_dir = false;
                    entry.insert(folder);
                }
            }
            for (name, folder) in self.fleets.iter_mut() {
                if catch(folder)? {
                    if !found.contains(name) {
                        self.warm.insert(name.clone(), now);
                    }
                    changed.push(Some(name.clone()));
                } else if found.contains(name) {
                    changed.push(Some(name.clone()));
                }
            }
            self.swept = Some(now);
        } else {
            self.warm.retain(|name, at| now.duration_since(*at) < WARM && self.fleets.contains_key(name));
            for (name, at) in self.warm.iter_mut() {
                if catch(self.fleets.get_mut(name).expect("a warm fleet has a folder"))? {
                    *at = now;
                    changed.push(Some(name.clone()));
                }
            }
        }
        let boot = effects_log::boot_id(Some(&log_path(&self.root)))?;
        if removed || self.folded.as_deref() != Some(boot.as_str()) {
            self.contributed.clear();
            let mut merged = Projection { boot: boot.clone(), ..Projection::default() };
            for (name, folder) in std::iter::once((None, &self.node)).chain(self.fleets.iter().map(|(n, f)| (Some(n.clone()), f))) {
                let part = contribution(folder.projection.snapshot(), &boot);
                add(&mut merged, &part);
                if name.is_none() && part.boot == boot { merged.node_ns = part.mono_ns.clone(); }
                self.contributed.insert(name, part);
            }
            *self.merged.write() = Arc::new(merged);
            self.folded = Some(boot);
        } else if !changed.is_empty() {
            let mut held = self.merged.write();
            let merged = Arc::make_mut(&mut *held);
            for name in changed {
                let folder = match &name { None => &self.node, Some(n) => &self.fleets[n] };
                let part = contribution(folder.projection.snapshot(), &boot);
                if name.is_none() && part.boot == boot { merged.node_ns = part.mono_ns.clone(); }
                if let Some(old) = self.contributed.insert(name, part.clone()) {
                    take(merged, &old);
                }
                add(merged, &part);
            }
            // A new union: what was derived from the old one (`execution_meter::newest`) is not reused.
            merged.identity = Arc::new(());
        }
        Ok(self.merged.clone())
    }
}

/// A log's fold as the union takes it at `boot` (now): closed at its last frame when it
/// was last written in an earlier boot.
fn contribution(part: Arc<Projection>, boot: &str) -> Arc<Projection> {
    if !part.boot.is_empty() && part.boot != boot {
        Arc::new(fold::closed_at_boot_end(&part))
    } else {
        part
    }
}

/// `part` added to the union `out` (the parts are disjoint).
fn add(out: &mut Projection, part: &Projection) {
    if part.boot == out.boot && part.mono_ns > out.mono_ns {
        out.mono_ns = part.mono_ns.clone();
    }
    if part.boot == out.boot {
        out.clocks.extend(part.fleets.keys().map(|k| (k.clone(), part.mono_ns.clone())));
    }
    out.wall = out.wall.max(part.wall);
    out.seq += &part.seq;
    out.offset += &part.offset;
    out.ignored += &part.ignored;
    out.fleets.extend(part.fleets.iter().map(|(k, v)| (k.clone(), v.clone())));
    out.works.extend(part.works.iter().map(|(k, v)| (k.clone(), v.clone())));
    out.reservations.extend(part.reservations.iter().map(|(k, v)| (k.clone(), v.clone())));
    out.last_reservations.extend(part.last_reservations.iter().map(|(k, v)| (k.clone(), v.clone())));
}

/// `part` taken out of the union `out`, before its newer fold is added. The clock (the
/// newest instant and wall time) only moves forward, so it stays.
fn take(out: &mut Projection, part: &Projection) {
    out.seq -= &part.seq;
    out.offset -= &part.offset;
    out.ignored -= &part.ignored;
    part.fleets.keys().for_each(|k| drop(out.fleets.remove(k)));
    part.fleets.keys().for_each(|k| drop(out.clocks.remove(k)));
    part.works.keys().for_each(|k| drop(out.works.remove(k)));
    part.reservations.keys().for_each(|k| drop(out.reservations.remove(k)));
    part.last_reservations.keys().for_each(|k| drop(out.last_reservations.remove(k)));
}

/// Catch `folder` up when its log has grown, and save its fold when due. Whether it moved.
fn catch(folder: &mut Folder) -> Result<bool> {
    let before = folder.projection.snapshot().offset.clone();
    // Unchanged, or absent with nothing folded (a node whose own log is not written yet):
    // a `stat`, no open.
    match fs::metadata(&folder.path) {
        Ok(st) if before == st.len().into() => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && before == 0.into() => return Ok(false),
        _ => {}
    }
    folder.catch_up()?;
    let moved = folder.projection.snapshot().offset != before;
    match folder.save_if_due() {
        Err(error) if !error.is_os() => Err(error),
        _ => Ok(moved),
    }
}

/// What a deleted fleet leaves in `effects/retained.jsonl`: content-free totals for
/// billing and accounting (US-14, US-23). No agent, model, tool or VM name, no error text
/// and no uid.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Retained {
    pub fleet: String,
    /// When it was erased (wall clock seconds).
    pub erased: f64,
    #[serde(with = "serde_bigint")]
    pub active_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub agent_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub unit_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub multiplet_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_agent_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub billable_unit_ns: BigInt,
    #[serde(with = "serde_bigint")]
    pub credit_ns: BigInt,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cost_microdollars: u64,
    pub tool_calls: u64,
    pub cpu_ns: u64,
    pub memory_mib_tick_sum: u64,
    pub ticks: u64,
}

impl Retained {
    /// `fleet`'s totals in its own fold `p` (closed if it last ran in an earlier boot).
    pub fn of(p: &Projection, fleet: &str, boot: &str) -> Option<Retained> {
        let closed = (!p.boot.is_empty() && p.boot != boot).then(|| fold::closed_at_boot_end(p));
        let p = closed.as_ref().unwrap_or(p);
        let mut out = Retained { fleet: fleet.to_owned(), ..Retained::default() };
        let mut any = false;
        for (k, f) in p.fleets.iter().filter(|(_, f)| of_key(&f.fleet) == Some(fleet)) {
            let u = fold::usage(&p, k, &p.boot, fold::clock(&p, k))?;
            out.active_ns += u.active_ns;
            out.agent_ns += u.agent_ns;
            out.unit_ns += u.unit_ns;
            out.multiplet_ns += u.multiplet_ns;
            out.billable_agent_ns += u.billable_agent_ns;
            out.billable_unit_ns += u.billable_unit_ns;
            out.credit_ns += u.credit_ns;
            any |= f.records > 0.into();
        }
        for (_, w) in p.works.iter().filter(|(k, _)| of_key(k) == Some(fleet)) {
            for a in w.agents.values() {
                out.model_calls += a.calls.calls;
                out.input_tokens += a.calls.input_tokens;
                out.cached_tokens += a.calls.cached_tokens;
                out.cache_write_tokens += a.calls.cache_write_tokens;
                out.output_tokens += a.calls.output_tokens;
                out.cost_microdollars = out.cost_microdollars.saturating_add(a.calls.cost_microdollars);
                out.tool_calls += a.tools.values().map(|t| t.calls).sum::<u64>();
            }
            out.cpu_ns = w.vms.values().fold(out.cpu_ns, |sum, v| sum.saturating_add(v.cpu_ns));
            out.memory_mib_tick_sum = out.memory_mib_tick_sum.saturating_add(w.memory_mib_tick_sum);
            out.ticks += w.ticks;
            any = true;
        }
        any.then_some(out)
    }
}

/// Every deleted fleet's retained totals.
pub fn retained(root: &Path) -> Result<Vec<Retained>> {
    let path = normalize(root).join(LOG_DIR).join(RETAINED);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::os(&err, Some(&path))),
    };
    // A torn last line (a crash mid-append) is skipped; it is written again on the retry.
    Ok(text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect())
}

fn retain(root: &Path, totals: &Retained) -> Result<()> {
    let root = normalize(root);
    let path = root.join(LOG_DIR).join(RETAINED);
    let lock_path = multiplet_kernel::fs::sibling(&path, ".lock");
    let lock_file = multiplet_kernel::fs::open_append(&lock_path)?;
    system::share(&lock_path, &root);
    let _lock = multiplet_kernel::fs::flocked(lock_file, libc::LOCK_EX)?;
    if retained(&root)?.iter().any(|r| r.fleet == totals.fleet) {
        return Ok(()); // a retried erasure
    }
    let mut line = serde_json::to_vec(totals).map_err(|err| Error::invalid(err.to_string()))?;
    line.push(b'\n');
    let mut file = multiplet_kernel::fs::open_append(&path)?;
    system::share(&path, &root);
    let io = |err: std::io::Error| Error::os(&err, Some(&path));
    // A torn line from a crash mid-append must not swallow this one.
    if file.metadata().map_err(io)?.len() > 0 {
        let text = fs::read(&path).map_err(io)?;
        if text.last() != Some(&b'\n') {
            file.write_all(b"\n").map_err(io)?;
        }
    }
    file.write_all(&line).map_err(io)?;
    multiplet_kernel::fs::sync(&file, false)
}

/// The number of records in `fleet`'s log and the bytes of its directory.
fn inventory(root: &Path, fleet: &str) -> Result<(usize, u64)> {
    let mut bytes = 0;
    if let Ok(entries) = fs::read_dir(dir(root, fleet)) {
        for entry in entries.flatten() {
            bytes += entry.metadata().map_or(0, |m| m.len());
        }
    }
    let mut records = 0;
    for result in effects_log::read(&log_of(root, fleet), 0) {
        records += result?.0.effects.len();
    }
    Ok((records, bytes))
}

/// Erase `fleet`'s usage records (`preview`: only count them): fold its log to the end,
/// keep its content-free totals in `effects/retained.jsonl`, then remove its directory.
/// The fleet's writers are fenced by then; the log's lock holds off a late one meanwhile.
/// Returns the records and bytes erased.
pub fn erase(root: &Path, fleet: &str, preview: bool) -> Result<(usize, u64)> {
    let root = normalize(root);
    if !valid(fleet) {
        return Err(Error::invalid(format!("invalid fleet id {fleet:?}")));
    }
    ensure_split(&root)?;
    let dir = dir(&root, fleet);
    if !dir.exists() {
        return Ok((0, 0));
    }
    let found = inventory(&root, fleet)?;
    if preview {
        return Ok(found);
    }
    let log = log_of(&root, fleet);
    let lock = multiplet_kernel::fs::open_append(&multiplet_kernel::fs::sibling(&log, ".lock"))?;
    let _lock = multiplet_kernel::fs::flocked(lock, libc::LOCK_EX)?;
    let mut folder = Folder::new(&log, Some(&fold_of(&root, fleet)))?;
    folder.make_cache_dir = false;
    let p = folder.catch_up()?.snapshot();
    if let Some(mut totals) = Retained::of(&p, fleet, &effects_log::boot_id(Some(&log_path(&root)))?) {
        totals.erased = effects_log::wall(Some(&log_path(&root)));
        retain(&root, &totals)?;
    }
    EffectsLog::forget_writers(&dir);
    match fs::remove_dir_all(&dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(Error::os(&err, Some(&dir))),
        _ => {}
    }
    multiplet_kernel::fs::fsync_dir(&fleets_dir(&root))?;
    super::capture::forget_workspace(&root.join("projects").join(fleet));
    // Every fold drops the fleet at its next read, not at its next sweep.
    moved(&root, fleet);
    Ok(found)
}

// ---- the one-time split of a shared log ----

static SPLIT: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Whether the node at `root` still has a shared log to split (read only).
pub fn needs_split(root: &Path) -> bool {
    let fleets = fleets_dir(root);
    fleets.join(SPLIT_FROM).exists() || (!fleets.is_dir() && log_path(root).exists())
}

/// Make sure the node's records are in per-fleet logs: split a shared log of an earlier
/// release once, under its writer lock (every writer takes it), and finish a split a crash
/// interrupted. A node with no log just gets its `fleets` directory.
pub fn ensure_split(root: &Path) -> Result<()> {
    let root = normalize(root);
    if SPLIT.lock().unwrap().contains(&root) {
        return Ok(());
    }
    if needs_split(&root) {
        split(&root)?;
    } else if !fleets_dir(&root).is_dir() {
        multiplet_kernel::fs::mkdirs(&fleets_dir(&root))?;
        system::share(&root.join(LOG_DIR), &root);
        system::share(&fleets_dir(&root), &root);
    }
    SPLIT.lock().unwrap().insert(root);
    Ok(())
}

/// Split the shared log (see `ensure_split`). Returns whether this call split it.
pub fn split(root: &Path) -> Result<bool> {
    let root = normalize(root);
    let shared = log_path(&root);
    let lock_path = multiplet_kernel::fs::sibling(&shared, ".lock");
    multiplet_kernel::fs::mkdirs(&root.join(LOG_DIR))?;
    let lock = multiplet_kernel::fs::open_append(&lock_path)?;
    system::share(&lock_path, &root);
    let lock = multiplet_kernel::fs::flocked(lock, libc::LOCK_EX)?;
    let fleets = fleets_dir(&root);
    let built = !fleets.is_dir();
    if built {
        if shared.exists() {
            write_split(&root)?;
        } else {
            multiplet_kernel::fs::mkdirs(&fleets)?;
        }
        system::share(&root.join(LOG_DIR), &root);
        system::share(&fleets, &root);
    }
    finish(&root)?;
    lock.finish()?;
    Ok(built)
}

fn identity(path: &Path) -> Option<String> {
    fs::metadata(path).ok().map(|st| format!("{} {}", st.ino(), st.len()))
}

/// One fleet's log being written by the split.
#[derive(Default)]
struct Part {
    file: Option<BufWriter<File>>,
    len: u64,
    tail: u64,
    crc: [u8; 8],
    last: Option<Frame>,
    calls_from: BTreeMap<String, u64>,
}

impl Part {
    fn write(&mut self, path: &Path, frame: Frame, open: &mut usize) -> Result<()> {
        let line = encode_line(&frame)?;
        if self.file.is_none() {
            let file = fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| Error::os(&e, Some(path)))?;
            self.file = Some(BufWriter::with_capacity(1 << 16, file));
            *open += 1;
        }
        self.file.as_mut().expect("opened").write_all(&line).map_err(|e| Error::os(&e, Some(path)))?;
        self.tail = self.len;
        self.crc.copy_from_slice(&line[..8]);
        self.len += line.len() as u64;
        self.last = Some(Frame { effects: Vec::new(), ..frame });
        Ok(())
    }

    fn close(&mut self, path: &Path, sync: bool) -> Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush().map_err(|e| Error::os(&e, Some(path)))?;
            if sync {
                multiplet_kernel::fs::sync(file.get_ref(), false)?;
            }
        }
        Ok(())
    }
}

fn header(frame: &Frame, effects: Vec<Effect>) -> Frame {
    Frame { seq: frame.seq.clone(), boot: frame.boot.clone(), mono_ns: frame.mono_ns.clone(), wall: frame.wall, effects, v: frame.v.clone() }
}

/// Write `fleets.split/` (each fleet's frames and saved fold) and the node-only log beside
/// the shared one, then publish `fleets/`. Each fleet's log gets its frames with their
/// sequence, boot and time, and at every boot change after its first frame the last frame
/// of the earlier boot (as a heartbeat) and the boot record of the next: its fold from zero
/// is the shared fold restricted to it. Its saved fold is cut from the shared one.
fn write_split(root: &Path) -> Result<()> {
    let effects = root.join(LOG_DIR);
    let shared = log_path(root);
    let staging = effects.join(STAGING);
    let node_staging = effects.join(NODE_STAGING);
    match fs::remove_dir_all(&staging) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(Error::os(&err, Some(&staging))),
        _ => {}
    }
    multiplet_kernel::fs::mkdirs(&staging)?;
    let mut whole = Folder::new(&shared, Some(&root.join(NODE_FOLD)))?;
    let whole = whole.catch_up()?.snapshot();
    let from = identity(&shared).unwrap_or_default();

    let mut parts: BTreeMap<String, Part> = BTreeMap::new();
    let mut node = Part::default();
    let mut uid_owner: HashMap<String, String> = HashMap::new();
    let mut previous: Option<Frame> = None;
    let mut open = 0usize;
    let path_of = |fleet: &str| staging.join(fleet).join(super::capture::LOG_NAME);
    for result in effects_log::read(&shared, 0) {
        let (frame, _) = result?;
        for effect in &frame.effects {
            let (uid, fleet) = match effect {
                Effect::VmStarted { fleet, uid: Some(uid), .. } | Effect::HarnessStarted { fleet, uid: Some(uid), .. } => (uid, of_key(fleet).map(str::to_owned)),
                Effect::Adopted(row) => match &row.uid { Some(uid) => (uid, of_key(&row.fleet).map(str::to_owned)), None => continue },
                Effect::Reserved(row) => (&row.uid, owner(root, effect)),
                _ => continue,
            };
            if let Some(fleet) = fleet {
                uid_owner.insert(uid.clone(), fleet);
            }
        }
        let mut groups = route(root, &frame.effects);
        // A release names its uid only: it goes to the fleet that reserved it.
        if let Some(at) = groups.iter().position(|(o, _)| o.is_none()) {
            let (_, unowned) = groups.remove(at);
            let mut rest = Vec::new();
            for effect in unowned {
                let owner = match &effect {
                    Effect::Released { uid } => uid_owner.get(uid).cloned(),
                    _ => None,
                };
                match owner {
                    Some(fleet) => match groups.iter_mut().find(|(o, _)| o.as_deref() == Some(fleet.as_str())) {
                        Some((_, group)) => group.push(effect),
                        None => groups.push((Some(fleet), vec![effect])),
                    },
                    None => rest.push(effect),
                }
            }
            if !rest.is_empty() {
                groups.push((None, rest));
            }
        }
        if let Some(before) = previous.as_ref().filter(|before| before.boot != frame.boot) {
            for (fleet, part) in parts.iter_mut() {
                part.write(&path_of(fleet), header(before, vec![Effect::Heartbeat]), &mut open)?;
                if !groups.iter().any(|(o, _)| o.as_deref() == Some(fleet.as_str())) {
                    part.write(&path_of(fleet), header(&frame, vec![Effect::Boot]), &mut open)?;
                }
            }
        }
        for (owner, group) in groups {
            match owner {
                Some(fleet) => {
                    let path = path_of(&fleet);
                    let part = parts.entry(fleet).or_insert_with(|| {
                        let _ = multiplet_kernel::fs::mkdirs(path.parent().expect("fleet directory"));
                        Part::default()
                    });
                    for effect in &group {
                        if let Effect::ModelCall(call) = effect {
                            part.calls_from.entry(call.fleet.clone()).or_insert(part.len);
                        }
                    }
                    part.write(&path, header(&frame, group), &mut open)?;
                }
                None => node.write(&node_staging, header(&frame, group), &mut open)?,
            }
        }
        if open > OPEN_WRITERS {
            for (fleet, part) in parts.iter_mut() {
                part.close(&path_of(fleet), false)?;
            }
            open = 0;
        }
        previous = Some(header(&frame, Vec::new()));
    }
    node.close(&node_staging, true)?;
    if node.last.is_none() {
        File::create(&node_staging).map_err(|e| Error::os(&e, Some(&node_staging)))?;
    }
    for (fleet, part) in parts.iter_mut() {
        let path = path_of(fleet);
        part.close(&path, false)?;
        File::open(&path).and_then(|f| f.sync_all()).map_err(|e| Error::os(&e, Some(&path)))?;
        let last = part.last.as_ref().expect("written");
        let mut p = Projection {
            v: fold::VERSION.into(), offset: part.len.into(), tail: part.tail.into(), seq: last.seq.clone(),
            boot: last.boot.clone(), mono_ns: last.mono_ns.clone(), wall: last.wall, ..Projection::default()
        };
        p.fleets = whole.fleets.iter().filter(|(_, f)| of_key(&f.fleet) == Some(fleet)).map(|(k, v)| (k.clone(), v.clone())).collect();
        p.works = whole.works.iter().filter(|(k, _)| of_key(k) == Some(fleet)).map(|(k, w)| {
            let mut w = w.clone();
            w.calls_from = part.calls_from.get(k).copied();
            (k.clone(), w)
        }).collect();
        let reserved = |r: &super::schema::Reserved| uid_owner.get(&r.uid).map(String::as_str) == Some(fleet)
            || r.work.as_deref().and_then(|w| of_work(root, Path::new(w))).as_deref() == Some(fleet);
        p.reservations = whole.reservations.iter().filter(|(_, r)| reserved(r)).map(|(k, v)| (k.clone(), v.clone())).collect();
        p.last_reservations = whole.last_reservations.iter().filter(|(_, r)| reserved(r)).map(|(k, v)| (k.clone(), v.clone())).collect();
        fold::save_projection(&staging.join(fleet).join(FOLD), &p)?;
        // The host (root) may split; the node service (the root's owner) appends after.
        for owned in [staging.join(fleet), path.clone(), staging.join(fleet).join(FOLD)] {
            system::share(&owned, root);
        }
        multiplet_kernel::fs::fsync_dir(&staging.join(fleet))?;
    }
    system::share(&node_staging, root);
    let marker = staging.join(SPLIT_FROM);
    fs::write(&marker, &from).map_err(|e| Error::os(&e, Some(&marker)))?;
    multiplet_kernel::fs::fsync_dir(&staging)?;
    let fleets = fleets_dir(root);
    fs::rename(&staging, &fleets).map_err(|e| Error::os(&e, Some(&staging)))?;
    multiplet_kernel::fs::fsync_dir(&effects)
}

/// Replace the shared log by the node-only one and drop its saved fold, if the split that
/// `fleets/.split-from` records has not done so yet.
fn finish(root: &Path) -> Result<()> {
    let fleets = fleets_dir(root);
    let marker = fleets.join(SPLIT_FROM);
    let Ok(from) = fs::read_to_string(&marker) else { return Ok(()) };
    let effects = root.join(LOG_DIR);
    let shared = log_path(root);
    let node_staging = effects.join(NODE_STAGING);
    if node_staging.exists() {
        if identity(&shared).as_deref() == Some(from.as_str()) || !shared.exists() {
            fs::rename(&node_staging, &shared).map_err(|e| Error::os(&e, Some(&node_staging)))?;
        } else {
            fs::remove_file(&node_staging).map_err(|e| Error::os(&e, Some(&node_staging)))?;
        }
    }
    let cache = root.join(NODE_FOLD);
    match fs::remove_file(&cache) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(Error::os(&err, Some(&cache))),
        _ => {}
    }
    multiplet_kernel::fs::fsync_dir(&effects)?;
    fs::remove_file(&marker).map_err(|e| Error::os(&e, Some(&marker)))?;
    multiplet_kernel::fs::fsync_dir(&fleets)
}

#[cfg(test)]
mod retain_lock_tests {
    use super::*;

    #[test]
    fn concurrent_retain_deduplicates_and_keeps_valid_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(LOG_DIR)).unwrap();
        std::thread::scope(|s| {
            for t in 0..8 {
                s.spawn(move || {
                    for i in 0..10 {
                        let totals = Retained { fleet: format!("f-{}", (i + t) % 5), ticks: 1, ..Default::default() };
                        retain(root, &totals).unwrap();
                    }
                });
            }
        });
        let rows = retained(root).unwrap();
        assert_eq!(rows.len(), 5, "concurrent retain must not duplicate rows: {rows:?}");
        let raw = fs::read_to_string(root.join(LOG_DIR).join(RETAINED)).unwrap();
        assert_eq!(raw.lines().count(), 5);
    }
}
