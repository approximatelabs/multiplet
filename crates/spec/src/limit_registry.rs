//! The limits as the grammar and a control plane read them: the `limits` section of the
//! configuration store's table (`multiplet_config`), one row per dial. A node's value of
//! a node row is its store's (`node_limits`); an organization's is its limits record on
//! the control plane (`org_limits`); a fixed row is its default. No layer exceeds the
//! row's hard maximum (the top of its range).
use crate::errors::{Error, Result};
use multiplet_config::{KeySpec, Scope, KEYS};
use serde_json::{json, Map, Value};

/// One limit row.
#[derive(Clone)]
pub struct Limit {
    pub name: &'static str,
    /// What the limit bounds (`fleet`, `org`, `vm`, ...).
    pub scope: &'static str,
    pub unit: &'static str,
    pub default: Option<u64>,
    pub hard_max: u64,
    /// The layers that may set it: `node`, `org`, or none (fixed).
    pub layers: &'static [&'static str],
    pub at_limit: &'static str,
    pub description: &'static str,
    pub node_key: Option<&'static str>,
    pub usage: Option<&'static str>,
    key: &'static KeySpec,
}

fn row(k: &'static KeySpec) -> Limit {
    let limit = k.limit.expect("a limit row");
    Limit {
        name: &k.name["limits.".len()..],
        scope: limit.bounds,
        unit: k.unit,
        default: k.default().as_u64(),
        hard_max: k.int_range().1.expect("a bounded limit") as u64,
        layers: match k.scope {
            Scope::Node => &["node"],
            Scope::Org => &["org"],
            Scope::Fixed => &[],
        },
        at_limit: limit.at_limit,
        description: k.effect,
        node_key: k.legacy.first().map(|(path, _)| *path),
        usage: limit.usage,
        key: k,
    }
}

/// Every row, in the table's order.
pub fn limits() -> impl Iterator<Item = Limit> {
    KEYS.iter().filter(|k| k.limit.is_some()).map(row)
}

/// The row `name`; the rows are static, so an unknown name is a programming error.
pub fn limit(name: &str) -> Limit {
    limits().find(|r| r.name == name).unwrap_or_else(|| panic!("no limit row {name}"))
}

/// The default of the row `name` (a fixed row's value).
pub fn default(name: &str) -> u64 {
    limit(name).default.unwrap_or_else(|| panic!("limit {name} has no default"))
}

pub fn org_limit_names() -> Vec<&'static str> {
    limits().filter(|r| r.key.scope == Scope::Org).map(|r| r.name).collect()
}

/// `(part, org limit)`: the org limits that bound the sum over its fleets that are not
/// stopped (the parts of a fleet's demand, and `fleets`: their count).
pub fn org_totals() -> Vec<(&'static str, &'static str)> {
    limits().filter(|r| r.name.starts_with("total_")).map(|r| (r.usage.unwrap(), r.name)).collect()
}

/// Why `value` cannot be `name`'s value in a layer (`location` names the key for the
/// message), or None.
pub fn value_error(name: &str, value: Option<&serde_json::Number>, location: &str) -> Result<Option<String>> {
    let k = multiplet_config::spec(&format!("limits.{name}")).ok_or_else(|| Error::new("MissingKey", name))?;
    // A node's `limits`-section limit is at least 1 (0 would refuse every fleet).
    let low = i128::from(k.legacy.first().is_some_and(|(path, _)| path.starts_with("limits.")));
    let high = k.int_range().1.unwrap_or(0);
    let ok = value.and_then(|n| n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)))
        .is_some_and(|v| low <= v && v <= high);
    Ok((!ok).then(|| {
        format!("{location} must be an integer from {low} to {high} ({}; {high} is the most any node or organization may have)", k.unit)
    }))
}

/// `{name: value}`: this node's value of each node row (its configuration store's).
pub fn node_limits() -> Map<String, Value> {
    let config = multiplet_config::get();
    limits()
        .filter(|r| r.key.scope == Scope::Node)
        .map(|r| (r.name.to_string(), config.value(r.key.name).and_then(|v| v.as_u64()).map_or(Value::Null, Value::from)))
        .collect()
}

/// `{key: {value, source}}`: an organization's effective limits from its limits record
/// (`{key: value}`, possibly empty): `source` is `org` for a value the record sets (never
/// above the hard maximum) and `default` otherwise.
pub fn org_limits(record: &Value) -> Map<String, Value> {
    limits()
        .filter(|r| r.key.scope == Scope::Org)
        .map(|r| {
            let set = record.get(r.name).filter(|v| v.is_i64() || v.is_u64());
            let entry = match set {
                Some(v) if v.as_u64().is_some_and(|n| n > r.hard_max) => json!({"value": r.hard_max, "source": "org"}),
                Some(v) => json!({"value": v, "source": "org"}),
                None => json!({"value": r.default, "source": "default"}),
            };
            (r.name.to_string(), entry)
        })
        .collect()
}

/// `(demand part, org limit)`: the org limits that bound one fleet's reservation
/// (`limits::reservation`).
pub fn fleet_reservation() -> Vec<(&'static str, &'static str)> {
    limits().filter(|r| r.key.scope == Scope::Org && r.scope == "fleet").map(|r| (r.usage.unwrap(), r.name)).collect()
}

/// `{name: "default" | "node"}` for a node's published `limits`: `node` where the node's
/// value differs from the row's default.
pub fn sources(published: &Value) -> Map<String, Value> {
    let Some(published) = published.as_object() else { return Map::new() };
    let same = |a: &Value, b: Option<u64>| match (a.as_f64(), b) {
        (Some(a), Some(b)) => a == b as f64,
        (_, b) => b.is_none() && a.is_null(),
    };
    published
        .iter()
        .filter_map(|(name, value)| {
            let row = limits().find(|r| r.name == name)?;
            let source = if same(value, row.default) { "default" } else { "node" };
            Some((name.clone(), json!(source)))
        })
        .collect()
}

/// The registry as plain rows (documentation, `GET /limits`).
pub fn table() -> Vec<Value> {
    limits()
        .map(|r| {
            json!({
                "name": r.name, "scope": r.scope, "unit": r.unit, "default": r.default,
                "hard_max": r.hard_max, "layers": r.layers, "at_limit": r.at_limit,
                "description": r.description,
            })
        })
        .collect()
}
