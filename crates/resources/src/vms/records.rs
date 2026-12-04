//! What a VM's record and its jail hold. Readers accept the previous shape (a missing
//! `boot_id`, a whole-number float, guest features as a list or an object). Writers emit
//! only these fields.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::vms::model::{Address, FileIdentity, GuestFeatures, PidIdentity};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HostOperation {
    #[serde(deserialize_with = "multiplet_kernel::lenient::int")]
    pub slot: i64,
    #[serde(deserialize_with = "multiplet_kernel::lenient::int")]
    pub limit: i64,
    pub wait_seconds: f64,
}

/// How a VM's disk was made. A field an older node did not write reads as its default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DiskPreparation {
    pub vm: String,
    pub created: bool,
    pub at: f64,
    pub model: String,
    pub seconds: f64,
    pub clone_seconds: f64,
    pub file_sync_seconds: f64,
    pub publish_seconds: f64,
    #[serde(rename = "guestFeatures")]
    pub guest_features: GuestFeatures,
    pub host_operation: HostOperation,
    pub disk_operation: HostOperation,
    pub source_operation: Option<HostOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower: Option<String>,
    #[serde(rename = "lowerIdentity", default, skip_serializing_if = "Option::is_none")]
    pub lower_identity: Option<FileIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JailRecord {
    pub id: String,
    #[serde(deserialize_with = "multiplet_kernel::lenient::int")]
    pub uid: i64,
    #[serde(deserialize_with = "multiplet_kernel::lenient::int")]
    pub gid: i64,
    pub chroot: String,
    pub cgroup: String,
    pub netns: String,
    pub at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StartupReceipt {
    pub asset: String,
    pub process: PidIdentity,
    pub unit: String,
    pub at: f64,
    pub guest: BTreeMap<String, String>,
    #[serde(rename = "applicationReady")]
    pub application_ready: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    #[serde(rename = "")]
    Pending,
    NonzeroExit,
    MissingMarker,
    Confirmed,
    Timeout,
    Error,
    #[serde(untagged)]
    Unknown(String),
}

impl<'de> Deserialize<'de> for SyncStatus {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let status = String::deserialize(de)?;
        Ok(match status.as_str() {
            "" => Self::Pending,
            "nonzero_exit" => Self::NonzeroExit,
            "missing_marker" => Self::MissingMarker,
            "confirmed" => Self::Confirmed,
            "timeout" => Self::Timeout,
            "error" => Self::Error,
            _ => Self::Unknown(status),
        })
    }
}

/// One sync attempt. `error_class` is a recovery class, never a raw exception
/// string: a timeout's message can contain the command line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncAttempt {
    pub schema_version: i64,
    pub vm: String,
    pub operation_id: Value,
    pub process: PidIdentity,
    pub started_at: f64,
    pub deadline_at: f64,
    pub timeout_seconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_unit_stopped_before_sync: Option<String>,
    pub status: SyncStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errno: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returncode: Option<i64>,
    pub marker_exact: bool,
    pub finished_at: f64,
    pub duration_seconds: f64,
    pub stderr: String,
    pub stderr_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AlreadyStopped {
    pub vm: String,
    pub already_stopped: bool,
    pub identity: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StopRecord {
    pub vm: String,
    pub identity: PidIdentity,
    pub sync_confirmed: bool,
    pub stop_mode: String,
    pub at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_attempt: Option<SyncAttempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IncarnationJail {
    pub id: String,
    #[serde(deserialize_with = "multiplet_kernel::lenient::int")]
    pub uid: i64,
    pub chroot: String,
    pub netns: String,
}

/// A VM's boot: its group and permission from the launch on, and the rest once it booted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Incarnation {
    #[serde(default)]
    pub permission: Value,
    #[serde(default)]
    pub cgroup: String,
    #[serde(rename = "resourceContract", default)]
    pub resource_contract: i64,
    #[serde(flatten)]
    pub boot: Option<Boot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Boot {
    pub at: f64,
    pub socket: String,
    pub jail: IncarnationJail,
    pub address: Address,
    pub console_offset: u64,
    pub disk_model: String,
    pub readiness: String,
    pub boot_nonce: String,
    pub launch_seconds_cumulative: BTreeMap<String, f64>,
    pub host_operation: HostOperation,
    #[serde(rename = "balloon_start_mib", default, skip_serializing_if = "Option::is_none")]
    pub balloon_start_mib: Option<i64>,
    pub memory_events_at_start: BTreeMap<String, i64>,
}

/// What `stop` returns. Both shapes keep the JSON field names operators already see.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum StopReport {
    Already(AlreadyStopped),
    Stopped(StopRecord),
}
impl StopReport {
    /// The VM stopped.
    pub fn vm(&self) -> &str { match self { StopReport::Already(already) => &already.vm, StopReport::Stopped(record) => &record.vm } }
    /// A sync stop whose guest did not confirm its sync.
    pub fn sync_failed(&self) -> bool { matches!(self, StopReport::Stopped(record) if record.stop_mode == "sync" && !record.sync_confirmed) }
}
