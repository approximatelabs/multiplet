//! Canonical typed representation of a normalized fleet document.
//!
//! This module is the single source of truth for decoding a normalized fleet spec
//! across the node, driver, controller, network, harness, control plane, and
//! alternate host backends. All downstream crates should deserialize
//! `NormalizedFleetDoc` or `NormalizedFleet` (or use `normalize_typed`) instead of
//! maintaining partial shadow structs that drift from `spec::fleet::normalize`.

pub use crate::fleet::records::{IngressEntry, SleepPolicy};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::collections::BTreeMap;

/// Full normalized fleet document (`apiVersion: fleet/v1alpha1`, `kind: Fleet`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedFleetDoc {
    #[serde(default = "default_api_version")]
    pub api_version: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub metadata: FleetMetadata,
    pub spec: NormalizedFleet,
}

fn default_api_version() -> String {
    "fleet/v1alpha1".to_owned()
}

fn default_kind() -> String {
    "Fleet".to_owned()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetMetadata {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

/// Desired fleet run state in a normalized spec.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    #[default]
    Running,
    Stopped,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }
}

/// Model profile reference (`spec.model`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
}

fn default_profile() -> String {
    "default".to_owned()
}

impl Default for ModelRef {
    fn default() -> Self {
        Self {
            profile: default_profile(),
            adapter: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifetimeMode {
    Finite,
    Manual,
}

impl LifetimeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finite => "finite",
            Self::Manual => "manual",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FinishStrategy {
    #[default]
    Cold,
    Hot,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Lifetime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<LifetimeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<Number>,
    #[serde(default)]
    pub finish: FinishStrategy,
    #[serde(default)]
    pub warnings: Vec<Number>,
}

impl Lifetime {
    pub fn is_manual(&self) -> bool {
        self.mode == Some(LifetimeMode::Manual)
    }

    pub fn seconds_f64(&self) -> Option<f64> {
        self.seconds.as_ref().and_then(Number::as_f64)
    }

    pub fn effective_mode(&self) -> LifetimeMode {
        self.mode.unwrap_or(LifetimeMode::Finite)
    }
}

/// Content-addressed asset reference (`{asset: "<sha256>"}`, also accepting bare string in test fixtures).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AssetRef {
    pub asset: String,
}

impl<'de> Deserialize<'de> for AssetRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Obj { asset: String },
            Str(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Obj { asset } => Ok(Self { asset }),
            Raw::Str(asset) => Ok(Self { asset }),
        }
    }
}

/// Entry under `spec.images.<name>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ImageSpec {
    Prebuilt {
        image: String,
    },
    Build {
        #[serde(default = "default_golden")]
        base: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup: Option<AssetRef>,
        #[serde(default, rename = "sizeMiB", skip_serializing_if = "Option::is_none")]
        size_mib: Option<Number>,
    },
}

fn default_golden() -> String {
    "golden".to_owned()
}

impl Default for ImageSpec {
    fn default() -> Self {
        Self::Build {
            base: default_golden(),
            setup: None,
            size_mib: None,
        }
    }
}

impl ImageSpec {
    pub fn prebuilt_tag(&self) -> Option<&str> {
        match self {
            Self::Prebuilt { image } => Some(image.as_str()),
            Self::Build { .. } => None,
        }
    }

    pub fn setup_asset(&self) -> Option<&str> {
        match self {
            Self::Build { setup: Some(s), .. } => Some(s.asset.as_str()),
            _ => None,
        }
    }

    pub fn size_mib(&self) -> Option<i64> {
        match self {
            Self::Build { size_mib: Some(n), .. } => n.as_i64().or_else(|| n.as_f64().map(|v| v as i64)),
            _ => None,
        }
    }

    pub fn is_stock_golden(&self) -> bool {
        matches!(self, Self::Build { base, setup: None, size_mib: None } if base == "golden")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeScope {
    #[default]
    Fleet,
    Vm,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SeedSource {
    Text(String),
    Fields(IndexMap<String, String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VolumeSeed {
    Asset {
        asset: String,
    },
    Fleet {
        fleet: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        volume: Option<String>,
    },
    Dataset {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dataset: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SeedSource>,
    },
}

impl VolumeSeed {
    pub fn asset_sha(&self) -> Option<&str> {
        match self {
            Self::Asset { asset } => Some(asset.as_str()),
            _ => None,
        }
    }

    pub fn dataset_digest(&self) -> Option<&str> {
        match self {
            Self::Dataset { digest, .. } => digest.as_deref(),
            _ => None,
        }
    }

    pub fn dataset_name(&self) -> Option<&str> {
        match self {
            Self::Dataset { dataset, .. } => dataset.as_deref(),
            _ => None,
        }
    }

    pub fn fleet_name(&self) -> Option<&str> {
        match self {
            Self::Fleet { fleet, .. } => Some(fleet.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeSpec {
    #[serde(default)]
    pub mount: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub archive: bool,
    #[serde(default)]
    pub scope: VolumeScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<VolumeSeed>,
}

fn default_true() -> bool {
    true
}

fn deserialize_opt_map<'de, D, V>(deserializer: D) -> std::result::Result<IndexMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    Ok(Option::<IndexMap<String, V>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskQuota {
    #[serde(default, rename = "diskMiB", skip_serializing_if = "Option::is_none")]
    pub disk_mib: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inodes: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetNetwork {
    #[serde(default = "default_true")]
    pub peer_network: bool,
    #[serde(default = "default_true")]
    pub messaging: bool,
}

impl Default for FleetNetwork {
    fn default() -> Self {
        Self {
            peer_network: true,
            messaging: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetTools {
    #[serde(default = "default_true")]
    pub publish: bool,
}

impl Default for FleetTools {
    fn default() -> Self {
        Self { publish: true }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkCapture {
    Connections,
    Proxy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudienceName {
    All,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Audience {
    Name(AudienceName),
    Groups(Vec<String>),
}

impl Audience {
    pub const ALL: Self = Self::Name(AudienceName::All);
    pub const NONE: Self = Self::Name(AudienceName::None);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportProtocol {
    #[default]
    Tcp,
    Udp,
}

impl TransportProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExposeRule {
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<TransportProtocol>,
    #[serde(default = "audience_all")]
    pub to: Audience,
}

impl ExposeRule {
    pub fn effective_protocol(&self) -> TransportProtocol {
        self.protocol.unwrap_or_default()
    }
}

fn audience_all() -> Audience {
    Audience::ALL
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedPort {
    #[serde(default = "default_loopback", rename = "hostIP")]
    pub host_ip: String,
    #[serde(default)]
    pub host_port: u16,
    pub guest_port: u16,
    #[serde(default)]
    pub protocol: TransportProtocol,
}

fn default_loopback() -> String {
    "127.0.0.1".to_owned()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmNetwork {
    #[serde(default)]
    pub internet: bool,
    #[serde(default = "default_capture")]
    pub capture: NetworkCapture,
    #[serde(default)]
    pub capture_content: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_mbps: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_mbps: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<PublishedPort>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<Audience>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expose: Option<Vec<ExposeRule>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
}

fn default_capture() -> NetworkCapture {
    NetworkCapture::Connections
}

impl Default for VmNetwork {
    fn default() -> Self {
        Self {
            internet: false,
            capture: NetworkCapture::Connections,
            capture_content: false,
            bandwidth_mbps: None,
            upload_mbps: None,
            ports: None,
            groups: None,
            peers: None,
            expose: None,
            allow: None,
        }
    }
}

impl VmNetwork {
    pub fn uses_proxy(&self) -> bool {
        self.internet && self.capture == NetworkCapture::Proxy
    }

    pub fn allowlist(&self) -> Option<&[String]> {
        self.allow.as_deref().filter(|hosts| !hosts.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmSpec {
    pub id: String,
    #[serde(default = "default_golden")]
    pub image: String,
    #[serde(default = "default_vcpu")]
    pub vcpu: Number,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_quota: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<Number>,
    #[serde(default = "default_memory_mib", rename = "memoryMiB")]
    pub memory_mib: Number,
    #[serde(default, rename = "memoryLimitMiB", skip_serializing_if = "Option::is_none")]
    pub memory_limit_mib: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<AssetRef>,
    #[serde(default)]
    pub network: VmNetwork,
    #[serde(default, rename = "fleetApi", skip_serializing_if = "Vec::is_empty")]
    pub fleet_api: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep: Option<SleepPolicy>,
}

fn default_vcpu() -> Number {
    Number::from(1u64)
}

fn default_memory_mib() -> Number {
    Number::from(2048u64)
}

impl VmSpec {
    pub fn vcpu_f64(&self) -> f64 {
        self.vcpu.as_f64().unwrap_or(1.0)
    }

    pub fn vcpu_i64(&self) -> i64 {
        self.vcpu.as_i64().unwrap_or_else(|| self.vcpu_f64().ceil() as i64)
    }

    pub fn cpu_limit_f64(&self) -> Option<f64> {
        self.cpu_limit.as_ref().and_then(Number::as_f64)
    }

    pub fn memory_mib_i64(&self) -> i64 {
        self.memory_mib.as_i64().unwrap_or_else(|| self.memory_mib.as_f64().unwrap_or(2048.0).round() as i64)
    }

    pub fn memory_limit_mib_i64(&self) -> Option<i64> {
        self.memory_limit_mib
            .as_ref()
            .and_then(|n| n.as_i64().or_else(|| n.as_f64().map(|v| v.round() as i64)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStart {
    Active,
    Idle,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub id: String,
    pub vm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<AgentStart>,
}

/// Secret reference inside `spec.endpoints.<name>.key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRef {
    pub secret: String,
}

/// Normalized custom model endpoint (`spec.endpoints.<name>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelEndpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub url: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_new_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<SecretRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<IndexMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyCoordination {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_network: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messaging: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<String>,
}

/// Canonical normalized `spec` block of a `fleet/v1alpha1` document.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedFleet {
    #[serde(default)]
    pub state: RunState,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub model: ModelRef,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub lifetime: Lifetime,
    #[serde(default)]
    pub images: IndexMap<String, ImageSpec>,
    #[serde(default)]
    pub vms: Vec<VmSpec>,
    #[serde(default)]
    pub agents: Vec<AgentSpec>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub volumes: IndexMap<String, VolumeSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_quota: Option<DiskQuota>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<FleetNetwork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<FleetTools>,
    #[serde(default, deserialize_with = "deserialize_opt_map", skip_serializing_if = "IndexMap::is_empty")]
    pub apps: IndexMap<String, Value>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub endpoints: IndexMap<String, ModelEndpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ingress: Vec<IngressEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep: Option<SleepPolicy>,
    /// Legacy pre-v1 coordination block preserved for decoding pre-upgrade stored specs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination: Option<LegacyCoordination>,
}

impl NormalizedFleet {
    /// Sorted names of volumes with `scope: vm` (private per-VM storage).
    pub fn private_volumes(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .volumes
            .iter()
            .filter(|(_, v)| v.scope == VolumeScope::Vm)
            .map(|(k, _)| k.clone())
            .collect();
        names.sort();
        names
    }
    /// Effective fleet-level tool switches (defaults to `publish: true`).
    pub fn effective_tools(&self) -> FleetTools {
        self.tools.clone().unwrap_or_default()
    }

    /// Effective model profile for an agent (its own override or the fleet's default profile).
    pub fn profile_of<'a>(&'a self, agent: &'a AgentSpec) -> &'a str {
        agent.model.as_deref().unwrap_or(self.model.profile.as_str())
    }

    /// Effective sleep policy for a VM. `spec::v1::lower` already propagates fleet-level `spec.sleep`
    /// onto VMs that did not opt out (`mode: off`), so `vm.sleep` is authoritative.
    pub fn vm_sleep<'a>(&self, vm: &'a VmSpec) -> Option<&'a SleepPolicy> {
        vm.sleep.as_ref()
    }

    /// Whether any VM requests outbound internet access.
    pub fn wants_internet(&self) -> bool {
        self.vms.iter().any(|vm| vm.network.internet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_full_v1_fleet_is_exact() {
        let raw = json!({
            "apiVersion": "fleet/v1",
            "kind": "Fleet",
            "metadata": {"name": "typed-roundtrip", "labels": {"env": "test"}},
            "spec": {
                "command": "Verify canonical typed spec.",
                "start": "idle",
                "priority": 5,
                "lifetime": {"mode": "finite", "seconds": 1800, "finish": "hot", "warnings": [300, 60]},
                "sleep": {"mode": "idle", "after": "2m", "cpuThresholdPct": 3.0},
                "model": {
                    "url": "https://api.example.com/v1",
                    "model": "custom-model",
                    "mode": "responses",
                    "context": 65536,
                    "key": {"secret": "api-key"},
                    "headers": {"X-Test": "1"},
                    "strictTools": true
                },
                "images": {
                    "custom": {"setup": {"asset": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}, "sizeMiB": 20480}
                },
                "vms": [
                    {"name": "sentinel", "image": "custom", "vcpu": 2, "cpuQuota": 1.5, "cpuLimit": 2, "memoryMiB": 1024, "memoryLimitMiB": 2048, "fleetApi": ["events", "status", "lifecycle"], "sleep": {"mode": "off"}},
                    {"name": "worker", "count": 2, "memoryMiB": 512, "startup": {"asset": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}
                ],
                "agents": [
                    {"name": "lead", "vm": {"id": "sentinel"}, "prompt": "Lead"},
                    {"name": "w", "count": 2, "vm": {"group": "worker"}, "start": "active"},
                    {"name": "pure", "vm": "none"}
                ],
                "ingress": [
                    {"name": "web", "vm": "sentinel", "port": 8080, "auth": "public"}
                ],
                "storage": {
                    "shared": {"mount": "/shared", "archive": true},
                    "scratch": {"mount": "/scratch", "archive": false, "scope": "vm"},
                    "refdata": {"mount": "/data/ref", "readOnly": true, "seed": {"dataset": "ref-ds"}}
                },
                "network": {
                    "default": {"egress": {"allow": ["example.com"]}, "peers": "none"},
                    "groups": {
                        "sentinel": {"expose": [{"port": 8080, "to": ["worker"]}], "peers": ["worker"]}
                    }
                },
                "tools": {"publish": false}
            }
        });
        let (lowered, _warnings) = crate::v1::lower(&raw).unwrap();
        let norm_val = crate::fleet::normalize(&lowered, true).unwrap();
        let typed: NormalizedFleetDoc = serde_json::from_value(norm_val.clone()).unwrap();
        let reserialized = serde_json::to_value(&typed).unwrap();
        assert_eq!(reserialized, norm_val, "NormalizedFleetDoc must round-trip normalized JSON identically");

        assert_eq!(typed.metadata.name, "typed-roundtrip");
        assert_eq!(typed.spec.priority, 5);
        assert_eq!(typed.spec.vms.len(), 3);
        assert!(typed.spec.vms[0].sleep.is_none(), "sentinel opted out with mode: off");
        assert_eq!(typed.spec.vms[1].sleep.as_ref().map(|s| s.mode.as_str()), Some("idle"));
        assert_eq!(typed.spec.vms[1].sleep.as_ref().map(|s| s.after_seconds), Some(120));
        assert_eq!(typed.spec.ingress.len(), 1);
        assert_eq!(typed.spec.volumes.len(), 3);
        assert_eq!(typed.spec.volumes["scratch"].scope, VolumeScope::Vm);
        assert!(typed.spec.volumes["refdata"].read_only);
        assert_eq!(typed.spec.endpoints.len(), 1);
        assert!(!typed.spec.effective_tools().publish);
    }
}
