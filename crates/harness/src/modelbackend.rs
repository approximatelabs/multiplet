//! Resolve a model profile into the client configuration a harness runs.
//!
//! Modes: local-sglang, remote, vllm, openai-chat, anthropic, responses, mock.
//! Credentials are a file and a variable name. This crate checks the file's mode and
//! never reads the secret, except the cache probe of an SGLang server that requires its key.

use crate::doc::{self, HarnessSettings, NodeConfig, Obj, ResolvedModel, Retry};
use crate::errors::{Error, Result};
use crate::spec;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const LOCAL_SGLANG: &str = "local-sglang";
pub const REMOTE: &str = "remote";
pub const MOCK: &str = "mock";
pub const VLLM: &str = "vllm";
pub const OPENAI_CHAT: &str = "openai-chat";
pub const ANTHROPIC: &str = "anthropic";
pub const RESPONSES: &str = "responses";
pub const MODES: [&str; 7] = [LOCAL_SGLANG, REMOTE, MOCK, VLLM, OPENAI_CHAT, ANTHROPIC, RESPONSES];
pub const COMPLETIONS_KIND: &str = "completions";
pub const CHAT_KIND: &str = "chat";
pub const ANTHROPIC_KIND: &str = "anthropic";
pub const RESPONSES_KIND: &str = "responses";
pub const HOSTED_MODES: [&str; 3] = [OPENAI_CHAT, ANTHROPIC, RESPONSES];
pub const HOSTED_KINDS: [&str; 3] = [CHAT_KIND, ANTHROPIC_KIND, RESPONSES_KIND];
pub const SGLANG_KIND: &str = "sglang";
pub const MOCK_KIND: &str = "mock";
pub const DEFAULT_MODE: &str = LOCAL_SGLANG;
pub const HARNESS_KEYS: [&str; 11] = [
    "tokenizer", "template", "templateOptions", "maxNewTokens", "summary", "admission", "fold", "adapters", "prices",
    "contextTokens", "cache",
];
pub const PRICE_KEYS: [&str; 4] = ["input", "cacheRead", "cacheWrite", "output"];
pub const TEMPLATES: [&str; 3] = ["glm53", "deepseek_v41", "messages"];
pub const CHAT_TEMPLATE: &str = "messages";
pub const DEFAULT_TEMPLATE: &str = "deepseek_v41";

const SGLANG_MODES: [&str; 2] = [LOCAL_SGLANG, REMOTE];
const CLIENT_COMMON: [&str; 7] = ["url", "sampling", "provider_options", "key_file", "key_name", "request_timeout_s", "retry"];
const RETRY_KEYS: [&str; 4] = ["for_s", "wait_s", "on", "refused"];

fn default_mode() -> String { DEFAULT_MODE.to_owned() }

/// A platform `models` entry, checked and then split into a client binding and harness settings.
#[derive(Clone, Debug, Deserialize)]
pub struct RawProfile {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tokenizer: Option<String>,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default, rename = "templateOptions")]
    pub template_options: Option<Obj>,
    #[serde(default, rename = "maxNewTokens", deserialize_with = "kernel::lenient::opt_int")]
    pub max_new_tokens: Option<i64>,
    #[serde(default)]
    pub summary: Option<Obj>,
    #[serde(default)]
    pub admission: Option<Value>,
    #[serde(default)]
    pub fold: Option<Value>,
    #[serde(default)]
    pub adapters: Option<Obj>,
    #[serde(default)]
    pub prices: Option<Value>,
    #[serde(default, rename = "contextTokens", deserialize_with = "kernel::lenient::opt_int")]
    pub context_tokens: Option<i64>,
    #[serde(default)]
    pub cache: Option<Value>,
    #[serde(default)]
    pub sampling: Option<Obj>,
    #[serde(default)]
    pub provider_options: Option<Obj>,
    #[serde(default)]
    pub key_file: Option<String>,
    #[serde(default)]
    pub key_name: Option<String>,
    #[serde(default)]
    pub request_timeout_s: Option<Value>,
    #[serde(default)]
    pub retry: Option<Value>,
    #[serde(default, deserialize_with = "kernel::lenient::opt_int")]
    pub ranks: Option<i64>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub stall_s: Option<Value>,
    #[serde(default)]
    pub sessions: Option<Value>,
    #[serde(default)]
    pub headers: Option<Obj>,
    #[serde(default)]
    pub cache_ttl: Option<String>,
    #[serde(default)]
    pub strict_tools: Option<bool>,
    #[serde(default)]
    pub max_tokens_field: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde::de::IgnoredAny>,
}

pub fn default_url(mode: &str) -> Option<&'static str> {
    match mode {
        ANTHROPIC => Some("https://api.anthropic.com"),
        RESPONSES => Some("https://api.openai.com/v1"),
        _ => None,
    }
}

fn url_suffix(mode: &str) -> &'static str {
    match mode {
        OPENAI_CHAT => "/chat/completions",
        ANTHROPIC => "/v1/messages",
        _ => "/responses",
    }
}

pub fn runtime_feature(kind: &str) -> Option<&'static str> {
    match kind {
        ANTHROPIC_KIND => Some("model_anthropic_messages"),
        RESPONSES_KIND => Some("model_openai_responses"),
        _ => None,
    }
}

pub fn kind_for(mode: &str) -> Option<&'static str> {
    Some(match mode {
        LOCAL_SGLANG | REMOTE => SGLANG_KIND,
        VLLM => COMPLETIONS_KIND,
        OPENAI_CHAT => CHAT_KIND,
        ANTHROPIC => ANTHROPIC_KIND,
        RESPONSES => RESPONSES_KIND,
        MOCK => MOCK_KIND,
        _ => return None,
    })
}

pub fn client_keys(mode: &str) -> Vec<&'static str> {
    if mode == MOCK { return Vec::new(); }
    let mut keys = CLIENT_COMMON.to_vec();
    match mode {
        LOCAL_SGLANG | REMOTE => { keys.extend(["ranks", "stream", "stall_s", "sessions"]); }
        VLLM => keys.extend(["ranks", "stream", "stall_s"]),
        OPENAI_CHAT => keys.extend(["model", "headers", "stream", "max_tokens_field"]),
        ANTHROPIC => keys.extend(["model", "headers", "stream", "cache_ttl"]),
        RESPONSES => keys.extend(["model", "headers", "stream", "strict_tools"]),
        _ => {}
    }
    keys
}

fn node_keys(mode: &str) -> Vec<&'static str> {
    let mut keys = vec!["mode", "kind"];
    if !HOSTED_MODES.contains(&mode) { keys.push("name"); }
    keys.extend(HARNESS_KEYS);
    keys
}

fn credential_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn header_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn parse_profile(value: &Value) -> Result<RawProfile> {
    if !value.is_object() { return Err(Error::control("models entry must be a mapping")); }
    RawProfile::deserialize(value).map_err(|error| Error::control(error.to_string()))
}

pub fn mode_of(model: &RawProfile) -> &str { model.mode.as_str() }

pub fn kind_of(model: &RawProfile) -> Result<Option<&'static str>> { Ok(kind_for(&model.mode)) }

pub fn endpoint_url(model: &RawProfile) -> Result<String> {
    if let Some(url) = model.url.as_deref().filter(|url| !url.is_empty()) { return Ok(url.to_owned()); }
    default_url(&model.mode).map(str::to_owned).ok_or_else(|| Error::control("model has no endpoint url"))
}

pub fn display_name(model: &RawProfile) -> Result<String> {
    let text = if HOSTED_MODES.contains(&model.mode.as_str()) { model.model.as_deref() } else { model.name.as_deref() };
    text.filter(|text| !text.is_empty()).map(str::to_owned).ok_or_else(|| Error::control("model has no display name"))
}

fn finite_number(value: &Value, key: &str, positive: bool) -> Result<()> {
    let bad = || Error::control(format!("models entry {key} must be a finite {} number", if positive { "positive" } else { "nonnegative" }));
    let number = match value { Value::Number(n) => n.as_f64(), _ => None };
    match number {
        Some(n) if n.is_finite() && n >= 0.0 && (!positive || n > 0.0) => Ok(()),
        _ => Err(bad()),
    }
}

fn sorted_join(mut names: Vec<&str>) -> String {
    names.sort();
    names.dedup();
    names.join(", ")
}

fn check_fields(profile: &RawProfile, mode: &str) -> Result<()> {
    let mut allowed = node_keys(mode);
    allowed.extend(client_keys(mode));
    let mut unknown: Vec<_> = profile.extra.keys().map(String::as_str).collect();
    for (key, present) in [
        ("name", profile.name.is_some()), ("url", profile.url.is_some()), ("model", profile.model.is_some()),
        ("sampling", profile.sampling.is_some()), ("provider_options", profile.provider_options.is_some()),
        ("key_file", profile.key_file.is_some()), ("key_name", profile.key_name.is_some()),
        ("request_timeout_s", profile.request_timeout_s.is_some()), ("retry", profile.retry.is_some()),
        ("ranks", profile.ranks.is_some()), ("stream", profile.stream.is_some()), ("stall_s", profile.stall_s.is_some()),
        ("sessions", profile.sessions.is_some()), ("headers", profile.headers.is_some()),
        ("cache_ttl", profile.cache_ttl.is_some()), ("strict_tools", profile.strict_tools.is_some()),
        ("max_tokens_field", profile.max_tokens_field.is_some()),
    ] {
        if present && !allowed.contains(&key) { unknown.push(key); }
    }
    if !unknown.is_empty() {
        return Err(Error::control(format!(
            "model backend mode {mode} does not accept field(s) {}; allowed: {}",
            sorted_join(unknown), sorted_join(allowed)
        )));
    }
    let kind = kind_for(mode).expect("a known mode");
    if let Some(stated) = profile.kind.as_deref() {
        if stated != kind {
            return Err(Error::control(format!("model backend mode {mode} uses kind {kind}, not {stated}")));
        }
    }
    if profile.key_file.is_some() != profile.key_name.is_some() {
        return Err(Error::control("model credentials need both key_file and key_name"));
    }
    if let Some(path) = &profile.key_file {
        if !path.starts_with('/') { return Err(Error::control("models entry key_file must be an absolute path on the node")); }
        if !profile.key_name.as_deref().is_some_and(credential_name) {
            return Err(Error::control("models entry key_name must be a variable name in key_file"));
        }
    }
    if let Some(timeout) = &profile.request_timeout_s { finite_number(timeout, "request_timeout_s", true)?; }
    Ok(())
}

fn check_hosted(profile: &RawProfile, mode: &str) -> Result<()> {
    let required: &[&str] = if default_url(mode).is_some() { &["model", "key_file", "key_name"] } else { &["url", "model", "key_file", "key_name"] };
    for key in required {
        let missing = match *key {
            "url" => profile.url.is_none(),
            "model" => profile.model.as_deref().unwrap_or("").trim().is_empty(),
            "key_file" => profile.key_file.is_none(),
            "key_name" => profile.key_name.is_none(),
            _ => false,
        };
        if missing { return Err(Error::control(format!("model backend mode {mode} requires {key}"))); }
    }
    if let Some(url) = &profile.url {
        let invalid = || Error::control(format!("model backend mode {mode} url must be an http(s) base URL"));
        let parts = kernel::fetch::parse_url(url).map_err(|_| invalid())?;
        if !parts.username().is_empty() || parts.password().is_some_and(|p| !p.is_empty())
            || parts.query().is_some_and(|q| !q.is_empty())
            || parts.fragment().is_some_and(|f| !f.is_empty())
        {
            return Err(Error::control("model url cannot contain credentials, a query or a fragment"));
        }
        let suffix = url_suffix(mode);
        if parts.path().trim_end_matches('/').ends_with(suffix) {
            return Err(Error::control(format!("model url is the API base; omit the {suffix} suffix")));
        }
    }
    let headers = profile.headers.as_ref();
    if let Some(headers) = headers {
        if !headers.iter().all(|(name, value)| header_name(name) && value.is_string()) {
            return Err(Error::control("models entry headers must map header names to string values"));
        }
        if headers.values().any(|value| value.as_str().is_some_and(|text| text.bytes().any(|b| b != 9 && (b < 32 || b == 127)))) {
            return Err(Error::control("models entry header values cannot contain control characters"));
        }
        let mut lowered: Vec<String> = headers.keys().map(|name| name.to_ascii_lowercase()).collect();
        let count = lowered.len();
        lowered.sort();
        lowered.dedup();
        if lowered.len() != count { return Err(Error::control("models entry headers name one header twice")); }
        let mut owned = vec!["authorization", "content-type", "x-api-key"];
        if mode == ANTHROPIC { owned.push("anthropic-version"); }
        if lowered.iter().any(|name| owned.contains(&name.as_str())) {
            return Err(Error::control(format!(
                "models entry headers cannot set Authorization, Content-Type, X-Api-Key{}",
                if mode == ANTHROPIC { " or Anthropic-Version" } else { "" }
            )));
        }
    } else if profile.headers.is_some() {
        return Err(Error::control("models entry headers must map header names to string values"));
    }
    if mode == ANTHROPIC {
        let ttl = profile.cache_ttl.as_deref().unwrap_or("5m");
        if !matches!(ttl, "5m" | "1h") { return Err(Error::control("models entry cache_ttl must be 5m or 1h")); }
    }
    if let Some(field) = profile.max_tokens_field.as_deref() {
        if !matches!(field, "max_tokens" | "max_completion_tokens") {
            return Err(Error::control("models entry max_tokens_field must be max_tokens or max_completion_tokens"));
        }
    }
    Ok(())
}

fn retry_of(stated: Option<&Value>, mode: &str) -> Result<Retry> {
    let empty = Value::Object(Obj::new());
    let stated = stated.unwrap_or(&empty);
    let Value::Object(fields) = stated else {
        return Err(Error::control(format!("models entry retry must be a mapping of {}", RETRY_KEYS.join(", "))));
    };
    if let Some(unknown) = spec::unknown(fields.keys(), &RETRY_KEYS, ", ") {
        return Err(Error::control(format!("models entry retry must be a mapping of {} ({unknown})", RETRY_KEYS.join(", "))));
    }
    let mut retry = Retry {
        for_s: if mode == ANTHROPIC || mode == RESPONSES { Value::from(7) } else { Value::from("forever") },
        wait_s: None, on: None, refused: None,
    };
    if let Some(value) = fields.get("for_s") { retry.for_s = value.clone(); }
    retry.wait_s = fields.get("wait_s").cloned();
    retry.on = fields.get("on").cloned();
    retry.refused = fields.get("refused").cloned();
    Ok(retry)
}

/// Separate node profile metadata from the model client's configuration.
pub fn resolve(profile: &RawProfile) -> Result<ResolvedModel> {
    let mode = profile.mode.as_str();
    if !MODES.contains(&mode) {
        return Err(Error::control(format!("unknown model backend mode {mode}; expected one of {}", MODES.join(", "))));
    }
    check_fields(profile, mode)?;
    if profile.cache.is_some() && !SGLANG_MODES.contains(&mode) {
        return Err(Error::control("models entry cache (the model cache budget) is for an SGLang endpoint: local-sglang or remote"));
    }
    let mut resolved = ResolvedModel {
        kind: kind_for(mode).expect("known").to_owned(),
        url: profile.url.clone(),
        name: profile.name.clone(),
        model: profile.model.clone(),
        sampling: profile.sampling.clone(),
        provider_options: profile.provider_options.clone(),
        key_file: profile.key_file.clone(),
        key_name: profile.key_name.clone(),
        request_timeout_s: profile.request_timeout_s.clone(),
        retry: None,
        ranks: profile.ranks,
        stream: profile.stream,
        stall_s: profile.stall_s.clone(),
        sessions: profile.sessions.clone(),
        headers: profile.headers.clone(),
        cache_ttl: profile.cache_ttl.clone(),
        strict_tools: profile.strict_tools,
        max_tokens_field: profile.max_tokens_field.clone(),
        template: None,
        template_options: None,
        context: None,
        tokenizer: None,
    };
    if SGLANG_MODES.contains(&mode) {
        if resolved.url.as_deref().unwrap_or("").is_empty() {
            return Err(Error::control(format!("model backend mode {mode} requires a url")));
        }
        resolved.name = None;
    } else if mode == VLLM {
        if resolved.url.as_deref().unwrap_or("").is_empty() || resolved.name.as_deref().unwrap_or("").is_empty() {
            return Err(Error::control("model backend mode vllm requires a url and the served model name"));
        }
        resolved.ranks = None;
    } else if HOSTED_MODES.contains(&mode) {
        check_hosted(profile, mode)?;
        resolved.url = Some(endpoint_url(profile)?);
        resolved.name = None;
    }
    if mode != MOCK { resolved.retry = Some(retry_of(profile.retry.as_ref(), mode)?); }
    Ok(resolved)
}

pub type Stat<'a> = &'a dyn Fn(&Path) -> Result<u32>;

pub fn real_stat(path: &Path) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    if path.as_os_str().as_encoded_bytes().contains(&0) { return Err(Error::invalid("stat: embedded null in path")); }
    std::fs::metadata(path).map(|meta| meta.mode()).map_err(|error| crate::errors::io(&error, path))
}

/// A hosted key file must be a regular file private to the service user. The secret is not read.
pub fn check_credential_source(model: &ResolvedModel, stat: Stat) -> Result<()> {
    if !HOSTED_KINDS.contains(&model.kind.as_str()) { return Ok(()); }
    let path = model.key_file.as_deref().unwrap_or("");
    let mode = stat(Path::new(path)).map_err(|error| {
        if error.kind == crate::errors::Kind::Io { Error::control(format!("model credential file {path} is unavailable: {error}")) } else { error }
    })?;
    if mode & libc::S_IFMT != libc::S_IFREG { return Err(Error::control(format!("model credential file {path} must be a regular file"))); }
    if mode & 0o007 != 0 { return Err(Error::control(format!("model credential file {path} must not be accessible to other users (chmod o-rwx)"))); }
    Ok(())
}

pub type Connect<'a> = &'a dyn Fn(&str, u16, f64) -> Result<()>;

pub fn real_connect(host: &str, port: u16, timeout: f64) -> Result<()> {
    use std::net::ToSocketAddrs;
    if timeout.is_nan() || timeout < 0.0 { return Err(Error::invalid("timeout must be a nonnegative number of seconds")); }
    let addresses = (host, port).to_socket_addrs().map_err(|error| Error::other(error.to_string()))?;
    let mut last = Error::other("no address for endpoint");
    for address in addresses {
        let connection = if timeout == 0.0 {
            let socket = socket2::Socket::new(socket2::Domain::for_address(address), socket2::Type::STREAM, None)
                .map_err(|error| Error::os(&error, None))?;
            socket.set_nonblocking(true).map_err(|error| Error::os(&error, None))?;
            match socket.connect(&address.into()) {
                Err(error) if error.raw_os_error() == Some(libc::EINPROGRESS) => Ok(()),
                other => other,
            }
        } else {
            std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs_f64(timeout)).map(drop)
        };
        match connection {
            Ok(()) => return Ok(()),
            Err(error) => last = Error::os(&error, None),
        }
    }
    Err(last)
}

/// `(healthy, detail)`. A mock profile is healthy. No request is sent and no credential is read.
pub fn health(model: &RawProfile, timeout: f64, connect: Connect) -> Result<(bool, Option<String>)> {
    if model.mode == MOCK { return Ok((true, None)); }
    let url = match endpoint_url(model) {
        Ok(url) if !url.is_empty() => url,
        _ => return Ok((false, Some("no endpoint url".into()))),
    };
    let parts = match kernel::fetch::parse_url(&url) {
        Ok(parts) => parts,
        Err(error) => return Ok((false, Some(error.message))),
    };
    let host = parts.host_str().unwrap_or("").trim_matches(['[', ']']);
    let Some(port) = parts.port_or_known_default() else { return Ok((false, Some("no endpoint url".into()))) };
    match connect(host, port, timeout) {
        Ok(()) => Ok((true, None)),
        Err(error) if matches!(error.kind, crate::errors::Kind::Io | crate::errors::Kind::Invalid) || error.kind == crate::errors::Kind::Other => {
            Ok((false, Some(format!("endpoint unreachable: {error}"))))
        }
        Err(error) => Err(error),
    }
}

pub fn is_sglang(model: &ResolvedModel) -> bool { model.kind == SGLANG_KIND }

/// Alias → registered adapter name, for the agents on this profile. Customer YAML cannot name a path.
pub fn adapter_bindings(profile: &RawProfile, agents: &[&crate::doc::SpecAgent]) -> Result<BTreeMap<String, String>> {
    let mut catalog = BTreeMap::new();
    for (alias, name) in profile.adapters.iter().flatten() {
        let registered = name.as_str().filter(|text| !text.trim().is_empty() && !alias.is_empty())
            .ok_or_else(|| Error::control("models entry adapters must map aliases to registered adapter names"))?;
        catalog.insert(alias.clone(), registered.to_owned());
    }
    let requested: BTreeSet<_> = agents.iter().filter_map(|agent| agent.adapter.as_deref()).collect();
    if (!catalog.is_empty() || !requested.is_empty()) && !SGLANG_MODES.contains(&profile.mode.as_str()) {
        return Err(Error::control("named adapters require an SGLang model"));
    }
    let missing: Vec<_> = requested.into_iter().filter(|alias| !catalog.contains_key(*alias)).collect();
    if !missing.is_empty() {
        return Err(Error::control(format!("adapter aliases not offered by this model: {}", missing.join(", "))));
    }
    Ok(catalog)
}

fn check_prices(model: &RawProfile) -> Result<()> {
    let Some(value) = &model.prices else { return Ok(()) };
    fn rates(obj: &Value, nested: bool) -> Result<&serde_json::Map<String, Value>> {
        let invalid = || Error::control(format!(
            "models entry prices take {} (USD per million tokens){}",
            PRICE_KEYS.join(", "), if nested { "" } else { " and longContext" }
        ));
        let fields = obj.as_object().ok_or_else(invalid)?;
        let extra = if nested { "above" } else { "longContext" };
        if fields.keys().any(|key| !PRICE_KEYS.contains(&key.as_str()) && key != extra) {
            return Err(invalid());
        }
        for key in PRICE_KEYS {
            if let Some(rate) = fields.get(key) { finite_number(rate, key, false)?; }
        }
        Ok(fields)
    }
    let fields = rates(value, false)?;
    if !(fields.contains_key("input") && fields.contains_key("output")) {
        return Err(Error::control("models entry prices need input and output"));
    }
    if let Some(long) = fields.get("longContext") {
        let above = rates(long, true)?.get("above")
            .ok_or_else(|| Error::control("models entry prices.longContext needs above (prompt tokens)"))?;
        finite_number(above, "above", true)?;
    }
    Ok(())
}

pub fn harness_settings(model: &Value, config: &NodeConfig) -> Result<HarnessSettings> {
    profile_settings(&parse_profile(model)?, config)
}

pub(crate) fn profile_settings(profile: &RawProfile, config: &NodeConfig) -> Result<HarnessSettings> {
    check_prices(profile)?;
    let tokenizer = profile.tokenizer.clone().or_else(|| config.tokenizer.clone()).filter(|path| !path.is_empty())
        .ok_or_else(|| Error::control("models entry tokenizer must be a path"))?;
    let max_new = profile.max_new_tokens.or(config.max_new_tokens).unwrap_or(4096);
    if max_new < 1 { return Err(Error::control("maxNewTokens must be a positive integer")); }
    let chat = HOSTED_MODES.contains(&profile.mode.as_str());
    let template = profile.template.clone().unwrap_or_else(|| if chat { CHAT_TEMPLATE } else { DEFAULT_TEMPLATE }.to_owned());
    if !TEMPLATES.contains(&template.as_str()) {
        return Err(Error::control(format!("unknown model template {template}; expected one of {}", TEMPLATES.join(", "))));
    }
    if chat {
        if template != CHAT_TEMPLATE {
            return Err(Error::control(format!("model backend mode {} renders only template {CHAT_TEMPLATE}", profile.mode)));
        }
        if profile.template_options.is_some() {
            return Err(Error::control("templateOptions do not apply to template messages; use sampling or provider_options"));
        }
    } else if template == CHAT_TEMPLATE {
        return Err(Error::control(format!(
            "template messages needs a hosted chat backend (mode {}), not {}",
            HOSTED_MODES.join(", "), profile.mode
        )));
    }
    let mut options = if chat { Obj::new() } else {
        let mut kept = Obj::new();
        kept.insert("keep_replies".into(), Value::Bool(true));
        kept
    };
    if let Some(given) = &profile.template_options {
        for (key, value) in given { options.insert(key.clone(), value.clone()); }
    }
    let mut props = Obj::new();
    if let Some(fold) = &profile.fold {
        let problems = multiplet_spec::session::fold_problems(fold, "models entry fold");
        if !problems.is_empty() { return Err(Error::control(problems.join("; "))); }
        if let Some(map) = fold.as_object() {
            for (key, value) in map { props.insert(key.clone(), value.clone()); }
        }
    }
    let max_prompt = if let Some(window) = profile.context_tokens {
        if window <= max_new { return Err(Error::control("models entry contextTokens must be an integer above maxNewTokens")); }
        let ceiling = window - max_new;
        let c_hi = props.get("c_hi").and_then(Value::as_i64).unwrap_or(0);
        if c_hi > ceiling {
            return Err(Error::control(format!(
                "models entry fold c_hi ({c_hi}) must not exceed contextTokens - maxNewTokens ({ceiling})"
            )));
        }
        Some(ceiling)
    } else { None };
    Ok(HarnessSettings { tokenizer, max_new, template, template_options: options, props, max_prompt })
}

/// Apply template and context onto a resolved client binding.
pub fn present(resolved: &mut ResolvedModel, settings: &HarnessSettings, context_tokens: Option<i64>) {
    resolved.template = Some(settings.template.clone());
    if !settings.template_options.is_empty() {
        resolved.template_options = Some(settings.template_options.clone());
    }
    if let Some(window) = context_tokens { resolved.context = Some(window); }
}

pub fn summary_props(config: &NodeConfig, profile: Option<&RawProfile>) -> Result<doc::SummaryProps> {
    let mut settings = config.harness_summary.clone();
    if let Some(layer) = profile.and_then(|profile| profile.summary.as_ref()) {
        for (key, value) in layer { settings.insert(key.clone(), value.clone()); }
    }
    if let Some(unknown) = spec::unknown(settings.keys(), &["maxNewTokens", "temperature"], ", ") {
        return Err(Error::control(format!("unknown harnessSummary settings: {unknown}")));
    }
    let max_new = settings.get("maxNewTokens").map(i64::deserialize).transpose()?.unwrap_or(4096);
    if max_new < 1 { return Err(Error::control("harnessSummary.maxNewTokens must be a positive integer")); }
    let mut sampling = Obj::new();
    if let Some(temperature) = settings.get("temperature") {
        let number = temperature.as_f64();
        if !number.is_some_and(|n| (0.0..=2.0).contains(&n)) {
            return Err(Error::control("harnessSummary.temperature must be a number in [0, 2]"));
        }
        sampling.insert("temperature".into(), temperature.clone());
    }
    match profile.map(|p| p.mode.as_str()) {
        Some(RESPONSES) => { sampling.insert("tool_choice".into(), "none".into()); }
        Some(ANTHROPIC) => { sampling.insert("tool_choice".into(), serde_json::json!({"type": "none"})); }
        _ => {}
    }
    Ok(doc::SummaryProps { max_new, sampling })
}

/// The API key a local SGLang probe sends. Empty or absent is None. The value is not logged.
pub fn model_key(model: &ResolvedModel) -> Result<Option<String>> {
    let (Some(path), Some(name)) = (model.key_file.as_deref(), model.key_name.as_deref()) else { return Ok(None) };
    if path.is_empty() || name.is_empty() { return Ok(None); }
    let text = crate::system::read_text(Path::new(path))?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(&format!("{name}=")) {
            let value = rest.trim();
            return Ok(if value.is_empty() { None } else { Some(value.to_owned()) });
        }
    }
    Ok(None)
}
