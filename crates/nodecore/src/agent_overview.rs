//! Cheap agent activity summaries from the existing harness observation.
use crate::failures::Failures;
use crate::fleet_stats::canonical;
use kernel::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::{BTreeMap, HashMap};

const NOTE: &str = "Activity means model/tool progress, not movement or task success inside the VM.";

/// An agent of the fleet's spec.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Agent {
    pub id: String,
    #[serde(default)]
    pub vm: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// The harness observation of a fleet (inspection ``observed``).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Observed {
    /// When it was taken (seconds), if it was.
    pub at: Json,
    #[serde(deserialize_with = "kernel::lenient::or_default")]
    pub agents: Vec<Sample>,
}

/// One agent's observed state. Failure, stop and error records are shown as they are.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Sample {
    #[serde(deserialize_with = "kernel::lenient::or_default")]
    pub id: Option<String>,
    #[serde(deserialize_with = "kernel::lenient::or_default")]
    pub state: Option<String>,
    pub last_activity_ms: Json,
    pub healthy: Json,
    pub turns: Json,
    pub generated_tokens: Json,
    pub failure: Json,
    pub stop: Json,
    pub errored: Json,
    pub stuck: Json,
}

#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub agent_id: String,
    pub vm: Option<String>,
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: String,
    pub category: &'static str,
    pub healthy: Json,
    pub last_activity_ms: Json,
    pub activity_age_s: Option<f64>,
    pub turns: Json,
    pub generated_tokens: Json,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errored: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stuck: Option<Json>,
    /// Why the agent needs attention (empty when it does not).
    pub attention: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub configured: usize,
    pub observed: usize,
    pub counts: BTreeMap<&'static str, usize>,
    pub attention: usize,
    pub as_of: Json,
    pub stale: bool,
    pub note: &'static str,
}

fn present(v: &Json) -> Option<&Json> {
    match v {
        Json::Null | Json::Bool(false) => None,
        Json::String(s) if s.is_empty() => None,
        Json::Object(o) if o.is_empty() => None,
        Json::Array(a) if a.is_empty() => None,
        v => Some(v),
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Why ``sample`` (of an agent with a VM when ``vm``) needs attention.
fn reasons(f: &Failures, sample: Option<&Sample>, category: &str, age: Option<f64>, vm: bool, idle: f64) -> Result<Vec<String>> {
    let Some(s) = sample else { return Ok(vec!["No agent observation".into()]) };
    let mut out = vec![];
    let text = |v: &Json, k: &str| v.get(k).and_then(Json::as_str).unwrap_or_default().to_owned();
    if present(&s.failure).is_some() {
        out.push(capitalized(&text(&s.failure, "reason")));
    } else if s.stop.get("cause").and_then(Json::as_str).is_some_and(|c| c != "finished") {
        let stop = serde_json::from_value(s.stop.clone()).unwrap_or_default();
        out.push(crate::agent_stops::describe(f, &stop));
    } else if present(&s.errored).is_some() {
        out.push(format!("Errored and idle: {}", text(&s.errored, "error")));
    } else if present(&s.stuck).is_some() {
        out.push(text(&s.stuck, "error"));
    } else if matches!(s.state.as_deref(), Some("failed" | "error")) || s.healthy == Json::Bool(false) {
        out.push("Reported unhealthy".into());
    }
    if vm && !matches!(category, "wait" | "paused" | "stopped") && age.is_some_and(|a| a > idle) {
        out.push(format!("No completed activity for over {} minutes", idle / 60.0));
    }
    if s.state.as_deref().is_none_or(|s| s == "unknown") {
        out.push("No agent observation".into());
    }
    Ok(out)
}

/// One row per agent of ``agents`` and a summary, from ``observed`` at ``now`` (seconds).
/// Attention is flagged only while the fleet is ``running`` and the observation is fresh.
/// ``profile``: the fleet's default model, shown for agents that name none.
pub fn overview(f: &Failures, now: f64, agents: &[Agent], observed: &Observed, running: bool,
                              profile: Option<&str>) -> Result<(Vec<Row>, Summary)> {
    let config = multiplet_config::get();
    let stale = observed.at.as_f64().is_none_or(|at| now - at > config.harness.overview_stale_s);
    let seen: HashMap<&str, &Sample> = observed.agents.iter().filter_map(|s| Some((s.id.as_deref()?, s))).collect();
    let mut rows = vec![];
    let mut counts = BTreeMap::new();
    for a in agents {
        let sample = seen.get(a.id.as_str()).copied();
        let state = sample.and_then(|s| s.state.clone()).unwrap_or_else(|| "unknown".into());
        let category = canonical(&state);
        let activity = sample.map(|s| s.last_activity_ms.clone()).unwrap_or(Json::Null);
        let age = activity.as_f64().filter(|ms| *ms > 0.0).map(|ms| ((now - ms / 1000.0).max(0.0) * 10.0).round() / 10.0);
        let attention = if running && !stale { reasons(f, sample, category, age, a.vm.is_some(), config.harness.agent_idle_s)? } else { vec![] };
        *counts.entry(category).or_insert(0) += 1;
        let field = |get: fn(&Sample) -> &Json| sample.map(get).cloned().unwrap_or(Json::Null);
        rows.push(Row {
            agent_id: a.id.clone(),
            vm: a.vm.clone(),
            app: a.app.clone().unwrap_or_else(|| "session".into()),
            model: profile.map(|p| a.model.clone().unwrap_or_else(|| p.to_owned())),
            state,
            category,
            healthy: field(|s| &s.healthy),
            last_activity_ms: activity,
            activity_age_s: age,
            turns: field(|s| &s.turns),
            generated_tokens: field(|s| &s.generated_tokens),
            failure: sample.and_then(|s| present(&s.failure)).cloned(),
            stop: sample.and_then(|s| present(&s.stop)).cloned(),
            errored: sample.and_then(|s| present(&s.errored)).cloned(),
            stuck: sample.and_then(|s| present(&s.stuck)).cloned(),
            attention,
        });
    }
    let summary = Summary {
        configured: agents.len(),
        observed: agents.iter().filter(|a| seen.contains_key(a.id.as_str())).count(),
        counts,
        attention: rows.iter().filter(|r| !r.attention.is_empty()).count(),
        as_of: observed.at.clone(),
        stale,
        note: NOTE,
    };
    Ok((rows, summary))
}
