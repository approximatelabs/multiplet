//! The Affordance apps a node offers its agents (spec ``agents[].app``).
//!
//! An app is an Affordance view (a .tsx file) and its entry component. Every node
//! offers ``session`` (views/multiplet/session.tsx, the platform ``appView``): a
//! long-session agent with notes, todo, branches and messaging, plus a ``shell``
//! on its home VM when it has one. session.tsx adapts to an agent without a VM
//! (``home_vm: null``, ``machines: []``): it has no shell tool and is told so, so
//! ``app: session`` with no VM is the machine-less agent.
//!
//! An operator adds apps in the platform config::
//!
//! ```text
//! "apps": {"reviewer": {"view": "/data/multiplet/app/views/reviewer.tsx",
//!                       "entry": "Main", "machine": "none",
//!                       "description": "Reads results in a volume and messages its peers."}}
//! ```
//!
//! ``machine`` says which agents may run the app: ``optional`` (with or without a
//! VM, the default), ``required`` (only agents with a home VM) or ``none`` (only
//! agents without one). The driver advertises the set (name, machine,
//! description; never the view path) in its capabilities receipt, the node API
//! publishes it in ``info.apps`` and validation refuses an app the node does not
//! offer.

use crate::Result;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The app every node offers, as a receipt lists it.
pub static SESSION: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({"name": "session", "machine": "optional", "description": "Long-session agent: notes, todo, branches and messaging; a shell on its home VM when it has one (an agent without a VM has no shell)."})
});
/// What the receipt says of a registered app (never its view).
#[derive(Deserialize)]
struct Registered {
    machine: String,
    #[serde(default)]
    description: Option<String>,
}
/// The apps a driver advertises in its capabilities receipt, by name, from the installed
/// registry (harness::apps::registry).
pub fn advertised(registry: Value) -> Result<Value> {
    let registry: BTreeMap<String, Registered> = serde_json::from_value(registry)
        .map_err(|e| crate::Error::value(format!("the app registry: {e}")))?;
    let listed = registry.into_iter().map(|(name, app)| json!({"name": name, "machine": app.machine, "description": app.description}));
    Ok(Value::Array(listed.collect()))
}
/// The apps a receipt lists, by name (each as listed); `session` alone when it lists none.
pub fn offered(receipt: &Value) -> Value {
    let Some(listed) = receipt.get("apps").and_then(Value::as_array) else {
        return json!({"session": SESSION.clone()});
    };
    let named = listed.iter().filter_map(|app| Some((app.get("name")?.as_str()?.to_owned(), app.clone())));
    Value::Object(named.collect())
}

fn unsupported(text: String) -> crate::Error {
    crate::Error::new("Unsupported", text)
}

fn offers(apps: &Map<String, Value>) -> String {
    let mut names: Vec<&str> = apps.keys().map(String::as_str).collect();
    names.sort();
    names.join(", ")
}

/// An agent as `check` reads it: its id and the VM it is bound to (null: none).
#[derive(Deserialize)]
struct Bound {
    id: String,
    #[serde(default)]
    vm: Option<serde::de::IgnoredAny>,
}

/// Refuse an agent whose app the node does not offer, or whose VM binding the
/// app's `machine` rule forbids, or a `spec.apps.<name>.config` for an app the
/// node does not offer. `apps` is the map returned by `offered`.
pub fn check(spec: &Value, apps: &Value) -> Result<()> {
    let mut all = apps.as_object().cloned().unwrap_or_default();
    all.extend(multiplet_spec::fleet::inline_apps_of(spec));
    for name in multiplet_spec::fleet::app_configs_of(spec).keys() {
        if !all.contains_key(name) {
            return Err(unsupported(format!(
                "spec.apps.{name}.config: app {} is not offered by this node (offers: {})",
                crate::doc::repr_str(name), offers(&all))));
        }
    }
    let agents = spec.get("agents").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    for agent in agents {
        let name = match multiplet_spec::fleet::app_of(agent) {
            Value::String(name) => name,
            other => other.to_string(),
        };
        let bound = Bound::deserialize(agent).map_err(|e| crate::Error::control(format!("an agent: {e}")))?;
        let (id, has_vm) = (bound.id, bound.vm.is_some());
        let Some(app) = all.get(&name) else {
            return Err(unsupported(format!(
                "agent {id}: app {} is not offered by this node (offers: {})", crate::doc::repr_str(&name), offers(&all))));
        };
        let machine = app.get("machine").and_then(Value::as_str).unwrap_or("optional");
        if machine == "none" && has_vm {
            return Err(crate::Error::control(format!("agent {id}: app {name} runs without a VM; bind it to vm: null")));
        }
        if machine == "required" && !has_vm {
            return Err(crate::Error::control(format!("agent {id}: app {name} needs a home VM")));
        }
    }
    Ok(())
}
