//! Agent losses: every agent that stops, fails or gets stuck, recorded once with its cause.
//!
//! The fleet keeps running when an agent is lost; each loss is one ``incident.agent_lost`` with
//! the classified cause and its evidence. This module is the one place that reads why and
//! names the cause; the agent list, the node's health and the incident feed all use it.
//!
//! What the harness's observation (agents/observed.json) says is only a state. The reason is in
//! the agent's trace, its last record of one of:
//!
//! - an app stop: ``{"t": "stop", "value": {"reason": "loop_error", "error": ...}}`` (session.tsx:
//!   ``loop_error``, ``context_over_limit``, ...), or an app's own result (no reason: finished);
//! - an engine stop: ``{"t": "stop", "reason": "prompt_over_limit", "tokens": N}`` or
//!   ``max_turns``;
//! - an agent error (state ``failed``): ``{"t": "agent_error", "error": "panicked: ..."}``.
//!   Affordance fails a panicking agent alone (its worker serves the others); an agent
//!   that could not start, or whose worker died, has no trace record and its error is the
//!   harness log's ``<agent>: <error>`` line.
//!
//! An agent that errored and went idle is lost too: observed.json counts
//! each agent's ``handler_errors`` (an uncaught rejection, a failed ``model()`` render), and
//! one that is ``idle`` (nothing outstanding, so nothing will wake it) with any is recorded once
//! per count, its error the trace's last ``{"t": "handler_error", "error": ...}``.
//!
//! A stuck agent is one with a model call or a tool call outstanding (Affordance's ``model`` or
//! ``tool`` phase) that made no progress (its ``last_activity_ms``) for `harness.agent_stuck_s` while the harness
//! reports, counted from this harness's launch at the earliest (a resumed agent's last activity
//! may predate the pause). An ``idle`` agent waits for a message and a ``waiting`` one for its
//! own timer (``wait`` sleeps up to 1800 s): either is quiet by design, never stuck; a model
//! call being retried shows ``retrying``, which is progress.
//!
//! The host observation calls [`record`]: each new stop or stuck episode is read once, kept in
//! ``runtime/agent-stops.json`` and appended to the fleet's ledger as ``agent.stopped``,
//! ``agent.errored`` or ``agent.stuck``; a record with ``lost`` true is the loss, raised by the
//! controller as the one ``incident.agent_lost``. A stop seen again (a resume replays it, with a
//! new activity time) is the same loss, never a second incident. [`overlay`] adds ``stop``,
//! ``errored`` and ``stuck`` to agents wherever agents are shown, from that file alone.
//!
//! Evidence is bounded and never names a URL or a host: ``error`` is the scrubbed last error
//! text; ``evidence`` points at the agent's journal, trace and model captures (workspace paths).

use crate::{
    failures::Failures,
    memory_failures::{self, FleetAgent, Ledger},
};
use kernel::{run_layout, Result};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value as Json;
use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::LazyLock,
};

pub const STATE_FILE: &str = "runtime/agent-stops.json";

pub const HARNESS_LOG: &str = "runtime/harness.log";

const TAIL_BYTES: u64 = 65536;

pub const STOPPED_STATES: &[&str] = &["stopped", "stop", "done", "failed", "error", "fail"];

pub const EVIDENCE_MAX: usize = 300;

/// The phases with work outstanding that should finish (Affordance agent_outstanding_summary).
const BUSY: &[&str] = &["model", "tool"];

/// Why an agent stopped; every cause but ``finished`` is a loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    ContextOverLimit,
    OutOfMemory,
    Panicked,
    ModelError,
    BudgetExhausted,
    Cancelled,
    AppError,
    HandlerError,
    Stuck,
    Finished,
    #[serde(other)]
    Unknown,
}

impl Cause {
    pub fn name(self) -> &'static str {
        match self {
            Cause::ContextOverLimit => "context_over_limit",
            Cause::OutOfMemory => "out_of_memory",
            Cause::Panicked => "panicked",
            Cause::ModelError => "model_error",
            Cause::BudgetExhausted => "budget_exhausted",
            Cause::Cancelled => "cancelled",
            Cause::AppError => "app_error",
            Cause::Unknown => "unknown",
            Cause::HandlerError => "handler_error",
            Cause::Stuck => "stuck",
            Cause::Finished => "finished",
        }
    }
}

const FINISHED: &[&str] = &[
    "canceled", "cancelled", "complete", "completed", "done", "end", "ended", "exit", "finished", "goal",
    "max_turns", "pause", "paused", "shutdown", "stop", "stop_requested", "stopped", "task_complete",
];
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}
static CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)longer than the model's context length|maximum context length|context_length_exceeded|exceeds? the context window|prompt is too long")
});
static CONTEXT_SIZES: LazyLock<Regex> =
    LazyLock::new(|| regex(r"input \((\d+) tokens\) is longer than the model's context length \((\d+) tokens\)"));
static MODEL: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)\b(?:sglang|vllm|model|openai|anthropic)\b.*(?:HTTP \d{3}|timed out|refused|unreachable|reset)|HTTP 5\d\d")
});
static BUDGET: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)budget of \$?[\d.]+ cannot cover|budget (?:is )?exhausted"));
static CANCELLED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^\s*cancel+ed\b"));
static URL: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\b[a-z][a-z0-9+.-]*://\S+"));
static HOST: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)\b(?:\d{1,3}\.){3}\d{1,3}(?::\d+)?\b|\[[0-9a-f:]+\](?::\d+)?|\blocalhost(?::\d+)?\b|\b(?:[a-z0-9-]+\.)+(?:com|net|org|io|ai|dev|cloud|internal|local|lan|ts\.net)(?::\d+)?\b")
});

/// Error text fit to show: no URL or host, one line, at most ``limit`` characters.
pub fn evidence(f: &Failures, text: &str, limit: usize) -> String {
    let cleaned = f.scrub(&URL.replace_all(text, "<url>"));
    let text = HOST.replace_all(&cleaned, "<host>").split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    format!("{}…", text.chars().take(limit.saturating_sub(1)).collect::<String>())
}

/// The last lines of a file (at most its last 64 KiB); none when it cannot be read.
fn tail(path: &Path) -> Vec<Vec<u8>> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let end = f.seek(SeekFrom::End(0))?;
        f.seek(SeekFrom::Start(end.saturating_sub(TAIL_BYTES)))?;
        let mut buf = vec![];
        f.read_to_end(&mut buf)?;
        Ok(buf)
    };
    let buf = read().unwrap_or_default();
    buf.split(|b| *b == b'\n').flat_map(|l| l.split(|b| *b == b'\r')).map(<[u8]>::to_vec).collect()
}

enum TraceEvent {
    Stop(Stop),
    HandlerError { error: Option<String>, origin: Option<String> },
}

/// The last matching stop or handler error in the trace.
fn last_record(path: &Path, kinds: &[&str]) -> Option<TraceEvent> {
    let marks: Vec<Vec<u8>> = kinds.iter().map(|k| format!("\"{k}\"").into_bytes()).collect();
    tail(path).iter().rev().find_map(|line| {
        if !marks.iter().any(|m| line.windows(m.len()).any(|w| w == m)) {
            return None;
        }
        let row: Json = serde_json::from_slice(line).ok()?;
        let kind = row.get("t")?.as_str().filter(|k| kinds.contains(k))?;
        if kind == "handler_error" {
            let text = |k: &str| row.get(k)?.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
            return Some(TraceEvent::HandlerError { error: text("error"), origin: text("origin") });
        }
        let fields = row.get("value").filter(|v| v.is_object()).unwrap_or(&row);
        let reason = if kind == "agent_error" { kind } else {
            fields["reason"].as_str().filter(|s| !s.is_empty()).unwrap_or("finished")
        };
        Some(TraceEvent::Stop(Stop {
            reason: reason.into(), tokens: fields["tokens"].as_i64(), limit: fields["limit"].as_i64(),
            error: fields["error"].as_str().map(|s| head(s, 2000)),
        }))
    })
}

/// Why an agent stopped, as its trace says.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stop {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_int")]
    pub tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_int")]
    pub limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_text")]
    pub error: Option<String>,
}

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The agent's last stop in its trace (its instance's ``trace.jsonl``).
pub fn read_stop(path: &Path) -> Option<Stop> {
    let TraceEvent::Stop(stop) = last_record(path, &["stop", "agent_error"])? else { return None };
    Some(stop)
}

pub fn last_stop(work: &Path, id: &str) -> Option<Stop> {
    read_stop(&run_layout::file(work, id, "trace.jsonl"))
}

/// The harness log's last ``<agent>: <error>`` line for the agent.
pub fn logged_error(work: &Path, id: &str) -> Option<String> {
    let prefix = format!("{id}: ");
    tail(&work.join(HARNESS_LOG))
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix(prefix.as_bytes()).map(|s| head(&String::from_utf8_lossy(s), 2000)))
}

fn commas(digits: &str) -> String {
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i != 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The cause of a stop and its detail. ``failure`` is the agent's memory failure, when
/// its VM was killed for memory under it.
pub fn classify(f: &Failures, stop: Option<&Stop>, failure: Option<&str>) -> (Cause, Option<String>) {
    if let Some(failure) = failure.filter(|r| r.contains("out of memory")) {
        return (Cause::OutOfMemory, Some(failure.into()));
    }
    let Some(stop) = stop else { return (Cause::Unknown, None) };
    let reason = stop.reason.to_lowercase();
    let error = stop.error.as_deref().unwrap_or_default();
    if ["prompt_over_limit", "context_over_limit"].contains(&reason.as_str()) || CONTEXT.is_match(error) {
        let detail = if let Some(c) = CONTEXT_SIZES.captures(error) {
            format!("input {} tokens > context {}", commas(&c[1]), commas(&c[2]))
        } else if error.is_empty() {
            describe(f, stop)
        } else {
            evidence(f, error, 160)
        };
        return (Cause::ContextOverLimit, Some(detail));
    }
    if FINISHED.contains(&reason.as_str()) && error.is_empty() {
        return (Cause::Finished, None);
    }
    let cause = if error.contains("panicked") {
        Cause::Panicked
    } else if MODEL.is_match(error) {
        Cause::ModelError
    } else if BUDGET.is_match(error) {
        Cause::BudgetExhausted
    } else if CANCELLED.is_match(error) {
        Cause::Cancelled
    } else if !error.is_empty() || !matches!(reason.as_str(), "" | "unknown") {
        Cause::AppError
    } else {
        return (Cause::Unknown, None);
    };
    (cause, Some(evidence(f, if error.is_empty() { &reason } else { error }, 160)))
}

/// A stop in a sentence: ``Stopped: prompt over limit (250001 tokens > 245760)``.
pub fn describe(f: &Failures, stop: &Stop) -> String {
    let mut text = format!("Stopped: {}", stop.reason.replace('_', " "));
    if let Some(tokens) = stop.tokens {
        text.push_str(&format!(" ({tokens} tokens"));
        if let Some(limit) = stop.limit {
            text.push_str(&format!(" > {limit}"));
        }
        text.push(')');
    } else if let Some(error) = stop.error.as_deref().filter(|e| !e.is_empty()) {
        text.push_str(&format!(": {}", evidence(f, error, 160)));
    }
    text
}

fn replayed(error: Option<&str>) -> &str {
    let s = error.unwrap_or_default();
    s.strip_prefix("resume failed: ").unwrap_or(s)
}

/// Where a loss's evidence is, in the fleet's workspace.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Evidence {
    pub journal: String,
    pub trace: String,
    pub captures: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<&'static str>,
}

impl Evidence {
    fn of(work: &Path, id: &str, logged: bool) -> Self {
        let dir = run_layout::dir(work, id);
        Evidence {
            journal: format!("{dir}/journal.jsonl"),
            trace: format!("{dir}/trace.jsonl"),
            captures: format!("{}/", run_layout::captures_rel(work, id)),
            log: logged.then_some(HARNESS_LOG),
        }
    }
}

/// What ``runtime/agent-stops.json`` keeps of an agent: its last stop (with the activity
/// time it was seen at), its handler errors, or its stuck episode.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_int")]
    pub tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_int")]
    pub limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_text")]
    pub error: Option<String>,
    pub cause: Option<Cause>,
    pub at: f64,
    /// A stop: the agent's activity time when it was seen stopped (null when it had none).
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub activity_ms: Option<Option<f64>>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_int")]
    pub handler_errors: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient_number")]
    pub stuck_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

impl Entry {
    fn new(stop: &Stop, cause: Cause, at: f64) -> Self {
        let Stop { reason, tokens, limit, error } = stop.clone();
        Entry { reason, tokens, limit, error, cause: Some(cause), at, ..Entry::default() }
    }
}

/// One loss (or a finished stop) as the fleet's ledger records it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Loss {
    pub at: f64,
    pub kind: &'static str,
    pub fleet_uid: String,
    pub agent: String,
    #[serde(flatten)]
    pub stop: Stop,
    pub cause: Cause,
    pub lost: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub earlier_incarnation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler_errors: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<f64>,
    pub detail: String,
    pub evidence: Evidence,
}

/// The harness's observation (``agents/observed.json``), as far as losses read it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Observed {
    #[serde(deserialize_with = "lenient_number")]
    pub at: Option<f64>,
    #[serde(deserialize_with = "lenient_agents")]
    pub agents: Vec<ObservedAgent>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ObservedAgent {
    #[serde(deserialize_with = "lenient_text")]
    pub id: Option<String>,
    #[serde(deserialize_with = "lenient_text")]
    pub state: Option<String>,
    #[serde(deserialize_with = "lenient_number")]
    pub last_activity_ms: Option<f64>,
    #[serde(deserialize_with = "lenient_int")]
    pub handler_errors: Option<i64>,
    #[serde(deserialize_with = "lenient_int")]
    pub outstanding: Option<i64>,
}

impl ObservedAgent {
    pub fn status(&self) -> String {
        self.state.as_deref().unwrap_or_default().to_lowercase()
    }
}

/// ``runtime/affordance.json``, for each agent's prompt limit.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Affordance {
    #[serde(deserialize_with = "lenient_agents")]
    agents: Vec<AffordanceAgent>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct AffordanceAgent {
    #[serde(deserialize_with = "lenient_text")]
    id: Option<String>,
    #[serde(deserialize_with = "lenient_int")]
    max_prompt: Option<i64>,
}

fn read_state(work: &Path) -> BTreeMap<String, Entry> {
    let raw: BTreeMap<String, Json> = kernel::fs::read(&work.join(STATE_FILE)).ok().flatten().unwrap_or_default();
    raw.into_iter().filter_map(|(id, v)| Some((id, serde_json::from_value(v).ok()?))).collect()
}

/// Add ``stop``, ``errored`` and ``stuck`` from ``runtime/agent-stops.json`` to the agents of
/// the harness's observation, where its record is of the agent's current episode.
pub fn overlay(observed: &mut Json, work: &Path) {
    let state = read_state(work);
    if state.is_empty() {
        return;
    }
    let Some(rows) = observed.get_mut("agents").and_then(Json::as_array_mut) else { return };
    for a in rows.iter_mut().filter_map(Json::as_object_mut) {
        let Some(entry) = a.get("id").and_then(Json::as_str).and_then(|id| state.get(id)) else { continue };
        let activity = a.get("last_activity_ms").and_then(Json::as_f64);
        let status = a.get("state").and_then(Json::as_str).unwrap_or_default().to_lowercase();
        let handler_errors = a.get("handler_errors").and_then(Json::as_number).and_then(kernel::lenient::whole);
        let (key, drop) = if STOPPED_STATES.contains(&status.as_str()) {
            match entry.activity_ms {
                Some(seen) if seen.is_none() || seen == activity => ("stop", "activity_ms"),
                _ => continue,
            }
        } else if entry.handler_errors.is_some() && entry.handler_errors == handler_errors {
            ("errored", "")
        } else if entry.stuck_ms.is_some() && entry.stuck_ms == activity {
            ("stuck", "stuck_ms")
        } else {
            continue;
        };
        let mut shown = serde_json::to_value(entry).unwrap_or_default();
        if let Some(fields) = shown.as_object_mut() {
            fields.remove(drop);
        }
        a.insert(key.into(), shown);
    }
}

fn secs(ms: Option<f64>) -> Option<f64> {
    ms.filter(|ms| *ms > 0.0).map(|ms| ms / 1000.0)
}

/// Read each new stop, handler error or stuck episode of the fleet's agents once: keep it in
/// ``runtime/agent-stops.json`` and append it to the fleet's ledger. Returns what was appended.
#[allow(clippy::too_many_arguments)]
pub fn record(
    f: &Failures,
    ledger: &dyn Ledger,
    work: &Path,
    uid: &str,
    observed: &Observed,
    agents: &[FleetAgent],
    now: f64,
) -> Result<Vec<Loss>> {
    let mut state = read_state(work);
    // When the running harness was launched (its pins are written then).
    let launched = resources::harness_record::read(work).ok().and_then(|held| held.pins).map(|pins| pins.at);
    let fresh = observed.at.is_some_and(|at| now - at <= multiplet_config::get().driver.observation_stale_s);
    let mut limits: Option<HashMap<String, i64>> = None;
    let memory = memory_failures::records(work);
    let vm_of: HashMap<&str, Option<&str>> = agents.iter().map(|a| (a.id.as_str(), a.vm.as_deref())).collect();
    let mut out = vec![];
    let mut changed = false;
    let loss = |id: &str, stop: Stop, cause: Cause, detail: String, logged: bool| Loss {
        at: now,
        kind: "agent.stopped",
        fleet_uid: uid.into(),
        agent: id.into(),
        stop,
        cause,
        lost: true,
        stopped_at: None,
        earlier_incarnation: false,
        handler_errors: None,
        origin: None,
        phase: None,
        last_activity_at: None,
        detail,
        evidence: Evidence::of(work, id, logged),
    };
    for agent in &observed.agents {
        let Some(id) = agent.id.as_deref() else { continue };
        let status = agent.status();
        let activity = agent.last_activity_ms;
        let prior = state.get(id).cloned().unwrap_or_default();
        if STOPPED_STATES.contains(&status.as_str()) {
            if prior.activity_ms == Some(activity) {
                continue;
            }
            let mut stop = last_stop(work, id);
            let mut logged = false;
            if ["failed", "error", "fail"].contains(&status.as_str())
                && stop.as_ref().and_then(|s| s.error.as_deref()).is_none_or(str::is_empty)
            {
                if let Some(error) = logged_error(work, id).filter(|e| !e.is_empty()) {
                    logged = true;
                    stop = Some(Stop { reason: "agent_error".into(), error: Some(error), ..Stop::default() });
                }
            }
            let mut stop = stop.unwrap_or_else(|| Stop { reason: "unknown".into(), ..Stop::default() });
            if stop.reason == "prompt_over_limit" && stop.limit.is_none() {
                let limits = limits.get_or_insert_with(|| {
                    let config: Affordance =
                        kernel::fs::read(&work.join("runtime/affordance.json")).ok().flatten().unwrap_or_default();
                    config.agents.into_iter().filter_map(|a| Some((a.id?, a.max_prompt?))).collect()
                });
                stop.limit = limits.get(id).copied();
            }
            let vm = vm_of.get(id).copied().flatten();
            let failure = memory_failures::agent_failure(&memory, vm, &status, activity).and_then(|(_, f)| f);
            let (cause, _) = classify(f, Some(&stop), failure.as_ref().map(|f| f.reason));
            if let Some(error) = &stop.error {
                stop.error = Some(evidence(f, error, EVIDENCE_MAX));
            }
            let same = prior.activity_ms.is_some()
                && prior.cause == Some(cause)
                && replayed(prior.error.as_deref()) == replayed(stop.error.as_deref());
            let at = if same && prior.at != 0.0 { prior.at } else { now };
            state.insert(
                id.into(),
                Entry { activity_ms: Some(activity), ..Entry::new(&stop, cause, at) },
            );
            changed = true;
            if same {
                continue;
            }
            let earlier = launched.zip(activity).is_some_and(|(start, ms)| 0.0 < ms / 1000.0 && ms / 1000.0 < start);
            let detail = describe(f, &stop);
            out.push(Loss {
                lost: cause != Cause::Finished && !earlier,
                stopped_at: secs(activity),
                earlier_incarnation: earlier,
                ..loss(id, stop, cause, detail, logged)
            });
        } else if is_idle_status(&status) && agent.handler_errors.is_some_and(|n| n > 0) {
            let count = agent.handler_errors;
            if prior.handler_errors == count {
                continue;
            }
            let last = last_record(&run_layout::file(work, id, "trace.jsonl"), &["handler_error"]);
            let (error, origin) = match last {
                Some(TraceEvent::HandlerError { error, origin }) => (error, origin),
                _ => (None, None),
            };
            let text = error.unwrap_or_else(|| format!("{} handler errors", count.unwrap_or(0)));
            let error = evidence(f, &text, EVIDENCE_MAX);
            let stop = Stop { reason: "handler_error".into(), error: Some(error.clone()), ..Stop::default() };
            state.insert(
                id.into(),
                Entry { handler_errors: count, ..Entry::new(&stop, Cause::HandlerError, now) },
            );
            changed = true;
            out.push(Loss {
                kind: "agent.errored",
                handler_errors: count,
                origin,
                last_activity_at: secs(activity),
                ..loss(id, stop, Cause::HandlerError, format!("Errored and idle: {error}"), false)
            });
        } else if fresh && BUSY.contains(&status.as_str()) {
            let Some(at) = secs(activity) else { continue };
            let since = at.max(launched.unwrap_or(0.0));
            if now - since <= multiplet_config::get().harness.agent_stuck_s || (prior.stuck_ms.is_some() && prior.stuck_ms == activity) {
                continue;
            }
            let mut detail = format!("No progress for {} min while {status}", ((now - at) / 60.0).floor());
            if let Some(n) = agent.outstanding {
                detail.push_str(&format!(" ({n} outstanding)"));
            }
            let stop = Stop { reason: "stuck".into(), error: Some(detail.clone()), ..Stop::default() };
            state.insert(
                id.into(),
                Entry { stuck_ms: activity, phase: Some(status.clone()), ..Entry::new(&stop, Cause::Stuck, now) },
            );
            changed = true;
            out.push(Loss {
                kind: "agent.stuck",
                phase: Some(status),
                last_activity_at: Some(at),
                ..loss(id, stop, Cause::Stuck, detail, false)
            });
        }
    }
    if changed {
        kernel::fs::atomic_json(&work.join(STATE_FILE), &state)?;
    }
    for entry in &out {
        ledger.ledger_append(work, serde_json::to_value(entry)?)?;
    }
    Ok(out)
}

// Lenient readers for the harness's documents: a value of another type reads as absent.
fn lenient_number<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<f64>, D::Error> {
    Ok(match Json::deserialize(d)? {
        Json::Number(n) => n.as_f64(),
        _ => None,
    })
}
fn lenient_int<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<i64>, D::Error> {
    Ok(Json::deserialize(d)?.as_number().and_then(kernel::lenient::whole))
}
fn lenient_text<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    Ok(match Json::deserialize(d)? {
        Json::String(s) => Some(s),
        _ => None,
    })
}
fn lenient_agents<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> std::result::Result<Vec<T>, D::Error> {
    Ok(match Json::deserialize(d)? {
        Json::Array(items) => items.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect(),
        _ => vec![],
    })
}
fn is_idle_status(wire: &str) -> bool {
    matches!(wire, "idle")
}

/// A field that is there, null or not (``Some(None)`` for null).
fn present<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<Option<f64>>, D::Error> {
    Ok(Some(lenient_number(d)?))
}
