//! The fleet file `fleet/v1`: its grammar, lowered to the internal form.
//!
//! `lower(document)` validates a `fleet/v1` document and returns
//! `(internal, warnings)`: the same fleet in the internal form a node stores and
//! runs (`fleet.VERSION`, with `spec.network` switches, per-VM `network` and `apps.session.config`), ready for
//! `fleet.normalize`. Nothing is dropped: a v1 field the node cannot run yet is
//! refused with a message naming it ("... is not supported by this node yet").
//!
//! Lowering is explicit and keeps the declared order. Agent groups become explicit
//! agents (`count` names them with `naming`; without `count` a group is one
//! agent named exactly `name`; `members` are named agents). VMs come from
//! `vms` entries in order (`count` gives `<name>-0000`...; without it the VM
//! is named `name`), then the agents' own VMs in group order (`<group>-0000`...;
//! a single-agent group's own VM is named like the group). `network.default` and
//! `network.groups` become each VM's `network` (see `network`); `storage` becomes
//! `volumes` (`{shared: {}}` when it names none), `storage.quota` becomes `diskQuota`; `permissions` and `peers` become the
//! fleet-wide switches; `apps.channels` becomes the hub's
//! `apps.session.config.channels` with group rules resolved to members.
//!
//! The node runs: up to 17 volumes, each writable (scope `fleet` or `vm`) or
//! read-only, seeded from a dataset version (a local directory is pushed as one by the
//! CLI); `message` of `all` or `none` for the whole fleet;
//! the network policy in full (`peers` and `expose` audiences per group,
//! `egress` `none`, `internet` or `{allow: [hosts]}`,
//! `capture` per group, `bandwidthMbps` `{down, up}`); any named
//! models the node serves (adapters per group). Group identity is stored only as
//! each VM's `network.groups` when the fleet has a per-VM network policy.
//!
//! Models: `spec.model` is the fleet default and a group's `model` its own: a
//! model's name (`NAME` or `{name, adapter}`) or an inline endpoint. The stored
//! form keeps the name under `spec.model.profile` (a field name kept so stored
//! fleets resume unchanged): that default when some group uses it, else the one
//! model every group uses, else the first group's; an agent on any other model
//! carries it as `agents[].model` (a hybrid fleet). A fleet whose groups all use
//! one model lowers exactly as before, so a node without hybrid
//! support (capability `agent_models`) still runs it and refuses only a hybrid one.
use crate::errors::{spec, Error, Result};
use serde_json::Value;
use std::collections::HashSet;

mod apps;
mod network;
mod plan;
mod storage;
pub use plan::lower;

// Internal-form names in errors raised while normalizing a lowered document.
const TRANSLATIONS: &[(&str, &str)] = &[
    (
        "apps.session.config.channels.groups",
        "apps.channels.config.channels",
    ),
    ("apps.session.config.channels", "apps.channels.config"),
    (
        "needs spec.network.messaging: true",
        "needs spec.permissions message: all",
    ),
    ("channel group", "channel rule"),
    ("agentGroups", "groups"),
    ("agentGroup", "agent group"),
    ("volumes.", "storage."),
    ("diskQuota", "storage.quota"),
    ("published port", "network publish"),
    ("guestPort", "port"),
];

fn unsupported_error(path: &str, what: &str) -> Error {
    spec(format!("{path}: {what} is not supported by this node yet"))
}

pub fn moved(path: &str, location: &str) -> Result<()> {
    Err(spec(format!("{path} is not fleet/v1; it moved to {location}")))
}

/// An audience today's node enforces: all or none.
fn audience_all(value: Value, path: &str) -> Result<bool> {
    if contains_team(&value) {
        return Err(spec(format!(
            "{path}: teams are not part of fleet/v1; list group names instead"
        )));
    }
    match value.as_str() {
        Some("all") => return Ok(true),
        Some("none") => return Ok(false),
        Some("group") => return Err(unsupported_error(path, "the audience group (my own group)")),
        _ => {}
    }
    if let Value::Array(groups) = value {
        if groups.is_empty() || !groups.iter().all(Value::is_string) {
            return Err(spec(format!(
                "{path} must be all, none, group or a non-empty list of group names"
            )));
        }
        return Err(unsupported_error(path, "an audience listing groups"));
    }
    Err(spec(format!(
        "{path} must be all, none, group or a list of group names"
    )))
}

fn contains_team(value: &Value) -> bool {
    let team = |value: &Value| value.as_str() == Some("team");
    team(value)
        || value
            .as_array()
            .is_some_and(|groups| groups.iter().any(team))
}

/// The lifetime mode used when accepting a fleet/v1 file with no lifetime block.
pub const DEFAULT_LIFETIME_MODE: &str = "manual";

/// An allowlist entry, lowercased: `example.com` or `*.example.com`.
fn host(value: Option<&str>, path: &str) -> Result<String> {
    let text = value.ok_or_else(|| spec(format!("{path} must be a host name such as example.com or *.example.com")))?;
    let pattern = text.trim().to_lowercase();
    let pattern = pattern.trim_end_matches('.');
    if pattern.contains("://") || pattern.contains('/') || pattern.contains(':') {
        return Err(spec(format!("{path}: {text} must be a host name only (no scheme, port or path)")));
    }
    Ok(crate::fleet::host_pattern(Some(pattern), path)?.to_string())
}

fn grant(value: Value, path: &str) -> Result<Option<bool>> {
    let mut grant = crate::fleet::records::object(value, path, &["message", "inspect"])?;
    let message = grant.shift_remove("message")
        .map(|value| audience_all(value, &format!("{path}.message")))
        .transpose()?;
    if let Some(value) = grant.shift_remove("inspect") {
        if value.as_str() != Some("none") {
            let path = format!("{path}.inspect");
            if contains_team(&value) {
                audience_all(value, &path)?;
            }
            return Err(unsupported_error(&path, "the inspect permission"));
        }
    }
    Ok(message)
}

/// Resolve the fleet-wide messaging switch from the rules for each agent group.
fn permissions(value: Value, group_names: &HashSet<String>) -> Result<bool> {
    let value = if value.is_null() {
        plan::empty_object()
    } else {
        value
    };
    if !value.is_object() {
        return Err(spec("spec.permissions must be an object {default, groups}"));
    }
    let mut permissions = crate::fleet::records::object(value, "spec.permissions", &["default", "groups"])?;
    let default = permissions.shift_remove("default").map(|v| grant(v, "spec.permissions.default")).transpose()?.flatten().unwrap_or(true);
    let Value::Object(entries) = permissions.shift_remove("groups").unwrap_or_else(plan::empty_object) else {
        return Err(spec(
            "spec.permissions.groups must map agent group names to permissions",
        ));
    };
    let mut effective = HashSet::new();
    if entries.len() < group_names.len() { effective.insert(default); }
    for (name, entry) in entries {
        let path = format!("spec.permissions.groups.{name}");
        if !group_names.contains(&name) {
            return Err(spec(format!("{path}: no agent group is named {name}")));
        }
        effective.insert(grant(entry, &path)?.unwrap_or(default));
    }
    if effective.len() > 1 {
        return Err(unsupported_error(
            "spec.permissions.groups.<name>.message",
            "message permissions that differ between groups",
        ));
    }
    Ok(!effective.contains(&false))
}

/// An error about a lowered document, in fleet/v1 words where they differ.
pub(crate) fn translate(mut message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    while let Some(first) = message.chars().next() {
        if let Some((old, new)) = TRANSLATIONS
            .iter()
            .find(|(old, _)| message.starts_with(old))
        {
            out.push_str(new);
            message = &message[old.len()..];
        } else {
            out.push(first);
            message = &message[first.len_utf8()..];
        }
    }
    out
}
