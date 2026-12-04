//! The network fields of a normalized VM spec.

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
pub struct Vm {
    pub id: String,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub network: VmNetwork,
    #[serde(default, rename = "fleetApi", skip_serializing_if = "Vec::is_empty")]
    pub fleet_api: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VmNetwork {
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub internet: bool,
    pub capture: Option<Capture>,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub capture_content: bool,
    pub allow: Option<Vec<String>>,
    pub bandwidth_mbps: Option<f64>,
    pub upload_mbps: Option<f64>,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub ports: Vec<PublishedPort>,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub groups: Vec<String>,
    /// Absent and null are the same: the VM names no peer audience.
    #[serde(default)]
    pub peers: Option<Audience>,
    #[serde(default)]
    pub expose: Option<Vec<Expose>>,
}

fn when_present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Capture {
    Connections,
    Proxy,
}

impl VmNetwork {
    pub fn uses_proxy(&self) -> bool {
        self.internet && self.capture == Some(Capture::Proxy)
    }

    pub fn direct(&self) -> bool {
        self.internet && !self.uses_proxy()
    }

    pub fn allowlist(&self) -> Option<&[String]> {
        self.allow.as_deref().filter(|hosts| !hosts.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Audience {
    Name(AudienceName),
    Groups(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudienceName {
    All,
    None,
}

impl Audience {
    pub const ALL: Self = Self::Name(AudienceName::All);
    pub const NONE: Self = Self::Name(AudienceName::None);
}

impl std::fmt::Display for Audience {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(AudienceName::All) => f.write_str("all"),
            Self::Name(AudienceName::None) => f.write_str("none"),
            Self::Groups(groups) => write!(f, "[{}]", groups.join(", ")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub struct Expose {
    #[serde(deserialize_with = "kernel::lenient::int")]
    pub port: i64,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub protocol: Protocol,
    #[serde(default = "all", deserialize_with = "audience_or_all")]
    pub to: Audience,
}

fn all() -> Audience {
    Audience::ALL
}

fn audience_or_all<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Audience, D::Error> {
    Ok(Option::<Audience>::deserialize(deserializer)?.unwrap_or(Audience::ALL))
}

/// `tcp` or `udp`. Any other text is kept so the caller can refuse it as a
/// control error instead of failing the decode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
    Invalid,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self { Self::Tcp => "tcp", Self::Udp => "udp", Self::Invalid => "invalid" }
    }
    pub fn is_transport(self) -> bool { matches!(self, Self::Tcp | Self::Udp) }
}
impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
}
impl Serialize for Protocol {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Protocol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "tcp" => Self::Tcp, "udp" => Self::Udp, _ => Self::Invalid,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedPort {
    #[serde(rename = "hostIP")]
    pub host_ip: String,
    #[serde(deserialize_with = "kernel::lenient::int")]
    pub host_port: i64,
    #[serde(deserialize_with = "kernel::lenient::int")]
    pub guest_port: i64,
    pub protocol: Protocol,
}

/// Network policy reads these platform settings at the node's configuration edge.
#[derive(Debug, Default, Deserialize)]
pub struct Platform {
    pub(crate) publish: Option<Publish>,
    pub(crate) service: Option<Service>,
    #[serde(default)]
    pub models: Option<indexmap::IndexMap<String, Model>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Publish {
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub addresses: Vec<String>,
    #[serde(default, deserialize_with = "kernel::lenient::or_default")]
    pub host_local: Vec<String>,
    #[serde(default, deserialize_with = "crate::lenient::i64_list")]
    pub reserved_ports: Vec<i64>,
    // Imported into the central configuration store.
    #[serde(rename = "maxPortsPerFleet")]
    _max_ports: Option<serde::de::IgnoredAny>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Service {
    #[serde(default, deserialize_with = "kernel::lenient::opt_int")]
    pub port: Option<i64>,
}

/// Models and model endpoints only. A publish typo, a bad service port or a null
/// config does not stop a harness start.
#[derive(Debug, Default)]
pub struct HarnessPlatform {
    pub models: Option<indexmap::IndexMap<String, Model>>,
    pub model_endpoints: Option<ModelEndpoints>,
}

#[derive(Deserialize)]
struct HarnessPlatformBody {
    #[serde(default)]
    models: Option<indexmap::IndexMap<String, Model>>,
    #[serde(default, rename = "modelEndpoints")]
    model_endpoints: Option<ModelEndpoints>,
}

impl<'de> Deserialize<'de> for HarnessPlatform {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let body = Option::<HarnessPlatformBody>::deserialize(deserializer)?;
        Ok(body.map(|body| HarnessPlatform { models: body.models, model_endpoints: body.model_endpoints }).unwrap_or_default())
    }
}

#[derive(Debug, Deserialize)]
pub struct Model {
    #[serde(default, deserialize_with = "when_present")]
    pub url: Option<Option<String>>,
    mode: Option<String>,
}

impl Model {
    pub(crate) fn endpoint(&self) -> Option<&str> {
        match &self.url {
            Some(url) => url.as_deref(),
            None => match self.mode.as_deref() {
                Some("anthropic") => Some("https://api.anthropic.com"),
                Some("responses") => Some("https://api.openai.com/v1"),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ModelEndpoints {
    pub allow: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FleetEndpoints {
    endpoints: Option<indexmap::IndexMap<String, Endpoint>>,
}

#[derive(Debug, Deserialize)]
struct Endpoint {
    url: Option<String>,
}

impl FleetEndpoints {
    pub fn urls(&self) -> impl Iterator<Item = &str> {
        self.endpoints
            .iter()
            .flat_map(|endpoints| endpoints.values())
            .filter_map(|endpoint| endpoint.url.as_deref())
    }
}
