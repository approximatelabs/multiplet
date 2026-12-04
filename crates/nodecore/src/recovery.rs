//! Durable component recovery gates, separate from the fleet's lifecycle.
//!
//! An open VM gate removes that VM from automatic launches while its peers keep
//! working. The controller owns the settings record (`recovery:<uid>`); the host reads
//! its atomic mirror in the fleet's control home (gates_path), so retrying a frozen
//! driver request cannot bypass a newer gate. Reservations and the running lifetime
//! remain unchanged. An open runtime or egress gate is not degraded health: the fleet
//! cannot work without them, so it stops (recovery_failed) and is not billed until its
//! owner resumes it (FLEET_WIDE).
use crate::authority;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const GATES_FILE: &str = "recovery-gates.json";

/// Components without which the fleet does not run: a breaker of these that opens
/// parks the whole fleet, never "runs" it without them.
use store::RecoveryKind;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RecoveryStatus {
    Failed,
    Retry,
    Retrying,
    #[serde(untagged)]
    Other(String),
}
impl<'de> serde::Deserialize<'de> for RecoveryStatus {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(d)?;
        Ok(match text.as_str() {
            "failed" => Self::Failed,
            "retry" => Self::Retry,
            "retrying" => Self::Retrying,
            _ => Self::Other(text),
        })
    }
}


fn unspecified_kind() -> RecoveryKind {
    RecoveryKind::Other(String::new())
}

/// One component's recovery record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Component {
    /// `vm`, `runtime` or `egress`.
    #[serde(default = "unspecified_kind")]
    pub kind: RecoveryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm: Option<String>,
    /// `failed`, `retry` or `retrying`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RecoveryStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<f64>,
}

impl Component {
    fn of(kind: RecoveryKind, vm: Option<&str>) -> Self {
        Component { kind, vm: vm.map(str::to_owned), status: None, operation_id: None, attempts: None,
                    error: None, failed_at: None, retry_at: None }
    }
    pub fn failed(&self) -> bool {
        self.status == Some(RecoveryStatus::Failed)
    }
}

/// A fleet's recovery state: each component by its scope (`vm:<id>`, `runtime`, `egress`).
pub type RecoveryState = BTreeMap<String, Component>;

pub use hostbase::records::RecoveryGates as Gates;

/// An agent's VM in the fleet spec; none for an agent that runs without one.
#[derive(Clone, Debug, Deserialize)]
pub struct Binding {
    pub id: String,
    #[serde(default)]
    pub vm: Option<String>,
}

/// A host-observed issue (an observation's `issues`).
#[derive(Default, Deserialize)]
struct Issue {
    #[serde(default)]
    vm: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

fn issue(v: &serde_json::Value) -> Issue {
    Issue::deserialize(v).unwrap_or_default()
}

pub fn gates_path(work: &Path) -> Option<PathBuf> {
    authority::home(work).ok().map(|p| p.join(GATES_FILE))
}

/// The fleet's gates file; no gates when it is absent.
pub fn read_gates(work: &Path) -> kernel::Result<Gates> {
    hostbase::records::read_gate_file(gates_path(work).as_deref())
}

/// The components an observation's issues name (the runtime when none does).
pub fn scopes(issues: &[serde_json::Value]) -> RecoveryState {
    let mut out = RecoveryState::new();
    for i in issues.iter().map(issue) {
        match (i.vm.filter(|v| !v.is_empty()), i.kind.as_deref()) {
            (Some(vm), _) => {
                out.insert(format!("vm:{vm}"), Component::of(RecoveryKind::Vm, Some(&vm)));
            }
            (None, Some("egress-proxy-exited")) => {
                out.insert("egress".into(), Component::of(RecoveryKind::Egress, None));
            }
            (None, Some("agent-stopped")) => {}
            _ => {
                out.insert("runtime".into(), Component::of(RecoveryKind::Runtime, None));
            }
        }
    }
    if out.is_empty() {
        out.insert("runtime".into(), Component::of(RecoveryKind::Runtime, None));
    }
    out
}

/// The failed VMs, sorted.
fn failed_vms<'a>(components: impl Iterator<Item = &'a Component>) -> Vec<String> {
    let mut ids: Vec<String> = components.filter(|c| c.kind == RecoveryKind::Vm && c.failed()).filter_map(|c| c.vm.clone()).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The issues recovery may still act on: none while a non-VM component is recovering;
/// else those not on a failed VM (an agent's issue by its home VM).
pub fn actionable<'a>(issues: &[serde_json::Value], components: impl Iterator<Item = &'a Component> + Clone, agents: &[Binding]) -> Vec<serde_json::Value> {
    if components.clone().any(|c| c.kind != RecoveryKind::Vm) {
        return vec![];
    }
    let blocked = failed_vms(components.clone());
    let is_blocked = |vm: Option<&str>| vm.is_some_and(|vm| blocked.iter().any(|b| b == vm));
    issues.iter().filter(|raw| {
        let i = issue(raw);
        if is_blocked(i.vm.as_deref()) {
            return false;
        }
        if i.kind.as_deref() == Some("agent-stopped") {
            let home = agents.iter().find(|a| Some(&a.id) == i.agent.as_ref()).and_then(|a| a.vm.as_deref());
            return !is_blocked(home);
        }
        true
    }).cloned().collect()
}

/// The fleet view's `recovery`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct View {
    pub status: &'static str,
    pub failed_vms: Vec<String>,
    pub retry_operations: Vec<String>,
    pub components: Vec<Component>,
}

pub fn view<'a>(scopes: impl IntoIterator<Item = (&'a String, &'a Component)>) -> View {
    let state: BTreeMap<_, _> = scopes.into_iter().collect();
    let degraded = state.values().any(|c| c.failed());
    let mut operations: Vec<String> = state.values().filter(|c| c.failed()).filter_map(|c| c.operation_id.clone()).collect();
    operations.sort();
    operations.dedup();
    View { status: if degraded { "degraded" } else { "recovering" }, failed_vms: failed_vms(state.values().copied()),
           retry_operations: operations, components: state.into_values().cloned().collect() }
}

/// The gates the host enforces for this state.
pub fn host_gates<'a>(components: impl Iterator<Item = &'a Component> + Clone, agents: &[Binding]) -> Gates {
    let blocked = failed_vms(components.clone());
    let failed = |kind: RecoveryKind| components.clone().any(|c| c.kind == kind && c.failed());
    Gates {
        blocked_agents: agents.iter().filter(|a| a.vm.as_ref().is_some_and(|vm| blocked.contains(vm))).map(|a| a.id.clone()).collect(),
        blocked_vms: blocked,
        blocked_runtime: failed(RecoveryKind::Runtime),
        blocked_egress: failed(RecoveryKind::Egress),
        retry_at: components.filter(|c| c.kind == RecoveryKind::Vm)
            .filter_map(|c| Some((c.vm.clone()?, c.retry_at?))).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_words_are_strings_and_unknown_words_round_trip() {
        for row in [r#"{"kind":{"vm":null}}"#, r#"{"kind":"vm","status":{"failed":null}}"#] {
            assert!(serde_json::from_str::<Component>(row).unwrap_err().to_string().contains("expected a string"));
        }
        let text = r#"{"kind":"future","status":"suspended"}"#;
        assert_eq!(serde_json::to_string(&serde_json::from_str::<Component>(text).unwrap()).unwrap(), text);
    }

    #[test]
    fn unknown_component_words_survive_a_recovery_update() {
        let text = r#"{"kind":"device","status":"inspecting"}"#;
        let c: Component = serde_json::from_str(text).unwrap();
        assert!(!c.failed());
        assert_eq!(serde_json::to_string(&c).unwrap(), text);
    }

    #[test]
    fn a_failed_vm_gates_its_agents_and_a_failed_runtime_the_fleet() {
        let state: RecoveryState = serde_json::from_str(r#"{
            "vm:w-1":{"kind":"vm","vm":"w-1","status":"failed","operation_id":"op-2","retry_at":5},
            "vm:w-2":{"kind":"vm","vm":"w-2","status":"retrying","operation_id":"op-1"}}"#).unwrap();
        let agents = [Binding { id: "a".into(), vm: Some("w-1".into()) }, Binding { id: "b".into(), vm: Some("w-2".into()) }];
        let gates = host_gates(state.values(), &agents);
        assert_eq!((gates.blocked_vms, gates.blocked_agents, gates.blocked_runtime), (vec!["w-1".to_string()], vec!["a".to_string()], false));
        assert_eq!(gates.retry_at.get("w-1"), Some(&5.0));
        let issues: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"vm":"w-1"},{"vm":"w-2"},{"kind":"agent-stopped","agent":"a"},{"kind":"agent-stopped","agent":"b"}]"#).unwrap();
        assert_eq!(actionable(&issues, state.values(), &agents), vec![issues[1].clone(), issues[3].clone()]);
        let v = view(&state);
        assert_eq!((v.status, v.retry_operations), ("degraded", vec!["op-2".to_string()]));
        assert_eq!(scopes(&[]).keys().collect::<Vec<_>>(), ["runtime"]);
        assert_eq!(scopes(&issues[2..3]).keys().collect::<Vec<_>>(), ["runtime"]);
    }
}
