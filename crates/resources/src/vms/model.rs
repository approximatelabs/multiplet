//! Records the VM lifecycle reads and writes. Field names match the JSON that
//! production nodes already store and the driver already sends. Extra keys on a
//! VM or platform document ride in `rest` so a peer that still wants them (the
//! resource manager) sees them; this crate writes only the fields it owns.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

use crate::vms::errors::{Error, Result};

fn fleet_scope() -> String {
    "fleet".into()
}

fn read_only_default() -> bool {
    true
}

/// One exported volume. A missing `readOnly` stays read-only: an incomplete
/// record must not become a writable mount.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Volume {
    pub name: String,
    pub mount: String,
    #[serde(rename = "readOnly", default = "read_only_default")]
    pub read_only: bool,
    #[serde(default = "fleet_scope")]
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VmNetwork {
    #[serde(default)]
    pub internet: bool,
    #[serde(default = "connections")]
    pub capture: String,
    #[serde(rename = "captureContent", default)]
    pub capture_content: bool,
    #[serde(rename = "bandwidthMbps", default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_mbps: Option<f64>,
    #[serde(rename = "uploadMbps", default, skip_serializing_if = "Option::is_none")]
    pub upload_mbps: Option<f64>,
}

fn connections() -> String {
    "connections".into()
}

impl Default for VmNetwork {
    fn default() -> Self {
        Self {
            internet: false,
            capture: connections(),
            capture_content: false,
            bandwidth_mbps: None,
            upload_mbps: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StartupSpec {
    pub asset: String,
    #[serde(flatten, default)]
    pub rest: Map<String, Value>,
}

/// One VM as the driver describes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VmSpec {
    pub id: String,
    #[serde(rename = "memoryMiB", deserialize_with = "multiplet_kernel::lenient::int")]
    pub memory_mib: i64,
    #[serde(rename = "memoryLimitMiB", default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub memory_limit_mib: Option<i64>,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub vcpu: Option<i64>,
    #[serde(rename = "cpuLimit", default)]
    pub cpu_limit: Option<f64>,
    #[serde(rename = "cpuQuota", default)]
    pub cpu_quota: Option<f64>,
    #[serde(default)]
    pub network: Option<VmNetwork>,
    #[serde(default)]
    pub cgroup: Option<String>,
    #[serde(rename = "memoryPolicy", default)]
    pub memory_policy: Option<String>,
    #[serde(rename = "memoryNodes", default)]
    pub memory_nodes: Vec<i64>,
    /// The integer contract on a placed VM (`1`). The profile object lives on [`Platform`].
    #[serde(rename = "resourceContract", default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub resource_contract: Option<i64>,
    #[serde(default)]
    pub startup: Option<StartupSpec>,
    /// The memory the resource manager backs, on a placed VM.
    #[serde(rename = "memoryGrantMiB", default, deserialize_with = "multiplet_kernel::lenient::opt_int", skip_serializing_if = "Option::is_none")]
    pub memory_grant_mib: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep: Option<multiplet_spec::fleet::SleepPolicy>,
    #[serde(flatten, default)]
    pub rest: Map<String, Value>,
}

impl VmSpec {
    pub fn network(&self) -> VmNetwork {
        self.network.clone().unwrap_or_default()
    }

    pub fn contract_current(&self) -> bool {
        self.resource_contract == Some(1)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Address {
    pub ip: String,
    pub gateway: String,
    pub mac: String,
    pub tap: String,
    #[serde(default)]
    pub share: Option<String>,
}

impl Address {
    /// A private volume's share name. Absent and `""` are the fleet registry.
    pub fn share_name(&self) -> Option<&str> {
        self.share.as_deref().filter(|s| !s.is_empty())
    }

    pub fn slot(&self) -> Result<i64> {
        let octet = self.ip.split('.').nth(1).ok_or_else(|| Error::invalid(format!("VM address {} has no network slot", self.ip)))?;
        octet.parse::<i64>().map_err(|_| Error::invalid(format!("VM address {} has no network slot", self.ip)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct JailIds {
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub base: Option<i64>,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub count: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Capacity {
    #[serde(rename = "memoryMiB", default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub memory_mib: Option<i64>,
}

/// Platform document. `resourceContract` here is the profile object and stays in `rest`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Platform {
    #[serde(default)]
    pub kernel: Option<String>,
    #[serde(rename = "extraBootArgs", default)]
    pub extra_boot_args: Option<String>,
    #[serde(default)]
    pub readiness: Option<String>,
    #[serde(rename = "diskModel", default)]
    pub disk_model: Option<String>,
    #[serde(rename = "overlayUpperMiB", default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub overlay_upper_mib: Option<i64>,
    #[serde(default)]
    pub jailer: Option<String>,
    #[serde(default)]
    pub firecracker: Option<String>,
    #[serde(rename = "jailIds", default)]
    pub jail_ids: Option<JailIds>,
    #[serde(default)]
    pub capacity: Option<Capacity>,
    #[serde(rename = "multipletMemoryMiB", default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub multiplet_memory_mib: Option<i64>,
    #[serde(rename = "hostRoot", default)]
    pub host_root: Option<String>,
    #[serde(flatten, default)]
    pub rest: Map<String, Value>,
}

impl Platform {
    pub fn parse(value: &Value) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::default());
        }
        Ok(Self::deserialize(value)?)
    }
}

/// Guest capabilities recorded on a disk. An array of names is the shape this
/// crate writes. An object (older notes) contributes its keys. A single string
/// is one feature name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(transparent)]
pub struct GuestFeatures(pub BTreeSet<String>);

impl GuestFeatures {
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

}

impl<'de> Deserialize<'de> for GuestFeatures {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error;
        Ok(Self(match Value::deserialize(deserializer)? {
            Value::Null => BTreeSet::new(),
            Value::String(text) if text.is_empty() => BTreeSet::new(),
            Value::String(text) => BTreeSet::from([text]),
            Value::Array(items) => items.into_iter().map(|item| match item {
                Value::String(name) => Ok(name),
                _ => Err(D::Error::custom("guest feature must be a name")),
            }).collect::<std::result::Result<_, _>>()?,
            Value::Object(map) => map.into_iter().map(|(name, _)| name).collect(),
            _ => return Err(D::Error::custom("guest features must be a list of names")),
        }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BootSource {
    pub kernel_image_path: String,
    pub boot_args: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MachineConfig {
    pub vcpu_count: i64,
    pub mem_size_mib: i64,
    pub smt: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub track_dirty_pages: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Drive {
    pub drive_id: String,
    pub path_on_host: String,
    pub is_root_device: bool,
    pub is_read_only: bool,
    pub cache_type: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discard: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetIf {
    pub iface_id: String,
    pub guest_mac: String,
    pub host_dev_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Balloon {
    pub amount_mib: i64,
    pub deflate_on_oom: bool,
    pub stats_polling_interval_s: i64,
    pub free_page_reporting: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Vsock {
    pub guest_cid: u32,
    pub uds_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FirecrackerConfig {
    #[serde(rename = "boot-source")]
    pub boot_source: BootSource,
    #[serde(rename = "machine-config")]
    pub machine_config: MachineConfig,
    pub drives: Vec<Drive>,
    #[serde(rename = "network-interfaces")]
    pub network_interfaces: Vec<NetIf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balloon: Option<Balloon>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock: Option<Vsock>,
}

/// What `GET /balloon/statistics` contributes to readiness. Other fields are ignored.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct BalloonStats {
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub actual_mib: Option<i64>,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::opt_int")]
    pub target_mib: Option<i64>,
}

/// Process identity on disk (shared with every crate that records a process).
pub use multiplet_kernel::process::Identity as PidIdentity;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileIdentity {
    #[serde(deserialize_with = "u64_lenient")]
    pub inode: u64,
    #[serde(default, deserialize_with = "u64_lenient")]
    pub size: u64,
    #[serde(rename = "mtimeNs", default)]
    pub mtime_ns: i64,
}

fn u64_lenient<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<u64, D::Error> {
    let value = multiplet_kernel::lenient::int(deserializer)?;
    u64::try_from(value).map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod balloon_stats_tests {
    use super::BalloonStats;

    /// Firecracker's `GET /balloon/statistics` reports pages and MiB side by side; both must
    /// parse (a duplicate-field alias once made every VM with a balloon look never ready).
    #[test]
    fn firecracker_statistics_parse_with_pages_and_mib_together() {
        let reply = serde_json::json!({
            "target_pages": 262144, "actual_pages": 262144, "target_mib": 1024, "actual_mib": 1024,
            "swap_in": 0, "swap_out": 0, "major_faults": 12, "minor_faults": 3400,
            "free_memory": 1000000, "total_memory": 4000000, "available_memory": 2000000
        });
        let stats: BalloonStats = serde_json::from_value(reply).expect("statistics parse");
        assert_eq!((stats.actual_mib, stats.target_mib), (Some(1024), Some(1024)));
    }

    #[test]
    fn vm_network_preserves_bandwidth_and_upload_limits() {
        let raw = serde_json::json!({
            "id": "vm-0000",
            "memoryMiB": 512,
            "network": {
                "internet": true,
                "capture": "connections",
                "captureContent": false,
                "bandwidthMbps": 8.0,
                "uploadMbps": 4.5
            }
        });
        let vm: super::VmSpec = serde_json::from_value(raw).expect("vm spec parses");
        let net = vm.network();
        assert!(net.internet);
        assert_eq!(net.bandwidth_mbps, Some(8.0));
        assert_eq!(net.upload_mbps, Some(4.5));
    }
}
