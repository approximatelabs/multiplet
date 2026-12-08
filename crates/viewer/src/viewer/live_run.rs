//! LiveRun: tails a run folder on a background thread into a live fleet map
//! (MapBuilder with a LiveState) and a MetricStore.
//!
//! ``lock`` holds what readers share (the map, the metrics, each agent's call sources and
//! tool trace) and is held only for work on them: files are listed and read outside it,
//! and catching up lets readers in every SLICE seconds. What the viewer asks most,
//! ``poll`` and ``summary_bytes``, never takes it: the tailing thread publishes a snapshot
//! of each after every pass (the summary only while someone reads it).
//!
//! ``tree`` reads the folder's files that the viewer lists and serves, and the volumes:
//! by default the folder itself (files.LocalTree); a node passes one that reads what
//! guests wrote through its host service.
use crate::viewer::calls::{self, ToolTrace};
use crate::viewer::capture_index::{self, Indexed};
use crate::viewer::mapbuilder::{self as fm, MapBuilder, Member, Role, BLOCK};
use crate::viewer::live_map::RunRecord;
use crate::viewer::metrics::MetricStore;
use crate::viewer::tokenizer::Tokenizer;
use multiplet_kernel::{Error, Kind, Result};
use crate::json::{self as codec, Json};
use indexmap::IndexMap;
use multiplet_kernel::clock::wall_time as now_s;
use multiplet_kernel::clock::monotonic as mono;
use multiplet_kernel::run_layout;
use multiplet_kernel::filetree::{Entry, FileTree};
use serde::{Deserialize, Serialize};
use serde_json::{json, Number};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};

pub const POLL: f64 = 1.0;
pub const BATCH: usize = 500;
pub const HEAD: usize = 4096;
pub const STALE: f64 = 1800.0;
pub const OBSERVED_FRESH: f64 = 30.0;
pub const CHANGES: usize = 600;
pub const MAX_TILES_DIRTY: usize = 4000;
pub const SUMMARY_EVERY: f64 = 2.0;
pub const SUMMARY_WANTED: f64 = 120.0;
pub const SUMMARY_WAIT: f64 = 2.0;
pub const SLICE: f64 = 0.05;
pub const UNREAD: f64 = 120.0;
pub const UNREAD_POLL: f64 = 15.0;
pub const STOPPED: [&str; 1] = ["stopped"];
pub const DISK_FILES: [&str; 2] = ["upper.ext4", "root.ext4"];
pub const AWAITING: usize = 256;
pub const VOLUME_DEPTH: usize = 256;
pub const WAITING_TOOLS: [&str; 4] = ["wait", "wait_process", "wait_file", "read_event"];

static AT: LazyLock<regex::bytes::Regex> = LazyLock::new(|| regex::bytes::Regex::new(r#""at"\s*:\s*(-?[0-9][0-9.eE+-]*)"#).unwrap());
static TAG: LazyLock<regex::bytes::Regex> = LazyLock::new(|| regex::bytes::Regex::new(r#""tag"\s*:\s*(?:null|"([^"\\]*)")"#).unwrap());
static RID: LazyLock<regex::bytes::Regex> = LazyLock::new(|| regex::bytes::Regex::new(r#""request_id"\s*:\s*"([^"\\]*)""#).unwrap());
static VOLUME_NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[a-z][a-z0-9-]*$").unwrap());

fn observed_state(s: &str) -> char {
    match s { "model" => 't', "tool" => 'w', "waiting" => 'a', "idle" | "starting" => 'i', "stopped" | "failed" => 'o', _ => 'i' }
}

pub fn live_error(message: impl Into<String>) -> Error {
    Error::invalid(message)
}
pub fn not_ready(message: impl Into<String>) -> Error {
    Error::new(Kind::Pending, message)
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Option<T> {
    let data = std::fs::read(path).ok()?;
    Some(codec::record(&data).ok()?.unwrap_or_default())
}

/// What a run's ``runtime/models.json`` says: each profile's prices, and the profile each
/// agent, or else its model binding, runs on.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Models { profiles: HashMap<String, calls::Profile>, agents: HashMap<String, String>, bindings: HashMap<String, String> }

/// The pins an instance record keeps.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Instance { model: Json, pins: Pins }
#[derive(Deserialize, Default)]
#[serde(default)]
struct Pins { #[serde(deserialize_with = "calls::lenient")] tokenizer: Option<String> }

/// The harness's members and the model profile each runs on,
/// and each profile's prices.
pub fn runfolder_agents(root: &Path) -> (Vec<Member>, HashMap<String, calls::Prices>) {
    let models: Models = read_json(&root.join("runtime/models.json")).unwrap_or_default();
    let mut rows = vec![];
    for instance in run_layout::instances(root) {
        let data = instance.record;
        let Instance { model: binding, pins } = Instance::deserialize(&data).unwrap_or_default();
        let home_vm = fm::home_vm(&data);
        let role = if home_vm.is_some() { Role::Agent } else { Role::Service };
        let vm = home_vm.cloned().unwrap_or(Json::Null);
        let profile = models.agents.get(&instance.name).filter(|p| !p.is_empty())
            .or_else(|| binding.as_str().filter(|b| !b.is_empty()).and_then(|b| models.bindings.get(b))).map_or(Json::Null, |p| Json::from(p.as_str()));
        rows.push(Member { id: instance.name, dir: Some(instance.dir), role: Some(role), vm, model: binding, profile, tokenizer: pins.tokenizer });
    }
    (rows, models.profiles.into_iter().filter_map(|(name, p)| Some((name, p.prices?))).collect())
}

/// Where a call came from: a capture's stem, or a journal line (byte offset, line number).
#[derive(Clone)]
pub enum Source {
    Capture(String),
    Journal(u64, i128),
}

/// What readers share about an agent (under ``lock``).
#[derive(Default)]
pub struct Shared {
    pub files: HashMap<i128, Source>,
    pub trace: ToolTrace,
    pub tokenizer: Option<Arc<Tokenizer>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Recording { Captures, Journal }

/// The tailing thread's per-agent tracking state.
#[derive(Default)]
struct Tail {
    row: Member,
    seq: i128,
    seen: HashSet<String>,
    pending: IndexMap<String, (f64, Option<String>, Option<String>)>,
    retry: HashMap<String, u32>,
    mode: Option<Recording>,
    listed: Option<i128>,
    journal: (u64, i128, Vec<u8>),
    last: Option<f64>,
    last_done: Option<f64>,
    last_tools: Vec<String>,
    tokenizer_known: bool,
    trace_offset: u64,
    awaiting: IndexMap<String, (i128, f64)>,
    unadmitted: IndexMap<String, (i128, f64)>,
}

/// The tailing thread's own state of the folder.
#[derive(Default)]
struct Tailer {
    tails: IndexMap<String, Tail>,
    dirs: HashMap<String, (i128, Vec<String>)>,
    files: HashMap<String, (f64, f64)>,
    outbox: (u64, Vec<u8>, Option<u64>),
    last_full: f64,
    agents_listed: Option<i128>,
    observed_at: Option<f64>,
    tokenizers: HashMap<String, Option<Arc<Tokenizer>>>,
    /// Each agent's next call to index and the scan of the one before it.
    indexing: HashMap<String, (i128, Option<(String, capture_index::Scan)>)>,
}

/// What ``lock`` guards.
pub struct Inner {
    pub map: Option<MapBuilder>,
    pub store: MetricStore,
    pub shared: HashMap<String, Shared>,
    progress: Option<Progress>,
    pub states: String,
    pub prices: HashMap<String, calls::Prices>,
    observed: (f64, HashMap<String, char>),
    metric_count: usize,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Stage { Calls, Journals }

#[derive(Clone, Copy, Default, Serialize)]
struct Progress {
    done: usize, total: usize,
    #[serde(skip_serializing_if = "Option::is_none")] stage: Option<Stage>,
}

#[derive(Clone, Default, Serialize)]
struct Activity { calls: usize, messages: usize, writes: i128, metrics: usize }

#[derive(Clone, Default, Serialize)]
struct PollView {
    #[serde(skip)] at: f64,
    #[serde(rename = "catching_up")] progress: Option<Progress>,
    #[serde(serialize_with = "seconds")] now: Option<f64>, phase: Option<String>, frozen: bool, t0: Option<f64>,
    n: usize, horizon: f64, chunks: usize, #[serde(serialize_with = "seconds")] max_call: Option<f64>, lines: usize, #[serde(flatten, serialize_with = "state_counts")] states: String,
    inflight: Vec<(usize, f64)>, last: Vec<Option<f64>>, #[serde(rename = "T")] activity: Activity,
    observed: bool, error: Option<String>,
}

fn state_counts<S: serde::Serializer>(states: &str, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    #[derive(Serialize, Default)]
    struct Counts { thinking: usize, working: usize, waiting: usize, idle: usize, off: usize }
    #[derive(Serialize)]
    struct States<'a> { states: &'a str, counts: Counts }
    let mut counts = Counts::default();
    for state in states.bytes() {
        match state { b't' => counts.thinking += 1, b'w' => counts.working += 1, b'a' => counts.waiting += 1,
            b'i' => counts.idle += 1, b'o' => counts.off += 1, _ => {} }
    }
    States { states, counts }.serialize(serializer)
}

fn seconds<S: serde::Serializer>(value: &Option<f64>, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    match value { Some(value) => serializer.serialize_f64(*value), None => serializer.serialize_i64(0) }
}

#[derive(Default)]
struct Published {
    version: i128,
    changes: VecDeque<(i128, BTreeSet<(usize, usize)>, Option<f64>, bool)>,
    view: Option<PollView>,
    summary_snap: Option<(i128, f64, Arc<Vec<u8>>)>,
    summary_wanted: f64,
}

pub type Log = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Serialize)]
pub(super) struct FileEntry {
    pub path: String, pub name: String, #[serde(flatten)] pub kind: FileKind, mtime: Option<f64>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum FileKind {
    Dir { size: (), files: () },
    Symlink { size: u64, target: Option<String> },
    File { size: Option<i64> },
    Special { size: Option<i64> },
}

impl FileKind {
    pub fn name(&self) -> &'static str {
        match self { Self::Dir { .. } => "dir", Self::Symlink { .. } => "symlink", Self::File { .. } => "file", Self::Special { .. } => "special" }
    }
}

pub struct LiveRun {
    pub root: PathBuf,
    tree: Box<dyn FileTree + Send + Sync>,
    log: Log,
    poll_seconds: f64,
    tokenizer_dirs: Vec<PathBuf>,
    pub lock: Mutex<Inner>,
    published: Mutex<Published>,
    changed: Condvar,
    stopping: AtomicBool,
    wake: (Mutex<bool>, Condvar),
    read_at: Mutex<f64>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    records: Mutex<IndexMap<(String, i128), calls::CallRecord>>,
    /// Where each captured call's new messages are (agent, capture stem): a transcript
    /// reads those, not the call's whole prompt.
    index: Mutex<HashMap<(String, String), Arc<capture_index::Indexed>>>,
    /// Bytes the transcript read from the run folder.
    transcript_read: AtomicU64,
    /// The tailing pass's own state: taken by whoever passes (the thread, or a caller
    /// stepping the run itself).
    tailer: Mutex<Tailer>,
}

impl LiveRun {
    pub fn new(folder: &Path, tokenizer_dirs: Vec<PathBuf>, log: Option<Log>, poll: Option<f64>,
               tree: Option<Box<dyn FileTree + Send + Sync>>) -> Result<Arc<LiveRun>> {
        let root = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
        if !root.join("agents").is_dir() && !root.join("requests").is_dir() {
            return Err(live_error(format!("{} is not a run folder (no agents/ or requests/)", folder.display())));
        }
        let tree = tree.unwrap_or_else(|| Box::new(multiplet_kernel::filetree::LocalTree { root: root.clone() }));
        Ok(Arc::new(LiveRun {
            root, tree, log: log.unwrap_or_else(|| Box::new(|_| {})), poll_seconds: poll.unwrap_or(POLL), tokenizer_dirs,
            lock: Mutex::new(Inner { map: None, store: MetricStore::default(), shared: HashMap::new(),
                progress: Some(Progress::default()), states: String::new(), prices: HashMap::new(),
                observed: (0.0, HashMap::new()), metric_count: 0, error: None }),
            published: Mutex::new(Published { summary_wanted: f64::NEG_INFINITY, ..Default::default() }), changed: Condvar::new(),
            stopping: AtomicBool::new(false), wake: (Mutex::new(false), Condvar::new()), read_at: Mutex::new(mono()),
            thread: Mutex::new(None), records: Mutex::new(IndexMap::new()), tailer: Mutex::new(Tailer::default()),
            index: Mutex::new(HashMap::new()), transcript_read: AtomicU64::new(0),
        }))
    }

    pub(super) fn inner(&self) -> MutexGuard<'_, Inner> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---------- lifecycle ----------

    pub fn start(self: &Arc<Self>) -> Arc<Self> {
        let run = self.clone();
        let handle = std::thread::Builder::new().name("multiplet-live".into()).spawn(move || run.run_loop()).expect("a thread");
        *self.thread.lock().unwrap() = Some(handle);
        self.clone()
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.set_wake();
        self.changed.notify_all();
        if let Some(h) = self.thread.lock().unwrap().take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !h.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if h.is_finished() { let _ = h.join(); }
        }
    }

    fn stopped(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
    fn set_wake(&self) {
        *self.wake.0.lock().unwrap() = true;
        self.wake.1.notify_all();
    }
    fn wait_wake(&self, seconds: f64) {
        let mut woken = self.wake.0.lock().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds.max(0.0));
        while !*woken {
            let now = std::time::Instant::now();
            if now >= deadline { break; }
            woken = self.wake.1.wait_timeout(woken, deadline - now).unwrap().0;
        }
        *woken = false;
    }

    /// Until the first pass over the folder is done.
    pub fn wait_ready(&self, timeout: f64) -> bool {
        let deadline = mono() + timeout;
        while self.inner().progress.is_some() && mono() < deadline && !self.stopped() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.inner().progress.is_none()
    }

    pub fn has_map(&self) -> bool {
        self.inner().map.is_some()
    }

    fn thread_alive(&self) -> bool {
        self.thread.lock().unwrap().as_ref().is_some_and(|h| !h.is_finished())
    }

    /// The first pass, by the caller (a run stepped without its thread).
    pub fn catch_up(&self) -> Result<()> {
        let mut tailer = self.tailer.lock().unwrap_or_else(|e| e.into_inner());
        self.catch_up_with(&mut tailer)
    }

    /// One pass, by the caller.
    pub fn step(&self) -> Result<()> {
        let mut tailer = self.tailer.lock().unwrap_or_else(|e| e.into_inner());
        self.step_with(&mut tailer)
    }

    fn run_loop(self: Arc<Self>) {
        let mut guard = self.tailer.lock().unwrap_or_else(|e| e.into_inner());
        let tailer = &mut *guard;
        if let Err(e) = self.catch_up_with(tailer) {
            let message = format!("catching up: {e}");
            (self.log)(&message);
            let run_rec = self.run_record();
            let mut inner = self.inner();
            inner.error = Some(message);
            if inner.map.is_none() {
                inner.map = Some(MapBuilder::live(&[], now_s(), run_rec, vec![]));
            }
            inner.progress = None;
            self.publish(&mut inner, tailer, true);
        }
        drop(guard);
        let mut took = 0.0f64;
        while !self.stopped() {
            let unread = mono() - *self.read_at.lock().unwrap() > UNREAD;
            self.wait_wake(self.poll_seconds.max(took).max(if unread { UNREAD_POLL } else { 0.0 }));
            if self.stopped() { break; }
            let started = mono();
            if let Err(e) = self.step() {
                (self.log)(&format!("live: {e}"));
                self.inner().error = Some(e.to_string());
            }
            took = mono() - started;
        }
    }

    /// A page asked (poll or summary): a resting thread passes again at once.
    fn mark_read(&self) {
        let now = mono();
        let mut at = self.read_at.lock().unwrap();
        if now - *at > UNREAD { self.set_wake(); }
        *at = now;
    }

    // ---------- the folder ----------

    pub fn run_record(&self) -> RunRecord {
        #[derive(Deserialize, Default)] #[serde(default)] struct Current { name: Option<String>, created: Json, phase: Option<String> }
        let run: Current = read_json(&self.root.join("current.json")).unwrap_or_default();
        let name = run.name.filter(|n| !n.is_empty()).unwrap_or_else(|| self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        RunRecord { id: name.clone(), name, created: run.created, phase: run.phase, live: true, ..Default::default() }
    }

    fn agent_rows(&self) -> (Vec<Member>, HashMap<String, calls::Prices>) {
        let (mut rows, prices) = runfolder_agents(&self.root);
        if rows.is_empty() && self.root.join("requests").is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(self.root.join("requests")).map(|it| it.filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
            names.sort();
            rows = names.into_iter().map(|id| Member { id, role: Some(Role::Agent), ..Default::default() }).collect();
        }
        (rows, prices)
    }

    fn requests(&self, aid: &str) -> PathBuf {
        run_layout::captures(&self.root, aid)
    }

    /// ``_listing``: request stems with mtimes, and response stems.
    fn listing(&self, aid: &str) -> Option<(IndexMap<String, f64>, HashSet<String>)> {
        let (mut requests, mut responses) = (IndexMap::new(), HashSet::new());
        for e in std::fs::read_dir(self.requests(aid)).ok()? {
            let Ok(e) = e else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".request.json") {
                if let Ok(m) = std::fs::symlink_metadata(e.path()) {
                    requests.insert(stem.to_string(), m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9);
                }
            } else if let Some(stem) = name.strip_suffix(".response.json") {
                responses.insert(stem.to_string());
            }
        }
        Some((requests, responses))
    }

    /// ``_head``: ``(at, tag, request id)`` from a request's first bytes; None while it is written.
    fn head(&self, aid: &str, stem: &str, mtime: f64) -> Option<(f64, Option<String>, Option<String>)> {
        let path = self.requests(aid).join(format!("{stem}.request.json"));
        let mut head = vec![0u8; HEAD];
        let n = std::fs::File::open(&path).and_then(|mut f| {
            let mut total = 0;
            while total < HEAD {
                let k = f.read(&mut head[total..])?;
                if k == 0 { break; }
                total += k;
            }
            Ok(total)
        }).ok()?;
        head.truncate(n);
        let Some(found) = AT.captures(&head) else {
            let Some(whole) = read_json::<calls::Request>(&path) else {
                return if now_s() - mtime < 30.0 { None } else { Some((mtime, None, Some(stem.to_string()))) };
            };
            return Some((whole.at.as_ref().and_then(Number::as_f64).filter(|a| *a != 0.0).unwrap_or(mtime), whole.tag, whole.request_id));
        };
        let at = std::str::from_utf8(&found[1]).ok().and_then(|s| s.parse::<f64>().ok()).unwrap_or(mtime);
        let tag = TAG.captures(&head).and_then(|c| c.get(1)).map(|m| String::from_utf8_lossy(m.as_bytes()).into_owned()).filter(|t| !t.is_empty());
        let rid = RID.captures(&head).map(|c| String::from_utf8_lossy(&c[1]).into_owned()).unwrap_or_else(|| stem.to_string());
        Some((at, tag, Some(rid)))
    }

    fn prices_of(inner: &Inner, row: &Member) -> Option<calls::Prices> {
        row.profile.as_str().and_then(|p| inner.prices.get(p)).cloned()
    }

    /// ``_complete``: a response read (unless given) and its call added; false while it is written.
    #[allow(clippy::too_many_arguments)]
    fn complete(&self, inner: &mut Inner, tail: &mut Tail, aid: &str, stem: &str, at: f64, tag: &Option<String>, rid: &Option<String>,
                given: Option<calls::Response>) -> bool {
        let response = given.or_else(|| read_json(&self.requests(aid).join(format!("{stem}.response.json"))));
        let response = match response {
            Some(r) => r,
            None => {
                let tries = tail.retry.get(stem).copied().unwrap_or(0) + 1;
                tail.retry.insert(stem.to_string(), tries);
                if tries < 5 { return false; }
                calls::Response { at: None, data: Some(calls::Data { result: json!({"Err":"unreadable response capture"}), ..Default::default() }) }
            }
        };
        tail.retry.remove(stem);
        tail.seq += 1;
        let seq = tail.seq;
        let request = calls::Request { at: serde_json::Number::from_f64(at), request_id: rid.clone(), ..Default::default() };
        let done = response.at;
        let mut record = calls::capture_record(aid, seq, request, Some(response), calls::RecordedPrompt::Maintenance { maintenance: tag.as_deref() == Some("summary") },
            json!({"request":format!("{}/{stem}.request.json", run_layout::captures_rel(&self.root, aid))}), Self::prices_of(inner, &tail.row).as_ref(), None);
        if record.seconds.is_none() {
            if let Some(done) = done {
                record.seconds = Number::from_f64((done - at).max(0.0));
            }
        }
        let shared = inner.shared.entry(aid.to_string()).or_default();
        shared.files.insert(seq, Source::Capture(stem.to_string()));
        if let Some(rid) = rid {
            shared.trace.attach(&mut record);
            let at = record.at.as_ref().and_then(Number::as_f64).unwrap_or(at);
            if !shared.trace.queues.contains_key(rid) && record.seconds.is_some() {
                tail.unadmitted.insert(rid.clone(), (seq, at));
                if tail.unadmitted.len() > AWAITING { tail.unadmitted.shift_remove_index(0); }
            }
            if let Some(reply) = &record.reply {
                if reply.tool_calls.iter().all(|c| c.arguments.is_null()) {
                    tail.awaiting.insert(rid.clone(), (seq, at));
                    if tail.awaiting.len() > AWAITING { tail.awaiting.shift_remove_index(0); }
                }
            }
        }
        Self::add(inner, tail, aid, &record);
        true
    }

    fn add(inner: &mut Inner, tail: &mut Tail, aid: &str, record: &calls::CallRecord) {
        inner.map.as_mut().unwrap().add(aid, record);
        let f = |n: &Option<Number>| n.as_ref().and_then(Number::as_f64).unwrap_or(0.0);
        let done = f(&record.at) + f(&record.seconds);
        tail.last = Some(tail.last.unwrap_or(0.0).max(done));
        tail.last_done = Some(done);
        tail.last_tools = record.reply.as_ref().map(|r| r.tool_calls.iter()
            .map(|c| c.name.clone().unwrap_or_else(|| "None".into())).collect()).unwrap_or_default();
    }

    /// ``_captures``: new requests and responses of one agent; how many files were read.
    fn captures(&self, tailer: &mut Tailer, aid: &str) -> usize {
        let Some((requests, responses)) = self.listing(aid) else { return 0 };
        let tail = tailer.tails.get_mut(aid).unwrap();
        let mut read = 0;
        let mut fresh: Vec<(f64, String)> = requests.iter().filter(|(s, _)| !tail.seen.contains(*s)).map(|(s, m)| (*m, s.clone())).collect();
        fresh.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for (mtime, stem) in fresh {
            let head = self.head(aid, &stem, mtime);
            read += 1;
            let Some(head) = head else { continue };
            tail.seen.insert(stem.clone());
            tail.last = Some(tail.last.unwrap_or(0.0).max(head.0));
            tail.pending.insert(stem, head);
        }
        let mut stems: Vec<String> = tail.pending.keys().cloned().collect();
        stems.sort_by(|a, b| tail.pending[a].0.partial_cmp(&tail.pending[b].0).unwrap_or(std::cmp::Ordering::Equal));
        for stem in stems {
            if responses.contains(&stem) {
                let (at, tag, rid) = tail.pending[&stem].clone();
                read += 1;
                let response = read_json(&self.requests(aid).join(format!("{stem}.response.json")));
                let mut inner = self.inner();
                if self.complete(&mut inner, tail, aid, &stem, at, &tag, &rid, response) {
                    tail.pending.shift_remove(&stem);
                }
            }
        }
        read
    }

    fn tokenizer(&self, tailer: &mut Tailer, digest: &str) -> Option<Arc<Tokenizer>> {
        if digest.is_empty() { return None; }
        let digest = digest.to_owned();
        if !tailer.tokenizers.contains_key(&digest) {
            let mut found = None;
            'dirs: for d in &self.tokenizer_dirs {
                let mut candidates: Vec<PathBuf> = std::fs::read_dir(d).map(|it| it.filter_map(|e| e.ok()).map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "json")).collect()).unwrap_or_default();
                candidates.sort();
                for c in candidates {
                    let Ok(bytes) = std::fs::read(&c) else { continue };
                    let hex: String = sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(&bytes)).iter().map(|b| format!("{b:02x}")).collect();
                    if hex == digest {
                        found = Tokenizer::load(&c).ok().map(Arc::new);
                        break 'dirs;
                    }
                }
            }
            tailer.tokenizers.insert(digest.clone(), found);
        }
        tailer.tokenizers[&digest].clone()
    }

    fn read_from(path: &Path, offset: u64) -> Option<Vec<u8>> {
        let size = std::fs::metadata(path).ok()?.len();
        if size <= offset { return None; }
        let mut f = std::fs::File::open(path).ok()?;
        f.seek(SeekFrom::Start(offset)).ok()?;
        let mut data = vec![];
        f.take((size - offset).min(64 << 20)).read_to_end(&mut data).ok()?;
        Some(data)
    }

    /// ``_journal``: new journal records by byte offset: deliveries, and replies without captures.
    fn journal(&self, tailer: &mut Tailer, aid: &str) -> usize {
        let journal = format!("{}/journal.jsonl", tailer.tails[aid].row.dir());
        let Some(data) = Self::read_from(&self.root.join(&journal), tailer.tails[aid].journal.0) else { return 0 };
        let needs = { let t = &tailer.tails[aid]; !t.tokenizer_known && t.mode == Some(Recording::Journal) };
        let tokenizer = if needs {
            let digest = tailer.tails[aid].row.tokenizer.clone();
            Some(digest.as_deref().and_then(|d| self.tokenizer(tailer, d)))
        } else { None };
        let mut inner = self.inner();
        let tail = tailer.tails.get_mut(aid).unwrap();
        if let Some(t) = tokenizer {
            tail.tokenizer_known = true;
            inner.shared.entry(aid.to_string()).or_default().tokenizer = t;
        }
        let (mut offset, mut line, partial) = std::mem::take(&mut tail.journal);
        offset += data.len() as u64;
        let mut buf = partial;
        buf.extend_from_slice(&data);
        let mut start = offset - buf.len() as u64;
        let mut lines: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
        let rest = lines.pop().unwrap_or(&[]).to_vec();
        let mut read = 0;
        for raw in lines {
            line += 1;
            let at_offset = start;
            start += raw.len() as u64 + 1;
            let Ok(entry) = codec::load_bytes(raw) else { continue };
            for event in calls::message_events(&entry) {
                inner.map.as_mut().unwrap().delivery(aid, &event);
            }
            let entry = calls::JournalReply::deserialize(&entry).unwrap_or_default();
            if entry.input.as_deref() != Some("reply") || entry.clock_ms.is_none_or(|c| c == 0.0) || tail.mode != Some(Recording::Journal) {
                continue;
            }
            tail.seq += 1;
            let tok = inner.shared.get(aid).and_then(|s| s.tokenizer.clone());
            let record = calls::journal_record(aid, tail.seq, entry, tok.as_deref(),
                &journal, line);
            inner.shared.entry(aid.to_string()).or_default().files.insert(tail.seq, Source::Journal(at_offset, line));
            Self::add(&mut inner, tail, aid, &record);
            read += 1;
        }
        tail.journal = (offset, line, rest);
        read
    }

    /// ``_trace``: new records of an agent's tool trace: a tool that answers after its call
    /// is on the map is placed then, at its start.
    fn trace(&self, tailer: &mut Tailer, aid: &str) -> usize {
        let tail = tailer.tails.get_mut(aid).unwrap();
        let path = self.root.join(format!("{}/trace.jsonl", tail.row.dir()));
        let Some(data) = Self::read_from(&path, tail.trace_offset) else { return 0 };
        let mut inner = self.inner();
        let inner = &mut *inner;
        tail.trace_offset += data.len() as u64;
        let shared = inner.shared.entry(aid.to_string()).or_default();
        let added = shared.trace.feed(&data);
        let admitted = std::mem::take(&mut shared.trace.admitted);
        let clocks = std::mem::take(&mut shared.trace.clocks);
        let firsts: HashMap<String, String> = added.iter().filter_map(|(rid, _)| shared.trace.tools.get(rid)
            .and_then(|v| v.first()).map(|t| (rid.clone(), t.name.clone()))).collect();
        let map = inner.map.as_mut().unwrap();
        for (rid, admission) in admitted {
            if let Some((seq, at)) = tail.unadmitted.shift_remove(&rid) {
                map.admitted(aid, seq, at, admission);
            }
        }
        for (clock_ms, wall_ms) in clocks {
            map.clock(aid, clock_ms, wall_ms);
        }
        for (rid, tool) in &added {
            let Some((seq, at)) = tail.awaiting.get(rid).copied() else { continue };
            map.tool_ran(aid, seq, at + tool.offset_s, &tool.name, &firsts.get(rid).cloned().unwrap_or_default(), tool.seconds);
            let index = map.by[aid].index;
            let live = map.live.as_mut().unwrap();
            let (c, r) = (fm::chunk_of(at - live.t0), at - live.t0);
            live.dirty(index / BLOCK, c, r);
            if seq == tail.seq {
                tail.last_tools.push(tool.name.clone());
            }
        }
        added.len()
    }

    /// ``_mode``: captures when the agent has a capture directory, its journal otherwise.
    fn mode(&self, tailer: &mut Tailer, aid: &str) -> Option<Recording> {
        let tail = tailer.tails.get_mut(aid).unwrap();
        if tail.mode.is_none() || tail.seq == 0 {
            if self.requests(aid).is_dir() {
                tail.mode = Some(Recording::Captures);
            } else if self.root.join(format!("{}/journal.jsonl", tail.row.dir())).exists() {
                tail.mode = Some(Recording::Journal);
            }
        }
        tail.mode
    }

    fn ensure_tails(inner: &mut Inner, tailer: &mut Tailer) {
        let map = inner.map.as_ref().unwrap();
        for (id, p) in &map.by {
            if !tailer.tails.contains_key(id) {
                tailer.tails.insert(id.clone(), Tail { row: p.row.clone(), ..Default::default() });
                inner.shared.entry(id.clone()).or_default();
            }
        }
    }

    // ---------- the volumes ----------

    /// The rest of a directory after ``after``, page by page.
    fn rest_of(&self, parts: &[String], mut after: String) -> Result<Vec<Entry>> {
        let mut out = vec![];
        loop {
            let listed = self.tree.listing(&[(parts.to_vec(), None)], Some(&after), None)?.remove(0)?;
            let (entries, more) = listed.map_or((vec![], false), |l| (l.entries.unwrap_or_default(), l.more));
            if let Some(last) = entries.last() { after = last.name.clone(); }
            let empty = entries.is_empty();
            out.extend(entries);
            if !more || empty { return Ok(out); }
        }
    }

    /// Volume files new or changed since the last pass.
    fn walk_volumes(&self, tailer: &mut Tailer, full: bool) -> Result<Vec<(String, f64, f64)>> {
        let (mut out, now) = (vec![], now_s());
        let mut dirs: HashMap<String, (i128, Vec<String>)> = HashMap::new();
        let mut asked: HashSet<String> = HashSet::new();
        let mut queue: Vec<String> = if tailer.dirs.contains_key("") {
            let mut k: Vec<String> = tailer.dirs.keys().cloned().collect();
            k.sort();
            k
        } else { vec![String::new()] };
        while !queue.is_empty() {
            asked.extend(queue.iter().cloned());
            let batch: Vec<(Vec<String>, Option<i64>)> = queue.iter().map(|rel| {
                let known = tailer.dirs.get(rel);
                let mtime = match known { Some(k) if !full && now - k.0 as f64 / 1e9 >= 2.0 => Some(k.0 as i64), _ => None };
                let mut parts = vec!["volumes".to_string()];
                if !rel.is_empty() { parts.extend(rel.split('/').map(String::from)); }
                (parts, mtime)
            }).collect();
            let results = self.tree.listing(&batch, None, None)?;
            let mut found = vec![];
            for (((parts, _), rel), result) in batch.iter().zip(&queue).zip(results) {
                let Ok(result) = result else { continue };
                let mut entries = result.as_ref().and_then(|r| r.entries.clone());
                if let (Some(list), Some(r)) = (&entries, &result) {
                    if let Some(last) = list.last().filter(|_| r.more) {
                        match self.rest_of(parts, last.name.clone()) {
                            Ok(rest) => { let mut l = list.clone(); l.extend(rest); entries = Some(l); }
                            Err(_) => continue,
                        }
                    }
                }
                let subdirs = match entries {
                    None => tailer.dirs.get(rel).map(|d| d.1.clone()).unwrap_or_default(),
                    Some(list) => {
                        let mut subdirs = vec![];
                        for e in list {
                            let name = e.name.clone();
                            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                            if e.mode.is_none() { continue; }
                            let fmt = e.file_type();
                            if rel.is_empty() && !(fmt == libc::S_IFDIR && VOLUME_NAME.is_match(&name)) { continue; }
                            if fmt == libc::S_IFDIR {
                                subdirs.push(child);
                            } else if fmt == libc::S_IFREG {
                                let size = e.size.unwrap_or(0) as f64;
                                let mtime = e.mtime_ns.unwrap_or(0) as f64 / 1e9;
                                let key = format!("volumes/{child}");
                                let changed = tailer.files.get(&key).is_none_or(|old| old.1 != mtime || old.0 != size);
                                if changed {
                                    tailer.files.insert(key.clone(), (size, mtime));
                                    out.push((key, size, mtime));
                                }
                            }
                        }
                        subdirs
                    }
                };
                let mtime_ns = result.map_or(0, |r| i128::from(r.mtime_ns));
                found.extend(subdirs.iter().filter(|d| !asked.contains(*d) && d.matches('/').count() <= VOLUME_DEPTH).cloned());
                dirs.insert(rel.clone(), (mtime_ns, subdirs));
            }
            let set: BTreeSet<String> = found.into_iter().collect();
            queue = set.into_iter().collect();
        }
        tailer.dirs = dirs;
        Ok(out)
    }

    /// Read newly appended bytes of the fleet outbox (without holding `self.lock`).
    fn read_outbox(&self, tailer: &mut Tailer) -> Option<Vec<u8>> {
        let path = self.root.join(crate::viewer::metrics::LOG);
        let info = std::fs::symlink_metadata(&path).ok()?;
        if !info.file_type().is_file() { return None; }
        let state = &mut tailer.outbox;
        if Some(info.ino()) != state.2 || info.len() < state.0 {
            *state = (0, vec![], Some(info.ino()));
        }
        if info.len() == state.0 { return None; }
        let data = (|| -> std::io::Result<Vec<u8>> {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path)?;
            f.seek(SeekFrom::Start(state.0))?;
            let mut d = vec![];
            f.take(info.len() - state.0).read_to_end(&mut d)?;
            Ok(d)
        })();
        let Ok(data) = data else { return None };
        state.0 += data.len() as u64;
        Some(data)
    }

    /// Apply new metric bytes of the fleet outbox under `self.lock`.
    fn apply_outbox(inner: &mut Inner, tailer: &mut Tailer, data: Vec<u8>) -> usize {
        let mut buf = std::mem::take(&mut tailer.outbox.1);
        buf.extend_from_slice(&data);
        let mut lines: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
        tailer.outbox.1 = lines.pop().unwrap_or(&[]).to_vec();
        let mut added = 0;
        for raw in lines {
            let before = inner.store.len();
            inner.store.add_entry(raw);
            for (t, aid, label) in inner.store.markers(before) {
                inner.map.as_mut().unwrap().metric(t, aid, label);
                added += 1;
            }
        }
        added
    }

    /// Read ``agents/observed.json`` when its mtime changed (without holding `self.lock`).
    fn read_observed(&self, tailer: &mut Tailer) -> Option<(f64, HashMap<String, char>)> {
        /// ``agents/observed.json``: when the harness last looked, and each agent's state then.
        #[derive(Deserialize, Default)] #[serde(default)] struct Observed { at: Option<f64>, agents: Vec<Agent> }
        #[derive(Deserialize, Default)] #[serde(default)] struct Agent { id: Option<String>, state: Option<String> }
        let path = self.root.join("agents/observed.json");
        let m = std::fs::metadata(&path).ok()?;
        let mtime = m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9;
        if Some(mtime) == tailer.observed_at {
            return None;
        }
        let data: Observed = read_json(&path).unwrap_or_default();
        tailer.observed_at = Some(mtime);
        Some((
            data.at.filter(|a| *a != 0.0).unwrap_or(mtime),
            data.agents.into_iter().filter_map(|a| Some((a.id?, observed_state(a.state.as_deref().unwrap_or_default())))).collect(),
        ))
    }

    // ---------- passes ----------

    /// The first pass, oldest first, a slice at a time.
    fn catch_up_with(&self, tailer: &mut Tailer) -> Result<()> {
        let (rows, prices) = self.agent_rows();
        let mut listings: IndexMap<String, Option<(IndexMap<String, f64>, HashSet<String>)>> = IndexMap::new();
        for row in rows.iter().filter(|r| r.role == Some(Role::Agent)) {
            listings.insert(row.id.clone(), None);
        }
        let mut first = vec![];
        let ids: Vec<String> = listings.keys().cloned().collect();
        let dir_of = |aid: &str| rows.iter().find(|r| r.id == aid).map_or_else(|| format!("agents/{aid}"), Member::dir);
        for aid in &ids {
            let listing = self.listing(aid);
            let requests = listing.as_ref().map(|l| l.0.clone()).unwrap_or_default();
            if !requests.is_empty() {
                let (stem, mtime) = requests.iter().fold(None::<(&String, f64)>, |m, (s, t)| match m { Some((_, mt)) if mt <= *t => m, _ => Some((s, *t)) }).unwrap();
                if let Some(head) = self.head(aid, stem, mtime) { first.push(head.0); }
            } else if let Ok(f) = std::fs::File::open(self.root.join(format!("{}/journal.jsonl", dir_of(aid)))) {
                use std::io::BufRead;
                for raw in std::io::BufReader::new(f).split(b'\n') {
                    let Ok(raw) = raw else { break };
                    let Ok(entry) = codec::record::<calls::JournalReply>(&raw).map(Option::unwrap_or_default) else { continue };
                    if let Some(c) = entry.clock_ms.filter(|c| *c != 0.0) {
                        first.push(c / 1000.0);
                        break;
                    }
                }
            }
            listings.insert(aid.clone(), listing);
        }
        let run_rec = self.run_record();
        let t0 = if first.is_empty() {
            run_rec.created.as_f64().filter(|t| t.is_finite() && *t > 0.0).unwrap_or_else(now_s)
        } else {
            first.iter().copied().fold(f64::INFINITY, f64::min)
        };
        let written = match self.walk_volumes(tailer, true) {
            Ok(w) => w,
            Err(e) => {
                (self.log)(&format!("live volumes: {e}"));
                vec![]
            }
        };
        let mut queue: Vec<(f64, String, String)> = listings.iter().flat_map(|(aid, l)| l.iter()
            .flat_map(move |(requests, _)| requests.iter().map(move |(stem, mtime)| (*mtime, aid.clone(), stem.clone())))).collect();
        queue.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let agents_listed = self.agents_mtime();
        {
            let mut inner = self.inner();
            inner.prices = prices;
            let mut map = MapBuilder::live(&rows, t0, run_rec, written);
            let last = queue.iter().map(|q| q.0).fold(t0, f64::max) - t0;
            let live = map.live.as_mut().unwrap();
            while live.h < last.min(live.now() + 60.0) { live.h *= 2.0; }
            if live.run.phase.as_deref().is_some_and(|p| STOPPED.contains(&p)) && !queue.is_empty() {
                live.frozen = Some(t0 + last + 30.0);
            }
            inner.map = Some(map);
            Self::ensure_tails(&mut inner, tailer);
            tailer.agents_listed = agents_listed;
            inner.progress = Some(Progress { done: 0, total: queue.len(), stage: Some(Stage::Calls) });
            self.publish(&mut inner, tailer, true);
        }
        // the traces first: each call added with its tools and admission wait, as packing does
        for aid in &ids {
            if listings[aid].as_ref().is_some_and(|l| !l.0.is_empty()) && !self.stopped() {
                self.trace(tailer, aid);
            }
        }
        let mut k = 0;
        while k < queue.len() {
            if self.stopped() { return Ok(()); }
            let mut read = vec![];
            while k < queue.len() && read.len() < BATCH {
                let (mtime, aid, stem) = queue[k].clone();
                k += 1;
                let tail = tailer.tails.get_mut(&aid).unwrap();
                tail.mode = Some(Recording::Captures);
                if tail.seen.contains(&stem) { continue; }
                let Some(head) = self.head(&aid, &stem, mtime) else { continue };
                let answered = listings[&aid].as_ref().is_some_and(|l| l.1.contains(&stem));
                let response = if answered { read_json(&self.requests(&aid).join(format!("{stem}.response.json"))) } else { None };
                read.push((aid, stem, head, response, answered));
            }
            let mut i = 0;
            let mut read = read.into_iter().map(Some).collect::<Vec<_>>();
            while i < read.len() {
                let mut inner = self.inner();
                let deadline = mono() + SLICE;
                while i < read.len() && mono() < deadline {
                    let (aid, stem, head, response, answered) = read[i].take().unwrap();
                    i += 1;
                    let tail = tailer.tails.get_mut(&aid).unwrap();
                    tail.seen.insert(stem.clone());
                    tail.last = Some(tail.last.unwrap_or(0.0).max(head.0));
                    if !(answered && self.complete(&mut inner, tail, &aid, &stem, head.0, &head.1, &head.2, response)) {
                        tail.pending.insert(stem, head);
                    }
                }
                if i >= read.len() {
                    if let Some(p) = &mut inner.progress { p.done = k; }
                }
                self.publish(&mut inner, tailer, false);
            }
        }
        let agents: Vec<String> = tailer.tails.keys().cloned().collect();
        {
            let mut inner = self.inner();
            inner.progress = Some(Progress { done: 0, total: agents.len(), stage: Some(Stage::Journals) });
            self.publish(&mut inner, tailer, false);
        }
        let mut published = mono();
        for (i, aid) in agents.iter().enumerate() {
            if self.stopped() { return Ok(()); }
            self.mode(tailer, aid);
            self.journal(tailer, aid);
            if tailer.tails[aid].mode == Some(Recording::Captures) {
                self.trace(tailer, aid);
            }
            let mut inner = self.inner();
            if let Some(p) = &mut inner.progress { p.done = i + 1; }
            if mono() - published >= 0.5 {
                self.publish(&mut inner, tailer, false);
                published = mono();
            }
        }
        let outbox_data = self.read_outbox(tailer);
        let observed = self.read_observed(tailer);
        let phase = self.run_record().phase;
        let n = {
            let mut inner = self.inner();
            {
                let map = inner.map.as_mut().unwrap();
                for (path, size, mtime, _, writer) in std::mem::take(&mut map.written) {
                    map.write(&path, size, mtime, Some(writer.map(|w| w as i64).unwrap_or(-1)));
                }
                map.clear_names();
            }
            let inner = &mut *inner;
            if let Some(data) = outbox_data {
                Self::apply_outbox(inner, tailer, data);
            }
            if let Some(obs) = observed {
                inner.observed = obs;
            }
            Self::apply_phase(inner, tailer, phase);
            tailer.last_full = mono();
            inner.progress = None;
            self.publish(inner, tailer, true);
            inner.map.as_ref().map(|m| m.by.len()).unwrap_or(0)
        };
        (self.log)(&format!("live: caught up on {}: {} captures, {n} agents",
                            self.root.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(), queue.len()));
        Ok(())
    }

    /// Now frozen just after the last activity while the fleet is not running.
    fn apply_phase(inner: &mut Inner, tailer: &Tailer, phase: Option<String>) {
        let live = inner.map.as_mut().unwrap().live.as_mut().unwrap();
        live.run.phase = phase;
        if live.run.phase.as_deref().is_some_and(|p| STOPPED.contains(&p)) {
            let last = tailer.tails.values().filter_map(|t| t.last.filter(|l| *l != 0.0)).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
            live.frozen = Some(last.unwrap_or(live.t0) + 30.0);
        } else {
            live.frozen = None;
        }
    }

    fn agents_mtime(&self) -> Option<i128> {
        // An instance appears in `agents/instances/` (contract 9), or in `agents/` before it.
        ["agents/instances", "agents"].iter().find_map(|d| std::fs::metadata(self.root.join(d)).ok()).map(|m| m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128)
    }

    /// One pass: whatever changed since the last.
    fn step_with(&self, tailer: &mut Tailer) -> Result<()> {
        let (now, now_mono) = (now_s(), mono());
        let full = now_mono - tailer.last_full >= multiplet_config::get().viewer.live_full_scan_s;
        let listed = self.agents_mtime();
        if listed != tailer.agents_listed || full {
            tailer.agents_listed = listed;
            let (rows, prices) = self.agent_rows();
            let mut inner = self.inner();
            inner.prices = prices;
            for row in &rows { inner.map.as_mut().unwrap().add_agent(row); }
            Self::ensure_tails(&mut inner, tailer);
        }
        let agents: Vec<String> = tailer.tails.keys().cloned().collect();
        for aid in &agents {
            let mode = self.mode(tailer, aid);
            if mode == Some(Recording::Captures) {
                self.trace(tailer, aid);
                let Ok(m) = std::fs::metadata(self.requests(aid)) else { continue };
                let mtime = m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128;
                let tail = &tailer.tails[aid];
                if Some(mtime) != tail.listed || full || now - mtime as f64 / 1e9 < 2.0 || !tail.retry.is_empty() {
                    tailer.tails.get_mut(aid).unwrap().listed = Some(mtime);
                    self.captures(tailer, aid);
                }
            }
            if mode.is_some() {
                self.journal(tailer, aid);
            }
        }
        // the calls and messages first: a page waiting for a change is answered before the
        // volumes are walked (through the host service, the longest part of a pass)
        self.publish(&mut self.inner(), tailer, false);
        let written = match self.walk_volumes(tailer, full) {
            Ok(w) => w,
            Err(e) => {
                (self.log)(&format!("live volumes: {e}"));
                vec![]
            }
        };
        let outbox_data = self.read_outbox(tailer);
        let observed = self.read_observed(tailer);
        let phase = full.then(|| self.run_record().phase);
        {
            let mut inner = self.inner();
            let inner = &mut *inner;
            let cleared_error = inner.error.take().is_some();
            for (path, size, mtime) in written {
                inner.map.as_mut().unwrap().write(&path, size, mtime, None);
            }
            if let Some(data) = outbox_data {
                Self::apply_outbox(inner, tailer, data);
            }
            if let Some(obs) = observed {
                inner.observed = obs;
            }
            if let Some(phase) = phase {
                tailer.last_full = now_mono;
                inner.map.as_mut().unwrap().forget_words(now);
                Self::apply_phase(inner, tailer, phase);
            }
            self.publish(inner, tailer, cleared_error);
        }
        self.index_calls(tailer, (multiplet_config::get().viewer.live_index_budget_mib << 20) as i64);
        Ok(())
    }

    /// A new version when anything changed, and the snapshots readers
    /// are answered from (``_view`` every pass, the summary while it is read).
    fn publish(&self, inner: &mut Inner, tailer: &Tailer, force: bool) {
        let Some(map) = inner.map.as_mut() else { return };
        let (tiles, since, reset) = map.live.as_mut().unwrap().take_changes();
        let states = Self::states(inner, tailer, now_s());
        let changed = !tiles.is_empty() || reset || force || states != inner.states || since.is_some() || inner.store.len() != inner.metric_count;
        inner.states = states;
        let version = {
            let mut p = self.published.lock().unwrap();
            if changed {
                inner.metric_count = inner.store.len();
                p.version += 1;
                let v = p.version;
                p.changes.push_back((v, tiles, since, reset));
                while p.changes.len() > CHANGES { p.changes.pop_front(); }
            }
            p.version
        };
        let view = Self::view(inner, tailer);
        let (now, snap, wanted) = { let p = self.published.lock().unwrap(); (mono(), p.summary_snap.clone(), p.summary_wanted) };
        let summary = if now - wanted < SUMMARY_WANTED && match &snap {
            None => true,
            Some(s) => (force && s.0 != version) || (now - s.1 >= SUMMARY_EVERY && (s.0 != version || now - s.1 >= 15.0)),
        } { Some((version, now, Arc::new(Self::summary_raw(inner, version)))) } else { None };
        let mut p = self.published.lock().unwrap();
        p.view = Some(view);
        if summary.is_some() { p.summary_snap = summary; }
        drop(p);
        self.changed.notify_all();
    }

    fn states(inner: &Inner, tailer: &Tailer, now: f64) -> String {
        let (at, observed) = &inner.observed;
        let fresh = !observed.is_empty() && now - at < OBSERVED_FRESH;
        let Some(map) = inner.map.as_ref() else { return String::new() };
        map.by.keys().map(|id| {
            let Some(p) = tailer.tails.get(id) else { return 'i' };
            let done = p.last_done.filter(|d| *d != 0.0);
            if let Some(state) = observed.get(id).filter(|_| fresh) { *state
            } else if p.pending.values().any(|v| now - v.0 < STALE) {
                't'
            } else if done.is_some_and(|d| now - d < 600.0) && p.last_tools.iter().any(|t| WAITING_TOOLS.contains(&t.as_str())) {
                'a'
            } else if done.is_some_and(|d| now - d < 120.0) {
                'w'
            } else {
                'i'
            }
        }).collect()
    }

    /// What ``poll`` answers, as of this pass.
    fn view(inner: &Inner, tailer: &Tailer) -> PollView {
        let now = now_s();
        let m = inner.map.as_ref();
        let (mut inflight, mut last) = (vec![], vec![]);
        if let Some(m) = m {
            let live = m.live.as_ref().unwrap();
            for (i, id) in m.by.keys().enumerate() {
                let Some(p) = tailer.tails.get(id) else { last.push(None); continue };
                for (at, _, _) in p.pending.values() {
                    if now - at < STALE { inflight.push((i, live.rel(*at))); }
                }
                last.push(p.last.filter(|l| *l != 0.0).map(|l| live.rel(l)));
            }
        }
        let live = m.and_then(|m| m.live.as_ref());
        PollView {
            at: now, progress: inner.progress, now: live.map(|l| fm::round_n(l.now(), 2)),
            phase: live.and_then(|l| l.run.phase.clone()), frozen: live.is_some_and(|l| l.frozen.is_some_and(|f| f != 0.0)),
            t0: live.map(|l| l.t0), n: m.map_or(0, |m| m.by.len()), horizon: live.map_or(crate::viewer::live_map::HORIZON, |l| l.h),
            chunks: live.map_or(1, |l| l.chunks()), max_call: live.map(|l| fm::round_n(l.max_call, 2)),
            lines: live.map_or(0, |l| l.line_t.len()), states: inner.states.clone(), inflight, last,
            activity: Activity { calls: m.map_or(0, |m| m.by.values().map(|p| p.ct.len()).sum()), messages: m.map_or(0, |m| m.msgs.len()),
            writes: live.map_or(0, |l| l.writes), metrics: inner.store.len() },
            observed: !inner.observed.1.is_empty() && now - inner.observed.0 < OBSERVED_FRESH, error: inner.error.clone(),
        }
    }

    /// What changed after version ``since``, waiting up to ``wait``
    /// seconds for a change; never waits for the map's lock.
    pub(super) fn poll(&self, since: i128, wait: f64) -> impl Serialize {
        self.mark_read();
        let deadline = mono() + wait.clamp(0.0, 25.0);
        let mut p = self.published.lock().unwrap();
        while p.version <= since && !self.stopped() {
            let left = deadline - mono();
            if left <= 0.0 { break; }
            p = self.changed.wait_timeout(p, std::time::Duration::from_secs_f64(left)).unwrap().0;
        }
        let (version, view) = (p.version, p.view.clone());
        let newer: Vec<_> = p.changes.iter().filter(|c| c.0 > since).cloned().collect();
        let oldest = p.changes.front().map(|c| c.0).unwrap_or(version + 1);
        drop(p);
        let mut view = view.unwrap_or_else(|| {
            let inner = self.inner();
            PollView { progress: Some(inner.progress.unwrap_or_default()), horizon: crate::viewer::live_map::HORIZON,
                chunks: 1, error: inner.error.clone(), ..Default::default() }
        });
        let reset = since < oldest - 1 || newer.iter().any(|c| c.3) || since > version;
        let tiles: BTreeSet<(usize, usize)> = newer.iter().flat_map(|c| c.1.iter().copied()).collect();
        let from = newer.iter().filter_map(|c| c.2).reduce(f64::min).map(|f| fm::round_n(f, 2));
        if view.t0.is_some_and(f64::is_finite) && !view.frozen {
            view.now = Some(fm::round_n(view.now.filter(|n| n.is_finite()).unwrap_or(0.0) + (now_s() - view.at).max(0.0), 2));
        }
        #[derive(Serialize)]
        struct Dirty { tiles: Option<BTreeSet<(usize, usize)>>, from: Option<f64> }
        #[derive(Serialize)]
        struct Poll { version: i128, reset: bool, #[serde(flatten)] view: PollView, dirty: Dirty }
        Poll { version, reset, view, dirty: Dirty { tiles: (tiles.len() <= MAX_TILES_DIRTY).then_some(tiles), from } }
    }

    fn summary_raw(inner: &mut Inner, version: i128) -> Vec<u8> {
        #[derive(Serialize, Default)]
        struct Live<'a> { version: i128, states: &'a str, catching_up: Option<Progress> }
        let live = Live { version, states: &inner.states, catching_up: inner.progress };
        let counts = inner.store.counts();
        let mut bytes = Vec::new();
        if let Some(map) = inner.map.as_mut() {
            if map.write_live_summary(&mut serde_json::Serializer::new(&mut bytes), &Json::Null, Some(&live), Some(&counts)).is_err() {
                return b"null".to_vec();
            }
        }
        bytes
    }

    fn try_inner(&self, seconds: f64) -> Option<MutexGuard<'_, Inner>> {
        let deadline = mono() + seconds;
        loop {
            match self.lock.try_lock() {
                Ok(g) => return Some(g),
                Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if mono() >= deadline { return None; }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
    }

    /// The tailing thread's latest summary snapshot; NotReady when
    /// there is none yet after ``wait`` seconds.
    pub fn summary_bytes(&self, wait: f64) -> Result<Arc<Vec<u8>>> {
        self.mark_read();
        let mut snap = {
            let mut p = self.published.lock().unwrap();
            p.summary_wanted = mono();
            p.summary_snap.clone()
        };
        let version = || self.published.lock().unwrap().version;
        if !self.thread_alive() {
            let mut inner = self.inner();
            if inner.map.is_none() { return Err(not_ready("the run is not open")); }
            let v = version();
            return Ok(Arc::new(Self::summary_raw(&mut inner, v)));
        }
        let build_here = |seconds: f64, snap: &mut Option<(i128, f64, Arc<Vec<u8>>)>| {
            if snap.is_none() && self.has_map_quick() {
                if let Some(mut inner) = self.try_inner(seconds) {
                    if inner.map.is_some() {
                        let v = version();
                        let made = (v, mono(), Arc::new(Self::summary_raw(&mut inner, v)));
                        let mut p = self.published.lock().unwrap();
                        if p.summary_snap.is_none() { p.summary_snap = Some(made.clone()); }
                        *snap = Some(made);
                    }
                }
            }
        };
        build_here(wait.min(0.25), &mut snap);
        if snap.is_none() {
            let deadline = mono() + wait;
            let mut p = self.published.lock().unwrap();
            while p.summary_snap.is_none() && !self.stopped() {
                let left = deadline - mono();
                if left <= 0.0 { break; }
                p = self.changed.wait_timeout(p, std::time::Duration::from_secs_f64(left)).unwrap().0;
            }
            snap = p.summary_snap.clone();
        }
        build_here((wait / 3.0).max(0.1), &mut snap);
        match snap {
            Some(s) => Ok(s.2),
            None => {
                let total = self.try_inner(0.05).and_then(|i| i.progress.map(|p| p.total)).unwrap_or(0);
                let agents = if total > 0 { format!(" ({total} captures)") } else { String::new() };
                Err(not_ready(format!("the live run is still opening{agents}; retry in a few seconds")))
            }
        }
    }

    fn has_map_quick(&self) -> bool {
        self.try_inner(0.0).map(|i| i.map.is_some()).unwrap_or(true)
    }

    /// Decoded calls of an agent, read
    /// from its captures now.
    pub(super) fn transcript(&self, agent: &str, t0: Option<f64>, t1: Option<f64>, seq0: Option<i128>, seq1: Option<i128>, limit: usize) -> Result<Vec<calls::CallRecord>> {
        let (seqs, files, tokenizer, prices, journal) = {
            let inner = self.inner();
            let map = inner.map.as_ref().ok_or_else(|| not_ready("the live run is still opening; retry in a few seconds"))?;
            let p = map.by.get(agent).ok_or_else(|| Error::not_found(format!("'{agent}'")))?;
            let shared = inner.shared.get(agent);
            let files = shared.map(|s| &s.files);
            let base = map.live.as_ref().unwrap().t0;
            let mut seqs: Vec<i128>;
            if let Some(t0) = t0 {
                let lo = p.ct.partition_point(|x| *x < base + t0);
                let hi = match t1 { Some(t1) => p.ct.partition_point(|x| *x < base + t1), None => p.ct.len() };
                seqs = p.cs[lo..hi.max(lo)].to_vec();
                seqs.sort();
                seqs.truncate(limit);
                let bound = seqs.last().copied().unwrap_or(1 << 62);
                if let Some(next) = p.cs.iter().copied().filter(|s| *s > bound).min() { seqs.push(next); }
            } else {
                let lo = seq0.unwrap_or(1);
                let hi = seq1.unwrap_or(lo + 100).min(lo + limit as i128 - 1);
                seqs = (lo..=hi).filter(|s| files.is_some_and(|f| f.contains_key(s))).collect();
            }
            let mut wanted: HashMap<i128, Source> = HashMap::new();
            for s in seqs.iter().flat_map(|s| [*s, s - 1]) {
                if let Some(src) = files.and_then(|f| f.get(&s)) { wanted.insert(s, src.clone()); }
            }
            let row = map.by.get(agent).map_or_else(|| Member { id: agent.to_owned(), ..Default::default() }, |p| p.row.clone());
            let journal = format!("{}/journal.jsonl", row.dir());
            (seqs, wanted, shared.and_then(|s| s.tokenizer.clone()), Self::prices_of(&inner, &row), journal)
        };
        let attach = |record: &mut calls::CallRecord| {
            let inner = self.inner();
            if let Some(shared) = inner.shared.get(agent) { shared.trace.attach(record); }
        };
        let mut out = vec![];
        let directory = self.requests(agent);
        let folder = run_layout::captures_rel(&self.root, agent);
        let counted = |n: u64| { self.transcript_read.fetch_add(n, Ordering::Relaxed); };
        // the last capture scanned here, for the call after it
        let mut chain: Option<(String, capture_index::Scan, Vec<u8>)> = None;
        for seq in seqs {
            let Some(source) = files.get(&seq) else { continue };
            let cached = {
                let mut r = self.records.lock().unwrap();
                let key = (agent.to_string(), seq);
                let hit = r.get(&key).cloned();
                if hit.is_some() { if let Some(i) = r.get_index_of(&key) { let last = r.len() - 1; r.move_index(i, last); } }
                hit
            };
            if let Some(mut cached) = cached {
                attach(&mut cached);
                out.push(cached);
                continue;
            }
            match source {
                Source::Journal(offset, line) => {
                    let entry = (|| -> Option<calls::JournalReply> {
                        let mut f = std::fs::File::open(self.root.join(&journal)).ok()?;
                        f.seek(SeekFrom::Start(*offset)).ok()?;
                        let mut raw = vec![];
                        use std::io::BufRead;
                        std::io::BufReader::new(f).read_until(b'\n', &mut raw).ok()?;
                        counted(raw.len() as u64);
                        codec::record::<calls::JournalReply>(&raw).ok().map(Option::unwrap_or_default)
                    })();
                    let Some(entry) = entry else { continue };
                    out.push(calls::journal_record(agent, seq, entry, tokenizer.as_deref(),
                        &journal, *line));
                }
                Source::Capture(stem) => {
                    let response = Self::read_counted::<calls::Response>(&directory.join(format!("{stem}.response.json")), &counted);
                    let done = response.as_ref().and_then(|r| r.at);
                    let answered = response.is_some();
                    let before = match files.get(&(seq - 1)) { Some(Source::Capture(b)) => Some(b.as_str()), _ => None };
                    let (request, prompt) = match self.indexed_prompt(agent, &directory, stem, before, &mut chain, &counted) {
                        Some(found) => found,
                        None => {
                            // read whole, as a capture the index cannot read exactly
                            chain = None;
                            let read = |stem: &str| Self::read_counted::<calls::Request>(&directory.join(format!("{stem}.request.json")), &counted).unwrap_or_default();
                            let (request, previous) = (read(stem), before.map(read).unwrap_or_default());
                            let prompt = calls::prompt_delta(calls::request_messages(&previous), calls::request_messages(&request));
                            (request, prompt)
                        }
                    };
                    let source = json!({"request": format!("{}/{stem}.request.json", folder),
                        "response": answered.then(|| format!("{folder}/{stem}.response.json"))});
                    let mut record = calls::capture_record(agent, seq, request, response, prompt, source, prices.as_ref(), None);
                    if record.seconds.is_none() {
                        if let (Some(done), Some(at)) = (done, record.at.as_ref().and_then(Number::as_f64)) {
                            record.seconds = Number::from_f64((done - at).max(0.0));
                        }
                    }
                    attach(&mut record);
                    out.push(record.clone());
                    if answered {
                        let mut r = self.records.lock().unwrap();
                        r.insert((agent.to_string(), seq), record);
                        while r.len() > 2000 { r.shift_remove_index(0); }
                    }
                }
            }
        }
        Ok(out)
    }

    /// A capture's JSON (``read_json``), its bytes counted.
    fn read_counted<T: serde::de::DeserializeOwned + Default>(path: &Path, counted: &dyn Fn(u64)) -> Option<T> {
        let data = std::fs::read(path).ok()?;
        counted(data.len() as u64);
        Some(codec::record(&data).ok()?.unwrap_or_default())
    }

    /// How many captured calls are indexed.
    pub fn indexed_calls(&self) -> usize {
        self.index.lock().unwrap().len()
    }

    /// Bytes the transcript has read from the run folder.
    pub fn transcript_bytes(&self) -> u64 {
        self.transcript_read.load(Ordering::Relaxed)
    }

    /// Whether ``entry`` still describes the capture ``stem`` after ``before``.
    fn current(directory: &Path, stem: &str, before: Option<&str>, entry: &Indexed) -> bool {
        let request = |s: &str| directory.join(format!("{s}.request.json"));
        capture_index::stamp(&request(stem)) == Some((entry.size, entry.mtime))
            && match (&entry.prev, before) {
                (None, None) => true,
                (Some((p, at)), Some(b)) => p == b && capture_index::stamp(&request(b)) == *at,
                _ => false,
            }
    }

    /// The index of capture ``stem`` (the call after ``before``), made from scans: its own and
    /// the call before's (``chain`` when it holds it). None: only the full parse reads it.
    fn index_one(directory: &Path, before: Option<&str>, cur: &capture_index::Scan, cur_bytes: &[u8],
                 chain: Option<(&str, &capture_index::Scan, Option<&[u8]>)>, counted: &dyn Fn(u64)) -> Option<Indexed> {
        let (from, prev) = match before {
            None => (0, None),
            Some(b) => {
                let path = directory.join(format!("{b}.request.json"));
                let read;
                let (scan, bytes) = match chain.filter(|c| c.0 == b) {
                    Some((_, scan, bytes)) => (scan, bytes),
                    None => match capture_index::read_scan(&path, counted) {
                        Ok(None) => return Some(Self::index_entry(cur, 0, Some((b.to_string(), None)))),
                        Err(()) => return None,
                        Ok(Some(found)) => { read = found; (&read.0, Some(&read.1[..])) }
                    },
                };
                (capture_index::common(scan, bytes, &path, cur, cur_bytes, counted)?, Some((b.to_string(), Some((scan.size, scan.mtime)))))
            }
        };
        Some(Self::index_entry(cur, from, prev))
    }

    fn index_entry(cur: &capture_index::Scan, from: usize, prev: Option<(String, Option<(u64, i128)>)>) -> Indexed {
        Indexed { size: cur.size, mtime: cur.mtime, prev, from, total: cur.elements.len(), delta: cur.elements[from..].to_vec(), light: cur.light.clone() }
    }

    /// ``(request, prompt)`` of a captured call as the transcript shows it, read through the
    /// index (only the call's new messages), indexing it first if needed. None: read it whole.
    fn indexed_prompt(&self, agent: &str, directory: &Path, stem: &str, before: Option<&str>,
                      chain: &mut Option<(String, capture_index::Scan, Vec<u8>)>, counted: &dyn Fn(u64)) -> Option<(calls::Request, calls::RecordedPrompt)> {
        let key = (agent.to_string(), stem.to_string());
        let found = self.index.lock().unwrap().get(&key).cloned();
        let path = directory.join(format!("{stem}.request.json"));
        if let Some(entry) = found.filter(|e| Self::current(directory, stem, before, e)) {
            if let Some(messages) = capture_index::delta(&path, &entry, counted) {
                *chain = None;
                return Some((entry.light.clone(), calls::RecordedPrompt::Delta { from: entry.from, total: entry.total, messages }));
            }
        }
        let (scan, bytes) = capture_index::read_scan(&path, counted).ok()??;
        let link = chain.as_ref().map(|(s, scan, bytes)| (s.as_str(), scan, Some(&bytes[..])));
        let entry = Self::index_one(directory, before, &scan, &bytes, link, counted)?;
        let messages = entry.delta.iter().map(|(a, b)| codec::load_bytes(&bytes[*a as usize..*b as usize]).ok()).collect::<Option<Vec<_>>>()?;
        let answer = (entry.light.clone(), calls::RecordedPrompt::Delta { from: entry.from, total: entry.total, messages });
        self.index.lock().unwrap().insert(key, Arc::new(entry));
        *chain = Some((stem.to_string(), scan, bytes));
        Some(answer)
    }

    /// Captured calls indexed in the background, oldest first, until
    /// ``budget`` bytes were read; each is read once (a new call as it lands).
    fn index_calls(&self, tailer: &mut Tailer, mut budget: i64) {
        let agents: Vec<String> = tailer.tails.iter().filter(|(_, t)| t.mode == Some(Recording::Captures)).map(|(a, _)| a.clone()).collect();
        let quiet = |_: u64| {};
        for aid in agents {
            let directory = self.requests(&aid);
            loop {
                if budget <= 0 || self.stopped() { return; }
                let next = tailer.indexing.get(&aid).map_or(1, |s| s.0);
                let batch: Vec<(i128, Option<String>, Option<String>)> = {
                    let inner = self.inner();
                    let Some(files) = inner.shared.get(&aid).map(|s| &s.files) else { break };
                    let stem = |s: i128| match files.get(&s) { Some(Source::Capture(x)) => Some(x.clone()), _ => None };
                    (next..next + 64).take_while(|s| files.contains_key(s)).map(|s| (s, stem(s), stem(s - 1))).collect()
                };
                if batch.is_empty() { break; }
                for (seq, stem, before) in batch {
                    let state = tailer.indexing.entry(aid.clone()).or_insert((1, None));
                    let chain = std::mem::take(&mut state.1);
                    state.0 = seq + 1;
                    let Some(stem) = stem else { continue };
                    let key = (aid.clone(), stem.clone());
                    let known = self.index.lock().unwrap().get(&key).cloned();
                    if known.is_some_and(|e| Self::current(&directory, &stem, before.as_deref(), &e)) { continue; }
                    let Ok(Some((scan, bytes))) = capture_index::read_scan(&directory.join(format!("{stem}.request.json")), &quiet) else { continue };
                    budget -= bytes.len() as i64;
                    let link = chain.as_ref().map(|(s, scan)| (s.as_str(), scan, None));
                    if let Some(entry) = Self::index_one(&directory, before.as_deref(), &scan, &bytes, link, &quiet) {
                        self.index.lock().unwrap().insert(key, Arc::new(entry));
                        tailer.indexing.get_mut(&aid).unwrap().1 = Some((stem, scan));
                    }
                }
            }
        }
    }


    /// Calls whose actions mention ``q`` (the labels).
    pub(super) fn search_calls(&self, q: &str, agent: Option<&str>, limit: usize) -> Vec<super::CallHit> {
        let needle = q.to_lowercase();
        let mut out = vec![];
        let inner = self.inner();
        let Some(map) = inner.map.as_ref() else { return out };
        for (id, p) in &map.by {
            if agent.is_some_and(|x| !x.is_empty() && x != id) { continue; }
            for ((t, s), label) in p.et.iter().zip(&p.es).zip(&p.labels) {
                if *s >= 0 && label.to_lowercase().contains(&needle) {
                    out.push(super::CallHit { agent: id.as_str().into(), seq: (*s).into(), at: (*t).into(), snippet: label.clone() });
                    if out.len() >= limit { return out; }
                }
            }
        }
        out
    }

    pub(super) fn search_files(&self, q: &str, prefix: &str, limit: usize, max_files: usize, max_bytes: usize) -> Vec<super::FileHit> {
        let needle = q.to_lowercase();
        let (mut out, mut scanned) = (vec![], 0);
        let files: Vec<(String, f64)> = {
            let inner = self.inner();
            inner.map.as_ref().and_then(|m| m.live.as_ref()).map(|l| l.volume_files.iter().map(|(p, f)| (p.clone(), f.0)).collect()).unwrap_or_default()
        };
        let prefix = prefix.trim_matches('/');
        for (path, size) in files {
            if !prefix.is_empty() && !path.starts_with(prefix) { continue; }
            if size > max_bytes as f64 { continue; }
            scanned += 1;
            if scanned > max_files { break; }
            let Ok(data) = self.read(&path, Some(max_bytes)) else { continue };
            if data[..data.len().min(8192)].contains(&0) { continue; }
            for (n, line) in String::from_utf8_lossy(&data).split('\n').enumerate() {
                if line.to_lowercase().contains(&needle) {
                    out.push(super::FileHit { path: path.clone(), line: n + 1, text: line.chars().take(400).collect() });
                    if out.len() >= limit { return out; }
                }
            }
        }
        out
    }

    // ---------- files (read-only, inside the run folder) ----------

    /// ``(rel, parts)`` of a path the view may serve.
    pub fn safe(path: &str) -> Result<(String, Vec<String>)> {
        let path = path.trim().trim_matches('/');
        let parts: Vec<String> = path.split('/').filter(|p| !p.is_empty() && *p != ".").map(str::to_string).collect();
        let rel = parts.join("/");
        if parts.iter().any(|p| p == "..") || multiplet_archive::runfolder::hidden(&rel)
            || (parts.len() == 3 && parts[0] == "vms" && DISK_FILES.contains(&parts[2].as_str())) {
            return Err(live_error(format!("not served: {}", if path.is_empty() { "/" } else { path })));
        }
        Ok((rel, parts))
    }

    fn entry_of(path: String, name: String, mode: u32, size: Option<i64>, mtime_ns: Option<i64>, target: Option<String>) -> FileEntry {
        let kind = match mode & libc::S_IFMT {
            libc::S_IFDIR => FileKind::Dir { size: (), files: () },
            libc::S_IFLNK => FileKind::Symlink { size: 0, target },
            libc::S_IFREG => FileKind::File { size },
            _ => FileKind::Special { size },
        };
        FileEntry { path, name, kind, mtime: mtime_ns.map(|n| n as f64 / 1e9) }
    }

    /// A path of the run folder, reached through ``tree`` (never a symlink).
    pub(super) fn entry(&self, path: &str) -> Result<FileEntry> {
        let (rel, mut parts) = Self::safe(path)?;
        let info = self.tree.stat(&parts)
            .map_err(|_| live_error(format!("no such path in the run folder: {}", if rel.is_empty() { "/" } else { &rel })))?;
        Ok(Self::entry_of(rel, parts.pop().unwrap_or_default(), info.mode, Some(info.size), Some(info.mtime_ns), info.target))
    }

    pub(super) fn children(&self, path: &str, limit: usize) -> Result<Vec<FileEntry>> {
        let (rel, parts) = Self::safe(path)?;
        let result = self.tree.listing(&[(parts.clone(), None)], None, Some(limit))
            .and_then(|mut r| r.remove(0))
            .map_err(|_| live_error(format!("not a directory in the run folder: {rel}")))?;
        let mut out = vec![];
        for e in result.and_then(|r| r.entries).unwrap_or_default() {
            let child = if rel.is_empty() { e.name.clone() } else { format!("{rel}/{}", e.name) };
            let Some(mode) = e.mode else { continue };
            if Self::safe(&child).is_err() { continue; }
            let target = if mode & libc::S_IFMT == libc::S_IFLNK {
                let mut p = parts.clone();
                p.push(e.name.clone());
                match self.tree.stat(&p) { Ok(i) => i.target, Err(_) => continue }
            } else { None };
            out.push(Self::entry_of(child, e.name, mode, e.size, e.mtime_ns, target));
        }
        Ok(out)
    }

    fn open(&self, path: &str) -> Result<std::fs::File> {
        let (rel, parts) = Self::safe(path)?;
        if parts.is_empty() { return Err(live_error("/ is not a regular file")); }
        let fd = self.tree.open_file(&parts).map_err(|e| if e.not_regular_kind().is_some() {
            live_error(format!("{rel} is not a regular file"))
        } else {
            live_error(format!("{rel} is not a regular file in the run folder"))
        })?;
        let owned = fd.try_clone().map_err(|e| Error::os(&e, None))?;
        Ok(std::fs::File::from(owned))
    }

    pub(super) fn read(&self, path: &str, limit: Option<usize>) -> Result<Vec<u8>> {
        let file = self.open(path)?;
        let limit = match limit {
            Some(n) => n as u64,
            None => file.metadata().map_err(|e| Error::os(&e, None))?.len(),
        };
        let mut bytes = Vec::new();
        file.take(limit).read_to_end(&mut bytes).map_err(|e| Error::os(&e, None))?;
        Ok(bytes)
    }

    // ---------- metrics ----------

    pub(super) fn t0(inner: &Inner) -> f64 {
        inner.map.as_ref().and_then(|m| m.live.as_ref()).map(|l| l.t0).unwrap_or(0.0)
    }

}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use super::*;

    #[test]
    fn live_map_reads_direct_messages_between_agents_without_vms() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for (id, props) in [("a0", r#"{"home_vm":null}"#), ("a1", r#"{"home_vm":null}"#), ("registry", "{}")] {
            let dir = root.join("agents").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("agent.json"), format!(r#"{{"id":"{id}","props":{props}}}"#)).unwrap();
        }
        let journal = root.join("agents/a1/journal.jsonl");
        std::fs::write(&journal, concat!(
            r#"{"input":"event","name":"message","payload":{"from":"a0","text":"first greeting"},"clock_ms":1001000}"#,
            "\n",
        )).unwrap();
        let run = LiveRun::new(root, vec![], None, None, None).unwrap();
        run.catch_up().unwrap();
        let mut append = std::fs::OpenOptions::new().append(true).open(journal).unwrap();
        writeln!(append, "{}", r#"{"input":"batch","inputs":[{"input":"result","task":1,"outcome":{"Ok":null},"clock_ms":1002000},{"input":"event","name":"message","payload":{"from":"a0","text":"second greeting"},"clock_ms":1002000}]}"#).unwrap();
        run.step().unwrap();
        run.step().unwrap();
        let inner = run.inner();
        let map = inner.map.as_ref().unwrap();
        assert_eq!(map.by.len(), 2);
        let params = [("limit","10"), ("scope","direct"), ("from","a0"), ("to","a1"), ("q","greeting")]
            .into_iter().map(|(k,v)| (k.to_owned(),v.to_owned())).collect();
        let query = crate::viewer::fleetmap::MessageQuery::read(&params).unwrap();
        let messages = map.live_messages(&query).unwrap();
        let parsed: serde_json::Value = serde_json::to_value(&messages).unwrap();
        assert_eq!(parsed["total"], 2);
        assert_eq!(parsed["rows"][0][3], "first greeting");
        assert_eq!(parsed["rows"][1][3], "second greeting");
        let lines = map.live_lines_bytes(0);
        assert_eq!(&lines[..8], b"MPL1\x02\0\0\0");
    }

    #[test]
    fn live_map_reads_a_contract9_run() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::archive_analysis::tests::contract9_run(temp.path());
        let run = LiveRun::new(&root, vec![], None, None, None).unwrap();
        run.catch_up().unwrap();
        {
            let inner = run.inner();
            let map = inner.map.as_ref().unwrap();
            let ids: Vec<_> = map.by.keys().collect();
            assert_eq!(ids, ["alice", "team.b_1"]);
            assert!(map.by[0].row.dir().starts_with("agents/instances/"));
        }
        let calls = run.transcript("team.b_1", None, None, Some(1), None, 10).unwrap();
        assert_eq!(calls.len(), 1);
        let record = serde_json::to_value(&calls[0]).unwrap();
        let request = record["source"]["request"].as_str().unwrap();
        assert!(request.starts_with("requests/i-team.b_5f1/"), "{request}");
    }

    #[test]
    fn walk_volumes_error_degrades_gracefully_and_step_clears_error() {
        struct FailingVolumesTree {
            inner: multiplet_kernel::filetree::LocalTree,
        }
        impl FileTree for FailingVolumesTree {
            fn stat(&self, parts: &[String]) -> Result<multiplet_kernel::filetree::Stat> {
                self.inner.stat(parts)
            }
            fn listing(
                &self,
                dirs: &[(Vec<String>, Option<i64>)],
                after: Option<&str>,
                limit: Option<usize>,
            ) -> Result<Vec<Result<Option<multiplet_kernel::filetree::Listing>>>> {
                if dirs.iter().any(|(p, _)| p.first().map(String::as_str) == Some("volumes")) {
                    return Err(Error::other("simulated volume listing failure"));
                }
                self.inner.listing(dirs, after, limit)
            }
            fn open(&self, paths: &[Vec<String>]) -> Result<Vec<Result<Arc<std::os::fd::OwnedFd>>>> {
                self.inner.open(paths)
            }
            fn open_file(&self, parts: &[String]) -> Result<Arc<std::os::fd::OwnedFd>> {
                self.inner.open_file(parts)
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("agents/a0")).unwrap();
        std::fs::write(root.join("agents/a0/agent.json"), r#"{"id":"a0","props":{"home_vm":null}}"#).unwrap();
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let logs_cb = Arc::clone(&logs);
        let tree = Box::new(FailingVolumesTree {
            inner: multiplet_kernel::filetree::LocalTree { root: root.to_path_buf() },
        });
        let run = LiveRun::new(
            root,
            vec![],
            Some(Box::new(move |m: &str| logs_cb.lock().unwrap().push(m.to_owned()))),
            None,
            Some(tree),
        )
        .unwrap();

        run.catch_up().unwrap();
        assert!(run.has_map());
        assert!(logs.lock().unwrap().iter().any(|m| m.contains("live volumes:")));

        // Simulate a prior error, then verify a successful step clears it even with volume errors.
        run.inner().error = Some("transient failure".into());
        run.step().unwrap();
        assert!(run.inner().error.is_none());
    }
}
