//! Read-only views of a node's fleets: bounded reads of agent journals, traces and
//! blobs, observed agent state, lifecycle timings, and the operator CLI's ``overview``
//! and ``inspect``. Shared by the node API and the CLI; no HTTP and no side effects.
//!
//! The caller owns fleet access; agent membership comes from the durable identity
//! ledger, never a supplied path.

use crate::{
    storage::{read_json, Store},
    transcript_media::{self, open_file},
    Error, Result,
};
use regex::Regex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value as Json};
use std::{
    collections::{HashMap, HashSet},
    os::unix::fs::FileExt,
    path::Path,
    sync::LazyLock,
};
pub trait Controller: kernel::clock::Clock {
    /// Each fleet as its row names it (`{name, phase}`) and its overview entry, read on its own.
    fn list(&self) -> Result<Vec<(serde_json::Value, Result<serde_json::Value>)>>;
    fn resources(&self, fleet_spec: &serde_json::Value) -> Result<serde_json::Value>;
    fn configured(&self) -> Result<serde_json::Value>;
    /// The node backend's kind (`command`, `simulation`), if it names one.
    fn backend(&self) -> Option<String>;
    fn queue_hold(&self) -> Result<bool>;
    fn store(&self) -> &Store;
}
#[derive(Deserialize)]
struct Document { spec: Members }
#[derive(Deserialize)]
struct Members {
    #[serde(default)]
    agents: Vec<crate::memory_failures::FleetAgent>,
}
fn typed<T: DeserializeOwned>(value: &Json) -> Result<T> {
    T::deserialize(value).map_err(|e| Error::value(e.to_string()))
}
fn value(v: impl Serialize) -> Result<Json> {
    serde_json::to_value(v).map_err(|e| Error::value(e.to_string()))
}

/// The run's last observation (`agents/observed.json`, written by the harness launcher from the
/// run's status), its rows limited to the fleet's agents. An observation older than 15 s, or
/// of a fleet not running, marks every agent unhealthy; one that is not an object reads as empty.
pub fn observed(c: &dyn Controller, workspace: &str, phase: Option<crate::phases::Phase>, agents: &[crate::memory_failures::FleetAgent]) -> Result<Json> {
    let work = c.store().root.join(workspace);
    let mut v = match read_json(&work.join("agents/observed.json"), Json::Null)? {
        v @ Json::Object(_) => v,
        _ => Json::Object(Default::default()),
    };
    let running = phase == Some(crate::phases::Phase::Running);
    let fresh = v["at"].as_f64().is_some_and(|at| c.wall() - at <= 15.);
    if !running || !fresh {
        let state = if phase == Some(crate::phases::Phase::Stopped) { "stopped" } else { "unknown" };
        let rows = v.get_mut("agents").and_then(Json::as_array_mut).into_iter().flatten();
        for agent in rows.filter_map(Json::as_object_mut) {
            agent.insert("healthy".into(), false.into());
            agent.insert("state".into(), state.into());
        }
    }
    crate::agent_stops::overlay(&mut v, &work);
    crate::memory_failures::overlay(&mut v, agents, &work);
    // Model calls outstanding with none completing (model_stall): shown while it lasts.
    if let Some(stall) = running.then(|| crate::model_stall::view(&work, c.wall())).flatten() {
        v["model_stall"] = stall;
    }
    if let Some(rows) = v.get_mut("agents").and_then(Json::as_array_mut) {
        // The harness also reports internal services. Keep the last sample for each fleet agent.
        let mut members: HashSet<_> = agents.iter().map(|a| a.id.as_str()).collect();
        rows.reverse();
        rows.retain(|row| row["id"].as_str().is_some_and(|id| members.remove(id)));
        rows.reverse();
    }
    Ok(v)
}
mod lifecycle;
pub use lifecycle::{lifecycle_progress, lifecycle_timings, Progress, Status, Timing, TimingKind};


/// What [`overview`] shows of a fleet's spec.
#[derive(Deserialize)]
struct Listed {
    metadata: Metadata,
    spec: Shown,
}
#[derive(Deserialize)]
struct Metadata {
    labels: Option<Json>,
}
#[derive(Deserialize)]
struct Shown {
    agents: Vec<serde::de::IgnoredAny>,
    vms: Vec<serde::de::IgnoredAny>,
    priority: Json,
    state: Json,
    lifetime: Lifetime,
}
#[derive(Deserialize)]
struct Lifetime {
    seconds: Option<Json>,
}

/// The node's fleets and its capacity, backend and queue. Each fleet is answered on its
/// own: one whose record cannot be read is its row's `{name, phase}` with the `error`.
pub fn overview(c: &dyn Controller) -> Result<Json> {
    let fleets: Vec<Json> = c.list()?.into_iter()
        .map(|(mut row, record)| record.unwrap_or_else(|e| { row["error"] = e.to_string().into(); row }))
        .collect();
    Ok(Json::Object([
        ("fleets", Json::Array(fleets)),
        ("capacity", c.configured()?),
        ("backend", c.backend().into()),
        ("held", c.queue_hold()?.into()),
        ("run_next", c.store().setting("run_next", Json::Null)?),
        ("lifecycle_authority", value(crate::lifecycle_authority::status(c.store())?)?),
        ("at", c.wall().into()),
    ].into_iter().map(|(name, value)| (name.into(), value)).collect()))
}

/// One fleet as [`overview`] shows it: its record without the spec, what the spec says,
/// and what its agents were last observed doing unless it is stopped.
pub fn shown(c: &dyn Controller, fields: Json, document: &Json, workspace: &str, phase: crate::phases::Phase) -> Result<Json> {
    let Listed { metadata, spec } = typed(document)?;
    let shown = [
        ("agents", spec.agents.len().into()),
        ("vms", spec.vms.len().into()),
        ("resources", c.resources(document)?),
        ("command", multiplet_spec::fleet::command_of(&document["spec"])),
        ("labels", metadata.labels.unwrap_or_else(|| json!({}))),
        ("priority", spec.priority),
        ("desired", spec.state),
        ("duration_seconds", spec.lifetime.seconds.unwrap_or_default()),
        // A stopped fleet has no agents to observe: its folder is not read (a node keeps
        // thousands; `inspect` shows the last observation and why its agents stopped).
        ("observed", if phase == crate::phases::Phase::Stopped { json!({}) } else {
            let document: Document = typed(document)?;
            observed(c, workspace, Some(phase), &document.spec.agents)?
        }),
    ];
    let Json::Object(mut doc) = fields else { return Err(Error::value("a fleet record is an object")) };
    doc.shift_remove("spec");
    doc.extend(shown.map(|(k, v)| (k.to_owned(), v)));
    Ok(Json::Object(doc))
}
pub fn inspect(c: &dyn Controller, name: &str, workspace: &str, phase: crate::phases::Phase, mut fields: Json, spec: Json) -> Result<Json> {
    let document: Document = typed(&spec)?;
    let work = c.store().root.join(workspace);
    let of_fleet = ::store::operations::Filter { fleet: Some(name), ..Default::default() };
    let operations = c.store().connect(|db| Ok(::store::operations::find(db, &of_fleet, ::store::operations::Order::Recent, Some(100))?))?;
    let observed = observed(c, workspace, Some(phase), &document.spec.agents)?;
    fields.as_object_mut().ok_or_else(|| Error::value("a fleet record is an object"))?.insert("spec".into(), spec);
    Ok(Json::Object([
        ("fleet", fields),
        ("observed", observed),
        ("request_summary", value(crate::archives::request_summary(&work))?),
        ("health", read_json(&work.join("health.json"), Json::Null)?),
        ("events", value(c.store().connect(|db| Ok(::store::events::newest_of_fleet(db, name, 100)?))?)?),
        ("operations", value(&operations)?),
        ("lifecycle_progress", value(lifecycle_progress(&work, &operations)?)?),
        ("lifecycle_timings", value(lifecycle_timings(&work, &operations)?)?),
    ].into_iter().map(|(key, value)| (key.into(), value)).collect()))
}
pub fn has_agent(store: &Store, fleet: &str, agent: &str) -> Result<bool> {
    Ok(multiplet_spec::fleet::is_id(agent)
        && store.connect(|db| Ok(::store::identities::known(db, fleet, "agents", agent)?))?)
}

fn read_tail<T: DeserializeOwned>(
    base: &Path,
    parts: &[&str],
    limit: usize,
) -> kernel::Result<(Vec<T>, bool)> {
    let fd = match open_file(base, parts) {
        Err(e) if e.is_os() => return Ok((Vec::new(), false)),
        result => result?,
    };
    let size = fd.metadata()?.len();
    let start = size.saturating_sub(limit as u64);
    let mut bytes = vec![0; (size - start) as usize];
    let got = fd.read_at(&mut bytes, start)?;
    let rows = bytes[..got]
        .split(|&b| b == b'\n')
        .skip(usize::from(start > 0))
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    Ok((rows, start > 0))
}

pub fn read_tail_json(
    base: &Path,
    parts: &[&str],
    limit: usize,
) -> kernel::Result<Vec<Json>> {
    let (rows, _) = read_tail::<Json>(base, parts, limit)?;
    Ok(rows.into_iter().filter(Json::is_object).collect())
}

const TEXT_CAP: usize = 4096;
const MAX_TRANSCRIPT: i64 = 65536;

pub(crate) static BLOB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\x00blob:([0-9a-f]{64}):([0-9]+):([0-9]+)(?:\n)?\z").unwrap());

fn expand(
    value: &mut Json,
    agents: &Path,
    depth: usize,
) -> kernel::Result<bool> {
    match value {
        Json::String(text) => {
            let Some(reference) = BLOB.captures(text) else {
                return Ok(false);
            };
            let size = reference[2].parse::<u64>().unwrap_or(u64::MAX);
            let file = match open_file(agents, &["blobs", &reference[1]]) {
                Err(e) if e.is_os() => {
                    *text = "[blob unavailable]".into();
                    return Ok(true);
                }
                result => result?,
            };
            let mut bytes = vec![0; TEXT_CAP * 4];
            let read = file.read_at(&mut bytes, 0)?;
            *text = String::from_utf8_lossy(&bytes[..read]).into_owned();
            Ok(size > read as u64)
        }
        _ if depth > 32 => {
            *value = Json::Null;
            Ok(true)
        }
        Json::Array(items) => {
            let mut cut = items.len() > 200;
            items.truncate(200);
            for item in items {
                cut |= expand(item, agents, depth + 1)?;
            }
            Ok(cut)
        }
        Json::Object(fields) => {
            let mut cut = fields.len() > 200;
            let mut kept = 0;
            fields.retain(|_, _| {
                kept += 1;
                kept <= 200
            });
            for item in fields.values_mut() {
                cut |= expand(item, agents, depth + 1)?;
            }
            Ok(cut)
        }
        _ => Ok(false),
    }
}

#[derive(Deserialize)]
struct JournalEntry {
    clock_ms: Option<u64>,
    #[serde(flatten)]
    input: JournalInput,
}

#[derive(Deserialize)]
#[serde(tag = "input", rename_all = "snake_case")]
enum JournalInput {
    Reply {
        task: Option<u64>,
        ids: Option<Vec<u64>>,
        cut_off: Option<bool>,
    },
    ModelError {
        error: Option<String>,
    },
    Result {
        task: Option<u64>,
        outcome: Option<ToolOutcome>,
    },
    Event {
        name: Option<String>,
        payload: Option<Json>,
    },
}

#[derive(Default, Deserialize)]
struct ToolOutcome {
    status: Option<String>,
    #[serde(default)]
    value: Json,
}

#[derive(Deserialize)]
struct Generation {
    #[serde(rename = "t")]
    kind: TraceKind,
    task: u64,
    prompt_tokens: Option<u64>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum TraceKind {
    Generate,
    #[serde(other)]
    Other,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Assistant,
    Tool,
    Event,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Turn {
    Reply {
        tokens: usize,
        prompt_tokens: Option<u64>,
        cut_off: bool,
    },
    ModelError,
    ToolResult {
        status: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<transcript_media::Image>,
    },
    Event {
        name: Option<String>,
    },
}

#[derive(Serialize)]
struct TranscriptItem {
    role: Role,
    #[serde(flatten)]
    turn: Turn,
    clock_ms: Option<u64>,
    text: Option<String>,
    truncated: bool,
}

impl JournalEntry {
    fn render(
        self,
        agents: &Path,
        generations: &HashMap<u64, Option<u64>>,
    ) -> kernel::Result<TranscriptItem> {
        let (role, turn, mut value, expand_blobs) = match self.input {
            JournalInput::Reply { task, ids, cut_off } => (
                Role::Assistant,
                Turn::Reply {
                    tokens: ids.as_ref().map_or(0, Vec::len),
                    prompt_tokens: task.and_then(|id| generations.get(&id).copied().flatten()),
                    cut_off: cut_off.unwrap_or(false),
                },
                None,
                false,
            ),
            JournalInput::ModelError { error } => (
                Role::Assistant,
                Turn::ModelError,
                Some(Json::String(error.unwrap_or_default())),
                false,
            ),
            JournalInput::Result { task, outcome } => {
                let ToolOutcome { status, value } = outcome.unwrap_or_default();
                let tool = task.and_then(|task| transcript_media::describe(&value, task));
                (
                    Role::Tool,
                    Turn::ToolResult { status, tool },
                    Some(value),
                    true,
                )
            }
            JournalInput::Event { name, payload } => (
                Role::Event,
                Turn::Event { name },
                Some(payload.unwrap_or_default()),
                true,
            ),
        };
        let mut truncated = false;
        let text = if let Some(ref mut value) = value {
            if expand_blobs {
                truncated = expand(value, agents, 0)?;
            }
            let mut text = match value {
                Json::String(text) => std::mem::take(text),
                other => serde_json::to_string(other)?,
            };
            if let Some((offset, _)) = text.char_indices().nth(TEXT_CAP) {
                text.truncate(offset);
                truncated = true;
            }
            Some(text)
        } else {
            None
        };
        Ok(TranscriptItem {
            role,
            turn,
            clock_ms: self.clock_ms,
            text,
            truncated,
        })
    }
}

#[derive(Serialize)]
pub struct Transcript<'a> {
    agent_id: &'a str,
    items: Vec<TranscriptItem>,
    truncated: bool,
    reply_text_available: bool,
}

pub fn transcript<'a>(
    work: &Path,
    agent: &'a str,
    tail_bytes: i64,
) -> kernel::Result<Transcript<'a>> {
    if !(1024..=MAX_TRANSCRIPT).contains(&tail_bytes) {
        return Err(kernel::Error::invalid(format!(
            "tail_bytes must be between 1024 and {MAX_TRANSCRIPT}"
        )));
    }
    let limit = tail_bytes as usize;
    let dir = kernel::run_layout::dir(work, agent);
    let parts = |file| dir.split('/').chain([file]).collect::<Vec<_>>();
    let (journal, mut truncated) =
        read_tail::<JournalEntry>(work, &parts("journal.jsonl"), limit)?;
    let (trace, _) =
        read_tail::<Generation>(work, &parts("trace.jsonl"), 4 * limit)?;
    let generations = trace
        .into_iter()
        .filter(|row| row.kind == TraceKind::Generate)
        .map(|row| (row.task, row.prompt_tokens))
        .collect();
    let agents = work.join("agents");
    let mut items = Vec::new();
    let mut size = 0;
    for entry in journal.into_iter().rev() {
        let item = entry.render(&agents, &generations)?;
        size += serde_json::to_vec(&item)?.len() + 1;
        if size > limit && !items.is_empty() {
            truncated = true;
            break;
        }
        items.push(item);
    }
    items.reverse();
    Ok(Transcript {
        agent_id: agent,
        items,
        truncated,
        reply_text_available: false,
    })
}
