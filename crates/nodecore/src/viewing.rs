//! Run views: the run viewer's data API over a fleet's run, served by its node
//! (node/api/SPEC.md, "Run views") so the control plane's fleet console can show any fleet
//! on any node without a viewer process per run.
//!
//! A fleet has one or more *sources*:
//!
//! - ``live``: its run folder, tailed in memory while it runs. A stopped fleet's folder can
//!   still be read this way (frozen) when it has no archive;
//! - ``1``, ``2``, ...: the run version of each stop (``<archive root>/<fleet>/<n>``), once
//!   written (``manifest.json`` written last).
//!
//! The default is ``live`` while the fleet is not stopped, else its newest saved archive.
//!
//! Bounded: at most ``MAX_LIVE`` run folders are tailed and ``MAX_ARCHIVES`` archives held
//! open at once, the least recently used going first; an archive idle for `viewer.archive_idle_s` is let
//! go, a tailed folder idle for `viewer.live_idle_s` (its thread stops). A tailed folder stays
//! open that long because opening one is the expensive part (every capture read once; a
//! minute or more for a 512-agent fleet on a busy host): kept, it answers the summary and
//! polls at once from its published snapshot, and while nobody reads it, it is tailed only
//! every few seconds. Read-only: nothing here writes to a run folder or an archive. Paths
//! inside a run are checked by the viewer (no ``..``, no symlinked directories, ``keys/``
//! and ``images/`` never served).

use crate::exposure::Guard;
use multiplet_viewer::viewer::Viewer;
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::Duration,
};

pub const MAX_LIVE: usize = 6;
pub const MAX_ARCHIVES: usize = 16;
/// Archive summaries kept (each keyed by its manifest's path and mtime).
const SUMMARIES: usize = 4096;

/// What a viewer is told when a run cannot be opened or its pack failed. The cause can
/// name host paths and node internals: it goes to the node's log, never into an answer.
pub const CANNOT_OPEN: &str = "the run cannot be opened on this node";
pub const PACK_FAILED: &str = "the archive of this stop could not be packed; the node packs it again later";

/// A run of a fleet: its run folder, or the saved run version of a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Live,
    Archive(u32),
}

impl Source {
    /// ``default``, ``live`` or an archive number (None: the default).
    pub fn parse(text: &str) -> Result<Option<Source>> {
        match text {
            "default" => Ok(None),
            "live" => Ok(Some(Source::Live)),
            n if (1..10).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()) => {
                Ok(Some(Source::Archive(n.parse().expect("nine digits"))))
            }
            _ => Err(Error::not_found("source must be default, live or an archive number")),
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Live => f.write_str("live"),
            Source::Archive(n) => write!(f, "{n}"),
        }
    }
}

/// The best value of a run's most-reported self-reported metric with a direction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BestMetric {
    pub name: Json,
    pub value: Json,
    pub agent: Json,
    pub unit: Json,
    pub better: Json,
    pub records: Json,
}

/// Extract the best metric from a viewer's metrics summary (`{"metrics": [...]}`).
pub fn best_metric(summary: &Json) -> Option<BestMetric> {
    let metric = summary["metrics"].as_array()?.iter().find(|m| multiplet_spec::json::truthy(&m["best"]))?;
    let field = |k: &str| metric.get(k).cloned().unwrap_or(Json::Null);
    Some(BestMetric {
        name: field("name"),
        value: metric["best"].get("value").cloned().unwrap_or(Json::Null),
        agent: metric["best"].get("agent").cloned().unwrap_or(Json::Null),
        unit: field("unit"),
        better: field("better"),
        records: field("records"),
    })
}

/// The parts of a run version's ``manifest.json`` a summary shows.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub run: Json,
    pub totals: Json,
    pub agents: Vec<ManifestAgent>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ManifestAgent {
    pub profile: Json,
    pub model: Json,
}

/// One fleet as its run views need it (the node's controller, bound to the fleet).
pub trait Fleet: Send + Sync {
    fn name(&self) -> &str;
    fn workspace(&self) -> Result<PathBuf>;
    /// The node's archive root (platform ``archive.root``), when it keeps archives.
    fn archive_root(&self) -> Result<Option<PathBuf>>;
    fn exports_readable(&self, roots: &[PathBuf]) -> Result<crate::run_storage::Reading>;
    fn guest_files(&self) -> Result<Arc<dyn crate::guest_files::GuestCall + Send + Sync>>;
    fn exposure_guard(&self) -> Result<Arc<Guard>>;
    fn report_exposure(&self, source: &str) -> Result<()>;
    fn tokenizer_dirs(&self) -> Result<Vec<PathBuf>>;
}

/// The node's openers of runs and archives.
pub trait Views {
    /// The fleet's export roots (what its guests write).
    fn roots(&self, work: &Path) -> Result<Vec<PathBuf>>;
    fn manifest(&self, version: &Path) -> Result<Manifest>;
    /// The best metric of a saved run version (``t0`` its first call).
    fn archive_metric(&self, version: &Path, t0: f64) -> Result<Option<BestMetric>>;
    fn live_viewer(&self, path: &Path, tokenizer_dirs: Vec<PathBuf>,
                   guest: Arc<dyn crate::guest_files::GuestCall + Send + Sync>, work: &Path) -> Result<Arc<Viewer>>;
    fn viewer(&self, version: &Path) -> Result<Arc<Viewer>>;
    fn log(&self, line: &str);
}

type Key = (PathBuf, Source);
struct Open {
    viewer: OnceLock<Arc<Viewer>>,
    lock: Mutex<()>,
    closed: std::sync::atomic::AtomicBool,
    /// A live viewer of a stopped fleet holds its images mounted until it is closed.
    reading: Mutex<Option<crate::run_storage::Reading>>,
}
impl Open {
    fn new() -> Self {
        Self {
            viewer: OnceLock::new(),
            lock: Mutex::new(()),
            closed: std::sync::atomic::AtomicBool::new(false),
            reading: Mutex::new(None),
        }
    }
    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Acquire)
    }
    fn mark_closed(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::Release);
    }
    fn close(&self) {
        self.mark_closed();
        if let Some(v) = self.viewer.get() {
            v.close()
        }
        self.reading.lock().unwrap().take();
    }
}
struct Timed {
    key: Key,
    used: f64,
    entry: Arc<Open>,
}
/// A summary of a saved version: the manifest's path and mtime (ns).
type SummaryKey = (PathBuf, i128);
#[derive(Default)]
struct Cache {
    entries: VecDeque<Timed>,
    summaries: VecDeque<(SummaryKey, Summary)>,
    sweeper: bool,
}

pub struct State {
    cache: Mutex<Cache>,
    pub max_live: usize,
    pub max_archives: usize,
}
impl Default for State {
    fn default() -> Self {
        Self { cache: Mutex::default(), max_live: MAX_LIVE, max_archives: MAX_ARCHIVES }
    }
}
pub static STATE: LazyLock<Arc<State>> = LazyLock::new(|| Arc::new(State::default()));

fn running(work: &Path) -> bool {
    matches!(meter::execution_meter::running(work), Ok(Some(true)))
}

/// The entries to let go at ``now`` given the precomputed set of still-running live workspaces:
/// idle ones (a running fleet's live run is kept) and the least recently used past each bound;
/// ``keep`` is the one being opened. Marks every evicted entry closed while holding the cache lock.
fn evict_locked(
    cache: &mut Cache,
    state: &State,
    now: f64,
    keep: Option<&Key>,
    still_running: &std::collections::HashSet<PathBuf>,
) -> Vec<Arc<Open>> {
    let mut dropped = vec![];
    let config = multiplet_config::get();
    let mut i = 0;
    while i < cache.entries.len() {
        let row = &cache.entries[i];
        let live = row.key.1 == Source::Live;
        let idle = if live { config.viewer.live_idle_s } else { config.viewer.archive_idle_s };
        if !(live && still_running.contains(&row.key.0)) && keep != Some(&row.key) && now - row.used > idle {
            let entry = cache.entries.remove(i).unwrap().entry;
            entry.mark_closed();
            dropped.push(entry);
        } else {
            i += 1
        }
    }
    for (live, cap) in [(true, state.max_live), (false, state.max_archives)] {
        let keys: Vec<_> =
            cache.entries.iter().filter(|r| (r.key.1 == Source::Live) == live).map(|r| r.key.clone()).collect();
        for key in &keys[..keys.len().saturating_sub(cap)] {
            if Some(key) != keep {
                let i = cache.entries.iter().position(|r| &r.key == key).unwrap();
                let entry = cache.entries.remove(i).unwrap().entry;
                entry.mark_closed();
                dropped.push(entry);
            }
        }
    }
    dropped
}

/// Evict idle and over-capacity entries, checking `meter::execution_meter::running()` outside `state.cache`.
fn evict_from(state: &State, now: f64, keep: Option<&Key>) -> Vec<Arc<Open>> {
    let live_idle_s = multiplet_config::get().viewer.live_idle_s;
    let candidates: Vec<PathBuf> = {
        let cache = state.cache.lock().unwrap();
        cache.entries
            .iter()
            .filter(|r| r.key.1 == Source::Live && keep != Some(&r.key) && now - r.used > live_idle_s)
            .map(|r| r.key.0.clone())
            .collect()
    };
    let mut still_running = std::collections::HashSet::new();
    for work in candidates {
        if running(&work) {
            still_running.insert(work);
        }
    }
    let mut cache = state.cache.lock().unwrap();
    evict_locked(&mut cache, state, now, keep, &still_running)
}

fn close_entries(entries: Vec<Arc<Open>>) {
    for entry in entries {
        let _held = entry.lock.lock().unwrap();
        entry.close();
    }
}

fn sweep_once(state: &State) {
    let dropped = evict_from(state, kernel::clock::monotonic(), None);
    close_entries(dropped);
}

fn ensure_sweeper(state: &Arc<State>) -> Result<()> {
    {
        let mut cache = state.cache.lock().unwrap();
        if cache.sweeper {
            return Ok(());
        }
        cache.sweeper = true;
    }
    let s = Arc::clone(state);
    std::thread::Builder::new()
        .name("run-view-sweeper".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs_f64(multiplet_config::get().viewer.cache_sweep_s));
            sweep_once(&s)
        })
        .map(drop)
        .map_err(Error::from)
}

/// A forgotten fleet's open runs let go and its summaries dropped.
pub fn forget(state: &State, work: &Path) {
    let entries: Vec<Arc<Open>> = {
        let mut cache = state.cache.lock().unwrap();
        let mut taken = vec![];
        cache.entries.retain(|row| {
            let ours = row.key.0 == work;
            if ours {
                row.entry.mark_closed();
                taken.push(row.entry.clone());
            }
            !ours
        });
        if let Some(name) = work.file_name() {
            cache.summaries.retain(|(key, _)| !key.0.components().any(|c| c.as_os_str() == name));
        }
        taken
    };
    close_entries(entries);
}

pub fn close_all(state: &State) {
    let entries: Vec<Arc<Open>> = {
        let taken = std::mem::take(&mut state.cache.lock().unwrap().entries);
        taken
            .into_iter()
            .map(|row| {
                row.entry.mark_closed();
                row.entry
            })
            .collect()
    };
    close_entries(entries);
}

/// ``<archive root>/<workspace name>``: the fleet's run versions.
pub fn archive_root(fleet: &dyn Fleet) -> Result<Option<PathBuf>> {
    let Some(root) = fleet.archive_root()? else { return Ok(None) };
    Ok(Some(root.join(fleet.workspace()?.file_name().unwrap_or_default())))
}

/// The fleet's run version folders, by number.
fn versions(fleet: &dyn Fleet) -> Result<Vec<(u32, PathBuf)>> {
    let Some(base) = archive_root(fleet)? else { return Ok(vec![]) };
    let Ok(names) = fs::read_dir(&base) else { return Ok(vec![]) };
    let mut out: Vec<_> = names
        .flatten()
        .filter_map(|n| {
            let name = n.file_name().into_string().ok()?;
            let number = Source::parse(&name).ok().flatten().and_then(|s| match s {
                Source::Archive(n) => Some(n),
                Source::Live => None,
            })?;
            n.path().is_dir().then(|| (number, n.path()))
        })
        .collect();
    out.sort();
    Ok(out)
}

fn saved(version: &Path) -> bool {
    version.join("manifest.json").is_file()
}

pub fn default_source(fleet: &dyn Fleet, stopped: bool) -> Result<Source> {
    if !stopped {
        return Ok(Source::Live);
    }
    Ok(versions(fleet)?.into_iter().rev().find(|(_, p)| saved(p)).map_or(Source::Live, |(n, _)| Source::Archive(n)))
}

/// A saved run version as the source list shows it.
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub run: Json,
    pub totals: Json,
    pub agents: usize,
    pub models: Vec<String>,
    pub best_metric: Option<BestMetric>,
}

fn pick(value: &Json, keys: &[&str]) -> Json {
    Json::Object(keys.iter().map(|k| (k.to_string(), value.get(*k).cloned().unwrap_or(Json::Null))).collect())
}

fn summarize(views: &dyn Views, version: &Path) -> Result<Summary> {
    let manifest = views.manifest(version)?;
    let mut models: Vec<String> = manifest
        .agents
        .iter()
        .filter_map(|a| if multiplet_spec::json::truthy(&a.profile) { a.profile.as_str() } else { a.model.as_str() })
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .collect();
    models.sort();
    models.dedup();
    let t0 = manifest.run["first_call"].as_f64().unwrap_or(0.0);
    let best_metric = views.archive_metric(version, t0).unwrap_or_default();
    Ok(Summary {
        run: pick(&manifest.run, &["name", "created", "first_call", "last_call", "active_seconds", "phase_at_pack"]),
        totals: pick(&manifest.totals, &["calls", "input_tokens", "output_tokens", "cost_microdollars", "entries", "stored_bytes"]),
        agents: manifest.agents.len(),
        models,
        best_metric,
    })
}

/// The summary of a saved version, cached by its manifest's mtime; None when it cannot be read.
fn archive_summary(state: &State, views: &dyn Views, version: &Path) -> Option<Summary> {
    let stat = fs::metadata(version.join("manifest.json")).ok()?;
    let key = (version.to_path_buf(), i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec()));
    {
        let mut cache = state.cache.lock().unwrap();
        if let Some(i) = cache.summaries.iter().position(|r| r.0 == key) {
            let row = cache.summaries.remove(i).unwrap();
            let summary = row.1.clone();
            cache.summaries.push_back(row);
            return Some(summary);
        }
    }
    let summary = match summarize(views, version) {
        Ok(s) => s,
        Err(e) => {
            views.log(&format!("viewing: cannot summarize {}: {e}", version.display()));
            return None;
        }
    };
    let mut cache = state.cache.lock().unwrap();
    cache.summaries.retain(|r| r.0 != key);
    cache.summaries.push_back((key, summary.clone()));
    while cache.summaries.len() > SUMMARIES {
        cache.summaries.pop_front();
    }
    Some(summary)
}

/// One source in the list (node/api/SPEC.md "Run views").
#[derive(Clone, Debug, Serialize)]
pub struct SourceItem {
    pub source: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    /// Present (maybe null) for the live run and a summarized version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_metric: Option<Option<BestMetric>>,
}

impl SourceItem {
    fn new(source: String, kind: &'static str) -> Self {
        Self { source, kind, running: None, state: None, error: None, run: None, totals: None, agents: None, models: None, best_metric: None }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Sources {
    pub default: String,
    pub running: bool,
    pub sources: Vec<SourceItem>,
}

/// The sources of ``fleet`` (``stopped``: its phase is ``stopped``).
pub fn sources(state: &State, fleet: &dyn Fleet, views: &dyn Views, stopped: bool) -> Result<Sources> {
    let work = fleet.workspace()?;
    let mut items = vec![];
    if work.is_dir() {
        let mut item = SourceItem::new("live".into(), "run_folder");
        item.running = Some(!stopped);
        let open = state.cache.lock().unwrap().entries.iter()
            .find(|r| r.key == (work.clone(), Source::Live)).map(|r| r.entry.clone());
        let viewer = open.as_ref().and_then(|e| e.viewer.get());
        item.best_metric = Some(viewer.and_then(|v| v.metrics_summary().ok()).and_then(|s| best_metric(&s)));
        items.push(item)
    }
    for (n, path) in versions(fleet)? {
        let mut item = SourceItem::new(n.to_string(), "archive");
        item.state = Some(if saved(&path) { "saved" } else { "incomplete" }.into());
        if let Some(s) = saved(&path).then(|| archive_summary(state, views, &path)).flatten() {
            (item.run, item.totals, item.agents, item.models) = (Some(s.run), Some(s.totals), Some(s.agents), Some(s.models));
            item.best_metric = Some(s.best_metric);
        }
        items.push(item)
    }
    use crate::run_storage::PackState;
    if let Some(pack) = crate::run_storage::read(&work)?.pack() {
        if let (state @ (PackState::Packing | PackState::Failed), Some(n)) = (pack.state(), pack.number()) {
            let mut item = SourceItem::new(n.to_string(), "archive");
            item.error = (state == PackState::Failed).then_some(PACK_FAILED);
            item.state = Some(if state == PackState::Failed { "failed" } else { "packing" }.into());
            items.push(item);
        }
    }
    Ok(Sources { default: default_source(fleet, stopped)?.to_string(), running: !stopped, sources: items })
}

/// The open viewer of ``source`` (None: the default) of ``fleet``, shared and cached.
/// A missing source or one that cannot be opened is NotFound.
pub fn viewer(state: &Arc<State>, fleet: Arc<dyn Fleet>, views: &dyn Views,
              stopped: bool, source: Option<Source>) -> Result<Arc<Viewer>> {
    let source = match source {
        Some(s) => s,
        None => default_source(fleet.as_ref(), stopped)?,
    };
    let work = fleet.workspace()?;
    let key = (work.clone(), source);
    let now = kernel::clock::monotonic();
    // Fast path: return an already-open cached viewer BEFORE touching exports_readable() or disk.
    {
        let mut cache = state.cache.lock().unwrap();
        if let Some(i) = cache.entries.iter().position(|r| r.key == key) {
            let entry = cache.entries.remove(i).unwrap().entry;
            cache.entries.push_back(Timed { key: key.clone(), used: now, entry: entry.clone() });
            if !entry.is_closed() {
                if let Some(v) = entry.viewer.get() {
                    return Ok(v.clone());
                }
            }
        }
    }
    let path = match source {
        Source::Live => {
            if !work.is_dir() {
                return Err(Error::not_found("the fleet has no run folder on this node"));
            }
            work.clone()
        }
        Source::Archive(n) => archive_root(fleet.as_ref())?
            .map(|base| base.join(n.to_string()))
            .filter(|p| saved(p))
            .ok_or_else(|| Error::not_found(format!("no saved archive {n} for this fleet")))?,
    };
    let entry = {
        let mut cache = state.cache.lock().unwrap();
        let entry = match cache.entries.iter().position(|r| r.key == key) {
            Some(i) => cache.entries.remove(i).unwrap().entry,
            None => Arc::new(Open::new()),
        };
        cache.entries.push_back(Timed { key: key.clone(), used: now, entry: entry.clone() });
        entry
    };
    let dropped = evict_from(state, now, Some(&key));
    close_entries(dropped);
    ensure_sweeper(state)?;
    let _held = entry.lock.lock().unwrap();
    if entry.is_closed() {
        return Err(Error::not_found(CANNOT_OPEN));
    }
    if let Some(v) = entry.viewer.get() {
        return Ok(v.clone());
    }
    let remove_failed = |state: &State, key: &Key, entry: &Arc<Open>| {
        let mut cache = state.cache.lock().unwrap();
        if let Some(i) = cache.entries.iter().position(|r| r.key == *key && Arc::ptr_eq(&r.entry, entry)) {
            cache.entries.remove(i);
        }
        entry.mark_closed();
    };
    let reading = match source {
        Source::Live => match views.roots(&work).and_then(|roots| fleet.exports_readable(&roots)) {
            Ok(reading) => Some(reading),
            Err(e) => {
                remove_failed(state, &key, &entry);
                return Err(e);
            }
        },
        Source::Archive(_) => None,
    };
    let opened = match source {
        Source::Live => fleet
            .tokenizer_dirs()
            .and_then(|dirs| views.live_viewer(&path, dirs, fleet.guest_files()?, &work)),
        Source::Archive(_) => views.viewer(&path),
    };
    let opened = match opened {
        Ok(v) => v,
        Err(e) => {
            remove_failed(state, &key, &entry);
            views.log(&format!("viewing: cannot open {source} of fleet {}: {e}", fleet.name()));
            return Err(Error::not_found(CANNOT_OPEN));
        }
    };
    *opened.download_limit.lock().unwrap() = Some(multiplet_config::get().viewer.download_max_bytes as i64);
    let guard = match fleet.exposure_guard() {
        Ok(g) => g,
        Err(e) => {
            opened.close();
            remove_failed(state, &key, &entry);
            return Err(e);
        }
    };
    *opened.node_guard.lock().unwrap() = Some(Arc::new(move |bytes, source| guard.check_bytes(bytes, source)));
    let reporter = fleet.clone();
    *opened.on_exposure.lock().unwrap() = Some(Arc::new(move |source| Ok(reporter.report_exposure(source)?)));
    let cache = state.cache.lock().unwrap();
    if entry.is_closed() {
        drop(cache);
        opened.close();
        drop(reading);
        return Err(Error::not_found(CANNOT_OPEN));
    }
    let _ = entry.viewer.set(opened.clone());
    *entry.reading.lock().unwrap() = reading;
    drop(cache);
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_summaries_accept_signed_totals_and_open_run_fields() {
        let manifest: Manifest = serde_json::from_str(r#"{"totals":{"output_tokens":-1},"run":{"created":{"clock":2}},"agents":[{"profile":42,"model":"old"}]}"#).unwrap();
        assert_eq!(pick(&manifest.totals, &["output_tokens"]), serde_json::json!({"output_tokens":-1}));
        assert_eq!(pick(&manifest.run, &["created"]), serde_json::json!({"created":{"clock":2}}));
        assert!(multiplet_spec::json::truthy(&manifest.agents[0].profile));

        for totals in [serde_json::json!({"calls":10.0}), serde_json::json!({"entries":-1}), serde_json::json!([])] {
            let manifest: Manifest = serde_json::from_value(serde_json::json!({
                "run":false, "totals":totals, "agents":[{"profile":false,"model":"claude"}]
            })).unwrap();
            assert_eq!(manifest.totals, totals);
            assert_eq!(manifest.run, Json::Bool(false));
            assert_eq!(manifest.agents[0].profile, Json::Bool(false));
            assert_eq!(manifest.agents[0].model, "claude");
        }
    }

    #[test]
    fn sources_parse_to_live_or_an_archive_number() {
        assert_eq!(Source::parse("default").unwrap(), None);
        assert_eq!(Source::parse("live").unwrap(), Some(Source::Live));
        assert_eq!(Source::parse("007").unwrap(), Some(Source::Archive(7)));
        for bad in ["", "-1", "1234567890", "..%2fetc", "1.5", "Live"] {
            assert_eq!(Source::parse(bad).unwrap_err().kind, kernel::Kind::NotFound, "{bad}");
        }
    }

    #[test]
    fn the_best_metric_is_the_first_reported_with_a_best_value() {
        let summary = serde_json::json!({"metrics": [
            {"name": "loss", "best": null},
            {"name": "gap", "best": {"value": 1.5, "agent": "a1"}, "unit": "%", "better": "lower", "records": 3}]});
        let best = best_metric(&summary).unwrap();
        assert_eq!((best.name, best.value, best.agent), (Json::from("gap"), serde_json::json!(1.5), Json::from("a1")));
        assert_eq!(best_metric(&serde_json::json!({})), None);
    }

    #[test]
    fn an_idle_running_fleet_keeps_its_live_run_and_a_stopped_one_lets_it_go() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::default();
        let now = 1000.0;
        {
            let mut cache = state.cache.lock().unwrap();
            for phase in ["running", "stopped"] {
                let work = temp.path().join(phase);
                fs::create_dir_all(work.join("runtime")).unwrap();
                // A VM of the running fleet is open in its effects log (a workspace outside a
                // node keeps its own log, keyed ".").
                use meter::effects::{capture, log::EffectsLog, schema::{Effect, VmUnit}};
                let vm = VmUnit { id: "v".into(), cpu_units: 100.into(), memory_mib: 256.into() };
                let mut effects = vec![Effect::VmStarted { fleet: ".".into(), counter: "u:x".into(), vms: vec![vm.clone()], uid: None }];
                if phase == "stopped" {
                    effects.push(Effect::VmExited { fleet: ".".into(), counter: "u:x".into(), vms: vec![vm.id], cause: "stopped".into() });
                }
                EffectsLog::for_path(&capture::log_path(&work), true).append(&effects).unwrap();
                cache.entries.push_back(Timed {
                    key: (work, Source::Live),
                    used: now - multiplet_config::get().viewer.live_idle_s - 60.0,
                    entry: Arc::new(Open::new()),
                });
            }
        }
        let dropped = evict_from(&state, now, None);
        assert_eq!(dropped.len(), 1);
        let kept: Vec<_> = state.cache.lock().unwrap().entries.iter().map(|row| row.key.clone()).collect();
        assert_eq!(kept, vec![(temp.path().join("running"), Source::Live)]);
    }
}
