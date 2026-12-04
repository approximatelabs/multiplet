//! The fleet record read by the controller, workspace projection and node reports.
use crate::{intents::Requested, phases::Phase, recovery};
use meter::usage::UsageView;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The control part of a fleet view: the published snapshot's lifecycle fields.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ControlView {
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub epoch: Option<i64>,
    #[serde(default)]
    pub sequence: Option<i64>,
    #[serde(default)]
    pub requested: Option<Requested>,
    #[serde(default)]
    pub effective: Option<Requested>,
    /// As published (older snapshots keep a map).
    #[serde(default)]
    pub constraints: Value,
    #[serde(default)]
    pub enforced_sequence: i64,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stopped_at: Option<f64>,
}

/// Usage in a fleet view: the meter's full view, or the console index's billable time.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Usage {
    Measured(UsageView),
    Billable { billable_seconds: f64, at: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Funding {
    pub ceiling_seconds: f64,
    pub remaining_seconds: f64,
}

/// The stored facts a full view has and the console index does not read.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stored {
    pub observed_generation: i64,
    pub accounted_at: Option<f64>,
    pub prepared: i64,
    pub updated: f64,
}

/// The console index's extra facts.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IndexFacts {
    /// The node's backend setting, as stored (JSON text).
    pub backend_config: Option<String>,
    pub maintenance: Option<bool>,
    pub start_error: Option<String>,
}

/// A fleet as the controller and the node API read it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FleetView {
    pub seq: i64,
    pub name: String,
    pub uid: String,
    pub generation: i64,
    /// The fleet document, upgraded; its `spec.state` is the L1 requested state.
    pub spec: Value,
    pub active_seconds: f64,
    pub error: Option<String>,
    pub created: f64,
    pub workspace: String,
    pub phase: Phase,
    pub backend: Option<String>,
    pub project_path: String,
    #[serde(flatten)]
    pub stored: Option<Stored>,
    #[serde(flatten)]
    pub index: Option<IndexFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<recovery::View>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub lifetime_mode: String,
    pub remaining_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funding: Option<Funding>,
}
