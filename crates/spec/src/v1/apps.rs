use super::{moved, plan::empty_object};
use crate::fleet::records::object;
use crate::errors::{quoted, spec, Result};
use crate::fleet;
use indexmap::IndexMap;
use serde_json::{Map, Value};
use std::collections::HashSet;

type Membership = IndexMap<String, Vec<String>>;

/// Lower the channels app into the session app's config.
pub(super) fn lower(
    value: Value,
    members: &Membership,
    messaging: bool,
    warnings: &mut Vec<String>,
) -> Result<Map<String, Value>> {
    if value.is_null() {
        return Ok(Map::new());
    }
    let Value::Object(apps) = value else {
        return Err(spec("spec.apps must map names to apps"));
    };
    let mut out = Map::new();
    let mut hub = None;
    for (name, app) in apps {
        fleet::id_text(Some(&name), "app name")?;
        let path = format!("spec.apps.{name}");
        let Some(fields) = app.as_object() else {
            return Err(spec(format!("{path} must be an object")));
        };
        if name == "channels" {
            hub = Some(channels(app, members, messaging)?);
            continue;
        }
        if name == "session"
            && fields
                .get("config")
                .and_then(|config| config.get("channels"))
                .is_some()
        {
            moved(&format!("{path}.config.channels"), "spec.apps.channels (enabled; config: fullFleetChannel, allow, channels with the rule agentGroups renamed groups)")?;
        }
        let app = if fields.contains_key("code") {
            let mut fields = object(app, &path, &["code", "kind", "config", "entry", "files", "machine", "props"])?;
            if fields.get("kind").is_some_and(|kind| !matches!(kind.as_str(), Some("agent" | "service"))) {
                return Err(spec(format!("{path}.kind must be agent or service")));
            }
            if fields.contains_key("props") {
                warnings.push(format!("{path}.props is deprecated in fleet/v1; use {path}.config (passed as the config prop)"));
            }
            let record = ["code", "config", "entry", "files", "machine", "props"].into_iter()
                .filter_map(|key| fields.shift_remove(key).map(|v| (key.to_owned(), v))).collect();
            Value::Object(record)
        } else {
            let mut unknown: Vec<_> = fields.keys().filter(|key| *key != "config").collect();
            if !unknown.is_empty() {
                unknown.sort_unstable();
                let names: Vec<_> = unknown.into_iter().map(|key| quoted(key)).collect();
                return Err(spec(format!("{path}: [{}] need code (an inline app); an app the node offers takes only config", names.join(", "))));
            }
            app
        };
        out.insert(name, app);
    }
    if let Some(hub) = hub {
        let session = out
            .entry("session")
            .or_insert_with(empty_object)
            .as_object_mut()
            .expect("app object");
        let config = session
            .entry("config")
            .or_insert_with(empty_object)
            .as_object_mut()
            .ok_or_else(|| spec("spec.apps.session.config must be an object"))?;
        config.insert("channels".into(), hub);
    }
    Ok(out)
}

fn channels(app: Value, members: &Membership, messaging: bool) -> Result<Value> {
    const PATH: &str = "spec.apps.channels";
    if app.get("code").is_some() {
        return Err(spec(format!(
            "{PATH} is the built-in channel hub; it takes only enabled, fullFleetChannel, allow, channels, and config"
        )));
    }
    let mut hub = object(app, PATH, &["enabled", "config", "fullFleetChannel", "allow", "channels"])?;
    let enabled = hub.get("enabled").map(|v| v.as_bool().ok_or_else(|| spec(format!("{PATH}.enabled must be true or false")))).transpose()?;
    let config = hub.shift_remove("config").unwrap_or_else(empty_object);
    if config.get("groups").is_some() {
        moved(&format!("{PATH}.config.groups"), &format!("{PATH}.config.channels"))?;
    }
    let mut config = object(config, &format!("{PATH}.config"), &["fullFleetChannel", "allow", "channels"])?;
    // Allow setting fullFleetChannel, allow, and channels directly on spec.apps.channels
    // (shorthand for spec.apps.channels.config.*), rejecting duplicates if given in both.
    for key in ["fullFleetChannel", "allow", "channels"] {
        if let Some(top) = hub.shift_remove(key) {
            if config.contains_key(key) {
                return Err(spec(format!("{PATH}.{key} cannot be set in both {PATH} and {PATH}.config")));
            }
            config.insert(key.to_owned(), top);
        }
    }
    let mut lowered = Vec::new();
    if let Some(rules) = config.shift_remove("channels") {
        let Value::Array(rules) = rules else {
            return Err(spec(format!(
                "{PATH}.config.channels must be a list of channel rules"
            )));
        };
        for (index, rule) in rules.into_iter().enumerate() {
            let path = format!("{PATH}.config.channels[{index}]");
            lower_rule(rule, &path, members, &mut lowered)?;
        }
    }
    let mut fields: Map<_, _> = ["fullFleetChannel", "allow"].into_iter()
        .filter_map(|key| config.shift_remove(key).map(|v| (key.to_owned(), v))).collect();
    if let Some(enabled) = enabled {
        fields.insert("enabled".into(), enabled.into());
    }
    if !lowered.is_empty() {
        if !messaging {
            return Err(spec(format!("{PATH}.config.channels need agents that may message (spec.permissions message: all)")));
        }
        fields.insert("groups".into(), Value::Array(lowered));
    }
    Ok(Value::Object(fields))
}

fn lower_rule(rule: Value, path: &str, members: &Membership, out: &mut Vec<Value>) -> Result<()> {
    if rule.get("agentGroups").is_some() {
        moved(&format!("{path}.agentGroups"), &format!("{path}.groups"))?;
    }
    let allowed = ["name", "size", "modulo", "grid", "members", "groups", "per"];
    let fields = rule.as_object().filter(|fields| fields.keys().all(|k| allowed.contains(&k.as_str())))
        .ok_or_else(|| spec(format!("{path} is {{name, size | modulo | grid | members | groups | per}}")))?;
    let required = || spec(format!("{path} needs a name and exactly one of size, modulo, grid, members, groups or per"));
    let name = fields.get("name").ok_or_else(required)?;
    if fields.len() != 2 {
        return Err(required());
    }
    let (key, setting) = fields.iter().find(|(key, _)| *key != "name").ok_or_else(required)?;
    match key.as_str() {
        "per" => {
            if setting.as_str() == Some("team") {
                return Err(spec(format!(
                    "{path}.per: teams are not part of fleet/v1; use per: group or a size rule"
                )));
            }
            if setting.as_str() != Some("group") {
                return Err(spec(format!("{path}.per must be group")));
            }
            let name = name
                .as_str()
                .ok_or_else(|| spec(format!("{path}.name must be text")))?;
            for (group, ids) in members {
                out.push(serde_json::json!({ "name": format!("{name}-{group}"), "members": ids }));
            }
        }
        "groups" => {
            let groups = match setting.as_array() {
                Some(groups) if !groups.is_empty() && groups.iter().all(Value::is_string) => groups,
                _ => {
                    return Err(spec(format!(
                        "{path}.groups must be a non-empty list of agent group names"
                    )))
                }
            };
            let mut seen = HashSet::new();
            let mut ids = Vec::new();
            for group in groups {
                let group = group.as_str().expect("group name checked");
                if seen.insert(group) {
                    let group_ids = members.get(group).ok_or_else(|| {
                        spec(format!("{path}.groups: no agent group is named {group}"))
                    })?;
                    ids.extend(group_ids.iter());
                }
            }
            out.push(serde_json::json!({ "name": name, "members": ids }));
        }
        _ => out.push(serde_json::json!({"name": name, key: setting})),
    }
    Ok(())
}
