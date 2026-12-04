//! Apps a node offers its agents.

use crate::doc::{Fleet, NodeConfig, Obj, OfferedApp};
use crate::errors::{unsupported, Error, Result};
use crate::spec::{self, DEFAULT_APP};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const MACHINE: [&str; 3] = ["optional", "required", "none"];
const SESSION_DESCRIPTION: &str = "Long-session agent: notes, todo, branches and messaging; a shell on its \
                                   home VM when it has one (an agent without a VM has no shell).";

fn id_matches(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.chars().count() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn offered(view: String, entry: &str, machine: &str, description: &str, props: Obj) -> OfferedApp {
    OfferedApp { view, entry: entry.to_owned(), machine: machine.to_owned(), description: Some(description.to_owned()), props }
}

/// `{name: {view, entry, machine, description}}` from a platform config.
pub fn registry(config: &NodeConfig) -> Result<BTreeMap<String, OfferedApp>> {
    let view = config.app_view.clone().unwrap_or_default();
    let mut apps = BTreeMap::new();
    apps.insert(DEFAULT_APP.to_owned(), offered(view, "Main", "optional", SESSION_DESCRIPTION, Obj::new()));
    if config.apps.is_empty() {
        return Ok(apps);
    }
    for (name, app) in &config.apps {
        if !id_matches(name) || name == DEFAULT_APP {
            return Err(Error::control(format!(
                "platform app name {name} must match ^[a-z][a-z0-9-]{{0,62}}$ and not be {DEFAULT_APP}"
            )));
        }
        let Value::Object(fields) = app else {
            return Err(Error::control("platform apps must map app names to {view, entry, machine, description}"));
        };
        let allowed = ["view", "entry", "machine", "description"];
        if let Some(unknown) = spec::unknown(fields.keys(), &allowed, ", ") {
            return Err(Error::control(format!("platform app {name}: allowed fields are view, entry, machine, description ({unknown})")));
        }
        let view = fields.get("view").and_then(Value::as_str).filter(|text| !text.is_empty()).ok_or_else(|| {
            Error::control(format!("platform app {name}: view must be a .tsx path"))
        })?;
        let machine = fields.get("machine").and_then(Value::as_str).unwrap_or("optional");
        if !MACHINE.contains(&machine) {
            return Err(Error::control(format!("platform app {name}: machine must be one of {}", MACHINE.join(", "))));
        }
        let entry = fields.get("entry").and_then(Value::as_str).unwrap_or("Main");
        let description = fields.get("description").and_then(Value::as_str).unwrap_or("");
        apps.insert(name.clone(), offered(view.to_owned(), entry, machine, description, Obj::new()));
    }
    Ok(apps)
}

/// Resolve inline `spec.apps` entries without adding them to the node's registry.
pub(crate) fn for_fleet(work: Option<&Path>, inline: &Obj, config: &NodeConfig) -> Result<BTreeMap<String, OfferedApp>> {
    let mut result = registry(config)?;
    for (name, app) in inline {
        let parsed = crate::doc::InlineApp::deserialize(app)?;
        let view = crate::host::materialize(work, &parsed, config)?;
        result.insert(name.clone(), OfferedApp {
            view,
            entry: parsed.entry,
            machine: parsed.machine,
            description: None,
            props: parsed.props,
        });
    }
    Ok(result)
}

fn offers(apps: &BTreeMap<String, OfferedApp>) -> String {
    apps.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// Refuse an agent whose app the node does not offer, or whose VM binding the app forbids.
pub fn check(spec: &Fleet, apps: &BTreeMap<String, OfferedApp>) -> Result<()> {
    let input = spec::session_input(spec);
    let mut apps = apps.clone();
    for (name, app) in multiplet_spec::fleet::inline_apps_of(&input) {
        let parsed = crate::doc::InlineApp::deserialize(&app)?;
        apps.insert(name, OfferedApp {
            view: parsed.view.unwrap_or_default(),
            entry: parsed.entry,
            machine: if parsed.machine.is_empty() { "optional".into() } else { parsed.machine },
            description: None,
            props: parsed.props,
        });
    }
    check_offered(spec, &apps, &multiplet_spec::fleet::app_configs_of(&input))
}

pub(crate) fn check_offered(spec: &Fleet, apps: &BTreeMap<String, OfferedApp>, configs: &Obj) -> Result<()> {
    let listed = offers(apps);
    for name in configs.keys() {
        if !apps.contains_key(name) {
            return Err(unsupported(format!("spec.apps.{name}.config: app {name} is not offered by this node (offers: {listed})")));
        }
    }
    for agent in &spec.agents {
        let name = spec::app_name(agent);
        let Some(app) = apps.get(name) else {
            return Err(unsupported(format!("agent {}: app {name} is not offered by this node (offers: {listed})", agent.id)));
        };
        if app.machine == "none" && agent.vm.is_some() {
            return Err(Error::control(format!("agent {}: app {name} runs without a VM; bind it to vm: null", agent.id)));
        }
        if app.machine == "required" && agent.vm.is_none() {
            return Err(Error::control(format!("agent {}: app {name} needs a home VM", agent.id)));
        }
    }
    Ok(())
}
