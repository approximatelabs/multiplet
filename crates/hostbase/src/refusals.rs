//! Recognized provider refusals. Only a status and a fixed explanation cross the host boundary.
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::sync::LazyLock;

/// ``HTTP``: a hosted binding's status line at the start of an error.
pub static HTTP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:chat|anthropic|responses) HTTP (\d{3})\b").unwrap());
static UNKNOWN_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r#"(?i)^(?:unknown (?:model|route)(?:: .+)?|(?:model|route) not found(?:: .+)?|no endpoints found for .+|(?:the )?(?:model|route) [`'"]?[\w./:-]+[`'"]? does not exist(?: or you do not have access to it)?)\.?\z"#).unwrap());
static ELAPSED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" \(\d+ms\)\n?\z").unwrap());
static LOOP_ERROR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([\w.-]+): loop_error: (.+)\z").unwrap());

pub const INCIDENT: &str = "incident.platform_model_provider";
pub const ALERTED: &str = "; the operator has been alerted";

/// ``DETAIL``.
pub fn detail(status: i64) -> Option<&'static str> {
    match status { 401 => Some("invalid credentials"), 402 => Some("payment required"),
                   403 => Some("access denied"), 404 => Some("unknown model or route"), _ => None }
}
fn action(status: i64) -> Option<&'static str> {
    match status { 401 => Some("check your provider API key"), 403 => Some("check your provider key's permissions"),
                   404 => Some("check the model name and endpoint"), _ => None }
}

/// A refusal: ``{"status": int, "detail": str}``.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal { pub status: i64, pub detail: String }

#[derive(Default, Deserialize)]
#[serde(default)]
struct ProviderError {
    code: Value,
    message: Value,
}

/// The provider's answer says the model or route is unknown.
pub fn unknown_route(body: &str) -> bool {
    let message = ELAPSED.replace(body, "");
    if !message.starts_with('{') {
        return UNKNOWN_ROUTE.is_match(&message);
    }
    let Ok(Value::Object(mut response)) = serde_json::from_str(&message) else {
        return false;
    };
    let error = response.remove("error").unwrap_or(Value::Object(response));
    let Ok(error) = serde_json::from_value::<ProviderError>(error) else {
        return false;
    };
    matches!(error.code.as_str(), Some("model_not_found" | "route_not_found"))
        || error.message.as_str().is_some_and(|text| UNKNOWN_ROUTE.is_match(text))
}

/// A recognized provider refusal in a runtime's error line, or None.
pub fn fact(error: &str) -> Option<Refusal> {
    let raw = error.strip_prefix("loop_error: ").unwrap_or(error);
    let found = HTTP.captures(raw)?;
    let status: i64 = found[1].parse().ok()?;
    let known = detail(status)?;
    if status == 404 {
        let rest = raw[found.get(0).unwrap().end()..].trim_start_matches([':', ' ']).trim();
        if !unknown_route(rest) { return None; }
    }
    let detail = if status == 402 && raw.to_lowercase().contains("insufficient credits") { "insufficient credits" } else { known };
    Some(Refusal { status, detail: detail.to_string() })
}

/// None (unknown owner), Some(true) the customer's own
/// endpoint, Some(false) the platform's.
pub fn reason(refusal: &Refusal, customer: Option<bool>) -> String {
    let code = refusal.status;
    match customer {
        None => format!("a model provider refused the request (HTTP {code})"),
        Some(true) => format!("your model provider refused the request: {} (HTTP {code})",
                              action(code).unwrap_or(&refusal.detail)),
        Some(false) => format!("the platform's model provider refused the request (HTTP {code})"),
    }
}

/// ``stored_fact(error)`` of a text error.
pub fn stored_fact(text: &str) -> Option<Refusal> {
    let raw = text.strip_prefix("driver error: ").unwrap_or(text);
    fact(raw)
}

/// The run's final report, when every failed agent's
/// line is recognized by ``classify``; else nothing. Agents in report order.
pub fn launch_facts<T: Clone>(tail: &str, classify: impl Fn(&str) -> Option<T>) -> Vec<(String, T)> {
    let last = tail.rsplit_once(" agents failed:\n").map_or(tail, |(_, after)| after).trim();
    let mut facts: Vec<(String, T)> = vec![];
    for line in last.split(['\n', '\r']).filter(|l| !l.is_empty()) {
        let Some(found) = LOOP_ERROR.captures(line) else { return vec![] };
        let Some(refusal) = classify(&found[2]) else { return vec![] };
        let agent = found[1].to_string();
        match facts.iter_mut().find(|(a, _)| *a == agent) {
            Some(slot) => slot.1 = refusal,
            None => facts.push((agent, refusal)),
        }
    }
    facts
}

#[test]
fn route_refusal_uses_either_string_field() {
    for error in [
        r#"chat HTTP 404 {"error":{"code":404,"message":"model not found: foo"}}"#,
        r#"responses HTTP 404 {"error":{"code":"model_not_found","message":{"detail":"foo"}}}"#,
    ] {
        assert_eq!(fact(error).map(|f| f.status), Some(404));
    }
    assert_eq!(fact(r#"chat HTTP 404 {"error":{"code":404,"message":"wrong endpoint"}}"#), None);
}
