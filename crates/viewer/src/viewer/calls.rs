//! Call decoding for live runs: one decoded record per model call from its
//! request and response captures, the tools its reply asked for (the agent's trace), its
//! clock anchor and admission wait, and the messages a journal says its agent received.
use crate::json::{self as codec, Json, Map};
use serde::{Deserialize, Serialize};
use serde_json::Number;
use std::collections::HashMap;

fn thousandths(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}
fn nonzero(n: &Number) -> bool {
    n.as_f64() != Some(0.0)
}
/// A count, a fractional one cut to its whole part.
pub fn whole(n: &Number) -> i128 {
    n.as_i128().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i128)
}

/// A tool call's arguments, parsed when they are JSON text.
fn arguments(raw: Json) -> Json {
    match &raw { Json::String(s) => codec::load_bytes(s.as_bytes()).unwrap_or(raw), _ => raw }
}

/// Texts joined by blank lines; None when that is empty.
fn joined(parts: impl Iterator<Item = String>) -> Option<String> {
    Some(parts.collect::<Vec<_>>().join("\n\n")).filter(|j| !j.is_empty())
}

/// The elements of a list that read as ``T`` (others, as a provider may add, skipped).
fn readable<'a, T: Deserialize<'a>>(items: &'a [Json]) -> impl Iterator<Item = T> + 'a {
    items.iter().filter_map(|i| T::deserialize(i).ok())
}

/// A provider's token counts, each where it reports them.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Usage {
    prompt_tokens: Option<Number>, completion_tokens: Option<Number>, input_tokens: Option<Number>, output_tokens: Option<Number>,
    cache_creation_input_tokens: Option<Number>, cache_read_input_tokens: Option<Number>,
    input_tokens_details: Option<UsageDetails>, prompt_tokens_details: Option<UsageDetails>,
    total_cost_microdollars: Option<Number>, cost_microdollars: Option<Number>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UsageDetails { cached_tokens: Option<Number>, cache_write_tokens: Option<Number> }

/// A call's tokens as the view shows them.
#[derive(Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum Tokens {
    /// Anthropic Messages: the cache's writes and reads counted apart from the input.
    Cached { input: i128, cached: i128, cache_write: i128, output: Option<Number> },
    /// Chat completions, Responses and local servers.
    Counted { input: Option<Number>, cached: Option<Number>, output: Option<Number>,
              #[serde(skip_serializing_if = "Option::is_none")] cache_write: Option<i128> },
    /// A journal reply: its token ids.
    Replied { output: usize },
    Unknown {},
}

impl Default for Tokens { fn default() -> Tokens { Tokens::Unknown {} } }

impl Usage {
    /// ``{input, cached, cache_write?, output}``.
    fn tokens(self) -> Tokens {
        let count = |n: Option<Number>| n.filter(nonzero).map_or(0, |n| whole(&n));
        if self.prompt_tokens.is_none() && (self.cache_creation_input_tokens.is_some() || self.cache_read_input_tokens.is_some()) {
            let (written, read) = (count(self.cache_creation_input_tokens), count(self.cache_read_input_tokens));
            return Tokens::Cached { input: count(self.input_tokens) + written + read, cached: read, cache_write: written, output: self.output_tokens };
        }
        let (input, cached, output, details) = if self.input_tokens.is_some() && self.prompt_tokens.is_none() {
            let details = self.input_tokens_details.unwrap_or_default();
            (self.input_tokens, Some(details.cached_tokens.clone().filter(nonzero).unwrap_or(0.into())), self.output_tokens, details)
        } else {
            let details = self.prompt_tokens_details.unwrap_or_default();
            (self.prompt_tokens, details.cached_tokens.clone().or(self.cache_read_input_tokens), self.completion_tokens, details)
        };
        Tokens::Counted { input, cached, output, cache_write: details.cache_write_tokens.and_then(|w| w.as_i128()) }
    }
}

impl Tokens {
    /// ``(input, cached, written, output)``; None without an input count.
    fn counts(&self) -> Option<(f64, f64, f64, f64)> {
        let f = |n: &Option<Number>| n.as_ref().and_then(Number::as_f64).unwrap_or(0.0);
        match self {
            Tokens::Cached { input, cached, cache_write, output } => Some((*input as f64, *cached as f64, *cache_write as f64, f(output))),
            Tokens::Counted { input: Some(input), cached, output, cache_write } =>
                Some((input.as_f64()?, f(cached), cache_write.map_or(0.0, |w| w as f64), f(output))),
            _ => None,
        }
    }
    /// ``(input, cached, output)`` as the map counts them, 0 where unknown.
    pub fn ints(&self) -> (i128, i128, i128) {
        let n = |n: &Option<Number>| n.as_ref().map_or(0, whole);
        match self {
            Tokens::Cached { input, cached, output, .. } => (*input, *cached, n(output)),
            Tokens::Counted { input, cached, output, .. } => (n(input), n(cached), n(output)),
            Tokens::Replied { output } => (0, 0, *output as i128),
            Tokens::Unknown {} => (0, 0, 0),
        }
    }
}

/// A model profile as a run's `runtime/models.json` gives it: its prices.
#[derive(Deserialize, Default)]
pub struct Profile { #[serde(default, deserialize_with = "lenient")] pub prices: Option<Prices> }

/// A profile's prices: dollars per million tokens, dearer above a long context.
#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
pub struct Prices { input: Option<f64>, cache_read: Option<f64>, cache_write: Option<f64>, output: Option<f64>, long_context: Option<Box<Prices>>, above: Option<f64> }

impl Prices {
    /// Microdollars for one call, or None.
    fn price(&self, tokens: &Tokens) -> Option<i128> {
        let (total, read, written, output) = tokens.counts()?;
        let long = self.long_context.as_deref().filter(|l| total > l.above.unwrap_or(f64::INFINITY));
        let rate = |of: fn(&Prices) -> Option<f64>| long.and_then(of).or(of(self));
        let input = rate(|p| p.input).unwrap_or(0.0);
        let usd = (total - read - written).max(0.0) * input + read * rate(|p| p.cache_read).unwrap_or(input)
            + written * rate(|p| p.cache_write).unwrap_or(input) + output * rate(|p| p.output).unwrap_or(0.0);
        Some(usd.round_ties_even() as i128)
    }
}

/// A hosted provider's reply: a chat completion (``choices``), an Anthropic Messages
/// response (``content``) or an OpenAI Responses response (``output``).
#[derive(Deserialize, Default)]
#[serde(default)]
struct Hosted {
    object: Option<String>, #[serde(rename = "type")] kind: Option<String>, model: Option<String>, usage: Option<Usage>,
    choices: Vec<Json>, content: Vec<Json>, stop_reason: Option<String>,
    output: Vec<Json>, status: Option<String>, incomplete_details: Option<Incomplete>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Incomplete { reason: Option<String> }

/// A Responses output item or one of its parts, or an Anthropic content block.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Item {
    #[serde(rename = "type")] kind: Option<String>, text: Option<String>, thinking: Option<String>,
    summary: Vec<Json>, content: Vec<Json>, name: Option<String>, arguments: Json, input: Json,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Choice { message: Option<ChatMessage>, finish_reason: Option<String> }

#[derive(Deserialize, Default)]
#[serde(default)]
struct ChatMessage { content: Json, reasoning_content: Option<String>, reasoning: Option<String>, tool_calls: Vec<Json> }

#[derive(Deserialize, Default)]
#[serde(default)]
struct ChatToolCall { function: Option<ToolCall> }

/// What a reply asked a tool to do.
#[derive(Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct ToolCall { pub name: Option<String>, pub arguments: Json }

/// A call's reply as the view shows it.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct CallReply { pub text: Json, reasoning: Option<String>, pub tool_calls: Vec<ToolCall> }

impl Hosted {
    /// ``(reply, finish, model, usage)``.
    fn read(self) -> (CallReply, Option<String>, Option<String>, Usage) {
        let usage = self.usage.unwrap_or_default();
        let of_kind = |items: Vec<Item>, kind: &str| items.into_iter().filter(|i| i.kind.as_deref() == Some(kind)).collect::<Vec<_>>();
        if self.object.as_deref() == Some("response") {
            let items: Vec<Item> = readable(&self.output).collect();
            let parts = |item_type: &str, part_types: &[&str], of: fn(&Item) -> &[Json]| joined(items.iter()
                .filter(|i| i.kind.as_deref() == Some(item_type))
                .filter_map(|i| joined(readable::<Item>(of(i)).filter(|p| p.kind.as_deref().is_some_and(|t| part_types.contains(&t)))
                    .map(|p| p.text.unwrap_or_default()))));
            let reasoning = parts("reasoning", &["summary_text"], |i| &i.summary).or_else(|| parts("reasoning", &["reasoning_text"], |i| &i.content));
            let text = parts("message", &["output_text", "refusal"], |i| &i.content).into();
            let tool_calls = of_kind(items, "function_call").into_iter().map(|i| ToolCall { name: i.name, arguments: arguments(i.arguments) }).collect();
            let finish = match self.status.as_deref() {
                Some("incomplete") => self.incomplete_details.and_then(|d| d.reason).filter(|r| !r.is_empty()).or(self.status),
                _ => self.status,
            };
            return (CallReply { text, reasoning, tool_calls }, finish, self.model, usage);
        }
        if self.kind.as_deref() == Some("message") {
            let blocks: Vec<Item> = readable(&self.content).collect();
            let texts = |kind: &str, of: fn(&Item) -> &Option<String>| joined(blocks.iter()
                .filter(|b| b.kind.as_deref() == Some(kind)).map(|b| of(b).clone().unwrap_or_default()));
            let (text, reasoning) = (texts("text", |b| &b.text).into(), texts("thinking", |b| &b.thinking));
            let tool_calls = of_kind(blocks, "tool_use").into_iter().map(|b| ToolCall { name: b.name, arguments: b.input }).collect();
            return (CallReply { text, reasoning, tool_calls }, self.stop_reason, self.model, usage);
        }
        let choice: Choice = self.choices.first().and_then(|c| Choice::deserialize(c).ok()).unwrap_or_default();
        let message = choice.message.unwrap_or_default();
        let tool_calls = message.tool_calls.iter()
            .map(|c| ChatToolCall::deserialize(c).ok().and_then(|c| c.function).unwrap_or_default())
            .map(|f| ToolCall { name: f.name, arguments: arguments(f.arguments) }).collect();
        let reasoning = message.reasoning_content.filter(|r| !r.is_empty()).or(message.reasoning);
        (CallReply { text: message.content, reasoning, tool_calls }, choice.finish_reason, self.model, usage)
    }
}

/// A local server's reply: its text and what it says of the call.
#[derive(Deserialize)]
struct Local { #[serde(default)] text: Json, meta_info: Meta }

#[derive(Deserialize, Default)]
#[serde(default)]
struct Meta {
    finish_reason: Json, prompt_tokens: Option<Number>, cached_tokens: Option<Number>, completion_tokens: Option<Number>,
    queue_time: Option<f64>,
}

/// A request capture: when, which, its tag, and the model the body asked for. A field of the wrong
/// type (a list never reads as a record) reads as absent; the others still read.
#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct Request {
    #[serde(deserialize_with = "lenient")] pub at: Option<Number>,
    #[serde(deserialize_with = "lenient")] pub request_id: Option<String>, #[serde(deserialize_with = "lenient")] pub tag: Option<String>,
    #[serde(deserialize_with = "lenient")] pub data: Option<Data>,
}

pub(crate) fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<Option<T>, D::Error> {
    Ok(Some(Json::deserialize(d)?).filter(|v| !v.is_array()).and_then(|v| T::deserialize(v).ok()))
}

/// A capture's ``data``: a request's body; a response's time and outcome.
#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct Data { #[serde(deserialize_with = "lenient")] pub body: Option<RequestBody>, pub seconds: Option<Number>, pub result: Json }

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct RequestBody { #[serde(deserialize_with = "lenient")] pub model: Option<String>, pub messages: Json, pub input: Json }

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct Response { #[serde(deserialize_with = "lenient")] pub at: Option<f64>, pub(crate) data: Option<Data> }

#[derive(Serialize, Deserialize, Clone)]
pub struct Cancelled { pub reason: String }

/// One model call as the view shows it, and as an archive's calls file keeps it.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct CallRecord {
    pub seq: i128, pub agent: String, pub request_id: Option<String>, pub at: Option<Number>, pub seconds: Option<Number>, pub model: Option<String>,
    pub status: Option<String>, pub finish: Option<String>, #[serde(deserialize_with = "saved_prompt")] pub prompt: RecordedPrompt, pub reply: Option<CallReply>, pub tokens: Tokens,
    pub cost_microdollars: Option<Number>, pub error: Json, source: Json,
    #[serde(skip_serializing_if = "Option::is_none")] cost_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub cancelled: Option<Cancelled>,
    #[serde(skip_serializing_if = "Option::is_none")] pub queue_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")] pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")] pub clock_ms: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")] pub admission_s: Option<f64>,
    // the whole queue time: where the reply's own was, else (the trace's admission wait alone) after that wait
    #[serde(skip_serializing_if = "Option::is_none", rename = "queue_s", skip_deserializing)] pub admitted_queue_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")] pub profile: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RecordedPrompt {
    Delta { from: usize, total: usize, messages: Vec<Json> },
    Maintenance { maintenance: bool },
    Journal { sha256: Option<String> },
    Saved(Json),
}

impl Default for RecordedPrompt {
    fn default() -> Self { Self::Saved(Json::Null) }
}
fn saved_prompt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<RecordedPrompt, D::Error> {
    Json::deserialize(d).map(RecordedPrompt::Saved)
}

#[derive(Default)]
pub(super) struct PromptView<'a> {
    pub from: Option<f64>, pub total: i128, pub maintenance: bool, pub messages: &'a [Json],
}

impl RecordedPrompt {
    #[cfg(feature = "pack")]
    fn messages(&self) -> &[Json] {
        match self {
            Self::Delta { messages, .. } => messages,
            Self::Saved(raw) => raw["messages"].as_array().map(Vec::as_slice).unwrap_or_default(),
            _ => &[],
        }
    }

    pub(super) fn view(&self) -> Option<PromptView<'_>> {
        let view = match self {
            Self::Delta { from, total, messages } => PromptView { from: Some(*from as f64), total: *total as i128, messages, maintenance: false },
            Self::Maintenance { maintenance } => PromptView { maintenance: *maintenance, ..Default::default() },
            Self::Journal { .. } => PromptView::default(),
            Self::Saved(raw) => {
                if raw.as_array().is_some_and(|a| a.len() > 4) { return None; }
                let field = |key: &str, i: usize| raw.get(key).or_else(|| raw.get(i));
                let number = |name, i| field(name, i).unwrap_or(&Json::Null);
                PromptView { from: Option::<f64>::deserialize(number("from", 0)).ok()?,
                    total: Option::<i128>::deserialize(number("total", 1)).ok()?.unwrap_or(0),
                    maintenance: field("maintenance", 2).and_then(Json::as_bool).unwrap_or(false),
                    messages: match field("messages", 3) { None => &[], Some(m) => m.as_array()? } }
            }
        };
        view.messages.iter().all(|m| m.is_object() || m.as_array().is_some_and(|a| a.len() <= 2)).then_some(view)
    }

    pub(super) fn brief(self) -> Option<Prompt> {
        match self {
            Self::Delta { messages, .. } => Some(Prompt {
                messages: messages.into_iter().map(Message::deserialize).collect::<Result<_, _>>().ok()?, ..Default::default()
            }),
            Self::Saved(raw) if !raw.is_array() => Prompt::deserialize(raw).ok(),
            _ => None,
        }
    }
}

/// The brief call view keeps message roles and content when its recorded offsets are valid.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Prompt { #[serde(skip_serializing, rename = "from")] _from: Option<f64>, #[serde(skip_serializing, rename = "total")] _total: Option<i128>,
                    pub messages: Vec<Message> }
#[derive(Serialize, Deserialize, Default)] #[serde(default)] pub struct Message { pub role: Json, pub content: Json }

pub const CANCELLED: &str = "cancelled:";

/// Build a decoded call record from a captured request and optional response.
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_record(agent: &str, seq: i128, request: Request, response: Option<Response>, prompt: RecordedPrompt, source: Json, prices: Option<&Prices>, name: Option<&str>) -> CallRecord {
    let model = name.map(str::to_owned).or_else(|| request.data.and_then(|d| d.body).and_then(|b| b.model));
    let mut record = CallRecord {
        seq, agent: agent.to_owned(), request_id: request.request_id, at: Some(request.at.filter(nonzero).unwrap_or(0.into())),
        seconds: None, model, status: None, finish: None, prompt, reply: None, tokens: Tokens::Unknown {}, cost_microdollars: None,
        error: Json::Null, source, ..Default::default()
    };
    let Some(response) = response else {
        record.status = Some("no_response".into());
        return record;
    };
    let data = response.data.unwrap_or_default();
    record.seconds = data.seconds;
    let mut result = if data.result.is_null() { Json::Object(Map::new()) } else { data.result };
    let single = result.as_object().is_some_and(|fields| fields.len() == 1);
    let pair = result.get_mut("Ok").and_then(Json::as_array_mut).map(Vec::as_mut_slice);
    let (status, mut body) = match pair {
        Some([status, body]) if single => (status.take(), body.take()),
        _ => {
            let error = if single { result.get_mut("Err").map(Json::take).unwrap_or(result) } else { result };
            if let Some(reason) = error.as_str().and_then(|e| e.strip_prefix(CANCELLED)) {
                record.status = Some("cancelled".into());
                record.cancelled = Some(Cancelled { reason: reason.trim().to_owned() });
            } else {
                record.status = Some("error".into());
                record.error = error;
            }
            return record;
        }
    };
    record.status = Some(codec::display(&status).into_owned());
    if body.as_object_mut().is_some_and(|b| multiplet_archive::replies::redact(b, name).0) {
        let (reply, finish, model, usage) = Hosted::deserialize(body).unwrap_or_default().read();
        record.reply = Some(reply);
        record.finish = finish;
        record.model = model.filter(|m| !m.is_empty()).or(record.model);
        record.cost_microdollars = usage.total_cost_microdollars.clone().or(usage.cost_microdollars.clone());
        record.tokens = usage.tokens();
        if record.cost_microdollars.is_none() {
            let priced = prices.and_then(|p| p.price(&record.tokens));
            if let Some(priced) = priced {
                record.cost_microdollars = Some(Number::from(priced as i64));
                record.cost_source = Some("profile prices".into());
            }
        }
    } else if let Ok(local) = Local::deserialize(&body) {
        let meta = local.meta_info;
        record.finish = match meta.finish_reason {
            Json::Object(reason) => reason.get("type").and_then(Json::as_str).map(str::to_owned),
            other => other.as_str().map(str::to_owned),
        };
        record.reply = Some(CallReply { text: local.text, ..Default::default() });
        record.tokens = Tokens::Counted { input: meta.prompt_tokens, cached: meta.cached_tokens, output: meta.completion_tokens, cache_write: None };
        if let Some(q) = meta.queue_time.filter(|q| *q >= 0.0) {
            let seconds = record.seconds.as_ref().and_then(Number::as_f64).filter(|s| *s != 0.0).unwrap_or(q);
            record.queue_s = Some(thousandths(q.min(seconds)));
        }
    } else {
        record.error = match body {
            Json::Object(mut d) => d.remove("error").unwrap_or(Json::Object(d)),
            other => other,
        };
    }
    record
}

/// ``ToolTrace``: the tools an agent ran, from its Affordance trace, by the request id
/// of the model call whose reply asked for them; fed a byte stream as it is read.
#[derive(Default)]
pub struct ToolTrace {
    pub tools: HashMap<String, Vec<ToolRun>>,
    pub queues: HashMap<String, f64>,
    pub admitted: Vec<(String, f64)>,
    partial: Vec<u8>,
    turns: HashMap<String, String>,
    tasks: HashMap<String, (String, f64)>,
    starts: HashMap<String, Number>,
    pub clocks: Vec<(f64, f64)>,
}

/// A tool an agent ran, ``offset_s`` after the start of the call that asked for it.
#[derive(Clone)]
pub struct ToolRun { pub name: String, pub offset_s: f64, pub seconds: Option<f64>, status: Json }

/// A tool as a call record shows it.
#[derive(Serialize, Deserialize, Clone)]
pub struct Tool { pub name: String, pub at: f64, pub seconds: Option<f64>, status: Json }

#[derive(Deserialize)]
#[serde(from = "String")]
enum TraceKind { Clock, Render, Generate, Tool, Other }
impl From<String> for TraceKind {
    fn from(kind: String) -> Self {
        match kind.as_str() {
            "clock" => Self::Clock, "render" => Self::Render, "generate" => Self::Generate, "tool" => Self::Tool, _ => Self::Other,
        }
    }
}

/// One line of a trace, as far as the calls read it.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Event {
    #[serde(deserialize_with = "lenient")] t: Option<TraceKind>,
    #[serde(deserialize_with = "lenient")] at_ms: Option<Number>,
    #[serde(deserialize_with = "lenient")] wall_ms: Option<f64>,
    #[serde(deserialize_with = "lenient")] request_id: Option<String>,
    #[serde(deserialize_with = "lenient")] harness_queue_ms: Option<f64>,
    #[serde(deserialize_with = "lenient")] tool: Option<String>,
    #[serde(deserialize_with = "lenient")] ms: Option<f64>,
    #[serde(deserialize_with = "trace_id")] turn: Option<String>, #[serde(deserialize_with = "trace_id")] task: Option<String>, status: Json,
}

fn trace_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<Json>::deserialize(d)?.map(|id| id.to_string()))
}

impl ToolTrace {
    /// ``(request_id, tool)`` for each tool it added.
    pub fn feed(&mut self, data: &[u8]) -> Vec<(String, ToolRun)> {
        let mut all = std::mem::take(&mut self.partial);
        all.extend_from_slice(data);
        let mut lines: Vec<&[u8]> = all.split(|b| *b == b'\n').collect();
        let last = lines.pop().unwrap_or_default().to_vec();
        let added = lines.into_iter().filter_map(|raw| self.line(raw)).collect();
        self.partial = last;
        added
    }

    fn line(&mut self, raw: &[u8]) -> Option<(String, ToolRun)> {
        let has = |n: &[u8]| raw.windows(n.len()).any(|w| w == n);
        if !has(b"\"tool\"") && !has(b"\"render\"") && !has(b"\"generate\"") && !has(b"\"clock\"") {
            return None;
        }
        let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw).trim_ascii_start();
        if !raw.starts_with(b"{") { return None; }
        let e = codec::record::<Event>(raw).ok()??;
        let at_ms = e.at_ms?;
        let at = at_ms.as_f64()?;
        match e.t? {
            TraceKind::Clock => self.clocks.extend(e.wall_ms.map(|w| (at, w))),
            TraceKind::Render => { self.turns.insert(e.turn?, e.task?); }
            TraceKind::Generate => {
                let Some(rid) = e.request_id else { return None };
                self.tasks.insert(e.task?, (rid.clone(), at));
                self.starts.insert(rid.clone(), at_ms);
                if let Some(q) = e.harness_queue_ms.filter(|q| *q >= 0.0) {
                    self.queues.insert(rid.clone(), thousandths(q / 1000.0));
                    self.admitted.push((rid, thousandths(q / 1000.0)));
                }
            }
            TraceKind::Tool => {
                let task = self.turns.get(&e.turn?)?;
                let (rid, start) = self.tasks.get(task)?.clone();
                let tool = ToolRun { name: e.tool?, offset_s: thousandths((at - start) / 1000.0), seconds: e.ms.map(|ms| ms / 1000.0), status: e.status };
                let runs = self.tools.entry(rid.clone()).or_default();
                runs.push(tool.clone());
                runs.sort_by(|a, b| a.offset_s.total_cmp(&b.offset_s));
                return Some((rid, tool));
            }
            TraceKind::Other => {}
        }
        None
    }

    /// What the trace adds to a call record: the tools its reply asked for (``at``
    /// absolute, named as its tool calls when the reply did not say), its clock anchor, and
    /// its admission wait and whole queue time.
    pub fn attach(&self, record: &mut CallRecord) {
        let Some(rid) = record.request_id.clone() else { return };
        let runs = self.tools.get(&rid).map_or(&[][..], |v| &v[..]);
        if let (Some(at), false) = (record.at.as_ref().and_then(Number::as_f64), runs.is_empty()) {
            record.tools = Some(runs.iter().map(|t| Tool { name: t.name.clone(), at: thousandths(at + t.offset_s), seconds: t.seconds, status: t.status.clone() }).collect());
            if let Some(reply) = record.reply.as_mut().filter(|r| r.tool_calls.iter().all(|c| c.arguments.is_null())) {
                reply.tool_calls = runs.iter().map(|t| ToolCall { name: Some(t.name.clone()), arguments: Json::Null }).collect();
            }
        }
        if let (Some(start), Some(_)) = (self.starts.get(&rid), &record.at) {
            record.clock_ms = Some(start.clone());
        }
        if let (Some(admission), Some(_)) = (self.queues.get(&rid), record.seconds.as_ref().and_then(Number::as_f64)) {
            let total = Some(thousandths(record.queue_s.or(record.admitted_queue_s).unwrap_or(0.0) - record.admission_s.unwrap_or(0.0) + admission));
            if record.queue_s.is_some() { record.queue_s = total } else { record.admitted_queue_s = total }
            record.admission_s = Some(*admission);
        }
    }
}

/// A call's new messages since the previous call.
pub fn prompt_delta(previous: &[Json], messages: &[Json]) -> RecordedPrompt {
    let start = previous.iter().zip(messages).take_while(|(a, b)| a == b).count();
    RecordedPrompt::Delta { from: start, total: messages.len(), messages: messages[start..].to_vec() }
}

/// Chat/Anthropic messages, else Responses input items.
pub fn request_messages(request: &Request) -> &[Json] {
    match request.data.as_ref().and_then(|d| d.body.as_ref()).map(|b| (&b.messages, &b.input)) {
        Some((Json::Array(m), _) | (Json::Null, Json::Array(m))) => m,
        _ => &[],
    }
}

/// A message or channel post an agent's journal says it received, as the harness sends it.
#[derive(Deserialize)]
pub struct Delivery { pub(crate) name: Posting, pub(crate) clock_ms: f64, pub(crate) payload: Posted }

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Posting { Message, ChannelMsg }

/// A post's request id (an older release's ``_msg``) tells one post from its copies to each member.
#[derive(Deserialize)]
pub(crate) struct Posted { pub text: String, pub from: Option<String>, pub from_member: Option<String>, #[serde(default)] pub channel: String,
                           pub request: Option<Json>, #[serde(rename = "_msg")] pub msg: Option<Json> }

/// A committed journal frame: one input, or a batch of events and results.
#[derive(Deserialize)]
#[serde(tag = "input", rename_all = "lowercase")]
enum Frame { Event(Delivery), Batch { inputs: Vec<Json> } }

/// The deliveries a journal frame records (those with a clock).
pub(crate) fn message_events(entry: &Json) -> Vec<Delivery> {
    let event = |frame: Result<Frame, _>| match frame { Ok(Frame::Event(d)) if d.clock_ms != 0.0 => Some(d), _ => None };
    match Frame::deserialize(entry) {
        Ok(Frame::Batch { inputs }) => inputs.iter().filter_map(|e| event(Frame::deserialize(e))).collect(),
        frame => event(frame).into_iter().collect(),
    }
}

/// The message and channel_msg events a journal records.
pub fn deliveries<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Vec<Delivery> {
    let has = |raw: &[u8], n: &[u8]| raw.windows(n.len()).any(|w| w == n);
    lines.filter(|raw| has(raw, b"\"message\"") || has(raw, b"\"channel_msg\""))
        .filter_map(|raw| codec::load_bytes(raw).ok()).flat_map(|entry| message_events(&entry)).collect()
}

#[cfg(feature = "pack")]
impl CallRecord {
    pub(crate) fn search_text(&self) -> serde_json::Result<String> {
        let mut response = Vec::new();
        if let Some(reply) = &self.reply {
            response.extend(reply.reasoning.iter().cloned());
            if !reply.text.is_null() { response.push(codec::display(&reply.text).into_owned()); }
            for tool in &reply.tool_calls { response.push(serde_json::to_string(tool)?); }
        }
        Ok(multiplet_archive::calls::search_text(self.prompt.messages(), response, &self.error))
    }
}

/// A journal line as far as its calls read it: a ``reply`` input's token ids and clock.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct JournalReply { pub input: Option<String>, ids: Vec<i64>, cut_off: bool, pub clock_ms: Option<f64>, prompt: Option<String> }

/// One call from a journal
/// ``reply`` input, decoded with the agent's pinned tokenizer; the prompt known only by
/// its hash.
pub(crate) fn journal_record(agent: &str, seq: i128, entry: JournalReply, tokenizer: Option<&crate::viewer::tokenizer::Tokenizer>, journal: &str, line: i128) -> CallRecord {
    let text = tokenizer.map(|t| Json::from(t.decode(&entry.ids, false))).unwrap_or_default();
    CallRecord {
        seq, agent: agent.to_owned(), request_id: None, at: entry.clock_ms.filter(|ms| *ms != 0.0).and_then(|ms| Number::from_f64(ms / 1000.0)),
        seconds: None, model: None, status: Some(if entry.cut_off { "cut_off" } else { "ok" }.into()),
        finish: entry.cut_off.then(|| "length".into()), prompt: RecordedPrompt::Journal { sha256: entry.prompt },
        reply: Some(CallReply { text, ..Default::default() }), tokens: Tokens::Replied { output: entry.ids.len() }, cost_microdollars: None,
        error: if tokenizer.is_some() { Json::Null } else { "no tokenizer to decode token ids".into() }, source: serde_json::json!({"journal":journal,"line":line}), ..Default::default()
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::*;

    #[test]
    fn reads_tool_trace_with_a_lone_surrogate() {
        let mut trace = ToolTrace::default();
        let tools = trace.feed(
            concat!(
                r#"{"t":"render","at_ms":1000,"turn":1,"task":10}"#, "\n",
                r#"{"t":"generate","at_ms":1000,"task":10,"request_id":"req"}"#, "\n",
                r#"{"t":"tool","at_ms":2000,"turn":1,"tool":"search\udfff"}"#, "\n",
            ).as_bytes(),
        );
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].0, "req");
        assert_eq!(tools[0].1.name, "search�");
    }

    #[test]
    fn bills_cached_and_uncached_tokens_at_their_own_rates() {
        let rates = codec::load_bytes(br#"{"cacheRead":0.3,"cacheWrite":3.75,"input":3,"longContext":{"above":100,"input":6,"output":22.5},"output":15}"#).unwrap();
        let rates = Prices::deserialize(&rates).unwrap();
        let counted = |input: Option<i64>, cached: Option<i64>, output: Option<i64>| Tokens::Counted {
            input: input.map(Number::from), cached: cached.map(Number::from), output: output.map(Number::from), cache_write: None };
        for (input, expected) in [
            (counted(Some(50), Some(10), Some(5)), Some(198)),
            (counted(Some(500), None, Some(1)), Some(3022)),
            (Tokens::Unknown {}, None),
            (counted(None, None, None), None),
        ] {
            assert_eq!(rates.price(&input), expected);
        }
    }

    #[test]
    fn counts_each_provider_usage_shape() {
        for (input, expected) in [
            (r#"{}"#, r#"{"cached":null,"input":null,"output":null}"#),
            (r#"null"#, r#"{"cached":null,"input":null,"output":null}"#),
            (r#"{"prompt_tokens":3}"#, r#"{"cached":null,"input":3,"output":null}"#),
            (r#"{"cache_creation_input_tokens":3,"cache_read_input_tokens":7,"input_tokens":10,"output_tokens":4}"#, r#"{"cache_write":3,"cached":7,"input":20,"output":4}"#),
            (r#"{"input_tokens":50,"input_tokens_details":{"cached_tokens":20},"output_tokens":5}"#, r#"{"cached":20,"input":50,"output":5}"#),
            (r#"{"completion_tokens":30,"cost_microdollars":42,"prompt_tokens":120,"prompt_tokens_details":{"cache_write_tokens":5,"cached_tokens":100,"note":"x"},"router_fee":1}"#, r#"{"cache_write":5,"cached":100,"input":120,"output":30}"#),
        ] {
            let input = codec::load_bytes(input.as_bytes()).unwrap();
            assert_eq!(serde_json::to_value(Usage::deserialize(&input).unwrap_or_default().tokens()).unwrap(), codec::load_bytes(expected.as_bytes()).unwrap());
        }
    }
}
