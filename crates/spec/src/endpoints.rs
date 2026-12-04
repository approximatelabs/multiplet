//! Model endpoints a fleet file names itself: an OpenAI-compatible server for the fleet or for
//! one agent group (an inline model), instead of a named model.
//!
//! In fleet/v1, wherever a model name is accepted (`spec.model`, `agents[].model`):
//!
//! ``text
//!     model: {url: http://host:8001/v1, model: some-model, context: 131072}
//!     model: {url: https://api.example.com/v1, model: some-model, key: {secret: example}}
//! ``
//!
//! `key` names a secret (`multiplet secret set NAME`): the fleet file carries the name, never
//! the value. The control plane holds the value and hands it to the node the fleet runs on.
//!
//! The internal form keeps each endpoint once, under `spec.endpoints`, by a name derived from its
//! settings (`ep-` and 12 hex digits), and agents name it as they name any model. A node turns it
//! into a model binding for that fleet only (node/api/SPEC.md "Model endpoints").
use crate::errors::{quoted, quoted_list, spec, Result};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::LazyLock;

pub const PREFIX: &str = "ep-";
pub const MODES: [&str; 3] = ["openai-chat", "responses", "anthropic"];
const KEYS: [&str; 15] = [
    "admission",
    "cacheTtl",
    "context",
    "headers",
    "key",
    "maxNewTokens",
    "maxTokensField",
    "mode",
    "model",
    "providerOptions",
    "sampling",
    "strictTools",
    "template",
    "tokenizer",
    "url",
];
/// A secret's name.
static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z][a-z0-9-]{0,62}$").unwrap());
pub const MAX_CONTEXT: i64 = 16777216;
pub const MAX_NEW: i64 = 1048576;
/// The most any fleet may ask for: the hard maximum of the registry's
/// max_endpoint_admission. A node allows its own value of that row (published in its
/// limits) and refuses more (limits.endpoint_errors).
pub static MAX_ADMISSION: LazyLock<i64> = LazyLock::new(|| crate::limit_registry::limit("max_endpoint_admission").hard_max as i64);

/// Whether `name` names an endpoint (`ep-...`) rather than a model.
pub fn is_name(name: &Value) -> bool {
    name.as_str().is_some_and(|n| n.starts_with(PREFIX))
}

pub fn is_secret_name(value: &str) -> bool {
    SECRET_NAME.is_match(value)
}

/// Whether `value` can be a secret's value: 1 to 8192 printable ASCII characters, no spaces.
pub fn is_secret_value(value: &str) -> bool {
    (1..=8192).contains(&value.len()) && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Parse an absolute HTTP(S) URL without accepting repaired or relative URLs.
pub fn parse_http_url(text: &str) -> Option<url::Url> {
    let text = text.trim_matches(|ch: char| ch.is_ascii_whitespace());
    let (scheme, rest) = text.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.is_empty()
        || rest.starts_with(['/', '\\', '?', '#'])
        || text.bytes().any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
    {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    url.has_host().then_some(url)
}

pub fn default_url(mode: &str) -> Option<&'static str> {
    match mode {
        "responses" => Some("https://api.openai.com/v1"),
        "anthropic" => Some("https://api.anthropic.com"),
        _ => None,
    }
}

fn header_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Validate endpoint fields and return the normalized API base.
fn validate(value: &Value, path: &str) -> Result<String> {
    let fields = value.as_object().ok_or_else(|| spec(format!("{path} must be an object")))?;
    let mut unknown: Vec<&String> = fields.keys().filter(|k| !KEYS.contains(&k.as_str())).collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(spec(format!("{path}: unknown fields {} (a model endpoint takes {})", quoted_list(unknown), quoted_list(KEYS))));
    }
    let mode = match fields.get("mode") {
        None => "openai-chat",
        Some(v) => v
            .as_str()
            .filter(|m| MODES.contains(m))
            .ok_or_else(|| spec(format!("{path}.mode must be {}", quoted_list(MODES))))?,
    };
    let url = match fields.get("url") {
        Some(v) => v
            .as_str()
            .filter(|u| !u.is_empty() && u.chars().count() <= 2048)
            .ok_or_else(|| spec(format!("{path}.url must be the server's API base, e.g. http://host:8000/v1")))?,
        None => default_url(mode)
            .ok_or_else(|| spec(format!("{path}.url must be the server's API base, e.g. http://host:8000/v1")))?,
    };
    let parts = parse_http_url(url).ok_or_else(|| spec(format!("{path}.url must be http(s) with a host")))?;
    if !parts.username().is_empty()
        || parts.password().is_some_and(|p| !p.is_empty())
        || parts.query().is_some_and(|q| !q.is_empty())
        || parts.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(spec(format!("{path}.url must have no credentials, query or fragment")));
    }
    let suffix = match mode {
        "anthropic" => "/v1/messages",
        "responses" => "/responses",
        _ => "/chat/completions",
    };
    if parts.path().trim_end_matches('/').ends_with(suffix) {
        return Err(spec(format!("{path}.url is the API base; omit the {suffix} suffix")));
    }
    let model = fields.get("model").and_then(Value::as_str).filter(|m| !m.trim().is_empty() && m.chars().count() <= 256);
    model.ok_or_else(|| spec(format!("{path}.model must name the server's model (its /v1/models id)")))?;
    let bounded = |key: &str, top| fields.get(key).map(|v| {
        v.as_i64().filter(|n| (1..=top).contains(n))
            .ok_or_else(|| spec(format!("{path}.{key} must be an integer from 1 to {top}")))
    }).transpose();
    let context = bounded("context", MAX_CONTEXT)?;
    let max_new_tokens = bounded("maxNewTokens", MAX_NEW)?;
    bounded("admission", *MAX_ADMISSION)?;
    fields.get("template").map(|v| {
        let kind = if mode == "openai-chat" { "an OpenAI-compatible" } else { "a hosted" };
        (v == "messages").then_some("messages")
            .ok_or_else(|| spec(format!("{path}.template must be messages for {kind} endpoint")))
    }).transpose()?;
    fields.get("tokenizer").map(|v| {
        v.as_str().filter(|t| !t.is_empty() && t.chars().count() <= 256 && !t.contains('/') && !t.starts_with('.'))
            .ok_or_else(|| spec(format!("{path}.tokenizer must name a tokenizer installed on the node (a file name, no path)")))
    }).transpose()?;
    if let Some(sampling) = fields.get("sampling") {
        if !sampling.as_object().is_some_and(|s| s.values().all(|v| v.is_number() || v.is_string() || v.is_boolean())) {
            return Err(spec(format!("{path}.sampling must map field names to numbers, strings or booleans")));
        }
    }
    if let Some(opts) = fields.get("providerOptions") {
        if !opts.is_object() {
            return Err(spec(format!("{path}.providerOptions must be an object")));
        }
    }
    if let Some(headers) = fields.get("headers") {
        let map = headers
            .as_object()
            .filter(|h| h.iter().all(|(k, v)| header_name(k) && v.is_string()))
            .ok_or_else(|| spec(format!("{path}.headers must map header names to string values")))?;
        if map.values().any(|v| v.as_str().is_some_and(|s| s.bytes().any(|b| b != 9 && (b < 32 || b == 127)))) {
            return Err(spec(format!("{path}.headers values cannot contain control characters")));
        }
        let mut lowered: Vec<String> = map.keys().map(|k| k.to_ascii_lowercase()).collect();
        let count = lowered.len();
        lowered.sort();
        lowered.dedup();
        if lowered.len() != count {
            return Err(spec(format!("{path}.headers names one header twice")));
        }
        let mut owned = vec!["authorization", "content-type", "x-api-key"];
        if mode == "anthropic" {
            owned.push("anthropic-version");
        }
        if lowered.iter().any(|k| owned.contains(&k.as_str())) {
            return Err(spec(format!(
                "{path}.headers cannot set Authorization, Content-Type, X-Api-Key{}",
                if mode == "anthropic" { " or Anthropic-Version" } else { "" }
            )));
        }
    }
    if let Some(field) = fields.get("maxTokensField") {
        if mode != "openai-chat" {
            return Err(spec(format!("{path}.maxTokensField is only supported for mode openai-chat")));
        }
        if !matches!(field.as_str(), Some("max_tokens" | "max_completion_tokens")) {
            return Err(spec(format!("{path}.maxTokensField must be max_tokens or max_completion_tokens")));
        }
    }
    if let Some(strict) = fields.get("strictTools") {
        if mode != "responses" {
            return Err(spec(format!("{path}.strictTools is only supported for mode responses")));
        }
        if !strict.is_boolean() {
            return Err(spec(format!("{path}.strictTools must be a boolean")));
        }
    }
    if let Some(ttl) = fields.get("cacheTtl") {
        if mode != "anthropic" {
            return Err(spec(format!("{path}.cacheTtl is only supported for mode anthropic")));
        }
        if !matches!(ttl.as_str(), Some("5m" | "1h")) {
            return Err(spec(format!("{path}.cacheTtl must be 5m or 1h")));
        }
    }
    if let Some(key) = fields.get("key") {
        let secret = key.as_object().filter(|k| k.len() == 1).and_then(|k| k.get("secret")?.as_str());
        if !secret.is_some_and(is_secret_name) {
            return Err(spec(format!("{path}.key must be {{secret: NAME}}, the name of a secret (lowercase letters, digits and hyphens, starting with a letter); set its value with `multiplet secret set NAME`")));
        }
    }
    if max_new_tokens.zip(context).is_some_and(|(new, context)| new >= context) {
        return Err(spec(format!("{path}.maxNewTokens must be below its context")));
    }
    Ok(url.trim_end_matches('/').to_owned())
}

/// A normalized endpoint in stored field order.
pub fn parse(mut value: Value, path: &str) -> Result<Value> {
    let url = validate(&value, path)?;
    if value.get("url").and_then(Value::as_str) != Some(url.as_str()) {
        value["url"] = url.into();
    }
    let Value::Object(mut fields) = value else { return Err(spec(format!("{path} must be an object"))) };
    let ordered = [
        "mode",
        "url",
        "model",
        "context",
        "maxNewTokens",
        "maxTokensField",
        "admission",
        "template",
        "tokenizer",
        "sampling",
        "providerOptions",
        "headers",
        "strictTools",
        "cacheTtl",
        "key",
    ]
    .into_iter()
    .filter_map(|key| fields.shift_remove_entry(key))
    .collect();
    Ok(Value::Object(ordered))
}

/// The secret names a normalized spec's endpoints use, sorted.
pub fn secrets_of(spec_body: &Value) -> Vec<String> {
    let endpoints = spec_body.get("endpoints").and_then(Value::as_object).into_iter().flatten();
    let names: BTreeSet<String> = endpoints.filter_map(|(_, e)| e.pointer("/key/secret")?.as_str().map(String::from)).collect();
    names.into_iter().collect()
}

/// Validate an internal `spec.endpoints` map against the model names agents use.
pub(crate) fn check(endpoints: Option<&Value>, used: &std::collections::HashSet<String>) -> Result<()> {
    let empty = Map::new();
    let endpoints = endpoints.map_or(Some(&empty), Value::as_object).ok_or_else(|| spec("spec.endpoints must map endpoint names to endpoints"))?;
    for (key, value) in endpoints {
        if !key.starts_with(PREFIX) {
            return Err(spec(format!("spec.endpoints: {} is not an endpoint name", quoted(key))));
        }
        let url = validate(value, &format!("spec.endpoints.{key}"))?;
        let expected = if value.get("url").and_then(Value::as_str) == Some(url.as_str()) {
            name(value)
        } else {
            let mut normalized = value.clone();
            normalized["url"] = url.into();
            name(&normalized)
        };
        if expected != *key {
            return Err(spec(format!("spec.endpoints.{key}: its name does not match its settings")));
        }
    }
    let mut missing: Vec<&str> = used.iter().map(String::as_str).filter(|n| n.starts_with(PREFIX) && !endpoints.contains_key(*n)).collect();
    missing.sort();
    if !missing.is_empty() {
        return Err(spec(format!("agents name model endpoints the fleet does not define: {}", quoted_list(missing))));
    }
    let mut unused: Vec<&String> = endpoints.keys().filter(|k| !used.contains(k.as_str())).collect();
    unused.sort();
    if !unused.is_empty() {
        return Err(spec(format!("spec.endpoints: {} are named by no agent", quoted_list(unused))));
    }
    Ok(())
}

/// The name of an endpoint: `ep-` and 12 hex digits of the hash of its canonical text.
pub fn name(endpoint: &Value) -> String {
    let digest = Sha256::digest(crate::json::canonical(endpoint).as_bytes());
    format!("{PREFIX}{}", &format!("{digest:x}")[..12])
}
