//! ``spec.apps.session.config``: the configuration of the built-in session app.
//!
//! ```text
//!     apps:
//!       session:
//!         config:
//!           fold:                  # context-fold thresholds, in the model's tokens
//!             c_hi: 64000          # fold, one step a turn, while the prompt passes this
//!                                  # (or 75% of the model's window, if lower)
//!             c_lo: 24000          # accepted and checked; no longer steers folding
//!             min_freed: 16000     # summarize only if that frees this much
//!             cooldown: 4000       # after a skipped or failed summary, wait this many tokens
//!             keep_recent: 3       # recent turns kept verbatim at every fold
//!           channels: {...}        # see ``channels``
//! ```
//!
//! Every key is optional. Fold precedence, per key: this ``fold`` > the
//! node-provided model's ``fold`` (node platform config) > the session app's own defaults
//! (``FOLD_DEFAULTS``, which mirror session.tsx). ``fold_problems`` checks one
//! layer as given; ``effective_fold_problems`` checks the merged values a fleet
//! will actually run with.
use crate::channels;
use crate::errors::{quoted_list, spec, Result};
use serde_json::{Map, Value};

pub const FOLD_FIELDS: [&str; 5] = ["c_hi", "c_lo", "min_freed", "cooldown", "keep_recent"];

const DEFAULTS: [i64; 5] = [64_000, 24_000, 16_000, 4_000, 3];
const RANGES: [(i64, i64); 5] = [
    (1024, 4_194_304),
    (256, 4_194_304),
    (0, 4_194_304),
    (0, 4_194_304),
    (1, 64),
];
const CONFIG_FIELDS: [&str; 2] = ["fold", "channels"];

fn unknown_keys(object: &Map<String, Value>, allowed: &[&str]) -> Vec<String> {
    let mut unknown: Vec<_> = object
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown.sort_unstable();
    unknown
}

fn pair_problems(thresholds: [Option<i64>; 5], label: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let Some(high) = thresholds[0] else { return problems };
    for (key, value) in FOLD_FIELDS[1..4].iter().copied().zip(thresholds.into_iter().skip(1)) {
        let Some(value) = value else { continue };
        if key == "cooldown" {
            if value > high {
                problems.push(format!(
                    "{label}.cooldown ({value}) must not exceed {label}.c_hi ({high})"
                ));
            }
        } else if value >= high {
            problems.push(format!(
                "{label}.{key} ({value}) must be below {label}.c_hi ({high})"
            ));
        }
    }
    problems
}

pub fn fold_problems(fold: &Value, label: &str) -> Vec<String> {
    let Some(object) = fold.as_object() else {
        return vec![format!("{label} must be an object")];
    };
    let unknown = unknown_keys(object, &FOLD_FIELDS);
    if !unknown.is_empty() {
        return vec![format!(
            "{label}: unknown fields {}; allowed: {}",
            quoted_list(&unknown),
            FOLD_FIELDS.join(", ")
        )];
    }
    let mut problems = Vec::new();
    for (key, value) in object {
        let index = FOLD_FIELDS
            .iter()
            .position(|field| *field == key)
            .expect("key checked");
        let (low, high) = RANGES[index];
        if !value
            .as_i64()
            .is_some_and(|value| (low..=high).contains(&value))
        {
            problems.push(format!(
                "{label}.{key} must be an integer from {low} to {high}"
            ));
        }
    }
    if problems.is_empty() {
        return pair_problems(FOLD_FIELDS.map(|key| object.get(key)?.as_i64()), label);
    }
    problems
}

/// Compare the thresholds the agent will actually see after applying each layer.
pub fn effective_fold_problems(layers: &[Option<&Value>]) -> Vec<String> {
    let merged = std::array::from_fn(|i| {
        match layers.iter().rev().flatten().find_map(|layer| layer.get(FOLD_FIELDS[i])) {
            Some(value) => value.as_i64(),
            None => Some(DEFAULTS[i]),
        }
    });
    pair_problems(merged, "fold").into_iter().map(|problem| problem.replace("fold.", "effective fold ")).collect()
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Session {
    #[serde(skip_serializing_if = "indexmap::IndexMap::is_empty")]
    fold: indexmap::IndexMap<&'static str, serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<channels::Channels>,
}

impl Session {
    pub(crate) fn empty(&self) -> bool { self.fold.is_empty() && self.channels.is_none() }
}

pub(crate) fn validate(config: &Value, messaging: bool, label: &str) -> Result<Session> {
    let fields = config.as_object().ok_or_else(|| spec(format!("{label} must be an object")))?;
    let unknown = unknown_keys(fields, &CONFIG_FIELDS);
    if !unknown.is_empty() {
        return Err(spec(format!("{label}: unknown fields {}; allowed: {}", quoted_list(&unknown), CONFIG_FIELDS.join(", "))));
    }
    let mut out = Session::default();
    if let Some(fold) = fields.get("fold") {
        let problems = fold_problems(fold, &format!("{label}.fold"));
        if !problems.is_empty() {
            return Err(spec(problems.join("; ")));
        }
        out.fold = FOLD_FIELDS.into_iter().filter_map(|key| Some((key, fold.get(key)?.as_number()?.clone()))).collect();
    }
    if let Some(block) = fields.get("channels") {
        let block = channels::validate(block, messaging, &format!("{label}.channels"))?;
        if block != channels::Channels::default() {
            out.channels = Some(block);
        }
    }
    Ok(out)
}

/// Read the stored session configuration, including the pre-network fleet format.
pub fn config_of(spec: &Value) -> Map<String, Value> {
    let spec = crate::upgrade::upgrade_spec(spec);
    match spec.pointer("/apps/session/config") {
        Some(Value::Object(config)) => config.clone(),
        _ => Map::new(),
    }
}

pub fn fold_of(spec: &Value) -> Map<String, Value> {
    match config_of(spec).get("fold") {
        Some(Value::Object(fold)) => fold.clone(),
        _ => Map::new(),
    }
}

pub fn channels_of(spec: &Value) -> Map<String, Value> {
    let Value::Object(mut block) = channels::defaults() else { unreachable!() };
    if let Some(Value::Object(fields)) = config_of(spec).get("channels") {
        block.extend(fields.clone());
    }
    block
}
