//! Read-only, bounded projection of a fleet's application message journals: the direct and
//! channel messages its agents received, deduplicated across recipients, newest first,
//! searchable and paged (node/api/SPEC.md "Messages").
use crate::transcript_media::open_file;
use kernel::{Error, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

/// Journal bytes one snapshot reads at most.
pub const BUDGET: u64 = 8 * 1024 * 1024;
/// Journal bytes one agent's read takes at most.
const READ_CAP: u64 = 4 * 1024 * 1024;
/// Where a first look at an agent's journal (without history) starts, before its end.
const TAIL: u64 = 16 * 1024;
/// Deliveries kept per fleet.
const KEPT: usize = 1000;
/// Fleets whose views are kept.
const VIEWS: usize = 16;
/// Characters of a message's text kept.
const TEXT: usize = 16384;
const HISTORY: &str = "Search and pages cover the latest 1,000 retained deliveries; older history may be omitted.";

/// An agent of the fleet as its spec names it.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Agent {
    pub id: String,
    #[serde(default)]
    pub app: Option<String>,
}

/// A page position: before the message ``(clock_ms, id)``.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    pub clock_ms: u64,
    pub id: String,
}

impl Cursor {
    /// ``<clock_ms>.<24 hex digits>``.
    pub fn parse(text: &str) -> Result<Cursor> {
        let bad = || Error::invalid("invalid message cursor");
        let (clock, id) = text.split_once('.').ok_or_else(bad)?;
        let digits = (1..=18).contains(&clock.len()) && clock.bytes().all(|c| c.is_ascii_digit());
        let hex = id.len() == 24 && id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
        if !digits || !hex {
            return Err(bad());
        }
        Ok(Cursor { clock_ms: clock.parse().map_err(|_| bad())?, id: id.to_owned() })
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.clock_ms, self.id)
    }
}

/// What a request asks of the messages.
#[derive(Clone, Debug, Default)]
pub struct Query {
    /// Items on the page (None: all).
    pub limit: Option<usize>,
    /// A channel's name, or ``@direct`` for direct messages only.
    pub channel: Option<String>,
    pub cursor: Option<Cursor>,
    /// Text searched in a message's text, sender, channel and recipients (case-insensitive).
    pub q: String,
    /// Only the counts and the head cursor.
    pub summary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Direct,
    Channel,
}

#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub id: String,
    pub kind: Kind,
    pub from: String,
    pub channel: Option<String>,
    pub text: String,
    pub clock_ms: Option<u64>,
    /// The agents it was delivered to (sorted).
    pub recipients: BTreeSet<String>,
    pub delivery_count: usize,
}

impl Message {
    fn cursor(&self) -> Cursor {
        Cursor { clock_ms: self.clock_ms.unwrap_or(0), id: self.id.clone() }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Channel {
    pub name: String,
    pub members: BTreeSet<String>,
    pub member_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub sampled_at: f64,
    /// Every channel registry journal was read to its end.
    pub registry_complete: bool,
    /// Every journal was read to its end.
    pub caught_up: bool,
    pub history: &'static str,
    pub head_cursor: Option<String>,
    pub filtered_count: usize,
    #[serde(flatten)]
    pub page: Option<Page>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Page {
    pub next_cursor: Option<String>,
    pub channels: Vec<Channel>,
    pub items: Vec<Message>,
}

/// A journal line the view reads (other lines and fields are ignored).
#[derive(Default, Deserialize)]
#[serde(default)]
struct Row {
    input: Option<String>,
    name: Option<String>,
    #[serde(deserialize_with = "clock")]
    clock_ms: Option<u64>,
    payload: Json,
}

fn clock<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<u64>, D::Error> {
    Ok(kernel::lenient::opt_int(d).unwrap_or(None).and_then(|n| u64::try_from(n).ok()))
}

/// A channel's members, per channel name, as one registry's journal has them.
type Book = BTreeMap<String, Vec<String>>;

fn book() -> Book {
    Book::from([("full_fleet".to_owned(), vec![])])
}

/// One fleet's view: where each journal was read to, the channel books, the deliveries.
#[derive(Default)]
struct View {
    cursors: HashMap<String, (u64, u64)>,
    books: BTreeMap<String, Book>,
    messages: VecDeque<((Kind, String, String), Message)>,
}

static CACHE: LazyLock<Mutex<VecDeque<(PathBuf, Arc<Mutex<View>>)>>> = LazyLock::new(Mutex::default);

pub fn clear() {
    CACHE.lock().clear()
}

impl View {
    /// The rows of ``agent``'s journal since the last read (the whole journal with
    /// ``history``, else its tail), at most ``budget`` bytes: (rows, bytes read, at its end).
    fn rows(&mut self, work: &Path, agent: &str, dir: &str, budget: u64, history: bool) -> Result<(Vec<Row>, u64, bool)> {
        let journal: Vec<&str> = dir.split('/').chain(["journal.jsonl"]).collect();
        let Ok(file) = open_file(work, &journal) else {
            return Ok((vec![], 0, true));
        };
        let stat = file.metadata()?;
        let old = self.cursors.get(agent).copied();
        let reset = old.is_none_or(|(ino, offset)| ino != stat.ino() || offset > stat.len());
        let mut offset = match old {
            Some((_, offset)) if !reset => offset,
            _ if history => 0,
            _ => stat.len().saturating_sub(TAIL),
        };
        let mut stream = BufReader::new(file);
        stream.seek(SeekFrom::Start(offset))?;
        if reset && offset != 0 {
            offset += stream.read_until(b'\n', &mut vec![])? as u64;
        }
        let mut data = vec![];
        stream.take(budget.min(READ_CAP)).read_to_end(&mut data)?;
        let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let pos = offset + end as u64;
        self.cursors.insert(agent.to_owned(), (stat.ino(), pos));
        let rows = data[..end]
            .split(|b| matches!(*b, b'\r' | b'\n'))
            .filter(|l| !l.is_empty())
            .filter_map(|line| serde_json::from_slice::<Row>(line).ok())
            .collect();
        if reset && history {
            self.books.insert(agent.to_owned(), book());
        }
        Ok((rows, data.len() as u64, pos >= stat.len()))
    }

    /// A channel registry's operation (create, join, leave).
    fn registry(&mut self, hub: &str, payload: &Payload) {
        let b = self.books.entry(hub.to_owned()).or_insert_with(book);
        let (Some(name), Some(who)) = (&payload.channel, &payload.from) else { return };
        let valid = (1..=128).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || b" _.-".contains(&c));
        if !valid {
            return;
        }
        let members = match payload.op.as_deref() {
            Some("create") => b.entry(name.clone()).or_default(),
            Some("join" | "leave") if b.contains_key(name) => b.get_mut(name).unwrap(),
            _ => return,
        };
        if payload.op.as_deref() == Some("leave") {
            members.retain(|m| m != who)
        } else if !members.contains(who) {
            members.push(who.clone())
        }
    }

    /// A message delivered to ``recipient``: one entry per message, however many received it.
    fn delivery(&mut self, recipient: &str, name: &str, clock_ms: Option<u64>, payload: &Payload) {
        let kind = match name {
            "channel_msg" => Kind::Channel,
            "message" => Kind::Direct,
            _ => return,
        };
        let Some(text) = &payload.text else { return };
        let sender = match kind {
            Kind::Channel => payload.from_member.clone(),
            Kind::Direct => payload.from.clone().or(Some("operator".into())),
        };
        let Some(sender) = sender else { return };
        let identity = payload.request.clone().or_else(|| payload.msg.clone())
            .unwrap_or_else(|| format!("{recipient}:{}", clock_ms.map_or("-".into(), |c| c.to_string())));
        let key = (kind, sender.clone(), identity);
        let idx = match self.messages.iter().position(|(k, _)| k == &key) {
            Some(i) => i,
            None => {
                let text_id = serde_json::to_string(&(name, &key.1, &key.2)).expect("strings");
                let digest = format!("{:x}", Sha256::digest(text_id.as_bytes()));
                self.messages.push_back((key, Message {
                    id: digest[..24].to_owned(),
                    kind,
                    from: sender,
                    channel: if kind == Kind::Channel { payload.channel.clone() } else { None },
                    text: text.chars().take(TEXT).collect(),
                    clock_ms,
                    recipients: BTreeSet::new(),
                    delivery_count: 0,
                }));
                self.messages.len() - 1
            }
        };
        let message = &mut self.messages[idx].1;
        message.recipients.insert(recipient.to_owned());
        message.delivery_count = message.recipients.len();
        while self.messages.len() > KEPT {
            self.messages.pop_front();
        }
    }
}

/// The payload fields a message or a registry operation carries (a field that is a
/// runtime blob reference is read from the agents' blobs).
#[derive(Default)]
struct Payload {
    channel: Option<String>,
    from: Option<String>,
    from_member: Option<String>,
    op: Option<String>,
    text: Option<String>,
    request: Option<String>,
    msg: Option<String>,
}

impl Payload {
    fn read(agents: &Path, payload: &Json) -> Option<Payload> {
        let fields = payload.as_object()?;
        let text = |k: &str| -> Option<String> {
            let s = fields.get(k)?.as_str()?;
            Some(blob_text(agents, s).unwrap_or_else(|| s.to_owned()))
        };
        // An identity that is not text is its JSON.
        let identity = |k: &str| match fields.get(k) {
            None | Some(Json::Null) | Some(Json::Bool(false)) => None,
            Some(Json::String(s)) if s.is_empty() => None,
            Some(Json::String(_)) => text(k),
            Some(other) => Some(other.to_string()),
        };
        Some(Payload {
            channel: text("channel"),
            from: text("from"),
            from_member: text("from_member"),
            op: text("op"),
            text: text("text"),
            request: identity("request"),
            msg: identity("_msg"),
        })
    }
}

/// The text a runtime blob reference (``\0blob:<sha256>:<size>:<n>``) stands for: the
/// first bytes of ``agents/blobs/<sha256>``, or a marker when it cannot be read.
fn blob_text(agents: &Path, text: &str) -> Option<String> {
    let m = crate::inspection::BLOB.captures(text)?;
    let Ok(file) = open_file(agents, &["blobs", &m[1]]) else { return Some("[blob unavailable]".into()) };
    let mut data = vec![0; TEXT * 4];
    let n = file.read_at(&mut data, 0).unwrap_or(0);
    data.truncate(n);
    Some(String::from_utf8_lossy(&data).into_owned())
}

fn view_of(work: &Path) -> Arc<Mutex<View>> {
    let mut cache = CACHE.lock();
    let view = match cache.iter().position(|(k, _)| k == work) {
        Some(i) => cache.remove(i).unwrap().1,
        None => Arc::default(),
    };
    cache.push_back((work.to_owned(), view.clone()));
    while cache.len() > VIEWS {
        cache.pop_front();
    }
    view
}

fn matches(m: &Message, needle: &str) -> bool {
    let mut fields = vec![m.text.as_str(), m.from.as_str(), m.channel.as_deref().unwrap_or("")];
    fields.extend(m.recipients.iter().map(String::as_str));
    fields.join("\n").to_lowercase().contains(needle)
}

/// The messages of the fleet at ``work`` (``agents``: its channel registries, ``app``
/// ``channel-hub``, and its agents), reading at most ``budget`` journal bytes.
pub fn snapshot(now: f64, work: &Path, agents: &[Agent], query: &Query, budget: u64) -> Result<Snapshot> {
    let needle = query.q.trim().to_lowercase();
    let view = view_of(work);
    let mut view = view.lock();
    let is_hub = |a: &Agent| a.app.as_deref() == Some("channel-hub");
    let order = agents.iter().filter(|a| is_hub(a)).chain(agents.iter().filter(|a| !is_hub(a)));
    let (mut registry_complete, mut caught_up, mut remaining) = (true, true, budget);
    let agents_dir = work.join("agents");
    let dirs = kernel::run_layout::Dirs::of(work);
    for agent in order {
        let hub = is_hub(agent);
        if remaining == 0 {
            caught_up = false;
            registry_complete &= !hub;
            continue;
        }
        let (rows, n, complete) = view.rows(work, &agent.id, &dirs.get(&agent.id), remaining, hub)?;
        remaining = remaining.saturating_sub(n);
        caught_up &= complete;
        if hub {
            registry_complete &= complete
        }
        for r in rows {
            if r.input.as_deref() != Some("event") {
                continue;
            }
            let Some(payload) = Payload::read(&agents_dir, &r.payload) else { continue };
            let name = r.name.as_deref().unwrap_or("");
            if hub && name == "channel_op" {
                view.registry(&agent.id, &payload)
            }
            view.delivery(&agent.id, name, r.clock_ms, &payload)
        }
    }
    let mut channels = BTreeMap::<String, BTreeSet<String>>::new();
    for book in view.books.values() {
        for (name, members) in book {
            channels.entry(name.clone()).or_default().extend(members.iter().cloned());
        }
    }
    let mut filtered: Vec<&Message> = view
        .messages
        .iter()
        .map(|(_, m)| m)
        .filter(|m| match query.channel.as_deref() {
            None | Some("") => true,
            Some("@direct") => m.kind == Kind::Direct,
            Some(c) => m.channel.as_deref() == Some(c),
        })
        .filter(|m| needle.is_empty() || matches(m, &needle))
        .collect();
    filtered.sort_by_key(|m| std::cmp::Reverse(m.cursor()));
    let mut snapshot = Snapshot {
        sampled_at: now,
        registry_complete,
        caught_up,
        history: HISTORY,
        head_cursor: filtered.first().map(|m| m.cursor().to_string()),
        filtered_count: filtered.len(),
        page: None,
    };
    if query.summary {
        return Ok(snapshot);
    }
    if let Some(before) = &query.cursor {
        filtered.retain(|m| &m.cursor() < before)
    }
    let end = query.limit.map_or(filtered.len(), |l| l.min(filtered.len()));
    let next_cursor = (end < filtered.len()).then(|| end.checked_sub(1).map(|i| filtered[i].cursor().to_string())).flatten();
    snapshot.page = Some(Page {
        next_cursor,
        channels: channels
            .into_iter()
            .map(|(name, members)| Channel { name, member_count: members.len(), members })
            .collect(),
        items: filtered[..end].iter().map(|m| (*m).clone()).collect(),
    });
    Ok(snapshot)
}
