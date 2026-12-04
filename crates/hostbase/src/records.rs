//! Records and names the driver and the crates under it both read: a fleet's recovery
//! gates, the last stop phase, the protocol name, a utilization row, and the launch
//! hand-off variable.

use crate::doc::{Value, DocExt as _};
use std::collections::BTreeMap;
use std::path::Path;

/// The variable an owned launch hands its identity file through.
pub const OWNED_LAUNCH_ENV: &str = "MULTIPLET_OWNED_LAUNCH";

/// One VM's utilization sample: reserved and used figures, absent where unknown.
pub type UtilizationRow = Vec<Option<f64>>;

/// A fleet's persisted recovery gates. The host and authority snapshot use this record.
/// A fleet's persisted recovery gates. The host and authority snapshot use this record.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RecoveryGates {
    pub blocked_vms: Vec<String>,
    pub blocked_agents: Vec<String>,
    pub blocked_runtime: bool,
    pub blocked_egress: bool,
    pub retry_at: BTreeMap<String, f64>,
}

/// The fleet's gates file. An absent file has no gates. Malformed records stop admission.
pub fn read_gate_file(path: Option<&Path>) -> kernel::Result<RecoveryGates> {
    let Some(path) = path else { return Ok(RecoveryGates::default()) };
    let bytes = match kernel::fs::read_bytes(path) {
        Ok(bytes) => bytes,
        Err(error) if error.is_not_found() => return Ok(RecoveryGates::default()),
        Err(error) => return Err(error),
    };
    let invalid = |reason: &str| kernel::Error::invalid(format!("invalid recovery gate record {}: {reason}", path.display()));
    if bytes.trim_ascii_start().first() != Some(&b'{') {
        return Err(invalid("expected an object"));
    }
    serde_json::from_slice(&bytes).map_err(|error| invalid(&error.to_string()))
}

#[test]
fn recovery_gates_treat_only_absence_as_no_record() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("recovery-gates.json");
    assert_eq!(read_gate_file(Some(&path)).unwrap(), RecoveryGates::default());
    std::fs::write(&path, r#"{"blocked_vms":["a"],"retry_at":{"a":15}}"#).unwrap();
    let gates = read_gate_file(Some(&path)).unwrap();
    assert_eq!(gates.blocked_vms, ["a"]);
    assert_eq!(gates.retry_at.get("a"), Some(&15.0));
    std::fs::write(&path, "[]").unwrap();
    assert_eq!(read_gate_file(Some(&path)).unwrap_err().kind, kernel::Kind::Invalid);
}

/// Message delivered when an agent's home VM changes.
pub fn rebind_notice(vm: &Value) -> String { format!("Your home VM is now {}. Files were not moved. Check your workspace.", vm.repr()) }

/// The last reported phase of a cold stop.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct StopProgress {
    pub operation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<BTreeMap<String, i64>>,
}

/// backends.PROTOCOL.
pub const PROTOCOL: &str = "fleet-driver/v1alpha1";

