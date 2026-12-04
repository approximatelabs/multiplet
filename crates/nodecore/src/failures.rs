//! Readable failure reasons that say nothing of the node, classified as transient or not.
//!
//! A driver or build error is raw text: a ``Command '[ssh, -i, <key path>, ...]' timed
//! out`` line, a setup transcript ending in curl progress bars, or a model error naming
//! the server's address and the node's key file. Tenants see [`Failures::reason`]
//! instead: one short line with a class prefix, no argv, no progress output, and nothing
//! [`Failures::scrub`] removes (paths on the host, addresses, the node's name). ``scrub``
//! is the one rule for any error text that leaves the node for a tenant; the raw text
//! stays in the node's own records and log for operators.

use fancy_regex::{Captures, Regex};
use serde::Serialize;
use serde_json::Value as Json;
use multiplet_viewer::exposure::PRIVATE_SUFFIXES;
use std::sync::{LazyLock, OnceLock};

/// The node's failure classifier and its host-name pattern.
pub static FAILURES: LazyLock<Failures> = LazyLock::new(Failures::new);

/// What kind of failure a reason describes, and so whether it is retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The node could not place the work yet (retried).
    Capacity,
    /// A fault of the node's own machinery: internal SSH or VM command timeout, a busy
    /// node database, a build VM that died (retried).
    Infrastructure,
    /// A transient network fault during a download (retried).
    Network,
    /// No space left on a fleet's own disk quota, or an image build over its disk bound.
    Storage,
    /// The image's setup script failed on its own, or not one of a start's WireGuard
    /// egress tunnels answered.
    Setup,
    /// A VM cannot boot in its memory (its shape fails the same way).
    Memory,
    /// The model provider refused the request.
    ModelProvider,
    /// Anything else.
    Error,
}

impl Class {
    const ALL: [Class; 8] = [
        Class::Capacity,
        Class::Infrastructure,
        Class::Network,
        Class::Storage,
        Class::Setup,
        Class::Memory,
        Class::ModelProvider,
        Class::Error,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Class::Capacity => "capacity",
            Class::Infrastructure => "infrastructure",
            Class::Network => "network",
            Class::Storage => "storage",
            Class::Setup => "setup",
            Class::Memory => "memory",
            Class::ModelProvider => "model_provider",
            Class::Error => "error",
        }
    }
    pub fn transient(self) -> bool {
        matches!(self, Class::Capacity | Class::Infrastructure | Class::Network)
    }
}

/// A failure as a tenant may see it.
///
/// `reason` is typed as [`kernel::PublicText`], guaranteeing at compile time that it passed
/// through audited scrubbing or is a static public message (never raw `OperatorText`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Description {
    pub class: Class,
    pub reason: kernel::PublicText,
    pub transient: bool,
}

impl Description {
    fn new(class: Class, reason: &str) -> Self {
        Description {
            class,
            reason: kernel::PublicText::from_scrubbed(short(reason), kernel::ScrubWitness::audited()),
            transient: class.transient(),
        }
    }

    /// Return the tenant-visible reason as a [`kernel::PublicText`].
    pub fn public_reason(&self) -> kernel::PublicText {
        self.reason.clone()
    }
}

/// Where the host appends the runtime's log for the operator only.
pub const OPERATOR_TAIL: &str = "\nOperator runtime log:\n";

/// The public part of a message the host extended with the operator's runtime log.
pub fn without_diagnostics(message: &str) -> String {
    match message.split_once(OPERATOR_TAIL) {
        Some((public, _)) => public.strip_prefix("driver error: ").unwrap_or(public).to_string(),
        None => message.to_string(),
    }
}

/// The hosted binding's determinate request refusals.
fn request_refusal(code: i64) -> Option<&'static str> {
    match code {
        400 | 422 => Some("invalid model request"),
        404 => Some("check the model name and endpoint"),
        413 => Some("request too large"),
        415 => Some("unsupported request format"),
        _ => None,
    }
}

/// A customer's actionable reason from a hosted binding error; only recognized
/// explanations leave the node.
pub fn model_refusal(error: &str, customer: Option<bool>) -> Option<String> {
    if let Some(fact) = hostbase::refusals::fact(error) {
        return Some(hostbase::refusals::reason(&fact, customer));
    }
    let found = hostbase::refusals::HTTP.captures(error.strip_prefix("loop_error: ").unwrap_or(error))?;
    let code: i64 = found[1].parse().ok()?;
    request_refusal(code).map(|detail| format!("your model provider refused the request: {detail} (HTTP {code})"))
}

/// The first failed agent's refusal in a run's final report.
pub fn run_refusal(tail: &str) -> Option<String> {
    hostbase::refusals::launch_facts(tail, |e| model_refusal(e, None)).into_iter().next().map(|(_, r)| r)
}

pub const MAX_REASON: usize = 300;

/// A model server that did not answer a request in time (harness model_cache).
pub fn model_server_silent(name: &str, url: &str, seconds: f64, path: &str) -> String {
    format!("model server {name} at {url} did not answer in {seconds} s (GET {path})")
}

/// A model server that answers its status endpoints but does not generate: a 1-token
/// completion on `rank` hung (or failed 5xx) while it runs no request (harness
/// model_cache::serving). Also [`is_model_server_silent`]: the start fails once.
pub fn model_server_not_serving(name: &str, url: &str, rank: i64, seconds: f64, error: &str) -> String {
    format!("model server {name} at {url} is not serving: a 1-token completion on rank {rank} did not answer in {seconds} s and it runs no requests (POST /generate: {error})")
}

/// Whether `error` is [`model_server_silent`]'s: a start retried at once would only wait
/// on the same server again, so it fails once.
pub fn is_model_server_silent(error: &str) -> bool {
    error.contains("model server ") && (error.contains(" did not answer in ") || error.contains(" is not serving: "))
}

/// Whether `error` says the fleet by itself is more than its model endpoint can hold (the
/// harness's model cache budget): only fewer agents or a lower context ceiling can start,
/// so the start fails once with that message instead of being retried.
pub fn is_fleet_over_model_budget(error: &str) -> bool {
    error.contains("model cache budget: this fleet alone ")
}

// The placement packer's "does not fit right now" vocabulary, also matched on build
// errors stored as flattened text.
const CAPACITY_SIGNATURES: &[&str] = &[
    "lacks memory headroom",
    "lack memory headroom",
    "host ram headroom insufficient",
    "placement does not fit",
    "cannot place fleet",
    "cannot fit a worker numa cpu pool yet",
    "does not fit remaining numa memory",
    "no longer fits its retained numa memory",
];

const NETWORK_SIGNATURES: &[&str] = &[
    "connection reset by peer",
    "could not resolve host",
    "temporary failure resolving",
    "temporary failure in name resolution",
    "no buffer space available",
    "network is unreachable",
    "connection timed out",
    "tls handshake timeout",
    "i/o timeout",
    "unexpected eof",
    "connection refused",
];

pub const PATH: &str = "(path)";
pub const ADDRESS: &str = "(address)";
pub const NODE: &str = "(node)";

// The fields of a record that hold free text: an exception's (``error``), or what the
// node's own code wrote about a cause or a place.
const FREE_TEXT: &[&str] = &["error", "detail", "reason", "host"];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}
static ANSI: LazyLock<Regex> = LazyLock::new(|| regex(r"\x1b\[[0-9;?]*[A-Za-z]"));
static PROGRESS: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\s\d.,:%kKMGTB/-]*$"));
static PROGRESS_HEADER: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s*(% Total|Dload\s+Upload)"));
static URL: LazyLock<Regex> = LazyLock::new(|| regex(r#"\b(?:https?|ftp)://([^/\s'"]+)[^\s'"]*"#));
static HOST_PATH: LazyLock<Regex> = LazyLock::new(|| regex(r"(?<![\w:/.~-])/(?:[\w.@+-]+/)+[\w.@+-]+"));
static IPV4: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?<![\w.])(?:\d{1,3}\.){3}\d{1,3}(?::\d{1,5})?(?!\w|\.\d)"));
static IPV6: LazyLock<Regex> = LazyLock::new(|| regex(r"(?<![\w:.])(?:[0-9A-Fa-f]{0,4}:){2,}[0-9A-Fa-f.]{0,15}(?![\w:])"));
static NAME_PORT: LazyLock<Regex> = LazyLock::new(|| regex(r"(?<![\w.@/-])[A-Za-z][\w.-]*:\d{2,5}(?![\w:.])"));
static BRACKETED: LazyLock<Regex> = LazyLock::new(|| regex(r"\[\(address\)\](?::\d{1,5})?"));
static ARGV: LazyLock<Regex> = LazyLock::new(|| regex(r"Command '\[([^\]]*)\]'"));
static TIMED_OUT: LazyLock<Regex> = LazyLock::new(|| regex(r"timed out after ([\d.]+) seconds"));
static CURL: LazyLock<Regex> = LazyLock::new(|| regex(r"curl: \((\d+)\)\s*(.*)"));
static BUILD_BOUND: LazyLock<Regex> = LazyLock::new(|| regex(r"the image build exceeded its disk bound of [^\n]*"));
static BOOT_MEMORY: LazyLock<Regex> = LazyLock::new(|| regex(r"memory: VM (\S+) cannot boot in its memory[^\n]*"));
const CURL_TRANSIENT: &[i64] = &[5, 6, 7, 16, 18, 28, 35, 52, 55, 56, 92];

/// The failure texts a tenant may see, without the node's own names (its host name and
/// fully qualified name), which a tenant never sees.
pub struct Failures {
    /// None: this host's, looked up when first needed.
    host: Option<[String; 2]>,
    names: OnceLock<Option<Regex>>,
    private: OnceLock<Regex>,
}

// A pattern too costly to match (fancy_regex's backtrack limit) is no match.
fn matched(re: &Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(false)
}
fn capture<'a>(re: &Regex, text: &'a str) -> Option<Captures<'a>> {
    re.captures(text).ok().flatten()
}
fn replace(re: &Regex, text: &str, value: &str) -> String {
    substitute(re, text, |_| value.to_string())
}
fn substitute(re: &Regex, text: &str, mut f: impl FnMut(&Captures) -> String) -> String {
    let mut out = String::new();
    let mut pos = 0;
    for c in re.captures_iter(text).map_while(|c| c.ok()) {
        let m = c.get(0).unwrap();
        out.push_str(&text[pos..m.start()]);
        out.push_str(&f(&c));
        pos = m.end();
    }
    out.push_str(&text[pos..]);
    out
}

impl Default for Failures {
    fn default() -> Self {
        Self::new()
    }
}

impl Failures {
    /// This node's.
    pub fn new() -> Self {
        Self { host: None, names: OnceLock::new(), private: OnceLock::new() }
    }
    /// A host named `hostname` (fully qualified, `fqdn`).
    pub fn named(hostname: &str, fqdn: &str) -> Self {
        Self { host: Some([hostname.into(), fqdn.into()]), names: OnceLock::new(), private: OnceLock::new() }
    }

    fn node_names(&self) -> Option<&Regex> {
        self.names
            .get_or_init(|| {
                let mut names = self.host.clone().unwrap_or_else(|| [hostname(), fqdn()]).to_vec();
                names.retain(|n| !n.is_empty() && n != "localhost");
                let short: Vec<String> = names.iter().map(|n| n.split('.').next().unwrap().to_string()).collect();
                names.extend(short);
                names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
                names.dedup();
                let (words, plain): (Vec<String>, Vec<String>) =
                    names.into_iter().partition(|n| n.chars().all(char::is_alphabetic));
                let escape = |v: Vec<String>| v.iter().map(|n| regex::escape(n)).collect::<Vec<_>>().join("|");
                let mut parts = vec![];
                if !plain.is_empty() {
                    parts.push(format!(r"(?<![\w.-])(?:{})", escape(plain)));
                }
                if !words.is_empty() {
                    parts.push(format!(r"(?<=@)(?:{})", escape(words)));
                }
                (!parts.is_empty()).then(|| regex(&format!(r"(?:{})(?![\w-]|\.\w)", parts.join("|"))))
            })
            .as_ref()
    }

    /// A URL's host as a tenant may see it: a public name, else ``(address)``.
    fn url_host(&self, c: &Captures) -> String {
        let host = c[1].rsplit('@').next().unwrap();
        let name = if host.starts_with('[') { host } else { host.rsplit_once(':').map_or(host, |p| p.0) };
        let public = name.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_err()
            && name.contains('.')
            && !PRIVATE_SUFFIXES.iter().any(|s| name.to_lowercase().ends_with(s));
        if public { name.into() } else { ADDRESS.into() }
    }

    fn private_name(&self) -> &Regex {
        self.private.get_or_init(|| {
            let suffixes: Vec<String> = PRIVATE_SUFFIXES.iter().map(|s| regex::escape(s)).collect();
            regex(&format!(r"(?<![\w.-])[\w-]+(?:\.[\w-]+)*(?:{})(?![\w-]|\.\w)", suffixes.join("|")))
        })
    }

    /// The text without host paths, addresses, argv or the node's names.
    pub fn scrub(&self, text: &str) -> String {
        let text = without_diagnostics(text);
        let text = substitute(&ARGV, &text, |c| format!("command {}", argv0(&c[1])));
        let text = substitute(&URL, &text, |c| self.url_host(c));
        let mut text = substitute(&IPV6, &text, |c| {
            if c[0].parse::<std::net::Ipv6Addr>().is_ok() { ADDRESS.into() } else { c[0].into() }
        });
        for (re, replacement) in [
            (&*BRACKETED, ADDRESS),
            (&*IPV4, ADDRESS),
            (self.private_name(), ADDRESS),
            (&*NAME_PORT, ADDRESS),
            (&*HOST_PATH, PATH),
        ] {
            text = replace(re, &text, replacement);
        }
        match self.node_names() {
            Some(names) => replace(names, &text, NODE),
            None => text,
        }
    }

    fn network(&self, lines: &[String], joined: &str) -> Option<String> {
        if let Some(c) = lines.iter().rev().find_map(|line| capture(&CURL, line)) {
            let code = c[1].parse::<i64>().ok().filter(|code| CURL_TRANSIENT.contains(code))?;
            let host = URL
                .captures_iter(joined)
                .map_while(|m| m.ok())
                .map(|m| self.url_host(&m))
                .filter(|h| h != ADDRESS)
                .last();
            let at = host.map(|s| format!(" from {s}")).unwrap_or_default();
            let error = self.scrub(&c[2]);
            let error = if error.trim().is_empty() { "curl error" } else { error.trim() };
            return Some(format!("download{at} failed: {error} (curl {code})"));
        }
        let lowered = joined.to_lowercase();
        let signature = NETWORK_SIGNATURES.iter().find(|s| lowered.contains(*s))?;
        let line = lines.iter().rev().find(|l| l.to_lowercase().contains(signature));
        Some(self.scrub(line.map_or(signature, |l| l.as_str())))
    }

    /// The class and the tenant's reason of a raw error text.
    pub fn describe(&self, error: &str) -> Description {
        let raw = without_diagnostics(error);
        let mut text = raw.trim();
        if text.is_empty() {
            return Description::new(Class::Error, "");
        }
        let driver_text = text.strip_prefix("driver error: ").unwrap_or(text);
        if driver_text.starts_with("model_provider: ") {
            text = driver_text; // the host classified the run before bounding its log tail
        }
        let exit_one = "the agent runtime exited with status 1 during its start:";
        let refusal = match driver_text.strip_prefix(exit_one) {
            Some(tail) => run_refusal(tail),
            None => model_refusal(driver_text, None),
        };
        if let Some(refusal) = refusal {
            return Description::new(Class::ModelProvider, &format!("model_provider: {refusal}"));
        }
        if let Some(bound) = capture(&BUILD_BOUND, text) {
            return Description::new(Class::Storage, &format!("storage: {}", self.scrub(&bound[0])));
        }
        if let Some(memory) = capture(&BOOT_MEMORY, text) {
            return Description::new(Class::Memory, &self.scrub(&memory[0]));
        }
        // network::wireguard::no_handshake: no tunnel answered the node's key, so a start
        // retried at once only sends it to new servers.
        if driver_text.starts_with("no WireGuard egress tunnel completed a handshake within ") {
            return Description::new(Class::Setup, &format!("setup: {}", self.scrub(driver_text)));
        }
        if let Some(class) = prefixed(text) {
            return Description::new(class, &self.scrub(text));
        }
        let (head, transcript) = text.split_once("; last output:").unwrap_or((text, ""));
        let mut head = head.strip_prefix("driver error: ").unwrap_or(head).trim();
        let lines = visible_lines(if transcript.is_empty() { text } else { transcript });
        let joined = lines.join("\n");
        let lowered = text.to_lowercase();
        let mut context = String::new();
        static IMAGE: LazyLock<Regex> = LazyLock::new(|| regex(r"^image (\S+) build failed: (?:driver error: )?"));
        if let Some(image) = capture(&IMAGE, head) {
            context = format!(" (image {})", &image[1]);
            head = &head[image.get(0).unwrap().end()..];
            if let Some(class) = prefixed(head) {
                return Description::new(class, &format!("{}{context}", self.scrub(head)));
            }
        }
        let result = |class: Class, reason: &str| Description::new(class, &format!("{}: {reason}{context}", class.name()));
        if CAPACITY_SIGNATURES.iter().any(|s| lowered.contains(s)) {
            let line = head.lines().next().or_else(|| lines.last().map(String::as_str)).unwrap_or_default();
            return result(Class::Capacity, &self.scrub(line));
        }
        for (needle, reason) in [
            ("did not become ready", "a VM did not become ready in time"),
            ("database is locked", "node database busy (database is locked)"),
            ("build vm exited while setup.sh was running", "the build VM exited while the setup script was running"),
        ] {
            if lowered.contains(needle) {
                return result(Class::Infrastructure, reason);
            }
        }
        if let (Some(time), Some(argv)) = (capture(&TIMED_OUT, head), capture(&ARGV, head)) {
            if let Ok(secs) = time[1].parse::<f64>() {
                let what = match argv0(&argv[1]) {
                    "ssh" => "internal SSH command to the VM".into(),
                    s => format!("internal command {s}"),
                };
                return result(Class::Infrastructure, &format!("{what} timed out after {secs} s"));
            }
        }
        if lowered.contains("[errno 28]") || lowered.contains("no space left on device") {
            return result(Class::Storage, "no space left on device (disk quota full)");
        }
        let last = || lines.last().map(|s| self.scrub(s));
        if head.starts_with("setup.sh for image") || !transcript.is_empty() {
            if let Some(network) = self.network(&lines, &joined) {
                return result(Class::Network, &format!("{network} during the setup script"));
            }
            if head.contains("still running after") {
                static LIMIT: LazyLock<Regex> = LazyLock::new(|| regex(r"after (\d+) s"));
                let limit = capture(&LIMIT, head).map(|c| format!(" after {} s", &c[1])).unwrap_or_default();
                let output = last().unwrap_or_else(|| "none".into());
                return Description::new(Class::Setup, &format!("setup script timed out{limit}{context}; last output: {output}"));
            }
            let output = last().unwrap_or_else(|| "no output".into());
            return Description::new(Class::Setup, &format!("setup script failed{context}: {output}"));
        }
        if let Some(network) = self.network(&lines, &joined) {
            return result(Class::Network, &network);
        }
        let first = lines.first().map(|s| self.scrub(s)).unwrap_or_default();
        let last = last().unwrap_or_default();
        let message = if lines.len() <= 1 || first == last { first } else { format!("{first} … {last}") };
        if context.is_empty() { Description::new(Class::Error, &message) } else { result(Class::Error, &message) }
    }

    /// The tenant's reason for a raw error text.
    pub fn reason(&self, error: &str) -> String {
        self.describe(error).reason.into_string()
    }

    /// A stored provider refusal from before ownership was classified is worded by who
    /// owns the binding (the spec's routes and endpoints; with ``agent``, only that
    /// agent's route); anything else is [`Failures::reason`].
    pub fn reason_for(&self, error: &str, spec: Option<&Json>, agent: Option<&str>) -> String {
        let spec = spec.filter(|s| s.as_object().is_some_and(|o| !o.is_empty()));
        let (Some(spec), Some(refusal)) = (spec, hostbase::refusals::stored_fact(error)) else { return self.reason(error) };
        let spec: Routes = serde_json::from_value(spec.clone()).unwrap_or_default();
        let routes = spec.routes();
        let mut profiles: Vec<&str> = vec![];
        for (id, profile) in &routes {
            if agent.is_none_or(|a| a == *id) && !profiles.contains(profile) {
                profiles.push(profile);
            }
        }
        let customer = |p: &&str| spec.is_customer(p);
        let customer = if profiles.is_empty() {
            None
        } else if profiles.iter().all(customer) {
            Some(true)
        } else if !profiles.iter().any(customer) {
            Some(false)
        } else {
            None
        };
        format!("model_provider: {}", hostbase::refusals::reason(&refusal, customer))
    }

    /// A record as a tenant may see it: every ``error`` text worded as a reason and
    /// every other free-text field scrubbed, at any depth.
    pub fn public(&self, value: &Json) -> Json {
        match value {
            Json::Object(fields) => Json::Object(
                fields
                    .iter()
                    .map(|(k, v)| {
                        let shown = match v.as_str() {
                            Some(s) if k == "error" => self.reason(s).into(),
                            Some(s) if FREE_TEXT.contains(&k.as_str()) => self.scrub(s).into(),
                            _ => self.public(v),
                        };
                        (k.clone(), shown)
                    })
                    .collect(),
            ),
            Json::Array(items) => Json::Array(items.iter().map(|v| self.public(v)).collect()),
            other => other.clone(),
        }
    }

    /// The reason a fleet waiting on a shared image build sees: its own build's reason,
    /// else only the class.
    pub fn shared_reason(&self, error: &str, own: bool) -> String {
        let d = self.describe(error);
        if own {
            return d.reason.into_string();
        }
        let retrying = if d.transient { "; retrying" } else { "" };
        format!("{}: the shared image build for these inputs failed{retrying}", d.class.name())
    }
}

/// The routes of a fleet spec: its model profile, and each agent's own.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub struct Routes {
    model: Option<ModelRoute>,
    agents: Vec<AgentRoute>,
    endpoints: serde_json::Map<String, Json>,
}
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct ModelRoute {
    profile: Option<String>,
}
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct AgentRoute {
    id: String,
    model: Option<Json>,
}
impl AgentRoute {
    fn profile<'a>(&'a self, default: &'a str) -> &'a str {
        self.model.as_ref().and_then(Json::as_str).unwrap_or(default)
    }
}
impl Routes {
    fn default_profile(&self) -> Option<&str> {
        self.model.as_ref().and_then(|model| model.profile.as_deref())
    }

    /// Each agent's model profile, when the fleet names one.
    pub fn routes(&self) -> Vec<(&str, &str)> {
        let Some(profile) = self.default_profile() else { return vec![] };
        let mut out: Vec<(&str, &str)> = vec![];
        for agent in &self.agents {
            let chosen = agent.profile(profile);
            match out.iter_mut().find(|(id, _)| *id == agent.id) {
                Some(slot) => slot.1 = chosen,
                None => out.push((&agent.id, chosen)),
            }
        }
        out
    }

    /// The default profile first, followed by the distinct agent overrides.
    pub fn profiles(&self) -> Vec<&str> {
        let Some(default) = self.default_profile() else { return Vec::new() };
        let mut seen = std::collections::BTreeSet::new();
        std::iter::once(default).chain(self.agents.iter().map(|agent| agent.profile(default)))
            .filter(|profile| seen.insert(*profile)).collect()
    }

    /// Whether the fleet supplies this model endpoint.
    pub fn is_customer(&self, profile: &str) -> bool {
        self.endpoints.contains_key(profile)
    }
}

fn prefixed(s: &str) -> Option<Class> {
    if s.starts_with("setup script failed") || s.starts_with("setup script timed out") {
        return Some(Class::Setup);
    }
    Class::ALL.into_iter().find(|c| s.strip_prefix(c.name()).is_some_and(|t| t.starts_with(": ")))
}

fn argv0(s: &str) -> &str {
    let name = s.split(',').next().unwrap().trim().trim_matches(['\'', '"']).rsplit('/').next().unwrap();
    if name.is_empty() { "command" } else { name }
}

fn short(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > MAX_REASON {
        format!("{}…", s.chars().take(MAX_REASON - 1).collect::<String>())
    } else {
        s
    }
}

/// The lines of a transcript a person reads: no colour codes, progress bars or blanks.
pub fn visible_lines(text: &str) -> Vec<String> {
    replace(&ANSI, text, "")
        .replace('\r', "\n")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !matched(&PROGRESS, l) && !matched(&PROGRESS_HEADER, l))
        .map(String::from)
        .collect()
}

/// The VM a boot-memory failure names.
pub fn boot_memory_vm(text: &str) -> Option<String> {
    capture(&BOOT_MEMORY, text).map(|c| c[1].to_string())
}

/// This host's name.
pub fn hostname() -> String {
    if let Ok(name) = std::env::var("MULTIPLET_NODE_HOSTNAME") {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is writable for its length; gethostname NUL-terminates within it.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return String::new();
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

#[repr(C)]
struct HostEnt {
    h_name: *mut libc::c_char,
    h_aliases: *mut *mut libc::c_char,
    h_addrtype: libc::c_int,
    h_length: libc::c_int,
    h_addr_list: *mut *mut libc::c_char,
}
unsafe extern "C" {
    fn gethostbyaddr_r(
        addr: *const libc::c_void, len: libc::socklen_t, kind: libc::c_int, ret: *mut HostEnt,
        buf: *mut libc::c_char, buflen: libc::size_t, result: *mut *mut HostEnt, h_errnop: *mut libc::c_int,
    ) -> libc::c_int;
}

/// The name resolved to its first address, then that address's (hostname, aliases).
fn gethostbyaddr(name: &str) -> Option<(String, Vec<String>)> {
    use std::net::ToSocketAddrs;
    let address = (name, 0).to_socket_addrs().ok()?.next()?;
    let (octets, family): (Vec<u8>, libc::c_int) = match address.ip() {
        std::net::IpAddr::V4(a) => (a.octets().to_vec(), libc::AF_INET),
        std::net::IpAddr::V6(a) => (a.octets().to_vec(), libc::AF_INET6),
    };
    let mut entry = std::mem::MaybeUninit::<HostEnt>::zeroed();
    let mut buffer = vec![0 as libc::c_char; 16384];
    let mut result: *mut HostEnt = std::ptr::null_mut();
    let mut herr: libc::c_int = 0;
    // SAFETY: every pointer is to live, correctly sized storage owned here.
    let rc = unsafe {
        gethostbyaddr_r(octets.as_ptr().cast(), octets.len() as libc::socklen_t, family, entry.as_mut_ptr(),
                        buffer.as_mut_ptr(), buffer.len(), &mut result, &mut herr)
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    let text = |p: *const libc::c_char| unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned();
    // SAFETY: on success result points at entry, whose strings live in buffer.
    let entry = unsafe { &*result };
    if entry.h_name.is_null() {
        return None;
    }
    let mut aliases = vec![];
    let mut cursor = entry.h_aliases;
    while !cursor.is_null() && unsafe { !(*cursor).is_null() } {
        aliases.push(text(unsafe { *cursor }));
        cursor = unsafe { cursor.add(1) };
    }
    Some((text(entry.h_name), aliases))
}

/// The first of the host's reverse name and aliases that contains a dot, else its
/// reverse name; the plain host name if lookup fails.
fn fqdn() -> String {
    let name = hostname();
    let Some((hostname, aliases)) = gethostbyaddr(&name) else { return name };
    std::iter::once(&hostname).chain(aliases.iter()).find(|n| n.contains('.')).cloned().unwrap_or(hostname)
}
