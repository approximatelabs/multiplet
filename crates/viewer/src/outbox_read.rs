//! Reading the fleet outbox: an Index of every
//! entry's position and filter fields, tailed from the log, a cursor page (optionally
//! long-polled) and who has answered an operator request.
use multiplet_kernel::Error;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

pub const MAX_PAGE: i64 = 1000;
/// Entries a filtered page examines before it returns its cursor.
pub const SCAN_MAX: i64 = 200_000;
pub const MAX_WAIT_S: f64 = 20.0; // the API's bound on wait_s (node/api/SPEC.md: 0-20)
const INDEXES_MAX: usize = 64;

pub struct OutboxError {
    pub code: String,
    pub message: String,
    pub retry_after_s: Value,
}
pub enum OutboxFailure {
    Outbox(OutboxError),
    Other(Error),
}

type Out<T> = std::result::Result<T, OutboxFailure>;

fn bad(message: impl Into<String>) -> OutboxFailure {
    OutboxFailure::Outbox(OutboxError { code: "bad_request".into(), message: message.into(), retry_after_s: Value::Null })
}
fn io(e: std::io::Error, path: &Path) -> OutboxFailure {
    OutboxFailure::Other(Error::os(&e, Some(path)))
}

fn is_ref(s: &str) -> bool {
    // REF: ^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(c))
}
fn is_kind(s: &str) -> bool {
    // KIND: ^[a-z][a-z0-9_.-]{0,31}$
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 32 && b[0].is_ascii_lowercase()
        && b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(c))
}
fn is_agent(s: &str) -> bool {
    // ^(operator|[a-z][a-z0-9-]{0,62})$
    if s == "operator" {
        return true;
    }
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 63 && b[0].is_ascii_lowercase()
        && b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

struct Row {
    offset: u64,
    length: u64,
    agent: String,
    kind: Option<String>,
}

#[derive(Default)]
struct State {
    offset: u64,
    ino: Option<u64>,
    rows: Vec<Row>,
    by_agent: HashMap<String, Vec<i64>>,
    by_reply: HashMap<String, Vec<i64>>,
    requests: HashMap<String, i64>,
}

/// ``Index``: positions and filter fields of every entry, tailed from the log.
pub struct Index {
    path: PathBuf,
    /// An archive's log, read once from memory instead of tailed.
    data: Option<Vec<u8>>,
    state: Mutex<State>,
}

fn key(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Index {
    fn new(path: PathBuf) -> Index {
        Index { path, data: None, state: Mutex::new(State::default()) }
    }

    /// The entries of a log's bytes (an archive's outbox).
    pub fn from_data(data: Vec<u8>) -> Index {
        Index { path: PathBuf::from("outbox/log.jsonl"), data: Some(data), state: Mutex::new(State::default()) }
    }

    fn scan(state: &mut State, chunk: &[u8], base: u64) {
        let mut at = 0usize;
        while let Some(rel) = chunk[at..].iter().position(|&c| c == b'\n') {
            let end = at + rel;
            let line = &chunk[at..end];
            let entry: Option<Value> = serde_json::from_slice(line).ok();
            let seq = entry.as_ref().and_then(|e| e.get("seq")).and_then(Value::as_i64);
            if let (Some(e), Some(seq)) = (entry.as_ref(), seq) {
                if seq == state.rows.len() as i64 + 1 {
                    let agent = key(&e["agent"]);
                    let kind = e["kind"].as_str().map(str::to_owned);
                    state.rows.push(Row { offset: base + at as u64, length: (end - at) as u64, agent: agent.clone(), kind });
                    state.by_agent.entry(agent).or_default().push(seq);
                    if let Some(reply) = e.get("reply_to").filter(|r| !r.is_null() && r.as_str() != Some("")) {
                        state.by_reply.entry(key(reply)).or_default().push(seq);
                    }
                    if let Some(request) = e.get("request_id").filter(|r| !r.is_null() && r.as_str() != Some("")) {
                        state.requests.entry(key(request)).or_insert(seq);
                    }
                }
            }
            at = end + 1;
        }
        state.offset = base + at as u64;
    }

    /// Whether the last indexed entry is still where it was, with its seq.
    fn last_intact(state: &State, f: &mut std::fs::File) -> bool {
        let Some(last) = state.rows.last() else { return true };
        let mut line = vec![0u8; last.length as usize + 1];
        if f.seek(SeekFrom::Start(last.offset)).is_err() {
            return false;
        }
        let Ok(n) = f.read(&mut line) else { return false };
        line.truncate(n);
        line.ends_with(b"\n")
            && serde_json::from_slice::<Value>(&line).ok().and_then(|e| e.get("seq").and_then(Value::as_i64)) == Some(state.rows.len() as i64)
    }

    /// Index entries appended since the last call; the head seq.
    pub fn refresh(&self) -> Out<i64> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(data) = &self.data {
            if state.offset == 0 && state.rows.is_empty() {
                Index::scan(&mut state, data, 0);
            }
            return Ok(state.rows.len() as i64);
        }
        let meta = match std::fs::metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *state = State::default();
                return Ok(0);
            }
            Err(e) => return Err(io(e, &self.path)),
        };
        let mut f = std::fs::File::open(&self.path).map_err(|e| io(e, &self.path))?;
        if Some(meta.ino()) != state.ino || meta.len() < state.offset || !Index::last_intact(&state, &mut f) {
            // Replaced, cut, or cut and written again past where this index read.
            *state = State::default();
            state.ino = Some(meta.ino());
        }
        if meta.len() > state.offset {
            f.seek(SeekFrom::Start(state.offset)).map_err(|e| io(e, &self.path))?;
            let mut chunk = vec![0u8; (meta.len() - state.offset) as usize];
            f.read_exact(&mut chunk).map_err(|e| io(e, &self.path))?;
            let base = state.offset;
            Index::scan(&mut state, &chunk, base);
        }
        Ok(state.rows.len() as i64)
    }

    pub fn head(&self) -> i64 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).rows.len() as i64
    }

    /// The entries at these seqs, in the API's form.
    fn read(&self, seqs: &[i64]) -> Out<Vec<Value>> {
        if seqs.is_empty() {
            return Ok(vec![]);
        }
        let rows: Vec<_> = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            seqs.iter().map(|s| state.rows.get((*s - 1) as usize).map(|r| (r.offset, r.length)))
                .collect::<Option<_>>().ok_or_else(|| bad("outbox changed while reading"))?
        };
        let mut file = self.data.is_none().then(|| std::fs::File::open(&self.path)).transpose().map_err(|e| io(e, &self.path))?;
        let mut buffer = Vec::new();
        let mut out = Vec::with_capacity(rows.len());
        for (offset, length) in rows {
            let raw = if let Some(f) = &mut file {
                f.seek(SeekFrom::Start(offset)).map_err(|e| io(e, &self.path))?;
                buffer.resize(length as usize, 0);
                f.read_exact(&mut buffer).map_err(|e| io(e, &self.path))?;
                &buffer[..]
            } else {
                self.data.as_deref().and_then(|d| d.get(offset as usize..(offset + length) as usize))
                    .ok_or_else(|| bad("outbox entry is outside the log"))?
            };
            let mut entry: serde_json::Map<String, Value> = serde_json::from_slice(raw)
                .map_err(|e| OutboxFailure::Other(Error::invalid(e.to_string())))?;
            let at = entry.get("at").and_then(Value::as_f64)
                .ok_or_else(|| OutboxFailure::Other(Error::invalid("invalid outbox timestamp")))?;
            let mut item = serde_json::Map::new();
            for field in ["seq", "at", "agent", "kind", "reply_to", "text", "data", "files"] {
                let value = match field {
                    "at" => Value::String(iso(at)?),
                    "files" => entry.swap_remove(field).filter(|v| !v.is_null()).unwrap_or_else(|| Value::Array(vec![])),
                    _ => entry.swap_remove(field).unwrap_or_default(),
                };
                item.insert(field.into(), value);
            }
            if let Some(id) = entry.swap_remove("request_id").filter(|v| !v.is_null() && v.as_str() != Some("")) {
                item.insert("request_id".into(), id);
            }
            out.push(Value::Object(item));
        }
        Ok(out)
    }

    /// (seqs, next_after).
    fn select(&self, after: i64, limit: i64, agents: Option<&[String]>, kinds: Option<&[String]>, reply_to: Option<&str>)
        -> (Vec<i64>, i64) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let head = state.rows.len() as i64;
        let matches = |row: &Row| {
            agents.is_none_or(|a| a.contains(&row.agent)) && kinds.is_none_or(|k| row.kind.as_ref().is_some_and(|kind| k.contains(kind)))
        };
        let source = match (reply_to, agents) {
            (Some(r), _) => Some(state.by_reply.get(r).cloned().unwrap_or_default()),
            (None, Some(a)) if a.len() == 1 => Some(state.by_agent.get(&a[0]).cloned().unwrap_or_default()),
            _ => None,
        };
        let mut out = vec![];
        if let Some(source) = source {
            let start = source.partition_point(|&s| s <= after);
            for &seq in &source[start..] {
                if matches(&state.rows[(seq - 1) as usize]) {
                    out.push(seq);
                    if out.len() as i64 >= limit {
                        return (out, seq);
                    }
                }
            }
            return (out, after.max(head));
        }
        let mut last = after;
        let end = head.min(after + SCAN_MAX);
        let mut seq = after + 1;
        while seq <= end {
            last = seq;
            if matches(&state.rows[(seq - 1) as usize]) {
                out.push(seq);
                if out.len() as i64 >= limit {
                    break;
                }
            }
            seq += 1;
        }
        (out, after.max(last))
    }
}

/// Format a Unix timestamp as UTC ISO-8601 to the millisecond with trailing "Z".
/// The timestamp is rounded to whole microseconds (half to even) and truncated to
/// milliseconds.
fn iso(x: f64) -> Out<String> {
    let scaled = x * 1e6;
    let mut micros = scaled.round();
    if (scaled - scaled.trunc()).abs() == 0.5 && (micros as i64) % 2 != 0 {
        micros -= scaled.signum();
    }
    let micros = micros as i64;
    let (secs, micro) = (micros.div_euclid(1_000_000), micros.rem_euclid(1_000_000));
    let when = chrono::DateTime::from_timestamp(secs, 0)
        .ok_or_else(|| OutboxFailure::Other(Error::invalid("timestamp out of range for platform time_t")))?;
    Ok(format!("{}.{:03}Z", when.format("%Y-%m-%dT%H:%M:%S"), micro / 1000))
}

/// A comma-separated filter as a set (None: no filter).
fn filter_set(value: &Value, valid: fn(&str) -> bool, name: &str) -> Out<Option<Vec<String>>> {
    let text = match value {
        Value::Null => return Ok(None),
        Value::String(s) if s.is_empty() => return Ok(None),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut items: Vec<String> = text.split(',').filter(|v| !v.is_empty()).map(str::to_string).collect();
    if items.is_empty() || items.len() > 64 || items.iter().any(|v| !valid(v)) {
        return Err(bad(format!("{name} must be a comma-separated list of at most 64 {name} values")));
    }
    items.sort();
    items.dedup();
    Ok(Some(items))
}

/// ``{items, next_after, head}``;
/// with ``wait_s`` it polls the log until an entry matches or the time is up.
pub fn page(index: &Index, after: i64, limit: i64, agent: &Value, kind: &Value, reply_to: &Value, wait_s: i64) -> Out<Value> {
    if after < 0 {
        return Err(bad("after must be a nonnegative integer"));
    }
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(bad(format!("limit must be 1..{MAX_PAGE}")));
    }
    let agents = filter_set(agent, is_agent, "agent")?;
    let kinds = filter_set(kind, is_kind, "kind")?;
    let reply = match reply_to {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) if is_ref(s) => Some(s.clone()),
        _ => return Err(bad("reply_to must be a request id")),
    };
    let start = std::time::Instant::now();
    let wait = (wait_s.max(0) as f64).min(MAX_WAIT_S);
    let mut cursor = after;
    loop {
        index.refresh()?;
        let (seqs, next) = index.select(cursor, limit, agents.as_deref(), kinds.as_deref(), reply.as_deref());
        cursor = next;
        if !seqs.is_empty() || start.elapsed().as_secs_f64() >= wait {
            let items = index.read(&seqs)?;
            let mut page = json!({"items":null, "next_after":cursor, "head":index.head()});
            page["items"] = Value::Array(items);
            return Ok(page);
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(multiplet_config::get().viewer.outbox_poll_s));
    }
}

/// Who has answered an operator request.
pub fn collect(index: &Index, request_id: &str, agents: &[Value], limit: i64) -> Out<Value> {
    if !is_ref(request_id) {
        return Err(bad("request id must be a request id"));
    }
    index.refresh()?;
    let (seq, replies, answered_by): (Option<i64>, Vec<i64>, Vec<String>) = {
        let state = index.state.lock().unwrap_or_else(|p| p.into_inner());
        let replies = state.by_reply.get(request_id).cloned().unwrap_or_default();
        let by = replies.iter().map(|s| state.rows[(*s - 1) as usize].agent.clone()).collect();
        (state.requests.get(request_id).copied(), replies, by)
    };
    let request = match seq { Some(s) => index.read(&[s])?.into_iter().next(), None => None };
    let from_request = request.as_ref().and_then(|r| r.get("data")).and_then(|d| d.get("targets")).and_then(Value::as_array);
    let targets: Vec<String> = from_request.filter(|t| !t.is_empty()).map(Vec::as_slice).unwrap_or(agents).iter().map(key).collect();
    let answered: std::collections::BTreeSet<String> = answered_by.into_iter().collect();
    let target_set: std::collections::BTreeSet<String> = targets.iter().cloned().collect();
    let pending: Vec<String> = targets.iter().filter(|a| !answered.contains(*a)).cloned().collect();
    let first = match replies.first() { Some(s) => index.read(&[*s])?.first().and_then(|r| r.get("at")).cloned().unwrap_or(Value::Null), None => Value::Null };
    let limit = limit.max(0) as usize;
    let mut reply = json!({
        "request_id": request_id,
        "request": null,
        "targets": targets.len(),
        "answered": if targets.is_empty() { answered.len() } else { answered.intersection(&target_set).count() },
        "answered_by_others": if targets.is_empty() { vec![] } else { answered.difference(&target_set).take(limit).cloned().collect::<Vec<_>>() },
        "pending": pending.iter().take(limit).cloned().collect::<Vec<_>>(),
        "pending_truncated": pending.len() > limit,
        "replies": replies.len(),
        "first_reply_at": first,
        "last_reply_seq": replies.last(),
        "head": index.head(),
    });
    reply["request"] = request.unwrap_or_default();
    Ok(reply)
}

/// The shared, tailed Index of ``<run>/outbox`` (at most 64 kept).
pub fn index_for(root: &Path) -> Arc<Index> {
    static INDEXES: LazyLock<Mutex<Vec<(PathBuf, Arc<Index>)>>> = LazyLock::new(Default::default);
    let path = std::fs::canonicalize(root.join("log.jsonl")).unwrap_or_else(|_| root.join("log.jsonl"));
    let mut all = INDEXES.lock().unwrap_or_else(|p| p.into_inner());
    let index = match all.iter().position(|(p, _)| *p == path) {
        Some(i) => all.remove(i).1,
        None => Arc::new(Index::new(path.clone())),
    };
    all.push((path, index.clone()));
    while all.len() > INDEXES_MAX {
        all.remove(0);
    }
    index
}
