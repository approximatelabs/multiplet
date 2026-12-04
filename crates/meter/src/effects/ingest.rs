//! Workspace records for L2: model calls from the harness's request captures, tool
//! calls and renders from agent traces, VM samples summarized over a window, and the
//! direct lifecycle and overhead writers.
//!
//! Captures are read once complete (the harness renames each into place, and a
//! streaming response is written after its events) and settled (older than
//! `SETTLE_NS`, unless the harness has stopped: `final`). Each agent's captures are
//! taken in `(mtime, request id)` order above the fold's watermark for that agent; a
//! capture the harness rewrote (a refused session resent under the same id) has a
//! later mtime, so it is a second attempt, recorded as such (the first one, if it was
//! taken, stays). Traces are read from the fold's cursor to the last complete line; one
//! truncated in place is read again from 0 (`reset_from`).
//!
//! A workspace is ingested under the node's lock (`effects/ingest.lock`) against the fold
//! caught up under it, so no record is appended twice and the raw records are exactly
//! what the fold counts. A directory whose mtime has not changed and holds nothing
//! pending is not listed again; that is remembered only after the append succeeded.

use super::capture;
use super::log::EffectsLog;
use super::schema::{Effect, FleetLifecycle, FleetTicks, ModelCall, OverheadSpan, ToolCall, TraceChunk, VmResourceSample};
use crate::errors::Result;
use crate::execution_meter;
use multiplet_kernel::run_layout;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, LazyLock};

const TOOL_TRACE_TAGS: &[&str] = &["tool", "shell", "send_message", "wait", "read", "write", "summarize", "send", "publish"];
pub const SETTLE_NS: u64 = 2_000_000_000;
/// A model call the harness admitted within this long was admitted at once.
pub const ADMITTED_IMMEDIATELY_NS: u64 = 1_000_000_000;

/// A capture directory as last listed: its mtime, and whether a capture was left pending.
static DIRS: LazyLock<Mutex<HashMap<PathBuf, ((i64, i64), bool)>>> = LazyLock::new(Default::default);

fn children(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<_> = rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    out.sort();
    out
}

fn count(v: Option<&Value>) -> u64 {
    v.and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))).unwrap_or(0)
}

fn ns(v: Option<&Value>, factor: f64) -> Option<u64> {
    v?.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| (f * factor).round() as u64)
}

/// `(input, cached, cache_write, output)` from a response body or stream event, None
/// if it reports no usage (unknown, not zero).
pub fn tokens(body: &Value) -> Option<(u64, u64, u64, u64)> {
    let info = match body.get("meta_info") {
        Some(Value::Array(arr)) if arr.len() == 1 => arr[0].as_object(),
        Some(Value::Object(map)) => Some(map),
        _ => None,
    };
    if let Some(u) = body.get("usage").filter(|v| v.is_object()) {
        if u.get("prompt_tokens").is_none() && (u.get("cache_read_input_tokens").is_some() || u.get("cache_creation_input_tokens").is_some()) {
            let (read, write) = (count(u.get("cache_read_input_tokens")), count(u.get("cache_creation_input_tokens")));
            return Some((count(u.get("input_tokens")) + read + write, read, write, count(u.get("output_tokens"))));
        }
        if u.get("input_tokens").is_some() && u.get("prompt_tokens").is_none() {
            let d = u.get("input_tokens_details");
            return Some((count(u.get("input_tokens")), count(d.and_then(|d| d.get("cached_tokens"))),
                count(d.and_then(|d| d.get("cache_write_tokens"))), count(u.get("output_tokens"))));
        }
        let d = u.get("prompt_tokens_details");
        let cached = count(u.get("cached_tokens")).max(count(d.and_then(|d| d.get("cached_tokens"))))
            .max(count(info.and_then(|m| m.get("cached_tokens"))));
        return Some((count(u.get("prompt_tokens")), cached, count(d.and_then(|d| d.get("cache_write_tokens"))),
            count(u.get("completion_tokens")).max(count(u.get("output_tokens")))));
    }
    let m = info.filter(|m| m.contains_key("prompt_tokens") || m.contains_key("completion_tokens"))?;
    Some((count(m.get("prompt_tokens")), count(m.get("cached_tokens")), 0, count(m.get("completion_tokens"))))
}

/// Provider-reported request cost in microdollars (1e-6 USD) from `usage.cost` (USD) or
/// `usage.cost_microdollars` / `usage.total_cost_microdollars`, or 0 when absent.
fn cost_microdollars(body: &Value) -> u64 {
    let Some(u) = body.get("usage").filter(|v| v.is_object()) else { return 0 };
    if let Some(mc) = u.get("cost_microdollars").or_else(|| u.get("total_cost_microdollars")) {
        if let Some(n) = mc.as_u64() { return n; }
        if let Some(f) = mc.as_f64().filter(|f| f.is_finite() && *f > 0.0) { return f.round() as u64; }
    }
    if let Some(usd) = u.get("cost").and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0) {
        return (usd * 1_000_000.0).round() as u64;
    }
    0
}

#[derive(Default)]
struct ResponseUsage {
    model: Option<String>,
    tokens: Option<(u64, u64, u64, u64)>,
    cost_microdollars: u64,
}

impl ResponseUsage {
    fn read(body: &Value) -> Self {
        Self {
            model: body.get("model").and_then(Value::as_str).map(str::to_owned),
            tokens: tokens(body),
            cost_microdollars: cost_microdollars(body),
        }
    }

    /// A JSON body or the last server-sent event with usage.
    fn from_text(text: &str) -> Self {
        if let Ok(body) = serde_json::from_str(text) { return Self::read(&body); }
        text.lines().rev().filter_map(|line| serde_json::from_str(line.strip_prefix("data:")?.trim()).ok())
            .map(|body| Self::read(&body)).find(|event| event.tokens.is_some()).unwrap_or_default()
    }
}

/// Read the provider request's model without allocating its messages or token IDs.
fn requested_model(path: &Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Request { data: Data }
    #[derive(serde::Deserialize)]
    struct Data { body: Body }
    #[derive(serde::Deserialize)]
    struct Body { model: Option<String> }

    let bytes = fs::read(path).ok()?;
    if let Ok(request) = serde_json::from_slice::<Request>(&bytes) {
        return request.data.body.model;
    }
    // Older captures can put the request body directly at either outer level.
    let request: Value = serde_json::from_slice(&bytes).ok()?;
    let data = request.get("data").unwrap_or(&request);
    data.get("body").unwrap_or(data).get("model")?.as_str().map(str::to_owned)
}

#[test]
fn cost_microdollars_extracts_openrouter_usd_and_microdollars() {
    assert_eq!(cost_microdollars(&serde_json::json!({"usage": {"cost": 0.0001825}})), 183);
    assert_eq!(cost_microdollars(&serde_json::json!({"usage": {"cost": 1.25}})), 1_250_000);
    assert_eq!(cost_microdollars(&serde_json::json!({"usage": {"cost_microdollars": 420}})), 420);
    assert_eq!(cost_microdollars(&serde_json::json!({"usage": {"total_cost_microdollars": 999}})), 999);
    assert_eq!(cost_microdollars(&serde_json::json!({"usage": {"prompt_tokens": 100}})), 0);
    assert_eq!(cost_microdollars(&serde_json::json!({})), 0);
}

#[test]
fn model_in_large_captures_comes_from_the_request_body() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let large = "x".repeat(8192);
    for (capture, expected) in [
        (serde_json::json!({"data":{"body":{"tool":{"model":"wrong"},"input":large,"model":"late"}}}), Some("late")),
        (serde_json::json!({"data":{"body":{"tool":{"model":"wrong"},"input":large}}}), None),
        (serde_json::json!({"body":{"model":"legacy"}}), Some("legacy")),
    ] {
        fs::write(file.path(), capture.to_string()).unwrap();
        assert_eq!(requested_model(file.path()).as_deref(), expected);
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The last stream event of a streaming capture (`<rid>.event-<n>.json`), found by
/// probing, so a long stream is not read event by event.
fn last_event(dir: &Path, rid: &str) -> Option<ResponseUsage> {
    let exists = |n: u64| dir.join(format!("{rid}.event-{n}.json")).exists();
    if !exists(0) {
        return None;
    }
    let (mut lo, mut hi) = (0u64, 1u64);
    while exists(hi) { lo = hi; hi *= 2; }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if exists(mid) { lo = mid } else { hi = mid }
    }
    (0..=lo).rev().take(8).find_map(|n| {
        let event = read_json(&dir.join(format!("{rid}.event-{n}.json")))?;
        let usage = ResponseUsage::read(event.get("data").unwrap_or(&event));
        usage.tokens.is_some().then_some(usage)
    })
}

/// The model call of one complete capture; None while it is incomplete.
fn model_call(fleet: &str, dir: &Path, rid: &str, mark_ns: u64, alias: &dyn Fn(&str) -> String) -> Option<ModelCall> {
    let cap = read_json(&dir.join(format!("{rid}.response.json")))?;
    let folder = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let agent = run_layout::capture_client(&cap).unwrap_or(folder).to_string();
    let data = cap.get("data")?;
    let result = data.get("result")?;
    let (status, body, error) = if let Some(err) = result.get("Err") {
        (None, ResponseUsage::default(), Some(err.as_str().map(str::to_owned).unwrap_or_else(|| err.to_string())))
    } else {
        match result.get("Ok") {
            Some(Value::Array(pair)) if pair.len() == 2 => (pair[0].as_i64(), match &pair[1] {
                Value::String(text) => ResponseUsage::from_text(text),
                other => ResponseUsage::read(other),
            }, None),
            // A stream: its usage is in its events, written before this response.
            Some(_) => (Some(200), last_event(dir, rid).unwrap_or_default(), None),
            None => return None,
        }
    };
    let usage = body.tokens;
    let (input_tokens, cached_tokens, cache_write_tokens, output_tokens) = usage.unwrap_or_default();
    let upstream_model = body.model
        .or_else(|| requested_model(&dir.join(format!("{rid}.request.json"))));
    Some(ModelCall {
        historical: false,
        fleet: fleet.into(), model: alias(&agent), agent, request_id: rid.into(), mark_ns, upstream_model,
        usage: usage.is_some() || error.is_some(), input_tokens, cached_tokens, cache_write_tokens, output_tokens,
        cost_microdollars: body.cost_microdollars,
        latency_ns: ns(data.get("seconds"), 1e9).unwrap_or(0),
        ttft_ns: ns(data.get("first_token_ms"), 1e6), status, error,
    })
}

fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

fn mtime_ns(meta: &fs::Metadata) -> u64 {
    (meta.mtime().max(0) as u64).saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec().max(0) as u64)
}

/// What a listing of one capture directory leaves to remember once its records are appended.
pub struct Listed {
    dir: PathBuf,
    stamp: (i64, i64),
    pending: bool,
}

fn captures(fleet: &str, dir: &Path, mark: Option<&(u64, String)>, final_: bool, alias: &dyn Fn(&str) -> String, out: &mut Vec<Effect>) -> Option<Listed> {
    let meta = fs::metadata(dir).ok()?;
    let stamp = (meta.mtime(), meta.mtime_nsec());
    if !final_ && DIRS.lock().unwrap().get(dir) == Some(&(stamp, false)) {
        return None;
    }
    let horizon = if final_ { u64::MAX } else { now_ns().saturating_sub(SETTLE_NS) };
    let mut found = Vec::new();
    let mut pending = false;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(rid) = name.to_str().and_then(|n| n.strip_suffix(".response.json")) else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        let key = (mtime_ns(&meta), rid.to_string());
        if mark.is_some_and(|m| &key <= m) { continue; }
        if key.0 > horizon { pending = true; continue; }
        found.push(key);
    }
    found.sort();
    for (mark_ns, rid) in found {
        match model_call(fleet, dir, &rid, mark_ns, alias) {
            Some(call) => out.push(Effect::ModelCall(call)),
            // Incomplete: nothing after it is taken, so the watermark cannot pass it.
            None if !final_ => { pending = true; break; }
            None => {}
        }
    }
    Some(Listed { dir: dir.to_path_buf(), stamp, pending })
}

fn trace(fleet: &str, agent: &str, path: &Path, cursor: (u64, u64)) -> Option<TraceChunk> {
    let mut file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let same = meta.ino() == cursor.0;
    let start = if same && meta.len() >= cursor.1 { cursor.1 } else { 0 };
    if meta.len() <= start { return None; }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    let complete = data.iter().rposition(|b| *b == b'\n')? + 1;
    let mut chunk = TraceChunk { fleet: fleet.into(), agent: agent.into(), ino: meta.ino(), start, end: start + complete as u64,
        reset_from: (same && meta.len() < cursor.1).then_some(cursor.1), ..Default::default() };
    let mut at = 0usize;
    for line in data[..complete].split_inclusive(|b| *b == b'\n') {
        let offset = start + at as u64;
        at += line.len();
        let Ok(ev) = serde_json::from_slice::<Value>(line) else { continue };
        let Some(tag) = ev.get("t").and_then(Value::as_str) else { continue };
        if TOOL_TRACE_TAGS.contains(&tag) {
            let tool = if tag == "tool" { ev.get("tool").or_else(|| ev.get("name")).and_then(Value::as_str).unwrap_or("tool") } else { tag };
            let failed = ev.get("error").is_some_and(|e| !e.is_null() && *e != Value::Bool(false))
                || ev.get("status").and_then(Value::as_str).is_some_and(|s| s != "ok");
            chunk.tools.push(ToolCall {
                offset, tool: tool.into(), vm: ev.get("vm").and_then(Value::as_str).map(str::to_owned),
                duration_ns: ns(ev.get("ms"), 1e6).unwrap_or(0), exit_code: ev.get("exit_code").and_then(Value::as_i64),
                timed_out: ev.get("timed_out").or_else(|| ev.get("timeout")).and_then(Value::as_bool).unwrap_or(false), failed,
            });
        } else if tag == "render" {
            chunk.renders += 1;
            chunk.render_ns += ns(ev.get("render_ms").or_else(|| ev.get("ms")), 1e6).unwrap_or(0);
        } else if tag == "generate" {
            if let Some(queued) = ns(ev.get("harness_queue_ms"), 1e6) {
                chunk.admissions += 1;
                chunk.admitted_immediately += u64::from(queued <= ADMITTED_IMMEDIATELY_NS);
            }
        }
    }
    Some(chunk)
}

/// A workspace's new records, and what to remember once they are appended (`commit`).
pub struct Collected {
    pub effects: Vec<Effect>,
    listed: Vec<Listed>,
}

impl Collected {
    pub fn commit(self) {
        let mut all = DIRS.lock().unwrap();
        for l in self.listed {
            all.insert(l.dir, (l.stamp, l.pending));
        }
    }
}

/// The spec's model name for each agent (`runtime/models.json`), `default` if none.
fn aliases(work: &Path) -> impl Fn(&str) -> String {
    let mut models = match read_json(&work.join("runtime/models.json")) {
        Some(Value::Object(fields)) => fields,
        _ => serde_json::Map::new(),
    };
    let profile = |value| match value { Value::String(name) => name, _ => "default".to_owned() };
    let fleet_profile = profile(models.shift_remove("fleet_profile").unwrap_or_default());
    let agents = match models.shift_remove("agents") {
        Some(Value::Object(entries)) => entries.into_iter().map(|(id, name)| (id, profile(name))).collect(),
        _ => HashMap::new(),
    };
    move |agent| agents.get(agent).unwrap_or(&fleet_profile).clone()
}

/// The workspace's new model calls and trace chunks. `final_`: the harness has stopped,
/// so every capture present is complete and none is still to come.
pub fn collect(root: &Path, work: &Path, final_: bool) -> Result<Collected> {
    let fleet = capture::fleet_key(root, work)?;
    let fleet = fleet.as_str();
    let p = execution_meter::fleet_projection(root, fleet)?.snapshot();
    Ok(collect_at(&p, work, fleet, final_))
}

/// Collect against a fixed log prefix, as used when the release migration has
/// exclusive access to the drained workspaces and the log.
pub fn collect_at(p: &super::fold::Projection, work: &Path, fleet: &str, final_: bool) -> Collected {
    let mut out = Collected { effects: Vec::new(), listed: Vec::new() };
    let agents = p.works.get(fleet).map(|w| &w.agents);
    let alias = aliases(work);
    // A capture folder and an instance directory name their instance (contract 9 escapes it).
    let instances = run_layout::instances(work);
    let folders: HashMap<String, &str> = instances.iter().map(|i| (run_layout::capture_folder(&i.name), i.name.as_str())).collect();
    let dirs: HashMap<PathBuf, &str> = instances.iter().map(|i| (work.join(&i.dir), i.name.as_str())).collect();
    for dir in children(&work.join(run_layout::CAPTURES)) {
        let folder = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let agent = folders.get(folder).copied().unwrap_or(folder);
        let mark = agents.and_then(|a| a.get(agent)).and_then(|a| a.request_mark.as_ref());
        out.listed.extend(captures(fleet, &dir, mark, final_, &alias, &mut out.effects));
    }
    for dir in run_layout::instance_dirs(work) {
        let agent = dirs.get(&dir).copied().unwrap_or_else(|| dir.file_name().and_then(|n| n.to_str()).unwrap_or(""));
        let cursor = agents.and_then(|a| a.get(agent)).map_or((0, 0), |a| (a.trace_ino, a.trace_end));
        out.effects.extend(trace(fleet, agent, &dir.join("trace.jsonl"), cursor).map(Effect::TraceChunk));
    }
    out
}

/// How many records an effect carries toward `usage.frame_records`.
fn weight(e: &Effect) -> usize {
    match e {
        Effect::ResourceSampleBatch { samples, .. } => samples.len().max(1),
        Effect::TraceChunk(c) => c.tools.len().max(1),
        _ => 1,
    }
}

/// Append `effects` to the logs they belong to (`fleets::route`), in frames of at most
/// `usage.frame_records` records each (a sample batch is split between fleets, never
/// within one, so one fleet's VMs may exceed it).
pub fn append(root: &Path, effects: &[Effect]) -> Result<()> {
    for (fleet, group) in super::fleets::route(root, effects) {
        match append_to(&EffectsLog::for_path(&super::fleets::log_for(root, fleet.as_deref())?, true), &group) {
            // A late record of a fleet whose deletion has fenced its writers (the node's
            // sample window, due after the fleet was erased) is erased with it.
            Err(error) if fleet.is_some() && multiplet_kernel::fleet_fence::refused(&error) => continue,
            result => result?,
        }
        if let Some(fleet) = &fleet {
            super::fleets::moved(root, fleet);
        }
    }
    Ok(())
}

/// Append with the caller's choice of durability. A drained migration syncs
/// the complete append before committing its schema change.
pub fn append_to(log: &EffectsLog, effects: &[Effect]) -> Result<()> {
    let most = (multiplet_config::get().usage.frame_records as usize).max(1);
    let (mut frame, mut size) = (Vec::new(), 0);
    let flush = |frame: &mut Vec<Effect>, size: &mut usize| -> Result<()> {
        if !frame.is_empty() { log.append(frame)?; }
        (frame.clear(), *size = 0);
        Ok(())
    };
    for e in effects {
        if let Effect::ResourceSampleBatch { samples, ticks } = e {
            // Split between fleets only, each part with its fleets' ticks: the fold
            // takes a fleet's memory over the window from one frame.
            let mut fleets = indexmap::IndexMap::<_, Vec<VmResourceSample>>::new();
            for sample in samples {
                fleets.entry(sample.fleet.as_str()).or_default().push(sample.clone());
            }
            flush(&mut frame, &mut size)?;
            let mut part: (Vec<VmResourceSample>, Vec<FleetTicks>) = (Vec::new(), Vec::new());
            for (fleet, vms) in fleets {
                if !part.0.is_empty() && part.0.len() + vms.len() > most {
                    log.append(&[Effect::ResourceSampleBatch { samples: std::mem::take(&mut part.0), ticks: std::mem::take(&mut part.1) }])?;
                }
                part.0.extend(vms);
                part.1.extend(ticks.iter().filter(|t| t.fleet == fleet).cloned());
            }
            if !part.0.is_empty() {
                log.append(&[Effect::ResourceSampleBatch { samples: part.0, ticks: part.1 }])?;
            }
            continue;
        }
        if size + weight(e) > most { flush(&mut frame, &mut size)?; }
        size += weight(e);
        frame.push(e.clone());
    }
    flush(&mut frame, &mut size)
}

/// Append the workspace's new calls, under the node's ingest lock and against the fold
/// caught up under it. Returns how many records it wrote.
pub fn ingest_workspace(root: &Path, work: &Path, final_: bool) -> Result<usize> {
    // In the control root, shared by the host and node services (a workspace's
    // runtime/ may be the host's).
    let lock = capture::log_path(root).with_file_name("ingest.lock");
    let held = multiplet_kernel::fs::locked(&lock)?;
    crate::system::share(&lock, root);
    held.run(|| {
        let collected = collect(root, work, final_)?;
        append(root, &collected.effects)?;
        // Model calls as metrics (kernel::metrics), once each: the effects just appended.
        for e in &collected.effects {
            if let Effect::ModelCall(m) = e {
                if m.historical {
                    continue;
                }
                let failed = m.error.is_some() || m.status.is_some_and(|s| s >= 400);
                multiplet_kernel::metrics::MODEL_CALLS.inc(&[if failed { "error" } else { "ok" }]);
                multiplet_kernel::metrics::MODEL_CALL_SECONDS.observe(&[], m.latency_ns as f64 / 1e9);
                multiplet_kernel::metrics::MODEL_OUTPUT_TOKENS.add(&[&m.model], m.output_tokens as f64);
            }
        }
        let n = collected.effects.len();
        collected.commit();
        Ok(n)
    })
}

/// The VM readings of a node's ticks, summarized per VM and fleet over a window
/// (`usage.sample_window_s`) before they are appended: one record per VM per window.
#[derive(Default)]
pub struct SampleWindow {
    opened: Option<std::time::Instant>,
    vms: BTreeMap<(String, String), VmResourceSample>,
    fleets: BTreeMap<String, FleetTicks>,
}

impl SampleWindow {
    /// One fleet's readings of one tick.
    pub fn add(&mut self, samples: Vec<VmResourceSample>) {
        self.opened.get_or_insert_with(std::time::Instant::now);
        let mut totals: BTreeMap<String, u64> = BTreeMap::new();
        for s in samples {
            let rss = s.memory_rss_bytes;
            *totals.entry(s.fleet.clone()).or_default() += rss.unwrap_or(0);
            let v = self.vms.entry((s.fleet.clone(), s.vm.clone())).or_insert_with(|| VmResourceSample { samples: 0, ..VmResourceSample::new(&s.fleet, &s.vm) });
            v.samples += 1;
            if let Some(rss) = rss {
                v.memory_rss_bytes = Some(rss);
                v.memory_rss_max_bytes = Some(v.memory_rss_max_bytes.unwrap_or(0).max(rss));
                v.memory_rss_mib_sum = Some(v.memory_rss_mib_sum.unwrap_or(0) + rss / (1 << 20));
            }
            v.cpu_usage_ns = s.cpu_usage_ns.or(v.cpu_usage_ns);
            v.memory_limit_bytes = s.memory_limit_bytes.or(v.memory_limit_bytes);
            v.guaranteed_mib = s.guaranteed_mib.or(v.guaranteed_mib);
            v.granted_mib = s.granted_mib.or(v.granted_mib);
        }
        for (fleet, bytes) in totals {
            let t = self.fleets.entry(fleet.clone()).or_insert_with(|| FleetTicks { fleet, ..Default::default() });
            t.ticks += 1;
            t.memory_mib_sum += bytes / (1 << 20);
            t.memory_bytes_max = t.memory_bytes_max.max(bytes);
        }
    }

    /// The window's summary once it has lasted `usage.sample_window_s`, else None.
    pub fn take_due(&mut self) -> Option<Effect> {
        let window = std::time::Duration::from_secs_f64(multiplet_config::get().usage.sample_window_s);
        if self.opened?.elapsed() < window {
            return None;
        }
        self.opened = None;
        let samples = std::mem::take(&mut self.vms).into_values().collect();
        Some(Effect::ResourceSampleBatch { samples, ticks: std::mem::take(&mut self.fleets).into_values().collect() })
    }
}

/// A position among a fleet's model calls in the log: the start of a frame and the
/// index of the effect after the last one read. The first page starts at the
/// workspace's first call (the fold's `calls_from`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallCursor {
    pub offset: u64,
    pub index: usize,
}

/// Up to `limit` of the fleet's model call records after `after` (None: from the
/// first), in log order, and the cursor to continue from if more may follow. These
/// are the raw records the fold counts: their sums are the usage totals.
pub fn model_calls(root: &Path, work: &Path, after: Option<CallCursor>, limit: usize) -> Result<(Vec<ModelCall>, Option<CallCursor>)> {
    let fleet = capture::fleet_key(root, work)?;
    let fleet = fleet.as_str();
    let after = match after {
        Some(after) => after,
        None => match execution_meter::fleet_projection(root, fleet)?.snapshot().works.get(fleet).and_then(|w| w.calls_from) {
            Some(offset) => CallCursor { offset, index: 0 },
            None => return Ok((Vec::new(), None)),
        },
    };
    let log = super::fleets::log_for(root, super::fleets::of_key(fleet))?;
    let Some((frames, _)) = super::log::Frames::open(&log, after.offset)? else { return Ok((Vec::new(), None)) };
    let (mut out, mut start) = (Vec::new(), after.offset);
    for result in frames {
        let (frame, end) = result?;
        let skip = if start == after.offset { after.index } else { 0 };
        for (i, e) in frame.effects.into_iter().enumerate().skip(skip) {
            if let Effect::ModelCall(m) = e {
                if m.fleet == fleet {
                    out.push(m);
                    if out.len() == limit {
                        return Ok((out, Some(CallCursor { offset: start, index: i + 1 })));
                    }
                }
            }
        }
        start = end;
    }
    Ok((out, None))
}

/// Record a completed start or a stop that closed the fleet's usage, with its cause,
/// its duration up to now and its stages. The fold records an operation's kind once,
/// so a retried operation may record again.
pub fn record_lifecycle(root: &Path, work: &Path, kind: &str, cause: &str, operation_id: Option<String>, duration_ns: u64, stages: Vec<(String, u64)>) -> Result<()> {
    let fleet = capture::fleet_key(root, work)?;
    append(root, &[Effect::FleetLifecycle(FleetLifecycle { fleet, kind: kind.into(), cause: cause.into(), operation_id, duration_ns, stages })])
}

/// Record a Multiplet-owned span that ended now.
pub fn record_overhead(root: &Path, work: &Path, kind: &str, duration_ns: u64, vm: Option<String>) -> Result<()> {
    let fleet = capture::fleet_key(root, work)?;
    append(root, &[Effect::OverheadSpan(OverheadSpan { fleet, kind: kind.into(), duration_ns, vm })])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_contract9_run_names_its_calls_and_traces_by_instance() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run");
        let work = temp.path().join("run");
        assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&work).status().unwrap().success());
        let collected = collect_at(&Default::default(), &work, "f", true);
        let mut calls: Vec<_> = collected.effects.iter().filter_map(|e| match e { Effect::ModelCall(m) => Some(m.agent.as_str()), _ => None }).collect();
        calls.sort();
        assert_eq!(calls, ["alice", "alice/kid", "team.b_1"]);
        let mut traces: Vec<_> = collected.effects.iter().filter_map(|e| match e { Effect::TraceChunk(c) => Some(c.agent.as_str()), _ => None }).collect();
        traces.sort();
        assert_eq!(traces, ["alice", "alice/kid", "team.b_1"]);
    }
}
