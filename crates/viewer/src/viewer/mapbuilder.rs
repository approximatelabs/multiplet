//! Fleet map builder: `MapBuilder`, fed every model call per agent, builds
//! the map files (textures, tiles, messages, agents, summary) as ``(path, bytes)``.
//! Used for a version packed without a current map and, extended, by the live viewer.
use multiplet_kernel::{Error, Result};
use crate::json::{self as codec, Json};
use crate::viewer::calls::{self, CallRecord};
use crate::viewer::fleetmap::MapMeta;
use multiplet_archive::layout;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Number};
use indexmap::IndexMap;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

pub const FORMAT: &str = "multiplet-fleet-map/v1";
pub const ROOT: &str = ".multiplet/derived/map";
pub const BINS: usize = 1000;
pub const LEVELS: [usize; 3] = [256, 1024, 4096];
pub const BLOCK: usize = 16;
pub const CHUNK: f64 = 900.0;
pub const NOTE: usize = 280;
pub const LABEL: usize = 160;
pub const MESSAGE: usize = 600;
pub const SAME_CLOCK: f64 = 5.0;
pub const CELL: usize = 3;
pub const EVENT_KINDS: [&str; 14] = ["shell", "plan", "talk", "post", "think", "read", "wait", "branch", "error", "other",
                                     "write", "result", "metric", "cancelled"];
/// Numeric order in a tile, with its names in the map summary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum EventKind { Shell, Plan, Talk, Post, Think, Read, Wait, Branch, Error, Other, Write, Result, Metric, Cancelled }

impl Serialize for EventKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> { s.serialize_u8(*self as u8) }
}

impl EventKind {
    pub(super) fn name(self) -> &'static str { EVENT_KINDS[self as usize] }

    pub(super) fn bit(self) -> u8 {
        match self { Self::Shell => 1, Self::Plan => 2, Self::Talk => 4, Self::Post => 8, Self::Write => 16, Self::Result => 32, Self::Error => 64, _ => 128 }
    }
}

fn kind_of(tool: &str) -> EventKind {
    match tool {
        "shell" => EventKind::Shell,
        "wait_process" | "wait_file" | "wait" => EventKind::Wait,
        "set_notes" | "set_todo" | "notes" | "todo" => EventKind::Plan,
        "send_message" | "send_channel_message" | "create_channel" | "join_channel" | "leave_channel" | "list_channels" => EventKind::Talk,
        "read_event" | "search_history" => EventKind::Read,
        "branch" | "return" | "branch_return" => EventKind::Branch,
        _ => EventKind::Other,
    }
}
const TRIVIAL: [&str; 39] = ["cd", "echo", "true", "false", "set", "export", "for", "do", "done", "then", "fi", "if", "else",
    "elif", "while", "printf", "exit", "local", "[", "test", "{", "}", "(", ")", "case", "esac", "in", "wait", "sleep", "time",
    "env", "nohup", "sudo", "exec", "source", ".", "read", "return", "break"];
const SOURCE: [&str; 23] = [".c", ".h", ".cc", ".cpp", ".hpp", ".py", ".rs", ".go", ".js", ".ts", ".sh", ".java", ".rb",
    ".patch", ".diff", ".md", ".txt", ".toml", ".yaml", ".yml", ".mk", ".s", ".S"];
const NOISE: [&str; 8] = ["/.cache/", "/var/log/", "/var/tmp/", "/etc/", "/run/", "/.git/", "/__pycache__/", "/node_modules/"];
static WORDS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"[\s'"=;|&<>()`,:/]+"#).unwrap());

/// Fleet agents carry the home VM prop, with a null value when they run without a VM.
pub(super) fn home_vm(record: &Json) -> Option<&Json> {
    record.get("props")?.get("home_vm")
}
/// Round `x` to `n` decimal places (round half to even).
pub fn round_n(x: f64, n: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.n$}").parse().unwrap_or(x)
}
/// ``round(x)`` to an integer, halves to even.
pub fn round_i(x: f64) -> i128 {
    x.round_ties_even() as i128
}

/// Whitespace collapsed, cut to n characters with an ellipsis.
pub fn short(text: &str, n: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= n { joined } else { joined.chars().take(n - 1).collect::<String>() + "…" }
}

/// How a tool call reads on the map.
pub fn label(name: &str, arguments: &Json) -> String {
    let field = |k: &str, default: &str| arguments.get(k).map_or_else(|| default.to_owned(), |v| codec::display(v).into_owned());
    let has_fields = arguments.as_object().is_some_and(|d| !d.is_empty());
    static CD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^(\s*cd\s+[^;&|]+?\s*(&&|;)\s*)+").unwrap());
    match name {
        "shell" => {
            let command = codec::display(arguments.get("command").unwrap_or(arguments));
            short(&CD.replace(&command, ""), LABEL)
        }
        "send_message" => format!("→ {}: {}", field("to", "null"), short(&field("text", ""), LABEL - 20)),
        "send_channel_message" => format!("→ #{}: {}", field("channel", "null"), short(&field("text", ""), LABEL - 20)),
        "create_channel" | "join_channel" | "leave_channel" => format!("{} #{}", name.replace('_', " "), field("channel", "null")),
        "set_notes" => format!("notes: {}", short(&field("text", ""), LABEL - 7)),
        "set_todo" => format!("todo: {}", short(&field("items", ""), LABEL - 6)),
        _ if name.starts_with("wait") => {
            let shown = if has_fields { short(&arguments.to_string(), 60) } else { String::new() };
            format!("{} {shown}", name.replace('_', " ")).trim().to_string()
        }
        _ => if has_fields { format!("{name} {}", short(&arguments.to_string(), LABEL.saturating_sub(name.chars().count()))) } else { name.to_string() },
    }
}

/// Program names a shell command runs.
pub fn programs(command: &str) -> Vec<String> {
    static HEREDOC: LazyLock<fancy_regex::Regex> = LazyLock::new(|| fancy_regex::Regex::new(r#"(?s)<<-?\s*['"]?(\w+)['"]?[^\n]*\n.*?\n\s*\1\b"#).unwrap());
    static REDIRECT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\d*>&\d*|&>|\d>").unwrap());
    static SPLIT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\|\||&&|[;|\n&]|\$\(|`").unwrap());
    static ASSIGN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap());
    static DURATION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^-?\d+[smh]?$").unwrap());
    static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_.+-]*$").unwrap());
    let command = HEREDOC.replace_all(command, " ").into_owned();
    let command = REDIRECT.replace_all(&command, " ").into_owned();
    let mut found = vec![];
    for segment in SPLIT.split(&command) {
        let mut words = shlex::split(segment).unwrap_or_else(|| segment.split_whitespace().map(str::to_string).collect());
        while words.first().is_some_and(|w| ASSIGN.is_match(w) || ["sudo", "time", "nohup", "env", "exec", "timeout"].contains(&w.as_str())) {
            words.remove(0);
            if words.first().is_some_and(|w| DURATION.is_match(w)) {
                words.remove(0);
            }
        }
        let Some(first) = words.first() else { continue };
        let name = first.rsplit('/').next().unwrap_or("").to_string();
        if !name.is_empty() && !TRIVIAL.contains(&name.as_str()) && NAME.is_match(&name) {
            found.push(name);
        }
    }
    found
}

/// ``name = value unit · note``.
pub fn metric_label(metric: &str, value: f64, unit: Option<&str>, note: Option<&str>) -> String {
    let mut t = format!("{metric} = {value}");
    if let Some(u) = unit.filter(|u| !u.is_empty()) { t += &format!(" {u}"); }
    if let Some(n) = note.filter(|n| !n.is_empty()) { t += &format!(" · {n}"); }
    short(&t, LABEL)
}

/// A Counter keeping insertion order (``most_common`` breaks ties by it).
#[derive(Default, Clone)]
pub struct Counter(pub IndexMap<String, i128>);
impl Counter {
    pub fn add(&mut self, k: &str, n: i128) {
        *self.0.entry(k.to_string()).or_insert(0) += n;
    }
    pub fn most_common(&self, n: Option<usize>) -> Vec<(String, i128)> {
        let mut v: Vec<(String, i128)> = self.0.iter().map(|(k, c)| (k.clone(), *c)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        if let Some(n) = n { v.truncate(n); }
        v
    }

}

/// An agent's row: as the live view reads it from the run folder's instances and as the
/// manifest keeps it (the packer's, with usage the map does not read).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(from = "String")]
pub enum Role { Agent, Service, Other }
impl From<String> for Role {
    fn from(role: String) -> Self {
        match role.as_str() {
            "agent" => Self::Agent, "service" => Self::Service, _ => Self::Other,
        }
    }
}

#[derive(Deserialize, Clone, Default)]
pub struct Member {
    pub id: String,
    #[serde(default)] pub dir: Option<String>, #[serde(default)] pub role: Option<Role>,
    #[serde(default)] pub vm: Json, #[serde(default)] pub model: Json, #[serde(default)] pub profile: Json, #[serde(default, deserialize_with = "calls::lenient")] pub tokenizer: Option<String>,
}

impl Member {
    /// Its instance's folder: manifests before contract 9 have no `dir` (the instance was named by its directory).
    pub fn dir(&self) -> String {
        self.dir.clone().unwrap_or_else(|| format!("agents/{}", self.id))
    }
}

/// ``_Agent``: one agent's calls and events, in absolute time until the run's start is known.
#[derive(Default, Clone)]
pub struct Agent {
    pub index: usize,
    pub row: Member,
    pub ct: Vec<f64>, pub cd: Vec<f64>, pub cs: Vec<i128>, pub ck: Vec<EventKind>, pub cq: Vec<f64>,
    pub ci: Vec<i128>, pub cc: Vec<i128>, pub co: Vec<i128>, pub cm: Vec<i128>,
    pub et: Vec<f64>, pub ek: Vec<EventKind>, pub es: Vec<i128>, pub ed: Vec<f64>,
    pub labels: Vec<String>,
    pub kinds: Counter, pub peers: Counter,
    pub commands: i128, pub sent: i128, pub received: i128, pub compactions: i128, pub summaries: i128,
    pub peak: i128, pub longest: i128, pub errors: i128,
    pub model_seconds: f64,
    pub notes: Option<(f64, String)>, pub todo: Option<(f64, String)>,
    pub previous_total: i128,
    pub uses_tools: bool,
    exact_j: Vec<f64>, exact_o: Vec<f64>, call_j: Vec<f64>, call_o: Vec<f64>,
    extra: Vec<String>,
    order: Vec<usize>,
}

fn bisect_right(v: &[f64], x: f64) -> usize {
    v.partition_point(|y| *y <= x)
}
fn bisect_left(v: &[f64], x: f64) -> usize {
    v.partition_point(|y| *y < x)
}

impl Agent {
    pub fn new(index: usize, row: Member) -> Agent {
        Agent { index, row, ..Default::default() }
    }
    /// A journal-clock time in wall time.
    pub fn wall(&self, t: f64) -> f64 {
        if !self.exact_j.is_empty() {
            return t + self.exact_o[bisect_right(&self.exact_j, t).saturating_sub(1)];
        }
        let n = self.call_j.len();
        if n == 0 {
            return t;
        }
        let i = bisect_right(&self.call_j, t);
        if i == 0 || i == n {
            return t + self.call_o[i.min(n - 1)];
        }
        if (self.call_o[i] - self.call_o[i - 1]).abs() <= SAME_CLOCK {
            return t + self.call_o[i - 1];
        }
        self.call_j[i] + self.call_o[i]
    }
    pub fn anchor(&mut self, clock_s: f64, wall_s: f64, exact: bool) {
        let (j, o) = if exact { (&mut self.exact_j, &mut self.exact_o) } else { (&mut self.call_j, &mut self.call_o) };
        let i = j.partition_point(|y| *y <= clock_s);
        j.insert(i, clock_s);
        o.insert(i, wall_s - clock_s);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn call(&mut self, at: f64, seconds: f64, seq: i128, kind: EventKind, (input, cached, output): (i128, i128, i128), cost: i128, queue: f64) {
        self.ct.push(at); self.cd.push(seconds); self.cs.push(seq); self.ck.push(kind); self.cq.push(queue);
        self.ci.push(input); self.cc.push(cached); self.co.push(output); self.cm.push(cost);
    }
    pub fn event(&mut self, t: f64, kind: EventKind, label: String, seq: i128, seconds: Option<f64>) {
        self.et.push(t); self.ek.push(kind); self.es.push(seq); self.labels.push(label);
        self.ed.push(seconds.unwrap_or(-1.0));
    }
}

/// A channel's members and messages.
#[derive(Default, Clone, Serialize)]
pub struct Channel {
    pub messages: i128,
    pub members: BTreeSet<String>,
    pub created_by: Option<String>,
}

/// A message: (at, sender index, to, text, seq).
pub type Message = (f64, usize, String, String, Option<i128>);

/// The agent a result belongs to.
pub fn result_owner(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.splitn(6, '/').collect();
    (parts.len() > 4 && parts[0] == "volumes" && parts[2] == "results").then(|| parts[3].to_string())
}

/// ``MapBuilder``: every model call fed with ``add``; ``build`` returns the map files.
pub struct MapBuilder {
    pub by: IndexMap<String, Agent>,
    pub commands: Counter,
    pub tools: Counter,
    pub msgs: Vec<Message>,
    pub channels: BTreeMap<String, Channel>,
    posts: BTreeSet<(usize, String)>,
    late: Vec<(f64, String, String)>,
    /// [path, size, mtime, writer time, writer index]
    pub written: Vec<(String, f64, f64, Option<f64>, Option<usize>)>,
    names: HashMap<String, Vec<(f64, usize)>>,
    /// Live run state: agents' columns kept in time order and the
    /// textures, tiles and lines kept current as calls arrive.
    pub live: Option<crate::viewer::live_map::LiveState>,
}

impl MapBuilder {
    pub fn new(agents: &[Member], written: Vec<(String, f64, f64)>) -> MapBuilder {
        let mut b = MapBuilder { by: IndexMap::new(), commands: Counter::default(), tools: Counter::default(), msgs: vec![],
                                 channels: BTreeMap::new(), posts: BTreeSet::new(), late: vec![], written: vec![], names: HashMap::new(), live: None };
        for a in agents {
            b.add_agent(a);
        }
        let mut written = written;
        written.sort_by(|x, y| x.2.partial_cmp(&y.2).unwrap_or(std::cmp::Ordering::Equal));
        b.written = written.into_iter().map(|(p, s, m)| (p, s, m, None, None)).collect();
        for (i, (path, _, mtime, _, _)) in b.written.iter().enumerate() {
            if result_owner(path).is_some() {
                continue;
            }
            let name = path.rsplit('/').next().unwrap_or("").to_string();
            b.names.entry(name).or_default().push((*mtime, i));
        }
        b
    }

    /// Catching up is over: the volume files' names stop attributing writes.
    pub fn clear_names(&mut self) {
        self.names.clear();
    }

    pub fn add_agent(&mut self, row: &Member) -> bool {
        if row.role.as_ref().is_some_and(|r| *r != Role::Agent) || self.by.contains_key(&row.id) {
            return false;
        }
        self.by.insert(row.id.clone(), Agent::new(self.by.len(), row.clone()));
        if let Some(live) = self.live.as_mut() {
            live.agent_added(self.by.len());
        }
        true
    }

    /// An agent's call: appended (packing) or inserted in time order (a live run), and
    /// on a live map its texture and tile updated (``_LiveAgent.call``).
    #[allow(clippy::too_many_arguments)]
    pub fn call_on(&mut self, aid: &str, at: f64, seconds: f64, seq: i128, kind: EventKind, tokens: (i128, i128, i128), cost: i128, queue: f64) {
        let p = self.by.get_mut(aid).unwrap();
        match self.live.as_mut() {
            None => p.call(at, seconds, seq, kind, tokens, cost, queue),
            Some(live) => {
                let k = p.ct.partition_point(|x| *x <= at);
                p.ct.insert(k, at); p.cd.insert(k, seconds); p.cs.insert(k, seq); p.ck.insert(k, kind); p.cq.insert(k, queue);
                p.ci.insert(k, tokens.0); p.cc.insert(k, tokens.1); p.co.insert(k, tokens.2); p.cm.insert(k, cost);
                live.call_added(p.index, at, seconds, tokens.2 as f64, queue);
            }
        }
    }

    /// An agent's event: appended or inserted in time order (``_LiveAgent.event``).
    pub fn event_on(&mut self, aid: &str, t: f64, kind: EventKind, label: String, seq: i128, seconds: Option<f64>) {
        let p = self.by.get_mut(aid).unwrap();
        match self.live.as_mut() {
            None => p.event(t, kind, label, seq, seconds),
            Some(live) => {
                let k = p.et.partition_point(|x| *x <= t);
                p.et.insert(k, t); p.ek.insert(k, kind); p.es.insert(k, seq); p.ed.insert(k, seconds.unwrap_or(-1.0)); p.labels.insert(k, label);
                live.event_added(p.index, t, kind, seconds);
            }
        }
    }

    /// One decoded call of agent ``aid``.
    pub fn add(&mut self, aid: &str, r: &CallRecord) {
        let Some(p) = self.by.get_mut(aid) else { return };
        let f = |n: &Option<Number>| n.as_ref().and_then(Number::as_f64);
        let admission = r.admission_s.unwrap_or(0.0);
        if let (Some(clock), Some(at)) = (f(&r.clock_ms), f(&r.at)) {
            p.anchor(clock / 1000.0, at - admission, false);
        }
        let at = f(&r.at).unwrap_or_else(|| p.ct.last().copied().unwrap_or(0.0));
        let seconds = f(&r.seconds).unwrap_or(0.0);
        let (done, seq) = (at + seconds, r.seq);
        let made = r.reply.as_ref().map_or(&[][..], |reply| &reply.tool_calls[..]);
        p.uses_tools = p.uses_tools || made.iter().any(|c| !c.arguments.is_null());
        let kind = match (made.first(), &r.reply, r.status.as_deref()) {
            (Some(first), _, _) => kind_of(first.name.as_deref().unwrap_or_default()),
            (None, Some(_), _) => EventKind::Think,
            (None, None, Some("cancelled")) => EventKind::Cancelled,
            _ => EventKind::Error,
        };
        let prompt = r.prompt.view().unwrap_or_default();
        p.compactions += i128::from(prompt.from.is_some_and(|from| p.previous_total != 0 && (from as i128) < p.previous_total.saturating_sub(1)));
        p.previous_total = prompt.total;
        let cost = r.cost_microdollars.as_ref().map_or(0, calls::whole);
        let tokens = r.tokens.ints();
        self.call_on(aid, at - admission, seconds + admission, seq, kind, tokens, cost, r.queue_s.or(r.admitted_queue_s).map(|q| q.min(seconds + admission)).unwrap_or(-1.0));
        let p = self.by.get_mut(aid).unwrap();
        p.peak = p.peak.max(tokens.0);
        p.longest = p.longest.max(tokens.2);
        p.model_seconds += seconds + admission;
        if kind == EventKind::Error {
            p.errors += 1;
        }
        fn content(m: &Json) -> &Json { m.get("content").or_else(|| m.get(1)).unwrap_or(&Json::Null) }
        let users = prompt.messages.iter().filter(|m| m.get("role").or_else(|| m.get(0)).is_some_and(|v| v == "user")).filter_map(|m| content(m).as_str());
        self.by.get_mut(aid).unwrap().received += users.map(|c| c.matches("[message from ").count() as i128).sum::<i128>();
        if let Some(t) = r.reply.as_ref().map(|reply| &reply.text).filter(|t| codec::has_content(t)) {
            if made.iter().all(|c| c.arguments.is_null()) {
                let maintenance = prompt.maintenance || prompt.messages.iter().any(|m| codec::display(content(m)).contains("[Context maintenance"));
                let prefix = if maintenance { "summarized its context: " } else { "wrote: " };
                self.event_on(aid, done, EventKind::Think, format!("{prefix}{}", short(&codec::display(t), LABEL - 24)), seq, None);
                if maintenance {
                    self.by.get_mut(aid).unwrap().summaries += 1;
                }
            }
        }
        if kind == EventKind::Error {
            self.event_on(aid, at, EventKind::Error, short(&r.error.to_string(), LABEL), seq, None);
        } else if kind == EventKind::Cancelled {
            let reason = r.cancelled.as_ref().map_or("", |c| &c.reason);
            self.event_on(aid, done, EventKind::Cancelled, short(&format!("cancelled: {reason}"), LABEL), seq, None);
        }
        // Each tool at its real start where the trace has it, matched by name in order.
        let mut runs: HashMap<&str, Vec<&calls::Tool>> = HashMap::new();
        for t in r.tools.iter().flatten().rev() {
            runs.entry(&t.name).or_default().push(t);
        }
        for c in made {
            let name = c.name.as_deref().filter(|n| !n.is_empty()).unwrap_or("?");
            let run = runs.get_mut(name).and_then(Vec::pop);
            self.tool(aid, run.map_or(done, |t| t.at), seq, name, &c.arguments, run.and_then(|t| t.seconds));
        }
    }

    /// A tool known only after its call.
    pub fn tool_ran(&mut self, aid: &str, seq: i128, at: f64, name: &str, first: &str, seconds: Option<f64>) {
        let Some(p) = self.by.get_mut(aid) else { return };
        if let Some(i) = (0..p.cs.len()).rev().find(|i| p.cs[*i] == seq) {
            p.ck[i] = kind_of(first);
        }
        self.tool(aid, at, seq, name, &Json::Null, seconds);
    }

    /// A tool call's event and what it tells.
    fn tool(&mut self, aid: &str, t: f64, seq: i128, name: &str, args: &Json, seconds: Option<f64>) {
        let k = kind_of(name);
        self.tools.add(name, 1);
        let shown_kind = if name == "send_channel_message" { EventKind::Post } else { k };
        let mut message = None;
        {
            let p = self.by.get_mut(aid).unwrap();
            p.kinds.add(k.name(), 1);
            if name == "shell" {
                p.commands += 1;
            }
        }
        if args.is_null() {
            self.event_on(aid, t, shown_kind, name.replace('_', " "), seq, seconds);
            return;
        }
        self.event_on(aid, t, shown_kind, label(name, args), seq, seconds);
        let field = |k: &str| args.get(k);
        let shown = |k: &str, default: &str| field(k).map_or_else(|| default.to_owned(), |v| codec::display(v).into_owned());
        let index = self.by[aid].index;
        match name {
            "shell" => {
                let command = field("command").and_then(|v| v.as_str()).unwrap_or_default();
                for prog in programs(command) {
                    self.commands.add(&prog, 1);
                }
                self.writer(t, index, command);
            }
            "set_notes" => if let Some(v) = field("text").filter(|v| codec::has_content(v)) { self.by.get_mut(aid).unwrap().notes = Some((t, codec::display(v).into_owned())); },
            "set_todo" => if let Some(v) = field("items").filter(|v| codec::has_content(v)) { self.by.get_mut(aid).unwrap().todo = Some((t, codec::display(v).into_owned())); },
            "send_message" => {
                let to = shown("to", "null");
                message = Some((t, index, to.clone(), short(&shown("text", ""), MESSAGE), Some(seq)));
                let p = self.by.get_mut(aid).unwrap();
                p.sent += 1;
                p.peers.add(&to, 1);
            }
            "send_channel_message" => {
                let channel = format!("#{}", shown("channel", "null"));
                message = Some((t, index, channel.clone(), short(&shown("text", ""), MESSAGE), Some(seq)));
                self.by.get_mut(aid).unwrap().sent += 1;
                let e = self.channels.entry(channel).or_default();
                e.messages += 1;
                e.members.insert(aid.to_string());
            }
            "create_channel" | "join_channel" => {
                let e = self.channels.entry(format!("#{}", shown("channel", "null"))).or_default();
                e.members.insert(aid.to_string());
                if name == "create_channel" && e.created_by.is_none() {
                    e.created_by = Some(aid.to_string());
                }
            }
            _ => {}
        }
        if let Some(m) = message {
            self.message(m);
        }
    }

    pub fn message(&mut self, m: Message) {
        match self.live.as_mut() {
            None => self.msgs.push(m),
            Some(live) => {
                let receiver = self.by.get(&m.2).map(|r| r.index);
                live.message(&mut self.msgs, m, receiver);
            }
        }
    }

    /// An exact anchor of an agent's journal clock.
    pub fn clock(&mut self, aid: &str, clock_ms: f64, wall_ms: f64) {
        if let Some(p) = self.by.get_mut(aid) {
            p.anchor(clock_ms / 1000.0, wall_ms / 1000.0, true);
        }
    }

    /// A message an agent's journal says it received.
    pub fn delivery(&mut self, aid: &str, entry: &calls::Delivery) {
        let (payload, channel) = (&entry.payload, entry.name == calls::Posting::ChannelMsg);
        let Some(from) = (if channel { &payload.from_member } else { &payload.from }) else { return };
        let Some(sender) = self.by.get(from) else { return };
        if sender.uses_tools || !self.by.contains_key(aid) {
            return;
        }
        let sender_index = sender.index;
        let mut to = aid.to_string();
        if channel {
            let request = payload.request.as_ref().or(payload.msg.as_ref()).map(|r| r.to_string()).unwrap_or_default();
            if !self.posts.insert((sender_index, request)) {
                return;
            }
            to = format!("#{}", payload.channel);
            let c = self.channels.entry(to.clone()).or_default();
            c.messages += 1;
            c.members.insert(from.clone());
        } else {
            self.by.get_mut(from).unwrap().peers.add(&to, 1);
        }
        self.by.get_mut(from).unwrap().sent += 1;
        let at = self.by[aid].wall(entry.clock_ms / 1000.0);
        self.message((at, sender_index, to, short(&payload.text, MESSAGE), None));
    }

    /// A marker on its agent's line.
    pub fn metric(&mut self, at: Option<f64>, aid: &str, label: String) {
        if let (true, Some(at)) = (self.by.contains_key(aid), at) {
            if self.live.is_some() {
                self.event_on(aid, at, EventKind::Metric, label, -1, None);
            } else {
                self.late.push((at, aid.to_string(), label));
            }
        }
    }

    fn writer(&mut self, at: f64, index: usize, command: &str) {
        if let Some(live) = self.live.as_mut() {
            live.remember_words(at, index, command);
        }
        if self.names.is_empty() || command.is_empty() {
            return;
        }
        let words: BTreeSet<&str> = WORDS.split(command).collect();
        for word in words {
            for (mtime, i) in self.names.get(word).cloned().unwrap_or_default() {
                if at - 5.0 <= mtime && mtime <= at + 120.0 {
                    let f = &mut self.written[i];
                    if f.3.is_none_or(|w| at > w) {
                        f.3 = Some(at);
                        f.4 = Some(index);
                    }
                }
            }
        }
    }

    /// Every file of the map, the summary last.
    pub fn build(&mut self, db: &rusqlite::Connection, run: &Json, totals: &Json, models: &Json, metrics: &super::metrics::MetricCounts) -> Result<Vec<(String, Vec<u8>)>> {
        let ids: Vec<String> = self.by.keys().cloned().collect();
        let mut agents: Vec<Agent> = self.by.values().cloned().collect();
        let n = agents.len();
        let starts: Vec<f64> = agents.iter().filter(|p| !p.ct.is_empty()).map(|p| p.ct[0]).collect();
        let t0 = starts.iter().copied().fold(f64::INFINITY, f64::min);
        let t0 = if starts.is_empty() { 0.0 } else { t0 };
        let ends: Vec<f64> = agents.iter().filter(|p| !p.ct.is_empty())
            .map(|p| p.ct.iter().zip(&p.cd).map(|(s, d)| s + d).fold(f64::NEG_INFINITY, f64::max) - t0).collect();
        let duration = round_n(if ends.is_empty() { 0.0 } else { ends.iter().copied().fold(f64::NEG_INFINITY, f64::max) }, 2);
        let d = if duration == 0.0 { 1.0 } else { duration };
        let rel = |t: f64| round_n(t - t0, 2);
        let mut out: Vec<(String, Vec<u8>)> = vec![];

        // writes to the volumes become stations on the writer's line
        let mut writes: Vec<(f64, String, f64)> = vec![];
        let labelled: Vec<usize> = agents.iter().map(|p| p.et.len()).collect();
        for p in agents.iter_mut() { p.extra.clear(); }
        for (path, size, mtime, _, writer) in self.written.clone() {
            writes.push((round_n(mtime - t0, 1), path.clone(), size));
            let aid = result_owner(&path);
            let owner = match &aid { Some(a) => self.by.get_index_of(a.as_str()), None => writer };
            if let Some(o) = owner {
                let result = aid.is_some();
                let p = &mut agents[o];
                p.et.push(mtime); p.ek.push(if result { EventKind::Result } else { EventKind::Write }); p.es.push(-1); p.ed.push(-1.0);
                p.extra.push(format!("{}{path}", if result { "▸ " } else { "✎ " }));
            }
        }
        for (at, aid, text_) in self.late.clone() {
            let o = self.by.get_index_of(aid.as_str()).unwrap();
            let p = &mut agents[o];
            p.et.push(at); p.ek.push(EventKind::Metric); p.es.push(-1); p.ed.push(-1.0);
            p.extra.push(text_);
        }
        // calls and events in time order (stable)
        for p in agents.iter_mut() {
            let mut calls: Vec<usize> = (0..p.ct.len()).collect();
            calls.sort_by(|a, b| p.ct[*a].partial_cmp(&p.ct[*b]).unwrap_or(std::cmp::Ordering::Equal));
            macro_rules! reorder { ($($f:ident),*) => { $( p.$f = calls.iter().map(|i| p.$f[*i]).collect(); )* } }
            reorder!(ct, cd, cs, ck, cq, ci, cc, co, cm);
            let mut order: Vec<usize> = (0..p.et.len()).collect();
            order.sort_by(|a, b| p.et[*a].partial_cmp(&p.et[*b]).unwrap_or(std::cmp::Ordering::Equal));
            p.et = order.iter().map(|i| p.et[*i]).collect();
            p.ek = order.iter().map(|i| p.ek[*i]).collect();
            p.es = order.iter().map(|i| p.es[*i]).collect();
            p.ed = order.iter().map(|i| p.ed[*i]).collect();
            p.order = order;
        }
        let labels_of = |p: &Agent, labelled: usize| -> Vec<String> {
            let mut every: Vec<String> = if labelled > 0 { p.labels.clone() } else { vec![] };
            every.extend(p.extra.iter().cloned());
            p.order.iter().map(|i| every[*i].clone()).collect()
        };
        let index: HashMap<String, usize> = ids.iter().enumerate().map(|(i, a)| (a.clone(), i)).collect();
        let mut messages = self.msgs.clone();
        messages.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)).then(a.3.cmp(&b.3)).then(a.4.cmp(&b.4)));
        let chunks = (1usize).max((d / CHUNK).floor() as usize + 1);
        let blocks = (1usize).max(n.div_ceil(BLOCK));

        // ---- textures and per-agent telemetry ----
        let mut tele: IndexMap<&str, Vec<f64>> = ["busy", "out", "msgs", "writes", "events"].iter().map(|k| (*k, vec![0.0; BINS])).collect();
        let mut textures: Vec<(usize, Vec<u8>)> = LEVELS.iter().map(|l| (*l, vec![0u8; CELL * l * n])).collect();
        for p in &agents {
            let ends: Vec<f64> = (0..p.ct.len()).map(|i| p.ct[i] + p.cd[i]).collect();
            let waits: Vec<(f64, f64)> = (0..p.ct.len()).filter(|i| p.cq[*i] > 0.0).map(|i| (p.ct[i], p.ct[i] + p.cq[i])).collect();
            let tools: Vec<(f64, f64)> = (0..p.et.len()).filter(|j| p.ed[*j] > 0.0 && p.ek[*j] != EventKind::Wait)
                .map(|j| (p.et[j], p.et[j] + p.ed[j])).collect();
            let busy = busy_bins(&p.ct, &ends, t0, d, BINS);
            for (b, v) in busy.iter().enumerate() {
                if *v != 0.0 { tele["busy"][b] += v.min(1.0); }
            }
            for (level, data) in textures.iter_mut() {
                let level = *level;
                let busy = busy_bins(&p.ct, &ends, t0, d, level);
                let (mut counts, mut bits) = (vec![0usize; level], vec![0u8; level]);
                for (t, kind) in p.et.iter().zip(&p.ek) {
                    let b = bin(t - t0, d, level);
                    if *kind != EventKind::Think { counts[b] += 1; }
                    bits[b] |= kind.bit();
                }
                let wait = busy_bins(&waits.iter().map(|w| w.0).collect::<Vec<_>>(), &waits.iter().map(|w| w.1).collect::<Vec<_>>(), t0, d, level);
                let tool = busy_bins(&tools.iter().map(|w| w.0).collect::<Vec<_>>(), &tools.iter().map(|w| w.1).collect::<Vec<_>>(), t0, d, level);
                let row = CELL * level * p.index;
                for b in 0..level {
                    data[row + CELL * b] = cell(busy[b], counts[b]);
                    data[row + CELL * b + 1] = bits[b];
                    data[row + CELL * b + 2] = states(wait[b], tool[b]);
                }
            }
            for (t, o) in p.ct.iter().zip(&p.co) { tele["out"][bin(t - t0, d, BINS)] += *o as f64; }
            for t in &p.et { tele["events"][bin(t - t0, d, BINS)] += 1.0; }
        }
        for m in &messages { tele["msgs"][bin(m.0 - t0, d, BINS)] += 1.0; }
        for (t, _, _) in &writes {
            if 0.0 <= *t && *t <= d { tele["writes"][bin(*t, d, BINS)] += 1.0; }
        }
        for (level, data) in &textures {
            out.push((format!("{ROOT}/texture/{level}.bin"), data.clone()));
        }

        // ---- messages: by time chunk, and who wrote to whom ----
        let mut offsets = vec![0usize];
        for c in 1..chunks {
            let t = t0 + c as f64 * CHUNK;
            offsets.push(messages.partition_point(|m| m.0 < t));
        }
        offsets.push(messages.len());
        for c in 0..chunks {
            let rows: Vec<_> = messages[offsets[c]..offsets[c + 1]].iter()
                .map(|m| (rel(m.0), &ids[m.1], &m.2, &m.3, m.4)).collect();
            if !rows.is_empty() {
                out.push((format!("{ROOT}/messages/{c}.json"), serde_json::to_vec(&rows).map_err(|e| Error::invalid(e.to_string()))?));
            }
        }
        let direct: Vec<(usize, f64, usize, usize)> = messages.iter().enumerate().filter(|(_, m)| index.contains_key(&m.2))
            .map(|(mid, m)| (mid, rel(m.0), m.1, index[&m.2])).collect();
        let mut cells: IndexMap<(usize, String), i128> = IndexMap::new();
        for m in &messages { *cells.entry((m.1, m.2.clone())).or_insert(0) += 1; }
        out.push((format!("{ROOT}/matrix.json"), matrix(n, &index, &self.channels, &cells)?));
        out.push((format!("{ROOT}/lines.bin"), crate::viewer::fleetmap::lines_bytes(&direct.iter().map(|x| x.1).collect::<Vec<_>>(),
            &direct.iter().map(|x| x.2 as u32).collect::<Vec<_>>(), &direct.iter().map(|x| x.3 as u32).collect::<Vec<_>>(), n, 0, None)));

        // ---- tiles: BLOCK agents x CHUNK seconds ----
        let mut max_call = 0.0f64;
        let mut by_block: HashMap<(usize, usize), Vec<(usize, f64, usize, usize)>> = HashMap::new();
        for x in &direct {
            let c = (chunks - 1).min(chunk_of(x.1));
            let line = *x;
            by_block.entry((x.2 / BLOCK, c)).or_default().push(line);
            if x.3 / BLOCK != x.2 / BLOCK {
                by_block.entry((x.3 / BLOCK, c)).or_default().push(line);
            }
        }
        for b in 0..blocks {
            let range = (b * BLOCK)..((b + 1) * BLOCK).min(n);
            let member_labels: Vec<Vec<String>> = range.clone().map(|i| labels_of(&agents[i], labelled[i])).collect();
            for c in 0..chunks {
                let (lo, hi) = tile_bounds(t0, c, chunks);
                let (body, labels) = tile(agents[range.clone()].iter().zip(member_labels.iter().map(Vec::as_slice)), b, c, lo, hi, &rel, by_block.remove(&(b, c)).unwrap_or_default());
                for member in &body.agents {
                    for &d in member.calls.d { max_call = max_call.max(d); }
                }
                if !body.messages.is_empty() || body.agents.iter().any(|a| !a.calls.t.times.is_empty() || !a.events.t.times.is_empty()) {
                    out.push((format!("{ROOT}/tiles/{b}/{c}.json"), serde_json::to_vec(&body).map_err(|e| Error::invalid(e.to_string()))?));
                    out.push((format!("{ROOT}/labels/{b}/{c}.json"), serde_json::to_vec(&labels).map_err(|e| Error::invalid(e.to_string()))?));
                }
            }
        }

        // ---- agents: the summary row and a file with everything about one agent ----
        let sql = |e: rusqlite::Error| crate::spec_error(multiplet_archive::store::sql_error(e));
        let vol = |p: &str| [format!("{p}/"), format!("{p}0")];
        let triples: Vec<(String, String, f64)> = db.prepare("SELECT path, kind, size FROM files WHERE path >= ? AND path < ?").map_err(sql)?
            .query_map(vol("volumes"), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(sql)?.collect::<rusqlite::Result<_>>().map_err(sql)?;
        let by_agent = results_of(&triples);
        let mut rows = vec![];
        for p in &agents {
            let id = &ids[p.index];
            let results = by_agent.get(id).map(Vec::as_slice).unwrap_or_default();
            let (vm_files, vm_bytes) = match p.row.vm.as_str().filter(|v| !v.is_empty()) {
                Some(vm) => db.query_row("SELECT count(*), coalesce(sum(size),0) FROM files WHERE path >= ? AND path < ?",
                                         vol(&layout::vm_files(vm)), |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql)?,
                None => (0, 0),
            };
            let row = agent_row(p, &rel, results.len(), vm_files, vm_bytes);
            out.push((format!("{ROOT}/agents/{id}.json"), agent_file(p, &rel, &row, results)?));
            rows.push(row);
        }
        let mut latencies: Vec<f64> = agents.iter().flat_map(|p| p.cd.iter().copied().filter(|d| *d > 0.0)).collect();
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut run_doc = run.as_object().cloned().unwrap_or_default();
        run_doc.insert("t0".into(), t0.into());
        run_doc.insert("duration".into(), duration.into());
        let talk = talk_order(n, direct.iter().map(|x| (x.2, x.3, 1)));
        let ([new, new_end], [old, old_end]) = (vol(layout::VMS), vol("vms"));
        let hot = hot_files(&db.prepare("SELECT path, object FROM files WHERE ((path >= ?1 AND path < ?2) OR (path >= ?3 AND path < ?4)) AND kind='file' AND mtime > ?5")
            .map_err(sql)?.query_map(rusqlite::params![new, new_end, old, old_end, t0 + 120.0], |r| Ok((r.get(0)?, r.get(1)?))).map_err(sql)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql)?);
        let volumes = volumes_tree(&triples);
        let meta = MapMeta::new(n, chunks, max_call, offsets, None);
        let mut summary = Vec::new();
        self.summary_of(&mut serde_json::Serializer::new(&mut summary), &run_doc, duration, agents.iter().map(|p| p.et.len()).sum(),
            &rows, &messages, &rel, &latencies, writes.len(), &tele, meta, talk, hot, volumes.as_ref(), totals, models, metrics, None::<(f64, &())>)
            .map_err(|e| Error::invalid(e.to_string()))?;
        out.push((format!("{ROOT}/summary.json"), summary));
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn summary_of<S: Serializer>(&self, serializer: S, run: &impl Serialize, duration: f64, events: usize, rows: &[AgentRow],
        messages: &[Message], rel: &dyn Fn(f64) -> f64, latencies: &[f64], writes: usize, tele: &IndexMap<&str, Vec<f64>>,
        meta: MapMeta, talk: Vec<usize>, hot: Vec<HotFile>, volumes: Option<&Volumes>, totals: &Json, models: &Json, metrics: &impl Serialize,
        live: Option<(f64, &impl Serialize)>) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize, Default)]
        struct Totals {
            calls: i128, input: i128, cached: i128, output: i128, cost: i128, commands: i128, events: usize, messages: usize,
            direct: usize, #[serde(rename = "agentHours")] agent_hours: f64, writes: usize, summaries: i128,
        }
        #[derive(Serialize)]
        struct Latency { p50: Option<Number>, p95: Option<Number> }
        #[derive(Serialize)]
        struct Messages { count: usize, direct: usize, first: Option<f64>, last: Option<f64> }
        #[derive(Serialize)]
        struct Summary<'a, R, M, L> {
            format: &'static str, run: &'a R, totals: &'a Json, #[serde(rename = "T")] usage: Totals, latency: Latency,
            agents: &'a [AgentRow<'a>], models: &'a Json, commands: Vec<(String, i128)>, tools: Vec<(String, i128)>,
            hot_files: Vec<HotFile>, volumes: Option<&'a Volumes>, channels: &'a BTreeMap<String, Channel>, messages: Messages,
            talk_order: Vec<usize>, bins: usize, telemetry: Telemetry<'a>, metrics: &'a M, map: MapMeta,
            #[serde(skip_serializing_if = "Option::is_none")] telemetry_span: Option<f64>,
            #[serde(skip_serializing_if = "Option::is_none")] live: Option<&'a L>,
        }
        let quantile = |q: f64| if latencies.is_empty() { Some(0.into()) } else { Number::from_f64(round_n(latencies[(q * (latencies.len() - 1) as f64) as usize], 2)) };
        let direct = messages.iter().filter(|m| !m.2.starts_with('#')).count();
        let mut usage = Totals { events, messages: messages.len(), direct, writes, agent_hours: rows.len() as f64 * duration / 3600.0,
            ..Default::default() };
        for row in rows {
            let r = &row.stats;
            usage.calls += r.calls;
            usage.input += r.input;
            usage.cached += r.cached;
            usage.output += r.output;
            usage.cost += r.cost;
            usage.commands += r.commands;
            usage.summaries += r.summaries;
        }
        let empty = json!({});
        Summary { format: FORMAT, run, totals: if codec::has_content(totals) { totals } else { &empty }, usage,
            latency: Latency { p50: quantile(0.5), p95: quantile(0.95) }, agents: rows, models: if codec::has_content(models) { models } else { &empty },
            commands: self.commands.most_common(Some(40)), tools: self.tools.most_common(None), hot_files: hot, volumes, channels: &self.channels,
            messages: Messages { count: messages.len(), direct, first: messages.first().map(|m| rel(m.0)), last: messages.last().map(|m| rel(m.0)) },
            talk_order: talk, bins: BINS, telemetry: Telemetry { busy: &tele["busy"], out: &tele["out"], msgs: &tele["msgs"],
                writes: &tele["writes"], events: &tele["events"] }, metrics,
            map: meta, telemetry_span: live.map(|(span, _)| span), live: live.map(|(_, doc)| doc) }.serialize(serializer)
    }
}

#[derive(Serialize)]
struct Telemetry<'a> {
    #[serde(serialize_with = "rounded")] busy: &'a [f64],
    #[serde(serialize_with = "bin_counts")] out: &'a [f64],
    #[serde(serialize_with = "bin_counts")] msgs: &'a [f64],
    #[serde(serialize_with = "bin_counts")] writes: &'a [f64],
    #[serde(serialize_with = "bin_counts")] events: &'a [f64],
}
fn rounded<S: Serializer>(bins: &[f64], serializer: S) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_seq(bins.iter().map(|v| round_n(*v, 2)))
}
fn bin_counts<S: Serializer>(bins: &[f64], serializer: S) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_seq(bins.iter().map(|v| *v as i128))
}

pub fn chunk_of(t: f64) -> usize {
    (t / CHUNK).floor().max(0.0) as usize
}
pub fn bin(t: f64, d: f64, bins: usize) -> usize {
    let x = (t / d * bins as f64).trunc();
    x.max(0.0).min((bins - 1) as f64) as usize
}
/// ``overlap``/``_busy``: per bin, the fraction the spans cover (summed).
pub fn busy_bins(starts: &[f64], ends: &[f64], t0: f64, d: f64, bins: usize) -> Vec<f64> {
    let mut out = vec![0.0; bins];
    let width = d / bins as f64;
    for (s, e) in starts.iter().zip(ends) {
        let (s, e) = (s - t0, e - t0);
        for b in bin(s, d, bins)..=bin(e, d, bins) {
            let lo = s.max(b as f64 * width);
            let hi = e.min((b + 1) as f64 * width);
            if hi > lo {
                out[b] += (hi - lo) / width;
            }
        }
    }
    out
}
pub fn cell(busy: f64, count: usize) -> u8 {
    ((15.min(round_i(15.0 * busy.min(1.0))) as u8) << 4) | (count.min(15) as u8)
}
pub fn states(wait: f64, tool: f64) -> u8 {
    ((15.min(round_i(15.0 * wait.min(1.0))) as u8) << 4) | (15.min(round_i(15.0 * tool.min(1.0))) as u8)
}
pub fn tile_bounds(t0: f64, c: usize, chunks: usize) -> (f64, f64) {
    (if c > 0 { t0 + c as f64 * CHUNK } else { f64::NEG_INFINITY }, if c < chunks - 1 { t0 + (c + 1) as f64 * CHUNK } else { f64::INFINITY })
}
struct RelativeTimes<'a> { times: &'a [f64], rel: &'a dyn Fn(f64) -> f64 }
impl Serialize for RelativeTimes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(self.times.iter().map(|t| (self.rel)(*t)))
    }
}
#[derive(Serialize)]
struct Calls<'a> {
    t: RelativeTimes<'a>, #[serde(serialize_with = "rounded")] d: &'a [f64], s: &'a [i128], k: &'a [EventKind], i: &'a [i128], o: &'a [i128], #[serde(serialize_with = "durations")] q: &'a [f64],
}
fn durations<S: Serializer>(values: &[f64], serializer: S) -> std::result::Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(values.len()))?;
    for &d in values {
        if d >= 0.0 { seq.serialize_element(&round_n(d, 2))?; } else { seq.serialize_element(&-1)?; }
    }
    seq.end()
}
impl Agent {
    fn calls<'a>(&'a self, r: std::ops::Range<usize>, rel: &'a dyn Fn(f64) -> f64) -> Calls<'a> {
        Calls { t: RelativeTimes { times: &self.ct[r.clone()], rel }, d: &self.cd[r.clone()],
            s: &self.cs[r.clone()], k: &self.ck[r.clone()], i: &self.ci[r.clone()], o: &self.co[r.clone()],
            q: &self.cq[r] }
    }
}
#[derive(Serialize)]
struct Events<'a> { t: RelativeTimes<'a>, k: &'a [EventKind], s: &'a [i128], #[serde(serialize_with = "durations")] d: &'a [f64] }
#[derive(Serialize)]
struct TileAgent<'a> { calls: Calls<'a>, events: Events<'a> }
#[derive(Serialize)]
pub(super) struct Tile<'a> {
    b: usize, c: usize, agents: Vec<TileAgent<'a>>, messages: Vec<(usize, f64, usize, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) labels: Option<Vec<&'a [String]>>,
}
#[allow(clippy::too_many_arguments)]
pub(super) fn tile<'a>(members: impl Iterator<Item = (&'a Agent, &'a [String])>, b: usize, c: usize, lo: f64, hi: f64,
    rel: &'a dyn Fn(f64) -> f64, messages: Vec<(usize, f64, usize, usize)>) -> (Tile<'a>, Vec<&'a [String]>) {
    let mut agents = Vec::new();
    let mut labels = Vec::new();
    for (p, words) in members {
        let calls = p.calls(bisect_left(&p.ct, lo)..bisect_left(&p.ct, hi), rel);
        let r = bisect_left(&p.et, lo)..bisect_left(&p.et, hi);
        labels.push(&words[r.clone()]);
        agents.push(TileAgent { calls, events: Events { t: RelativeTimes { times: &p.et[r.clone()], rel },
            k: &p.ek[r.clone()], s: &p.es[r.clone()], d: &p.ed[r] } });
    }
    (Tile { b, c, agents, messages, labels: None }, labels)
}

#[derive(Serialize)]
struct AgentStats<'a> {
    id: &'a str, vm: &'a Json, model: &'a Json, profile: &'a Json,
    calls: i128, input: i128, cached: i128, output: i128, cost: i128, model_seconds: f64,
    kinds: &'a IndexMap<String, i128>, commands: i128, sent: i128, received: i128,
    compactions: i128, peak_context: i128, summaries: i128, longest_reply: i128, errors: i128,
}
#[derive(Serialize)]
pub(super) struct AgentRow<'a> {
    #[serde(flatten)] stats: AgentStats<'a>,
    results: usize, vm_files: i64, vm_bytes: i64, notes: Option<(f64, std::borrow::Cow<'a, str>, usize)>,
}
pub(super) fn agent_row<'a>(p: &'a Agent, rel: &dyn Fn(f64) -> f64, results: usize, vm_files: i64, vm_bytes: i64) -> AgentRow<'a> {
    let notes = p.notes.as_ref().map(|(t, text)| {
        let length = text.chars().count();
        (rel(*t), if length > NOTE { short(text, NOTE).into() } else { text.as_str().into() }, length)
    });
    AgentRow { stats: AgentStats { id: &p.row.id, vm: &p.row.vm, model: &p.row.model, profile: &p.row.profile,
        calls: p.ct.len() as i128, input: p.ci.iter().sum(), cached: p.cc.iter().sum(), output: p.co.iter().sum(),
        cost: p.cm.iter().sum(), model_seconds: round_n(p.model_seconds, 1), kinds: &p.kinds.0, commands: p.commands,
        sent: p.sent, received: p.received, compactions: p.compactions, peak_context: p.peak, summaries: p.summaries,
        longest_reply: p.longest, errors: p.errors }, results, vm_files, vm_bytes, notes }
}
pub(super) fn agent_file(p: &Agent, rel: &dyn Fn(f64) -> f64, row: &AgentRow, results: &[FileGroup]) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Details<'a> {
        #[serde(flatten)] stats: &'a AgentStats<'a>, results: &'a [FileGroup], vm_files: i64, vm_bytes: i64,
        notes: Option<(f64, &'a str)>, todo: Option<(f64, &'a str)>, peers: &'a IndexMap<String, i128>,
    }
    #[derive(Serialize)]
    struct AgentFile<'a> { agent: Details<'a>, calls: Calls<'a> }
    let agent = Details { stats: &row.stats, results, vm_files: row.vm_files, vm_bytes: row.vm_bytes,
        notes: p.notes.as_ref().map(|(t, s)| (rel(*t), s.as_str())), todo: p.todo.as_ref().map(|(t, s)| (rel(*t), s.as_str())), peers: &p.peers.0 };
    serde_json::to_vec(&AgentFile { agent, calls: p.calls(0..p.ct.len(), rel) }).map_err(|e| Error::invalid(e.to_string()))
}
pub fn matrix(n: usize, index: &HashMap<String, usize>, channels: &BTreeMap<String, Channel>, cells: &IndexMap<(usize, String), i128>) -> Result<Vec<u8>> {
    let names: Vec<&str> = channels.keys().map(String::as_str).collect();
    let column = |to: &str| index.get(to).copied().or_else(|| names.iter().position(|c| *c == to).map(|i| n + i));
    let mut rows: Vec<(i128, i128, i128)> = cells.iter().filter_map(|((a, to), v)| column(to).map(|c| (*a as i128, c as i128, *v))).collect();
    rows.sort();
    #[derive(Serialize)]
    struct Matrix<'a> { agents: usize, channels: Vec<&'a str>, cells: Vec<(i128, i128, i128)> }
    serde_json::to_vec(&Matrix { agents: n, channels: names, cells: rows }).map_err(|e| Error::invalid(e.to_string()))
}
#[derive(Serialize)]
pub(super) struct FileGroup {
    name: String, #[serde(skip_serializing_if = "Option::is_none")] path: Option<String>, kind: String,
    #[serde(serialize_with = "file_size")] size: f64, files: usize,
}
fn file_size<S: serde::Serializer>(s: &f64, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    if s.fract() == 0.0 { serializer.serialize_i128(*s as i128) } else { serializer.serialize_f64(*s) }
}
pub(super) fn results_of(entries: &[(String, String, f64)]) -> HashMap<String, Vec<FileGroup>> {
    let mut groups: HashMap<String, BTreeMap<String, FileGroup>> = HashMap::new();
    for (path, kind, size) in entries {
        let Some(aid) = result_owner(path) else { continue };
        let parts: Vec<_> = path.splitn(6, '/').collect();
        let key = parts[..5].join("/");
        let group = groups.entry(aid).or_default().entry(key.clone()).or_insert_with(|| FileGroup {
            name: parts[4].into(), path: Some(key), kind: if parts.len() > 5 { "dir".into() } else { kind.clone() }, size: 0.0, files: 0 });
        group.size += size;
        group.files += 1;
    }
    groups.into_iter().map(|(id, files)| (id, files.into_values().collect())).collect()
}
#[derive(Serialize)]
pub(super) struct Volumes { files: usize, #[serde(serialize_with = "file_size")] bytes: f64, children: Vec<FileGroup> }
pub(super) fn volumes_tree(entries: &[(String, String, f64)]) -> Option<Volumes> {
    if entries.is_empty() { return None; }
    let mut children = BTreeMap::new();
    for (path, kind, size) in entries {
        let rest = &path["volumes/".len()..];
        let (name, more) = rest.split_once('/').map(|(a, b)| (a, !b.is_empty())).unwrap_or((rest, false));
        let group = children.entry(name).or_insert_with(|| FileGroup {
            name: name.into(), path: None, kind: if more { "dir".into() } else { kind.clone() }, size: 0.0, files: 0 });
        group.size += size;
        group.files += 1;
    }
    Some(Volumes { files: entries.len(), bytes: entries.iter().map(|e| e.2).sum(), children: children.into_values().collect() })
}
#[derive(Serialize)]
pub(super) struct HotFile { name: String, vms: usize, versions: usize, path: String }
fn hot_files(rows: &[(String, Option<i64>)]) -> Vec<HotFile> {
    struct G { vms: BTreeSet<String>, versions: BTreeSet<Option<i64>>, paths: Counter }
    let mut groups: IndexMap<String, G> = IndexMap::new();
    for (path, object) in rows {
        // a VM's changed files: vms/<vm>/files/... under the reserved folder (in older packed runs, at the root)
        let parts: Vec<&str> = path.strip_prefix(layout::RESERVED).and_then(|p| p.strip_prefix('/')).unwrap_or(path).splitn(4, '/').collect();
        if parts.len() < 4 || parts[2] != "files" { continue; }
        let rel = format!("/{}", parts[3]);
        let ext = std::path::Path::new(&rel).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        if !SOURCE.contains(&ext.as_str()) || NOISE.iter().any(|n| rel.contains(n)) { continue; }
        let start = rel.rmatch_indices('/').nth(2).map_or(0, |(i, _)| i + 1);
        let key = rel[start..].to_owned();
        let g = groups.entry(key).or_insert(G { vms: BTreeSet::new(), versions: BTreeSet::new(), paths: Counter::default() });
        g.vms.insert(parts[1].to_string());
        g.versions.insert(*object);
        g.paths.add(&rel, 1);
    }
    let mut ranked: Vec<(&String, &G)> = groups.iter().collect();
    ranked.sort_by(|a, b| (b.1.versions.len(), b.1.vms.len()).cmp(&(a.1.versions.len(), a.1.vms.len())).then(a.0.cmp(b.0)));
    ranked.into_iter().take(24).filter(|(_, g)| g.versions.len() > 1).map(|(k, g)| HotFile {
        name: k.clone(), vms: g.vms.len(), versions: g.versions.len(), path: g.paths.most_common(Some(1))[0].0.clone() }).collect()
}
pub(super) fn talk_order(n: usize, pairs: impl Iterator<Item = (usize, usize, i128)>) -> Vec<usize> {
    let mut weight: IndexMap<(usize, usize), i128> = IndexMap::new();
    for (a, b, count) in pairs {
        if a != b && count > 0 { *weight.entry((a.min(b), a.max(b))).or_insert(0) += count; }
    }
    let mut nb: Vec<Vec<(usize, i128)>> = vec![vec![]; n];
    for ((a, b), v) in &weight {
        nb[*a].push((*b, *v));
        nb[*b].push((*a, *v));
    }
    let degree: Vec<i128> = nb.iter().map(|l| l.iter().map(|x| x.1).sum()).collect();
    let mut placed = vec![false; n];
    let mut out = vec![];
    let mut remaining: Vec<usize> = (0..n).collect();
    remaining.sort_by_key(|a| (-degree[*a], *a));
    let mut k = 0;
    while out.len() < n {
        while placed[remaining[k]] { k += 1; }
        let mut cur = Some(remaining[k]);
        while let Some(c) = cur {
            placed[c] = true;
            out.push(c);
            let mut score: IndexMap<usize, i128> = IndexMap::new();
            for r in &out[out.len().saturating_sub(3)..] {
                for (b, v) in &nb[*r] {
                    if !placed[*b] { *score.entry(*b).or_insert(0) += v; }
                }
            }
            cur = score.iter().max_by(|x, y| (x.1, -(*x.0 as i64)).cmp(&(y.1, -(*y.0 as i64)))).map(|(b, _)| *b);
        }
    }
    out
}

/// The fleet map of a version, built from its derived calls.
pub fn from_archive<B: multiplet_spec::datasets::OpenBlob>(archive: &multiplet_archive::reader::Archive<B>) -> Result<Vec<(String, Vec<u8>)>> {
    let spec = crate::spec_error;
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Manifest { agents: Vec<Json>, run: Json, totals: Json, models: Json }
    let manifest = Manifest::deserialize(archive.manifest().map_err(spec)?).unwrap_or_default();
    let mut agents: Vec<Member> = manifest.agents.iter().filter_map(|row| Member::deserialize(row).ok()).collect();
    // Old manifests classified VM-less members as services. Recover their role from agent.json.
    for row in agents.iter_mut().filter(|row| row.role == Some(Role::Service)) {
        let path = format!("agents/{}/agent.json", row.id);
        if let Some(record) = archive.read_optional(&path).map_err(spec)? {
            if codec::load_bytes(&record).is_ok_and(|r| home_vm(&r).is_some()) {
                row.role = Some(Role::Agent);
            }
        }
    }
    let (written, paths) = archive.with_db(|db| {
        use multiplet_archive::store::sql_error;

        let mut files = db.prepare(
            "SELECT path, size, mtime FROM files
             WHERE path >= ? AND path < ? AND kind='file' AND mtime IS NOT NULL ORDER BY mtime",
        ).map_err(sql_error)?;
        let written = files.query_map(["volumes/", "volumes0"], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        }).map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
        let mut calls = db.prepare("SELECT agent, min(path) FROM calls GROUP BY agent").map_err(sql_error)?;
        let paths = calls.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(sql_error)?.collect::<rusqlite::Result<HashMap<String, String>>>().map_err(sql_error)?;
        Ok((written, paths))
    }).map_err(spec)?;
    let mut builder = MapBuilder::new(&agents, written);
    let dirs: Vec<(String, String)> = builder.by.iter().map(|(id, a)| (id.clone(), a.row.dir())).collect();
    for (id, _) in &dirs {
        if let Some(path) = paths.get(id) {
            let data = archive.read(path).map_err(spec)?;
            for line in String::from_utf8_lossy(&data).split('\n') {
                if !line.is_empty() {
                    if let Some(record) = codec::record(line.as_bytes())? { builder.add(id, &record); }
                }
            }
        }
    }
    for (id, dir) in &dirs {
        let journal = format!("{dir}/journal.jsonl");
        if let Some(data) = archive.read_optional(&journal).map_err(spec)? {
            for entry in crate::viewer::calls::deliveries(data.split(|b| *b == b'\n')) {
                builder.delivery(id, &entry);
            }
        }
    }
    let store = crate::viewer::metrics::MetricStore::from_archive(archive)?;
    for (t, aid, label) in store.markers(0) {
        builder.metric(t, aid, label);
    }
    let counts = store.counts();
    archive.with_db(|db| Ok(builder.build(db, &manifest.run, &manifest.totals, &manifest.models, &counts)))
        .map_err(spec)?
}
