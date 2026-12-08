//! The run viewer on the node: one run version, its
//! fleet map and an archive per request, and ``respond``, the viewer API. An answer that
//! would show an internal address is refused, never cleaned (``guarded``).
pub mod calls;
pub mod fleetmap;
pub mod mapbuilder;
pub mod live_map;
pub mod tokenizer;
pub mod capture_index;
pub mod live_run;
pub mod metrics;

pub type OnExposure = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;
pub type ResponseGuard = Arc<dyn Fn(&[u8], &str) -> Result<()> + Send + Sync>;
pub type Query = std::collections::BTreeMap<String, String>;

use multiplet_kernel::{Error, Kind, Result};
use crate::json::Json;
use crate::spec_error;
use multiplet_archive::reader::{Archive, CallWindow};
use multiplet_spec::datasets::{self, OpenBlob};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const PREVIEW_LIMIT: i64 = 2 << 20; // part of the viewer API's answer (a file's preview), also in the CLI's local viewer
pub const SEARCH_LIMIT: usize = 300; // part of the viewer API's answer (search results), also in the CLI's local viewer
pub const MAX_TILES: usize = 256;
pub const MAX_CALLS: i64 = 400;
pub const MAX_MESSAGES: i128 = 2000;
pub const BRIEF: usize = 2000;
pub const OPEN_WAIT: f64 = 3.0;
pub const RETRY_AFTER: u64 = 3;
pub const MAX_WAIT: f64 = 25.0;
pub const MAX_WAITING: usize = 32;
/// Live polls that may wait for a change at once; the rest are answered at once.
static WAITING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const FILE_POLICY: &str = "sandbox; default-src 'none'; img-src 'self'";

/// ``Reply``: status, body, content type, headers, and whether the body is gzip already.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub compressed: bool,
}

fn archive_error(message: String) -> Error {
    Error::new(Kind::Corrupt, message)
}

/// Encode a JSON response body compactly without escaping non-ASCII characters.
fn json(value: &impl Serialize, status: u16) -> Result<Reply> {
    let body = serde_json::to_vec(value).map_err(|e| archive_error(e.to_string()))?;
    Ok(Reply { status, body, content_type: "application/json".into(), headers: vec![], compressed: false })
}

fn gzip(bytes: &[u8], level: u32) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut stream = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
    stream.write_all(bytes).and_then(|()| stream.finish()).map_err(|e| Error::os(&e, None))
}

fn number_f(q: &Query, key: &str) -> Result<Option<f64>> {
    match q.get(key) {
        None => Ok(None),
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => v.trim().parse::<f64>().map(Some).map_err(|_| archive_error(format!("{key} must be a number"))),
    }
}
fn number_i(q: &Query, key: &str, default: i128) -> Result<i128> {
    match q.get(key) {
        None => Ok(default),
        Some(v) if v.is_empty() => Ok(default),
        Some(v) => v.trim().parse::<i128>().map_err(|_| archive_error(format!("{key} must be a number"))),
    }
}
fn text<'a>(q: &'a Query, key: &str) -> Option<&'a str> {
    q.get(key).map(String::as_str)
}

/// The text around the first match.
pub fn snippet(text: &str, needle: &str) -> String {
    const WIDTH: usize = 110;
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = text.to_lowercase().chars().collect();
    let n: Vec<char> = needle.to_lowercase().chars().collect();
    let at = (0..lower.len()).find(|&k| lower[k..].starts_with(&n));
    match at {
        None => chars.iter().take(WIDTH * 2).collect(),
        Some(at) => {
            let start = at.saturating_sub(WIDTH);
            let end = (at + needle.chars().count() + WIDTH).min(chars.len());
            format!("{}{}…", if start > 0 { "…" } else { "" }, chars[start..end].iter().collect::<String>())
        }
    }
}

#[derive(Serialize)]
struct CallHit { agent: Json, seq: Json, at: Json, snippet: String }
#[derive(Serialize)]
struct FileHit { path: String, line: usize, text: String }

/// A call as the fleet map draws it (no reasoning, messages cut short, tokens as recorded).
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Brief {
    seq: Json, agent: Json, at: Json, seconds: Json, tokens: Json, error: Json,
    #[serde(deserialize_with = "calls::lenient")] prompt: Option<calls::Prompt>,
    #[serde(deserialize_with = "calls::lenient")] reply: Option<BriefReply>,
}
#[derive(Serialize, Deserialize, Default)] #[serde(default)] struct BriefReply { text: Json, tool_calls: Json }

#[derive(Serialize)]
struct Listing<P, E> {
    path: P, kind: P, #[serde(skip_serializing_if = "Option::is_none")] entries: Option<Vec<E>>,
}

impl Brief {
    fn read(bytes: &[u8]) -> multiplet_spec::Result<Self> {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        let brief = match serde_json::from_slice(bytes) {
            Ok(brief) => brief,
            Err(_) => Self::deserialize(multiplet_spec::json::parse(bytes)?).unwrap_or_default(),
        };
        Ok(brief.abbreviate())
    }

    fn abbreviate(mut self) -> Self {
        for m in &mut self.prompt.get_or_insert_default().messages {
            m.content = m.content.as_str().map_or(String::new(), |s| s.chars().take(BRIEF).collect()).into();
        }
        let reply = self.reply.get_or_insert_default();
        if reply.tool_calls.is_null() { reply.tool_calls = Json::Array(vec![]); }
        self
    }

    fn live(r: calls::CallRecord) -> Self {
        let prompt = r.prompt.brief();
        Self { seq: r.seq.into(), agent: r.agent.into(), at: json!(r.at), seconds: json!(r.seconds), tokens: json!(r.tokens),
            error: r.error, prompt, reply: r.reply.map(|r| BriefReply { text: r.text, tool_calls: json!(r.tool_calls) }) }.abbreviate()
    }
}

/// The archive's own fleet map when it was packed under this
/// derivation, else one built now from the run's calls (the packed map is a cache). A run
/// whose calls cannot be read keeps the map it was packed with.
pub fn open_map<B: OpenBlob>(archive: &Archive<B>, read: fleetmap::Read, read_many: Option<fleetmap::ReadMany>) -> Result<fleetmap::FleetMap> {
    let mut packed = None;
    if archive.reader.entry(&format!("{}/summary.json", fleetmap::ROOT)).map_err(spec_error)?.is_some() {
        let mut map = fleetmap::FleetMap::new(read)?;
        if let Some(rm) = read_many {
            map = map.with_read_many(rm);
        }
        if map.meta.derivation == Some(fleetmap::DERIVATION) {
            return Ok(map);
        }
        packed = Some(map);
    }
    match mapbuilder::from_archive(archive) {
        Ok(files) => {
            let files: std::collections::HashMap<String, Vec<u8>> = files.into_iter().collect();
            fleetmap::FleetMap::new(Box::new(move |p: &str| Ok(files.get(p).cloned())))
        }
        Err(e) => packed.ok_or(e),
    }
}

struct LiveGzCache {
    raw: Arc<Vec<u8>>,
    gz: Vec<u8>,
    guard: Option<Arc<crate::exposure::Guard>>,
    node: Option<ResponseGuard>,
}

fn same_node_guard(a: &Option<ResponseGuard>, b: &Option<ResponseGuard>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => std::ptr::eq(Arc::as_ptr(a) as *const (), Arc::as_ptr(b) as *const ()),
        _ => false,
    }
}

struct ApiReply {
    reply: Reply,
    gzip_level: Option<u32>,
    pre_checked: bool,
}

impl ApiReply {
    fn plain(reply: Reply) -> Self {
        Self { reply, gzip_level: None, pre_checked: false }
    }
    fn gzip_after(reply: Reply, level: Option<u32>) -> Self {
        Self { reply, gzip_level: level, pre_checked: false }
    }
    fn pre_checked(reply: Reply) -> Self {
        Self { reply, gzip_level: None, pre_checked: true }
    }
}

/// ``Viewer``: one run version, its fleet map, an open archive.
pub struct Viewer {
    pub comparisons: Vec<metrics::Comparison>,
    pub path: PathBuf,
    archive: Option<Arc<Archive<Box<dyn OpenBlob>>>>,
    pub map: Option<fleetmap::FleetMap>,
    /// A running fleet's folder, tailed in the background (viewapi.LiveViewer).
    pub live: Option<Arc<live_run::LiveRun>>,
    /// A live summary snapshot and its checked+gzipped bytes, compressed once per snapshot.
    live_gz: Mutex<Option<LiveGzCache>>,
    metrics: Mutex<Option<Arc<metrics::MetricStore>>>,
    metrics_loading: Mutex<()>,
    outbox: Mutex<Option<Arc<crate::outbox_read::Index>>>,
    outbox_loading: Mutex<()>,
    guard: Mutex<Option<Option<Arc<crate::exposure::Guard>>>>,
    guard_loading: Mutex<()>,
    /// The server's own internal addresses: checked alongside the run's exposure guard,
    /// which is what merging them into one guard does.
    pub node_guard: Mutex<Option<ResponseGuard>>,
    pub on_exposure: Mutex<Option<OnExposure>>,
    pub download_limit: Mutex<Option<i64>>,
}

impl Viewer {
    /// A version folder; the fleet map it was packed with.
    pub fn open(path: &Path) -> Result<Viewer> {
        let (digest, reader) = datasets::open_local(path).map_err(spec_error)?;
        let reader = reader.map_open_blob(|blobs| Box::new(blobs) as Box<dyn OpenBlob>);
        let archive = Archive::new(Some(path.to_owned()), Some(digest), reader, None);
        Self::from_archive(path.to_owned(), archive)
    }

    pub fn from_archive(path: PathBuf, archive: Archive<Box<dyn OpenBlob>>) -> Result<Self> {
        let archive = Arc::new(archive);
        let source = archive.clone();
        let read: fleetmap::Read = Box::new(move |p| source.read_optional(p).map_err(spec_error));
        let batch_source = archive.clone();
        let read_many: fleetmap::ReadMany = Box::new(move |paths| batch_source.read_many_optional(paths).map_err(spec_error));
        let map = open_map(&archive, read, Some(read_many))?;
        Ok(Viewer { comparisons: Vec::new(), path, archive: Some(archive), map: Some(map), live: None, live_gz: Mutex::new(None),
                    metrics: Mutex::new(None), metrics_loading: Mutex::new(()),
                    outbox: Mutex::new(None), outbox_loading: Mutex::new(()),
                    guard: Mutex::new(None), guard_loading: Mutex::new(()),
                    node_guard: Mutex::new(None), on_exposure: Mutex::new(None), download_limit: Mutex::new(None) })
    }

    /// A running fleet's folder, tailed in the
    /// background. The first listing of a large folder can take a while on a busy host:
    /// it waits OPEN_WAIT seconds at most, then answers "retry" (NotReady) until ready.
    pub fn open_live(path: &Path, tokenizer_dirs: Vec<PathBuf>, tree: Option<Box<dyn multiplet_kernel::filetree::FileTree + Send + Sync>>) -> Result<Viewer> {
        let run = live_run::LiveRun::new(path, tokenizer_dirs, Some(Box::new(|m: &str| eprintln!("{m}"))), None, tree)?.start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(OPEN_WAIT);
        while !run.has_map() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(Viewer { comparisons: Vec::new(), path: path.to_path_buf(), archive: None, map: None, live: Some(run), live_gz: Mutex::new(None),
                    metrics: Mutex::new(None), metrics_loading: Mutex::new(()),
                    outbox: Mutex::new(None), outbox_loading: Mutex::new(()),
                    guard: Mutex::new(None), guard_loading: Mutex::new(()),
                    node_guard: Mutex::new(None), on_exposure: Mutex::new(None), download_limit: Mutex::new(None) })
    }

    /// A live run's tailing thread stops.
    pub fn close(&self) {
        if let Some(run) = &self.live {
            run.stop();
        }
    }

    fn with_archive<T>(&self, f: impl FnOnce(&Archive<Box<dyn OpenBlob>>) -> Result<T>) -> Result<T> {
        match &self.archive {
            Some(a) => f(a),
            None => Err(archive_error("a live run has no archive".into())),
        }
    }

    /// A file's bytes, or None (a live run: a run-folder record the viewer
    /// itself reads, never a served path).
    pub fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        if let Some(run) = &self.live {
            return Ok(std::fs::read(run.root.join(path)).ok());
        }
        self.with_archive(|a| {
            let Some(entry) = a.reader.entry(path).map_err(spec_error)? else { return Ok(None) };
            let kind = entry.get("kind").and_then(Json::as_str).unwrap_or("file");
            if kind == "file" { Ok(Some(a.reader.read(&entry, None).map_err(spec_error)?)) } else { Ok(None) }
        })
    }

    fn t0(&self) -> f64 {
        self.map.as_ref().map_or(0.0, |map| map.t0)
    }

    /// The internal addresses no answer of this run may show; None for a run
    /// from before the guard.
    pub fn guard(&self) -> Result<Option<Arc<crate::exposure::Guard>>> {
        if let Some(found) = self.guard.lock().unwrap().as_ref() {
            return Ok(found.clone());
        }
        let _loading = self.guard_loading.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = self.guard.lock().unwrap().as_ref() {
            return Ok(found.clone());
        }
        let made = (|| -> Result<Option<Arc<crate::exposure::Guard>>> {
            if !crate::exposure::guarded(&|p| self.read(p))? {
                return Ok(None);
            }
            let config = self.read("runtime/affordance.json")?;
            Ok(Some(Arc::new(crate::exposure::Guard::from_runtime(config.as_deref())?)))
        })();
        if self.live.is_some() && matches!(made, Ok(None)) {
            return Ok(None); // a live run's first harness start writes it later
        }
        let found = match made {
            Ok(g) => g,
            Err(e) if matches!(e.kind, Kind::Corrupt | Kind::Io | Kind::Invalid) => Some(Arc::new(crate::exposure::Guard::new(Vec::<String>::new())?)),
            Err(e) => return Err(e),
        };
        *self.guard.lock().unwrap() = Some(found.clone());
        Ok(found)
    }

    fn path_reply(&self, path: &str, listing: bool, full: bool) -> Result<Reply> {
        if let Some(run) = &self.live {
            let live_error = |e: Error| archive_error(e.to_string());
            let entry = run.entry(path).map_err(live_error)?;
            if listing {
                let entries = match entry.kind {
                    live_run::FileKind::Dir { .. } => Some(run.children(&entry.path, 5000).map_err(live_error)?),
                    _ => None,
                };
                return json(&Listing { path: entry.path.as_str(), kind: entry.kind.name(), entries }, 200);
            }
            return match entry.kind {
                live_run::FileKind::File { size } => serve_file(&entry.path, &entry.name, size.map(Into::into).as_ref(), full, &self.download_limit,
                    |length| run.read(&entry.path, length).map_err(live_error)),
                _ => json(&entry, 200),
            };
        }
        let normalized = multiplet_spec::datasets::norm(path);
        if multiplet_archive::runfolder::hidden(&normalized) { return Err(archive_error(format!("not served: {normalized}"))); }
        self.with_archive(|a| {
            if listing {
                if let Some(entry) = a.reader.entry(path).map_err(spec_error)? {
                    let kind = entry.get("kind").and_then(Json::as_str).unwrap_or("file");
                    if kind != "dir" {
                        let kind = Json::from(kind);
                        return json(&Listing { path: entry.get("path").unwrap_or(&Json::Null), kind: &kind, entries: None::<Vec<Json>> }, 200);
                    }
                }
                let entries: Vec<Json> = a.children(&normalized).map_err(spec_error)?.into_iter()
                    .filter(|e| !multiplet_archive::runfolder::hidden(e["path"].as_str().unwrap_or_default()))
                    .collect();
                return json(&Listing { path: normalized.as_str(), kind: "dir", entries: Some(entries) }, 200);
            }
            let entry = a.require(path).map_err(spec_error)?;
            if entry["kind"] != "file" { return json(&entry, 200); }
            serve_file(entry["path"].as_str().unwrap_or_default(), entry["name"].as_str().unwrap_or_default(), entry["size"].as_number(), full, &self.download_limit,
                |n| a.reader.read(&entry, n.map(|n| n as u64)).map_err(spec_error))
        })
    }

    fn metric_store(&self) -> Result<Arc<metrics::MetricStore>> {
        if let Some(found) = self.metrics.lock().unwrap().as_ref() {
            return Ok(Arc::clone(found));
        }
        let _loading = self.metrics_loading.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = self.metrics.lock().unwrap().as_ref() {
            return Ok(Arc::clone(found));
        }
        let store = Arc::new(self.with_archive(metrics::MetricStore::from_archive)?);
        *self.metrics.lock().unwrap() = Some(Arc::clone(&store));
        Ok(store)
    }

    fn with_metrics<T>(&self, read: impl FnOnce(&metrics::MetricStore, f64) -> Result<T>) -> Result<T> {
        if let Some(run) = &self.live {
            let inner = run.inner();
            read(&inner.store, live_run::LiveRun::t0(&inner))
        } else {
            read(self.metric_store()?.as_ref(), self.t0())
        }
    }

    pub fn metrics_summary(&self) -> Result<Json> {
        self.with_metrics(|store, t0| serde_json::to_value(store.report(t0, true)).map_err(|e| archive_error(e.to_string())))
    }

    fn call_window(&self, t0: Option<f64>, t1: Option<f64>, seq0: Option<i128>, seq1: Option<i128>) -> Result<CallWindow> {
        Ok(if let Some(start) = t0 {
            let base = self.t0();
            CallWindow::Time { start: base + start, end: t1.map_or(f64::INFINITY, |t| base + t), limit: MAX_CALLS }
        } else {
            let first = seq0.unwrap_or(1);
            let last = seq1.unwrap_or(first.saturating_add(100).min(i128::from(i64::MAX))).min(first.saturating_add(i128::from(MAX_CALLS) - 1));
            let bounds = |n| i64::try_from(n).map_err(|_| archive_error("sequence is outside the SQLite integer range".into()));
            CallWindow::Sequence { first: bounds(first)?, last: bounds(last)? }
        })
    }

    fn search_calls(&self, q: &str, agent: Option<&str>) -> Result<Vec<CallHit>> {
        if let Some(run) = &self.live {
            return Ok(run.search_calls(q, agent, SEARCH_LIMIT));
        }
        self.with_archive(|a| a.calls(agent, Some(q), Some(SEARCH_LIMIT), |mut hit| CallHit {
            agent: hit.row["agent"].take(), seq: hit.row["seq"].take(), at: hit.row["at"].take(),
            snippet: snippet(&hit.search_text, q),
        }).map_err(spec_error))
    }

    fn search_files(&self, q: &str, prefix: &str) -> Result<Vec<FileHit>> {
        if let Some(run) = &self.live {
            return Ok(run.search_files(q, prefix, SEARCH_LIMIT, 4000, 1 << 20));
        }
        let hits = self.with_archive(|a| {
            a.grep_filtered(q, prefix, true, true, Some(SEARCH_LIMIT), |path| {
                !(path.starts_with(".multiplet/")
                    || path.starts_with("requests/")
                    || path.starts_with("agents/")
                    || multiplet_archive::runfolder::hidden(path))
            })
            .map_err(spec_error)
        })?;
        Ok(hits
            .into_iter()
            .map(|(path, line, text)| FileHit { path, line, text: text.chars().take(400).collect() })
            .collect())
    }

    /// Return the archive's fleet outbox index, loading it lazily once.
    fn outbox_index(&self) -> Result<Arc<crate::outbox_read::Index>> {
        if self.live.is_some() {
            return Ok(crate::outbox_read::index_for(&self.path.join("outbox")));
        }
        if let Some(found) = self.outbox.lock().unwrap().as_ref() {
            return Ok(Arc::clone(found));
        }
        let _loading = self.outbox_loading.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = self.outbox.lock().unwrap().as_ref() {
            return Ok(Arc::clone(found));
        }
        let data = match self.with_archive(|a| a.read("outbox/log.jsonl").map_err(spec_error)) {
            Ok(d) => d,
            Err(e) if e.is(Kind::Corrupt) => vec![],
            Err(e) => return Err(e),
        };
        let index = Arc::new(crate::outbox_read::Index::from_data(data));
        *self.outbox.lock().unwrap() = Some(Arc::clone(&index));
        Ok(index)
    }
}

fn serve_file(path: &str, name: &str, size: Option<&serde_json::Number>, full: bool, limit: &Mutex<Option<i64>>,
              read: impl FnOnce(Option<usize>) -> Result<Vec<u8>>) -> Result<Reply> {
    let bytes = size.and_then(serde_json::Number::as_f64).map_or(0, |n| n as i64);
    if full {
        if let Some(limit) = limit.lock().unwrap().filter(|limit| bytes > *limit) {
            return json(&json!({"error":format!("the file is {bytes} bytes; downloads here stop at {limit}")}), 413);
        }
    }
    let body = read((!full).then_some(PREVIEW_LIMIT as usize))?;
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let content_type = match ext.as_str() {
        "png" => "image/png", "jpg" | "jpeg" | "jpe" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp",
        "bmp" => "image/bmp", "avif" => "image/avif",
        _ if body[..body.len().min(8192)].contains(&0) => "application/octet-stream",
        _ => "text/plain; charset=utf-8",
    };
    let truncated = !full && bytes > body.len() as i64;
    let mut headers = vec![("X-Size".into(), size.map(ToString::to_string).unwrap_or_default()), ("X-Truncated".into(), if truncated { "1" } else { "0" }.into()),
        ("X-Content-Type-Options".into(), "nosniff".into()), ("Content-Security-Policy".into(), FILE_POLICY.into())];
    if full {
        let name: String = name.chars().map(|c| if (' '..='~').contains(&c) && c != '"' && c != '\\' { c } else { '_' }).collect();
        headers.push(("Content-Disposition".into(), format!("attachment; filename=\"{name}\"")));
    }
    Ok(Reply { status: 200, body, content_type: content_type.into(), headers, compressed: false })
}

/// The selected agents and bins of a live or archived texture.
fn texture<T: AsRef<[u8]>>(q: &Query, agents: usize, cell: usize, read: impl FnOnce(i128) -> Result<T>) -> Result<Reply> {
    let level = number_i(q, "level", 1024)?;
    let a1 = number_i(q, "a1", agents as i128)?.clamp(0, agents as i128) as usize;
    let a0 = number_i(q, "a0", 0)?.clamp(0, a1 as i128) as usize;
    let bins = if ["b0", "b1"].iter().any(|k| q.get(*k).is_some_and(|s| !s.is_empty())) {
        let end = number_i(q, "b1", level)?.clamp(0, level.max(0));
        Some((number_i(q, "b0", 0)?.clamp(0, end), end))
    } else { None };
    let offset = |b| usize::try_from(b).unwrap_or(usize::MAX).saturating_mul(cell);
    let width = offset(level);
    let data = if a0 == a1 && bins.is_some() { None } else { Some(read(level)?) };
    let data = data.as_ref().map(AsRef::as_ref).unwrap_or_default();
    let at = |a: usize| a.saturating_mul(width).min(data.len());
    let rows = &data[at(a0)..at(a1)];
    let (body, header) = if let Some((b0, b1)) = bins {
        let (lo, hi) = (offset(b0), offset(b1));
        let body = rows.chunks(width.max(1)).flat_map(|r| &r[lo.min(r.len())..hi.min(r.len())]).copied().collect();
        (body, ("X-Bins".into(), format!("{b0},{b1}")))
    } else {
        (rows.to_vec(), ("X-Agents".into(), (rows.len() / width.max(1)).to_string()))
    };
    Ok(Reply { status: 200, body, content_type: "application/octet-stream".into(),
        headers: vec![("X-Level".into(), level.to_string()), header], compressed: false })
}

/// Parse `(block, chunk)` pairs requested by `map/tiles` (at most `MAX_TILES`).
fn tile_pairs(q: &Query, block_count: i128, chunk_count: i128) -> Result<Vec<(i128, i128)>> {
    let mut blocks: Vec<i128> = vec![];
    for b in text(q, "blocks").unwrap_or_default().split(',') {
        let b = b.trim();
        if !b.is_empty() && b.len() <= 9 && b.bytes().all(|c| c.is_ascii_digit()) {
            let n: i128 = b.parse().unwrap_or(i128::MAX);
            if n < block_count && !blocks.contains(&n) { blocks.push(n); }
        }
    }
    let (c0, c1) = (number_i(q, "c0", 0)?.max(0), number_i(q, "c1", 0)?.min(chunk_count - 1));
    let mut pairs = vec![];
    'pairs: for b in blocks.iter().take(MAX_TILES) {
        for c in c0..=c1 {
            if pairs.len() >= MAX_TILES { break 'pairs; }
            pairs.push((*b, c));
        }
    }
    Ok(pairs)
}

/// ``map/tiles``: the asked blocks' tiles over chunks ``c0..=c1`` (at most MAX_TILES), each from ``tile(b, c)``.
fn tiles(q: &Query, block_count: i128, chunk_count: i128, mut tile: impl FnMut(i128, i128) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    let pairs = tile_pairs(q, block_count, chunk_count)?;
    let mut tiles = Vec::with_capacity(pairs.len());
    for (b, c) in pairs {
        tiles.push(tile(b, c)?);
    }
    Ok([&b"{\"tiles\":["[..], &tiles.join(&b","[..]), b"]}"].concat())
}

/// Dispatch one viewer API route.
fn api(viewer: &Viewer, name: &str, q: &Query, gzip_ok: bool) -> Result<ApiReply> {
    if let Some(run) = &viewer.live {
        if let Some(reply) = live_api(viewer, run, name, q, gzip_ok)? {
            return Ok(reply);
        }
    }
    let fm = || viewer.map.as_ref().ok_or_else(|| archive_error("no fleet map".into()));
    let out = |v: Json| json(&v, 200).map(ApiReply::plain);
    match name {
        "live" => out(json!({"live":false})),
        "map/summary" => {
            let body = fm()?.summary_bytes.clone();
            Ok(ApiReply::gzip_after(
                Reply { status: 200, body, content_type: "application/json".into(), headers: vec![], compressed: false },
                gzip_ok.then_some(6),
            ))
        }
        "map/texture" => {
            let map = fm()?;
            texture(q, map.n, map.cell(), |level| map.texture(level)).map(ApiReply::plain)
        }
        "metrics" => viewer.with_metrics(|store, t0| json(&store.report(t0, true), 200)).map(ApiReply::plain),
        "metrics/series" => {
            let metric = q.get("metric").map_or("", String::as_str);
            viewer.with_metrics(|store, t0| json(&store.series(metric, t0, None), 200)).map(ApiReply::plain)
        }
        "metrics/recent" => {
            let limit = number_i(q, "limit", 50)?.clamp(1, 500) as usize;
            viewer.with_metrics(|store, t0| json(&store.recent(t0, limit), 200)).map(ApiReply::plain)
        }
        "map/tiles" => {
            let labels = text(q, "labels") == Some("1");
            let map = fm()?;
            let pairs = tile_pairs(q, map.meta.blocks, map.meta.chunks)?;
            let tiles = map.tiles_bytes(&pairs, labels)?;
            let body = [&b"{\"tiles\":["[..], &tiles.join(&b","[..]), b"]}"].concat();
            Ok(ApiReply::plain(Reply { status: 200, body, content_type: "application/json".into(), headers: vec![], compressed: false }))
        }
        "map/lines" => {
            let since = number_i(q, "since", 0)?.max(0) as usize;
            let body = fm()?.lines_bytes(since)?;
            Ok(ApiReply::gzip_after(
                Reply { status: 200, body, content_type: "application/octet-stream".into(), headers: vec![], compressed: false },
                (since == 0 && gzip_ok).then_some(6),
            ))
        }
        "map/agent" => match fm()?.agent_bytes(text(q, "id").unwrap_or_default())? {
            Some(body) => Ok(ApiReply::plain(Reply { status: 200, body, content_type: "application/json".into(), headers: vec![], compressed: false })),
            None => json(&json!({"error":"no such agent"}), 404).map(ApiReply::plain),
        },
        "map/matrix" => Ok(ApiReply::plain(Reply { status: 200, body: fm()?.matrix_bytes()?.unwrap_or_else(|| b"{}".to_vec()),
                                   content_type: "application/json".into(), headers: vec![], compressed: false })),
        "map/messages" => json(&fm()?.messages(&fleetmap::MessageQuery::read(q)?)?, 200).map(ApiReply::plain),
        "map/transcript" => {
            let agent = text(q, "agent").unwrap_or_default();
            if fm()?.position(agent).is_none() {
                return json(&json!({"error":"no such agent"}), 404).map(ApiReply::plain);
            }
            let seq = |key: &str| q.get(key).filter(|v| !v.is_empty()).map(|_| number_i(q, key, 0)).transpose();
            let window = viewer.call_window(number_f(q, "t0")?, number_f(q, "t1")?, seq("seq0")?, seq("seq1")?)?;
            viewer.with_archive(|archive| if text(q, "brief") == Some("1") {
                json(&archive.transcript(agent, window, Brief::read).map_err(spec_error)?, 200)
            } else {
                json(&archive.transcript(agent, window, multiplet_spec::json::parse).map_err(spec_error)?, 200)
            }).map(ApiReply::plain)
        }
        "ls" | "file" => viewer.path_reply(text(q, "path").unwrap_or_default(), name == "ls", text(q, "full") == Some("1")).map(ApiReply::plain),
        "outbox" | "outbox/request" => {
            let index = viewer.outbox_index()?;
            let failed = |e: crate::outbox_read::OutboxFailure| -> Result<ApiReply> {
                match e {
                    crate::outbox_read::OutboxFailure::Outbox(e) => {
                        json(&json!({"error":e.message}), 400).map(ApiReply::plain)
                    }
                    crate::outbox_read::OutboxFailure::Other(e) => Err(Error::other(format!("{e:?}"))),
                }
            };
            let answer = if name == "outbox/request" {
                crate::outbox_read::collect(&index, text(q, "id").unwrap_or_default(), &[], number_i(q, "limit", 1000)?.clamp(1, 4096) as i64)
            } else {
                let opt = |k: &str| text(q, k).map(serde_json::Value::from).unwrap_or(serde_json::Value::Null);
                crate::outbox_read::page(&index, number_i(q, "after", 0)?.max(0) as i64, number_i(q, "limit", 200)?.clamp(1, 1000) as i64,
                                         &opt("agent"), &opt("kind"), &opt("reply_to"), 0)
            };
            match answer { Ok(v) => out(v), Err(e) => failed(e) }
        }
        "search" => {
            let needle = text(q, "q").unwrap_or_default().trim();
            if needle.chars().count() < 3 {
                return json(&json!({"error":"search for at least three characters"}), 400).map(ApiReply::plain);
            }
            let calls = viewer.search_calls(needle, text(q, "agent").filter(|a| !a.is_empty()))?;
            let files = viewer.search_files(needle, text(q, "path").unwrap_or_default())?;
            #[derive(Serialize)]
            struct Search<'a> { q: &'a str, calls: Vec<CallHit>, files: Vec<FileHit> }
            json(&Search { q: needle, calls, files }, 200).map(ApiReply::plain)
        }
        _ => json(&json!({"error":"unknown"}), 404).map(ApiReply::plain),
    }
}

/// The routes a live run answers from its run (viewapi's ``viewer.live`` branches and its
/// map read under the run's lock, ``Locked``); None for the routes shared with a version.
fn live_api(viewer: &Viewer, run: &Arc<live_run::LiveRun>, name: &str, q: &Query, gzip_ok: bool) -> Result<Option<ApiReply>> {
    let bin = |body: Vec<u8>, kind: &str, headers: Vec<(String, String)>| Reply { status: 200, body, content_type: kind.into(), headers, compressed: false };
    if name == "live" {
        let since = number_i(q, "since", 0)?;
        let wait = number_f(q, "wait")?.unwrap_or(0.0).min(MAX_WAIT);
        use std::sync::atomic::Ordering::SeqCst;
        let admitted = wait > 0.0 && WAITING.try_update(SeqCst, SeqCst, |n| (n < MAX_WAITING).then_some(n + 1)).is_ok();
        let answer = run.poll(since, if admitted { wait } else { 0.0 });
        if admitted { WAITING.fetch_sub(1, SeqCst); }
        return json(&answer, 200).map(ApiReply::plain).map(Some);
    }
    if name == "map/summary" {
        let raw = run.summary_bytes(live_run::SUMMARY_WAIT)?;
        if !gzip_ok {
            return Ok(Some(ApiReply::plain(bin(raw.to_vec(), "application/json", vec![]))));
        }
        let guard = viewer.guard()?;
        let node = viewer.node_guard.lock().unwrap().clone();
        let cached_gz = {
            let cached = viewer.live_gz.lock().unwrap();
            match cached.as_ref() {
                Some(entry) if Arc::ptr_eq(&entry.raw, &raw) => {
                    let already_checked = guard.is_none()
                        || (entry.guard.as_ref().zip(guard.as_ref()).is_some_and(|(a, b)| Arc::ptr_eq(a, b))
                            && same_node_guard(&entry.node, &node));
                    if already_checked {
                        return Ok(Some(ApiReply::pre_checked(Reply {
                            status: 200,
                            body: entry.gz.clone(),
                            content_type: "application/json".into(),
                            headers: vec![],
                            compressed: true,
                        })));
                    }
                    Some(entry.gz.clone())
                }
                _ => None,
            }
        };
        if let Some(refused) = check_exposure_with(viewer, &guard, &node, &raw, name, q)? {
            return Ok(Some(ApiReply::pre_checked(refused)));
        }
        let gz = match cached_gz {
            Some(gz) => gz,
            None => gzip(&raw, 5)?,
        };
        *viewer.live_gz.lock().unwrap() = Some(LiveGzCache {
            raw,
            gz: gz.clone(),
            guard,
            node,
        });
        return Ok(Some(ApiReply::pre_checked(Reply {
            status: 200,
            body: gz,
            content_type: "application/json".into(),
            headers: vec![],
            compressed: true,
        })));
    }
    if name == "map/transcript" {
        let agent = text(q, "agent").unwrap_or_default();
        let known = {
            let inner = run.lock.lock().unwrap_or_else(|e| e.into_inner());
            let map = inner.map.as_ref().ok_or_else(|| live_run::not_ready("the live run is still opening; retry in a few seconds"))?;
            map.by.contains_key(agent)
        };
        if !known {
            return json(&json!({"error":"no such agent"}), 404).map(ApiReply::plain).map(Some);
        }
        let seq = |k: &str| q.get(k).filter(|v| !v.is_empty()).map(|_| number_i(q, k, 0)).transpose();
        let records = run.transcript(agent, number_f(q, "t0")?, number_f(q, "t1")?, seq("seq0")?, seq("seq1")?, MAX_CALLS as usize)?;
        return if text(q, "brief") == Some("1") {
            json(&records.into_iter().map(Brief::live).collect::<Vec<_>>(), 200)
        } else { json(&records, 200) }.map(ApiReply::plain).map(Some);
    }
    if !matches!(name, "map/texture" | "map/tiles" | "map/lines" | "map/agent" | "map/matrix" | "map/messages") {
        return Ok(None);
    }
    let mut inner = run.lock.lock().unwrap_or_else(|e| e.into_inner());
    let m = inner.map.as_mut().ok_or_else(|| live_run::not_ready("the live run is still opening; retry in a few seconds"))?;
    let reply = match name {
        "map/texture" => texture(q, m.by.len(), mapbuilder::CELL, |level| m.live_texture(level))?,
        "map/tiles" => {
            let labels = text(q, "labels") == Some("1");
            let meta = m.live_meta();
            bin(tiles(q, meta.blocks, meta.chunks, |b, c| m.live_tile_bytes(b as usize, c as usize, labels))?, "application/json", vec![])
        }
        "map/lines" => bin(m.live_lines_bytes(number_i(q, "since", 0)?.max(0) as usize), "application/octet-stream", vec![]),
        "map/agent" => match m.live_agent_bytes(text(q, "id").unwrap_or_default())? {
            Some(body) => bin(body, "application/json", vec![]),
            None => { json(&json!({"error":"no such agent"}), 404)? }
        },
        "map/matrix" => bin(m.live_matrix_bytes()?, "application/json", vec![]),
        _ => json(&m.live_messages(&fleetmap::MessageQuery::read(q)?)?, 200)?,
    };
    Ok(Some(ApiReply::plain(reply)))
}

/// One viewer API request, refused (500) when it
/// would show an internal address.
pub fn respond(viewer: &Viewer, name: &str, q: &Query, gzip_ok: bool) -> Result<Reply> {
    let mut reply = checked(viewer, name, q, api(viewer, name, q, gzip_ok))?;
    if reply.status != 200 || viewer.comparisons.is_empty() || !matches!(name, "metrics" | "metrics/series") {
        return Ok(reply);
    }
    // The checked object ends with its empty comparison array. Append the local runs
    // to those same bytes after the primary run's disclosure check.
    if !reply.body.ends_with(br#""compare":[]}"#) { return Err(archive_error("missing metric comparison array".into())); }
    reply.body.truncate(reply.body.len() - 2);
    let metric = q.get("metric").map_or("", String::as_str);
    for (i, c) in viewer.comparisons.iter().enumerate() {
        if i > 0 { reply.body.push(b','); }
        if name == "metrics" { serde_json::to_writer(&mut reply.body, &c.name) }
        else { serde_json::to_writer(&mut reply.body, &c.store.series(metric, c.start, Some(&c.name))) }
            .map_err(|e| archive_error(e.to_string()))?;
    }
    reply.body.extend_from_slice(b"]}");
    Ok(reply)
}

fn check_exposure_with(
    viewer: &Viewer,
    guard: &Option<Arc<crate::exposure::Guard>>,
    node: &Option<ResponseGuard>,
    body: &[u8],
    name: &str,
    q: &Query,
) -> Result<Option<Reply>> {
    let Some(guard) = guard else { return Ok(None) };
    let label = ["path", "agent", "id"].iter().find_map(|k| text(q, k).filter(|v| !v.is_empty()));
    let source = match label { Some(l) => format!("view api/{name} {l}"), None => format!("view api/{name}") };
    let checked = guard.check_bytes(body, &source)
        .and_then(|()| node.as_ref().map_or(Ok(()), |check| check(body, &source)));
    match checked {
        Ok(()) => Ok(None),
        Err(e) if e.is(Kind::InternalAddress) => {
            if let Some(cb) = viewer.on_exposure.lock().unwrap().as_ref() {
                let _ = cb(&source);
            }
            Ok(Some(json(&json!({"error":"internal_address", "message":format!("{e}: refused, and the operator alerted")}), 500)?))
        }
        Err(e) => Err(e),
    }
}

fn checked(viewer: &Viewer, name: &str, q: &Query, result: Result<ApiReply>) -> Result<Reply> {
    let api_reply = match result {
        Ok(r) => r,
        Err(e) if e.is(Kind::Pending) => {
            // a live run still opening: the page retries
            let mut r = json(&json!({"error":e.to_string(), "retry_after":RETRY_AFTER}), 503)?;
            r.headers.push(("Retry-After".into(), RETRY_AFTER.to_string()));
            ApiReply::plain(r)
        }
        Err(e) if matches!(e.kind, Kind::Corrupt | Kind::NotFound | Kind::Invalid) => {
            ApiReply::plain(json(&json!({"error":e.to_string().trim_matches(|c| c == '\'' || c == '"').to_string()}), 404)?)
        }
        Err(e) => return Err(e),
    };
    let mut reply = api_reply.reply;
    if !api_reply.pre_checked {
        let guard = viewer.guard()?;
        if guard.is_some() {
            let body = if reply.compressed {
                let mut out = vec![];
                std::io::Read::read_to_end(&mut flate2::read::MultiGzDecoder::new(&reply.body[..]), &mut out).map_err(|e| Error::os(&e, None))?;
                std::borrow::Cow::Owned(out)
            } else {
                std::borrow::Cow::Borrowed(reply.body.as_slice())
            };
            let node = viewer.node_guard.lock().unwrap().clone();
            if let Some(refused) = check_exposure_with(viewer, &guard, &node, &body, name, q)? {
                return Ok(refused);
            }
        }
    }
    if let Some(level) = api_reply.gzip_level {
        reply.body = gzip(&reply.body, level)?;
        reply.compressed = true;
    }
    Ok(reply)
}


#[cfg(test)]
mod index_tests {
    use super::*;

    #[test]
    fn listing_carries_independent_path_and_kind_fields() {
        for raw in [json!({"path":3,"kind":"old-kind"}), json!({"path":["name"],"kind":{"file":null}})] {
            let entry = Listing { path: &raw["path"], kind: &raw["kind"], entries: None::<Vec<Json>> };
            assert_eq!(serde_json::to_value(entry).unwrap(), raw);
        }
    }

    #[test]
    fn texture_columns_include_a_partial_archived_row() {
        let q = [("level", "4"), ("b0", "1"), ("b1", "3")].map(|(k,v)| (k.to_owned(), v.to_owned())).into();
        let reply = texture(&q, 2, 1, |_| Ok([10, 11, 12, 13, 20, 21])).unwrap();
        assert_eq!(reply.body, [11, 12, 21]);
        assert_eq!(reply.headers[1], ("X-Bins".into(), "1,3".into()));
        let mut empty = q.clone();
        empty.insert("a1".into(), "0".into());
        let unread = |_| -> Result<Vec<u8>> { panic!("unexpected texture read") };
        let reply = texture(&empty, 2, 1, unread).unwrap();
        assert!(reply.body.is_empty());
        assert_eq!(reply.headers[1], ("X-Bins".into(), "1,3".into()));
        empty.insert("b0".into(), "wrong".into());
        assert!(texture(&empty, 2, 1, unread).is_err());
    }

    #[test]
    fn archive_queries_preserve_sqlite_storage_classes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::archive_analysis::tests::contract9_run(tmp.path());
        std::fs::write(root.join("sample"), "hello needle").unwrap();
        let path = tmp.path().join("version");
        multiplet_archive::runpack::pack(&root, &path, &Default::default(), &|| {}, |w, root, agents, run, totals| {
            let result = crate::archive_analysis::analyze(w, root, agents, run, totals, &[])?;
            w.index().execute_batch("UPDATE calls SET seq=1.5, path=CAST(path AS BLOB), at='old' WHERE agent='alice/kid';
                UPDATE calls SET line='bad' WHERE agent='team.b_1'; UPDATE files SET path=CAST(path AS BLOB) WHERE path='sample'").unwrap();
            Ok(result)
        }).unwrap();
        let archive = Archive::open_local(&path).unwrap();
        assert!(archive.grep("needle", "", false, true).unwrap().contains(&("sample".into(), 1, "hello needle".into())));
        assert_eq!(archive.call("team.b_1#1").unwrap_err().kind, "OutOfBounds");
        let viewer = Viewer::open(&path).unwrap();
        let window = || viewer.call_window(None, None, Some(1), Some(2)).unwrap();
        let full = archive.transcript("alice/kid", window(), multiplet_spec::json::parse).unwrap();
        assert_eq!(full[0]["agent"], "alice/kid");
        let brief = archive.transcript("alice/kid", window(), Brief::read).unwrap();
        assert_eq!(brief[0].agent, full[0]["agent"]);
        let query = [("q".into(), "hello".into()), ("agent".into(), "alice/kid".into())].into();
        let reply = respond(&viewer, "search", &query, false).unwrap();
        assert_eq!(reply.status, 200);
        let body: Json = serde_json::from_slice(&reply.body).unwrap();
        let keys = |v: &Json| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&body), ["q", "calls", "files"]);
        let hit = &body["calls"][0];
        assert_eq!(keys(hit), ["agent", "seq", "at", "snippet"]);
        assert_eq!((&hit["seq"], &hit["at"]), (&json!(1.5), &json!("old")));
        let file = body["files"].as_array().unwrap().iter().find(|file| file["path"] == "sample").unwrap();
        assert_eq!(keys(file), ["path", "line", "text"]);
        assert_eq!(file, &json!({"path":"sample", "line":1, "text":"hello needle"}));

        // Listing dir, file, and missing path preserves exact JSON response & error shape.
        let root_ls = respond(&viewer, "ls", &Query::new(), false).unwrap();
        assert_eq!(root_ls.status, 200);
        let root_json: Json = serde_json::from_slice(&root_ls.body).unwrap();
        assert_eq!(root_json["path"], "");
        assert_eq!(root_json["kind"], "dir");
        assert!(root_json["entries"].as_array().unwrap().iter().any(|e| e["path"] == "sample"));

        let file_ls = respond(&viewer, "ls", &[("path".into(), "sample".into())].into(), false).unwrap();
        assert_eq!(file_ls.status, 200);
        let file_json: Json = serde_json::from_slice(&file_ls.body).unwrap();
        assert_eq!(file_json, json!({"path":"sample","kind":"file"}));

        let missing_ls = respond(&viewer, "ls", &[("path".into(), "no-such-file".into())].into(), false).unwrap();
        assert_eq!(missing_ls.status, 404);
        let missing_json: Json = serde_json::from_slice(&missing_ls.body).unwrap();
        assert_eq!(missing_json, json!({"error":"no such path in the archive: no-such-file"}));

        // Gzipped map/summary and map/lines check exposure before compressing and return valid gzip when clean.
        let gz_summary = respond(&viewer, "map/summary", &Query::new(), true).unwrap();
        assert_eq!(gz_summary.status, 200);
        assert!(gz_summary.compressed);
        let mut plain = vec![];
        std::io::Read::read_to_end(&mut flate2::read::MultiGzDecoder::new(&gz_summary.body[..]), &mut plain).unwrap();
        assert_eq!(plain, viewer.map.as_ref().unwrap().summary_bytes);

        let gz_lines = respond(&viewer, "map/lines", &Query::new(), true).unwrap();
        assert_eq!(gz_lines.status, 200);
        assert!(gz_lines.compressed);
        let mut plain_lines = vec![];
        std::io::Read::read_to_end(&mut flate2::read::MultiGzDecoder::new(&gz_lines.body[..]), &mut plain_lines).unwrap();
        assert_eq!(plain_lines, viewer.map.as_ref().unwrap().lines_bytes(0).unwrap());
    }
}
