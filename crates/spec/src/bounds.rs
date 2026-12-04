//! The bounds of a fleet document: how large and how deep it may be.
//!
//! A fleet's text is copied many times on its way to its agents: the command into every
//! agent's task, a group's prompt into each of its agents, an app's `config` and an inline
//! app's `props` into every agent that runs the app, and the whole expanded document into
//! what a control plane and a node store. `check` bounds each of those and the whole (the
//! registry rows `max_command_bytes`, `max_prompt_bytes`, `max_app_config_bytes`,
//! `max_spec_bytes` and `max_spec_depth`).
//!
//! `fleet.normalize` and `v1.lower` run `check`, so the CLI, a control plane and a node
//! refuse the same documents. A document is measured as JSON without building that JSON.
//! (YAML aliases are bounded when the file is read: `yaml`.)
use crate::errors::{spec, Error, Result};
use serde_json::Value;
use std::sync::LazyLock;

fn row(name: &str) -> i64 {
    crate::limit_registry::default(name) as i64
}
pub static MAX_DEPTH: LazyLock<i64> = LazyLock::new(|| row("max_spec_depth"));
pub static MAX_SPEC_BYTES: LazyLock<i64> = LazyLock::new(|| row("max_spec_bytes"));
pub static MAX_COMMAND_BYTES: LazyLock<i64> = LazyLock::new(|| row("max_command_bytes"));
pub static MAX_PROMPT_BYTES: LazyLock<i64> = LazyLock::new(|| row("max_prompt_bytes"));
pub static MAX_APP_CONFIG_BYTES: LazyLock<i64> = LazyLock::new(|| row("max_app_config_bytes"));

/// `n` with thousands separators: 32,769.
pub fn thousands(n: impl std::fmt::Display) -> String {
    let digits = n.to_string();
    let (sign, digits) = digits.split_at(digits.starts_with('-') as usize);
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}")
}

/// Refuse `document` (a `fleet/v1` document or the internal form) when it is nested deeper
/// than `max_spec_depth`, is larger than `max_spec_bytes` as JSON, or (the internal form,
/// whose agents are explicit) when its command, an agent's prompt, an app's config or an
/// inline app's props is over its limit. Returns its size.
pub fn check(document: &Value) -> Result<usize> {
    let size = measure(document)?;
    if size > *MAX_SPEC_BYTES as usize {
        return Err(spec(format!("the fleet is more than {} bytes as JSON once its groups are written out as agents and VMs (limit max_spec_bytes); shorten its prompts, or put long material in a file in a volume's seed", thousands(*MAX_SPEC_BYTES))));
    }
    let spec_body = match document.get("spec") {
        Some(body) if body.is_object() && document.get("apiVersion") != Some(&Value::from("fleet/v1")) => body,
        _ => return Ok(size),
    };
    if let Some(command) = spec_body.get("command").and_then(Value::as_str) {
        within(command.len(), *MAX_COMMAND_BYTES, "spec.command", "max_command_bytes", "every agent's task begins with it")?;
    }
    for agent in spec_body.get("agents").and_then(Value::as_array).into_iter().flatten() {
        if let Some(prompt) = agent.get("prompt").and_then(Value::as_str) {
            let id = agent.get("id").map_or("None".into(), |id| id.as_str().map_or_else(|| id.to_string(), String::from));
            within(prompt.len(), *MAX_PROMPT_BYTES, &format!("agent {id}: prompt"), "max_prompt_bytes", "it is part of the agent's task")?;
        }
    }
    for (name, app) in spec_body.get("apps").and_then(Value::as_object).into_iter().flatten() {
        // The session app's config is checked field by field (session.validate); it is not
        // handed to its agents whole.
        let keys: &[&str] = if name == "session" { &["props"] } else { &["config", "props"] };
        for key in keys {
            if let Some(block) = app.get(*key).filter(|b| b.is_object()) {
                within(measure(block)?, *MAX_APP_CONFIG_BYTES, &format!("apps.{name}.{key}"), "max_app_config_bytes", "every agent that runs the app gets a copy")?;
            }
        }
    }
    Ok(size)
}

fn within(size: usize, top: i64, what: &str, limit: &str, why: &str) -> Result<()> {
    if size as i64 > top {
        return Err(spec(format!("{what} is {} bytes; at most {} ({limit}: {why}); put long material in a file in a volume's seed and point to it", thousands(size), thousands(top))));
    }
    Ok(())
}

/// The size of `value` as compact JSON (strings counted without escapes), refusing nesting
/// deeper than `max_spec_depth`; stops counting once past `max_spec_bytes`.
pub fn measure(value: &Value) -> Result<usize> {
    Ok(Measure::default().measure(value, 0)?.0)
}

#[derive(Default)]
struct Measure {
    keys: Vec<String>,
}

impl Measure {
    fn path(&self) -> String {
        let mut path = String::new();
        for k in &self.keys {
            if k.starts_with('[') {
                path.push_str(k);
            } else {
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(k);
            }
        }
        if path.is_empty() { "the document".into() } else { path }
    }

    fn deep(&self) -> Error {
        spec(format!("{}: nested deeper than {} levels of objects and lists (limit max_spec_depth)", self.path(), *MAX_DEPTH))
    }

    /// `(size, height)` of `v` at `depth`.
    fn measure(&mut self, v: &Value, depth: usize) -> Result<(usize, usize)> {
        let top = *MAX_DEPTH as usize;
        let entries: Vec<(String, &Value, Option<&String>)> = match v {
            Value::String(t) => return Ok((t.len() + 2, 0)),
            Value::Array(items) => items.iter().enumerate().map(|(i, v)| (format!("[{i}]"), v, None)).collect(),
            Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v, Some(k))).collect(),
            other => return Ok((other.to_string().chars().count(), 0)),
        };
        if depth >= top {
            return Err(self.deep());
        }
        let mut size = 2 + entries.len().saturating_sub(1);
        let mut height = 1;
        for (label, value, key) in entries {
            self.keys.push(label);
            if let Some(key) = key {
                size += 1 + key.len() + 2;
            }
            let (bytes, h) = self.measure(value, depth + 1)?;
            self.keys.pop();
            size += bytes;
            height = height.max(h + 1);
            if size > *MAX_SPEC_BYTES as usize {
                break;
            }
        }
        if depth + height > top {
            return Err(self.deep());
        }
        Ok((size, height))
    }
}
