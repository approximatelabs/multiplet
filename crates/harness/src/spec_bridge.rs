//! Fleet facts owned by multiplet-spec. This module only converts the harness's records
//! to that crate's input and back; it does not reimplement a field.

use crate::doc::{self, Fleet, SpecAgent, VolumeScope, VolumeSpec};
use crate::errors::{Error, Result};
use indexmap::IndexMap;
use serde_json::{json, Value};

pub use multiplet_spec::fleet::DEFAULT_APP_NAME as DEFAULT_APP;

pub const ROLE_HEADING: &str = "Your role (these instructions are for you; the task above is shared):";

pub(crate) fn session_input(spec: &Fleet) -> Value {
    let apps = (!spec.apps.is_empty()).then_some(&spec.apps);
    json!({"network": spec.network, "coordination": spec.coordination, "apps": apps, "tools": spec.tools})
}

pub fn profile_name<'a>(spec: &'a Fleet, agent: &'a SpecAgent) -> &'a str {
    spec.profile_of(agent)
}

pub fn app_name(agent: &SpecAgent) -> &str {
    agent.app.as_deref().unwrap_or(DEFAULT_APP)
}

pub(crate) fn task_prompt(command: &str, environment: &impl serde::Serialize, prompt: Option<&str>) -> Result<String> {
    let role = match prompt.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => format!("\n\n{ROLE_HEADING}\n{text}"),
        None => String::new(),
    };
    Ok(format!("{command}{role}\n\nYour environment:\n{}", doc::sorted_text(environment)?))
}

pub(crate) fn session_intro(n_agents: usize, messaging: bool, volumes: &IndexMap<String, VolumeSpec>) -> Result<(String, String)> {
    let fleet = if messaging { format!("You are one of {n_agents} agents.") } else { "You work alone on this task.".to_owned() };
    let mut ordered: Vec<_> = volumes.values().collect();
    ordered.sort_by_key(|v| v.mount.as_str());
    let mut lines = String::from("Read ~/WHAT-THIS-HOST-HAS.md first. Other agents may share this VM.\n");
    for volume in ordered {
        if volume.mount.is_empty() {
            return Err(Error::invalid("volume mount must be a non-empty string"));
        }
        let access = if volume.read_only { "a read-only dataset" }
            else if volume.scope == VolumeScope::Vm { "private to your VM" }
            else { "visible to the VMs in this fleet" };
        lines.push_str(&format!("- {} is {access}.\n", volume.mount));
    }
    Ok((format!("{fleet} Agent identities and VM assignments are separate.\n"), lines))
}

pub fn unknown(keys: impl IntoIterator<Item = impl AsRef<str>>, allowed: &[&str], separator: &str) -> Option<String> {
    let mut names: Vec<String> = keys.into_iter().map(|key| key.as_ref().to_owned()).filter(|key| !allowed.iter().any(|item| item == key)).collect();
    names.sort();
    names.dedup();
    (!names.is_empty()).then(|| names.join(separator))
}
