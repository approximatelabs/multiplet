//! ``spec.apps.session.config.channels``: which channels exist at start and who is in them.
//!
//! ```text
//!     channels:
//!       enabled: true          # the channel tools (create, list, join, leave, send)
//!       fullFleetChannel: true # everyone joins full_fleet at start
//!       allow: [list, create, join, leave]   # what agents may do beyond posting in
//!                              # their own channels (enforced by the hub)
//!       groups:                # memberships assigned at start, by agent order
//!         - {name: team, size: 32}     # consecutive blocks: team-01, team-02, ...
//!         - {name: ring, modulo: 17}   # agent i joins ring-(i mod 17)
//!         - {name: mesh, grid: 32}     # two prime partitions near 32: mesh-r.., mesh-c..
//!         - {name: leads, members: [astrid, marco]}      # these agents, by id
//!         - {name: builders, agentGroups: [builder]}     # every agent of these agentGroups
//!                                      # (stored as members once the groups expand)
//! ```
//!
//! ``grid: S`` puts agent i in row ``i mod p`` and column ``i mod q`` for distinct
//! primes p and q chosen so groups hold about S agents and, when the fleet allows,
//! p x q <= agents. Then every row meets every column: any agent reaches any other
//! through at most one relay (the agent in the sender's row and the receiver's
//! column), while each agent reads two channels of about S members instead of the
//! whole fleet. The price of that guarantee: the agents past p x q repeat earlier
//! (row, column) pairs, so a few pairs share both channels.
use crate::errors::{spec, Error, Result};
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use serde::Serialize;
use serde_json::{json, Map, Number, Value};
use std::collections::HashSet;

const OPERATIONS: [&str; 4] = ["create", "join", "leave", "list"];
const RULES: [&str; 5] = ["size", "modulo", "grid", "members", "agentGroups"];
const MAX_GROUPS: usize = 16;

#[derive(PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Channels {
    enabled: bool,
    full_fleet_channel: bool,
    groups: Vec<Rule>,
    allow: Vec<&'static str>,
}

#[derive(PartialEq, Serialize)]
struct Rule {
    name: String,
    #[serde(flatten)]
    members: Selection,
}

#[derive(PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Selection {
    Size(Number),
    Modulo(Number),
    Grid(Number),
    Members(Vec<String>),
    AgentGroups(Vec<String>),
}

impl Default for Channels {
    fn default() -> Self {
        Self { enabled: true, full_fleet_channel: true, groups: Vec::new(), allow: OPERATIONS.to_vec() }
    }
}

pub fn defaults() -> Value {
    json!(Channels::default())
}

fn value_error(message: impl Into<String>) -> Error {
    Error::new("InvalidValue", message)
}

fn distinct_strings(list: &Value) -> Option<Vec<&str>> {
    let mut seen = HashSet::new();
    list.as_array()?
        .iter()
        .map(|item| {
            let name = item.as_str()?;
            seen.insert(name).then_some(name)
        })
        .collect()
}

fn group_count(number: &Number) -> Option<BigInt> {
    number.as_str().parse().ok().filter(|count| *count >= BigInt::from(2))
}

/// Normalize the channels block before agent groups are expanded.
pub(crate) fn validate(block: &Value, messaging: bool, label: &str) -> Result<Channels> {
    let fields = block.as_object().ok_or_else(|| spec(format!("{label} must be an object")))?;
    let mut unknown: Vec<_> = fields.keys().filter(|key| !matches!(key.as_str(), "enabled" | "fullFleetChannel" | "groups" | "allow")).collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(spec(format!("{label}: unknown fields {unknown:?}")));
    }
    let switch = |key| fields.get(key).map_or(Some(true), Value::as_bool)
        .ok_or_else(|| spec(format!("{label}.{key} must be true or false")));
    let enabled = switch("enabled")?;
    let full_fleet_channel = switch("fullFleetChannel")?;
    let groups = fields.get("groups").map_or(Some(&[][..]), |v| v.as_array().map(Vec::as_slice))
        .filter(|rules| rules.len() <= MAX_GROUPS)
        .ok_or_else(|| spec(format!("{label}.groups must be a list of at most {MAX_GROUPS} rules")))?;
    let mut names = HashSet::new();
    let mut clean = Vec::with_capacity(groups.len());
    for rule in groups {
        let fields = rule
            .as_object()
            .filter(|fields| {
                fields
                    .keys()
                    .all(|key| key == "name" || RULES.contains(&key.as_str()))
            })
            .ok_or_else(|| {
                spec("a channel group is {name, size | modulo | grid | members | agentGroups}",
                )
            })?;
        let name = rule["name"].as_str().filter(|name| {
            name.len() <= 40 && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        }).ok_or_else(|| spec("a channel group name is 1-40 lowercase letters, digits and hyphens, starting with a letter"))?;
        if !names.insert(name) {
            return Err(spec(format!("duplicate channel group {name}")));
        }
        let mut given = RULES.into_iter().filter(|key| fields.contains_key(*key));
        let key = match (given.next(), given.next()) {
            (Some(key), None) => key,
            _ => return Err(spec(format!("channel group {name} needs exactly one of size, modulo, grid, members or agentGroups"))),
        };
        let value = &rule[key];
        let members = match key {
            "size" | "modulo" | "grid" => {
                let n = value.as_number().filter(|n| group_count(n).is_some())
                    .ok_or_else(|| spec(format!("channel group {name}: {key} must be an integer of at least 2")))?.clone();
                match key { "size" => Selection::Size(n), "modulo" => Selection::Modulo(n), _ => Selection::Grid(n) }
            }
            _ => {
                let names = distinct_strings(value).filter(|names| !names.is_empty())
                    .ok_or_else(|| spec(format!("channel group {name}: {key} must be a non-empty list of distinct names")))?
                    .into_iter().map(str::to_owned).collect();
                if key == "members" { Selection::Members(names) } else { Selection::AgentGroups(names) }
            }
        };
        clean.push(Rule { name: name.into(), members });
    }
    let allow = match fields.get("allow") {
        None => OPERATIONS.to_vec(),
        Some(value) => {
            let given = distinct_strings(value).filter(|ops| ops.iter().all(|op| OPERATIONS.contains(op)))
                .ok_or_else(|| spec(format!("{label}.allow lists operations from {}", OPERATIONS.join(", "))))?;
            OPERATIONS.into_iter().filter(|op| given.contains(op)).collect()
        }
    };
    if !clean.is_empty() && !enabled {
        return Err(spec(format!("{label}.groups need channels enabled")));
    }
    if !clean.is_empty() && !messaging {
        return Err(spec(format!("{label} needs spec.network.messaging: true")));
    }
    Ok(Channels { enabled, full_fleet_channel, groups: clean, allow })
}

impl Channels {
    /// Replace agent-group names with the explicit members of those groups.
    pub(crate) fn resolve(&mut self, agents: &HashSet<String>, groups: &std::collections::HashMap<String, Vec<String>>) -> Result<()> {
        for Rule { name, members } in &mut self.groups {
            if let Selection::AgentGroups(names) = members {
                let mut ids = Vec::new();
                for group in names {
                    let group_ids = groups.get(group).ok_or_else(|| spec(format!("channel group {name}: no agentGroup {group}")))?;
                    ids.extend_from_slice(group_ids);
                }
                *members = Selection::Members(ids);
            }
            if let Selection::Members(ids) = members {
                if let Some(agent) = ids.iter().find(|id| !agents.contains(*id)) {
                    return Err(spec(format!("channel group {name}: no agent {agent}")));
                }
            }
        }
        Ok(())
    }
}

fn grid_primes(agents: usize, size: usize) -> (usize, usize) {
    let groups = agents.div_ceil(size).max(2);
    let limit = groups * 4;
    let mut sieve = vec![true; limit + 1];
    for p in 2..=limit.isqrt() {
        if sieve[p] {
            for multiple in (p * p..=limit).step_by(p) {
                sieve[multiple] = false;
            }
        }
    }
    let primes: Vec<_> = (2..=limit).filter(|p| sieve[*p]).collect();
    let mut best = None;
    for (index, &p) in primes.iter().enumerate() {
        for &q in &primes[index + 1..] {
            let score = (p > agents / q, p.abs_diff(groups) + q.abs_diff(groups), q);
            if best.is_none_or(|(_, _, best_score)| score < best_score) {
                best = Some((p, q, score));
            }
        }
    }
    let (p, q, _) = best.expect("the sieve always covers 2 and 3");
    (p, q)
}

enum Assignment {
    Size(usize),
    Modulo { divisor: usize, width: usize },
    Grid(usize, usize),
    Members(HashSet<String>),
}

impl Assignment {
    fn parse(rule: &Value, agents: usize) -> Result<Self> {
        let counted = |key: &str| {
            rule[key].as_number().and_then(group_count)
                .ok_or_else(|| {
                    value_error(format!(
                        "channel group {key} must be an integer of at least 2"
                    ))
                })
        };
        if rule.get("size").is_some() {
            return Ok(Self::Size(
                counted("size")?.to_usize().unwrap_or(usize::MAX),
            ));
        }
        if rule.get("modulo").is_some() {
            let divisor = counted("modulo")?;
            let width = (&divisor - BigInt::from(1)).to_string().len();
            return Ok(Self::Modulo {
                divisor: divisor.to_usize().unwrap_or(usize::MAX),
                width,
            });
        }
        if let Some(members) = rule["members"].as_array() {
            let members = members
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| value_error("channel member must be a name"))
                })
                .collect::<Result<_>>()?;
            return Ok(Self::Members(members));
        }
        let size = counted("grid")?.to_usize().unwrap_or(usize::MAX);
        let (p, q) = grid_primes(agents, size);
        Ok(Self::Grid(p, q))
    }
}

/// The channels each agent joins at start, in agent order.
pub fn memberships(agents: &[String], block: &Map<String, Value>) -> Result<Vec<(String, Vec<String>)>> {
    let enabled = block.get("enabled") == Some(&Value::Bool(true));
    let full = enabled && block.get("fullFleetChannel") == Some(&Value::Bool(true));
    let groups = match block.get("groups") {
        Some(Value::Array(groups)) if enabled => groups.as_slice(),
        _ => &[],
    };
    let mut rules = Vec::with_capacity(groups.len());
    for rule in groups {
        let name = rule["name"]
            .as_str()
            .ok_or_else(|| value_error("channel group needs a name"))?;
        if rule.get("agentGroups").is_some() {
            return Err(value_error(
                "resolve agentGroups before computing memberships",
            ));
        }
        rules.push((name.to_owned(), Assignment::parse(rule, agents.len())?));
    }
    let mut out = Vec::with_capacity(agents.len());
    for (index, agent) in agents.iter().enumerate() {
        let mut channels = Vec::new();
        if full {
            channels.push("full_fleet".to_string());
        }
        for (name, assignment) in &rules {
            match assignment {
                Assignment::Size(size) => {
                    let width = agents.len().div_ceil(*size).to_string().len();
                    let ordinal = index / size + 1;
                    channels.push(format!("{name}-{ordinal:0width$}"));
                }
                Assignment::Modulo { divisor, width } => {
                    let ordinal = index % divisor;
                    channels.push(format!("{name}-{ordinal:0width$}"));
                }
                Assignment::Grid(p, q) => {
                    for (prefix, divisor) in [('r', p), ('c', q)] {
                        let width = (divisor - 1).to_string().len();
                        let ordinal = index % divisor;
                        channels.push(format!("{name}-{prefix}{ordinal:0width$}"));
                    }
                }
                Assignment::Members(members) => {
                    if members.contains(agent) {
                        channels.push(name.clone());
                    }
                }
            }
        }
        out.push((agent.clone(), channels));
    }
    Ok(out)
}

/// `{channel: [agent, ...]}` from `memberships`.
pub fn by_channel(memberships: &[(String, Vec<String>)]) -> Map<String, Value> {
    let mut out = indexmap::IndexMap::<_, Vec<&str>>::new();
    for (agent, channels) in memberships {
        for channel in channels {
            out.entry(channel).or_default().push(agent);
        }
    }
    out.into_iter().map(|(name, members)| (name.clone(), json!(members))).collect()
}
