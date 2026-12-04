use super::plan::{check_moved, decode, empty_object, identifier, positive_integer};
use crate::errors::{spec, Result};
use crate::fleet;
use crate::fleet::records::{object, present};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Audience {
    #[default]
    All,
    None,
    Own,
    #[serde(untagged)]
    Groups(Vec<String>),
}

impl Audience {
    fn parse(value: Value, path: &str) -> Result<Self> {
        let team = |value: &Value| value.as_str() == Some("team");
        if team(&value)
            || value
                .as_array()
                .is_some_and(|values| values.iter().any(team))
        {
            return Err(spec(format!(
                "{path}: teams are not part of fleet/v1; list group names instead"
            )));
        }
        match value {
            Value::String(text) if text == "all" => Ok(Self::All),
            Value::String(text) if text == "none" => Ok(Self::None),
            Value::String(text) if text == "group" => Ok(Self::Own),
            Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_string) => {
                let mut groups = Vec::with_capacity(items.len());
                for item in items {
                    groups.push(if item.as_str() == Some("group") {
                        "group".into()
                    } else {
                        identifier(item, &format!("{path} entry"))?
                    });
                }
                if groups.iter().collect::<HashSet<_>>().len() != groups.len() {
                    return Err(spec(format!("{path} lists a group twice")));
                }
                Ok(Self::Groups(groups))
            }
            _ => Err(spec(format!(
                "{path} must be all, none, group or a non-empty list of group names"
            ))),
        }
    }

    fn resolve(&self, own: &[String]) -> Self {
        let groups = match self {
            Self::Own => return Self::Groups(own.to_vec()),
            Self::Groups(groups) => groups,
            _ => return self.clone(),
        };
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        for group in groups {
            let candidates = if group == "group" {
                own
            } else {
                std::slice::from_ref(group)
            };
            for name in candidates {
                if seen.insert(name) {
                    names.push(name.clone());
                }
            }
        }
        Self::Groups(names)
    }
}

#[derive(Clone, PartialEq)]
enum Egress {
    None,
    Internet,
    Allow(Vec<String>),
}

impl Egress {
    fn parse(value: Value, path: &str) -> Result<Self> {
        if value.get("allow").is_some() {
            let fields = object(value, path, &["allow"])?;
            let items = match fields["allow"].as_array() {
                Some(items) if !items.is_empty() => items,
                _ => {
                    return Err(spec(format!(
                        "{path}.allow must be a non-empty list of host names"
                    )))
                }
            };
            let hosts = items
                .into_iter()
                .enumerate()
                .map(|(index, value)| {
                    super::host(value.as_str(), &format!("{path}.allow[{index}]"))
                })
                .collect::<Result<BTreeSet<_>>>()?;
            return Ok(Self::Allow(hosts.into_iter().collect()));
        }
        match value.as_str() {
            Some("none") => Ok(Self::None),
            Some("internet") => Ok(Self::Internet),
            _ => Err(spec(format!(
                "{path} must be none, internet or {{allow: [hosts]}}"
            ))),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Capture {
    Connections,
    Requests,
    Content,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, PartialEq, Serialize)]
struct Expose {
    port: u16,
    protocol: Protocol,
    to: Audience,
}

impl Expose {
    fn parse(value: Value, path: &str) -> Result<Self> {
        let mut fields = object(value, path, &["port", "protocol", "to"])?;
        let n = fields.shift_remove("port").ok_or_else(|| spec(format!("{path}: missing field `port`")))?;
        let port = positive_integer(n.as_number(), &format!("{path}.port"))?
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| spec(format!("{path}.port must be 1..65535")))?;
        let protocol = match fields.get("protocol").map_or(Some("tcp"), Value::as_str) {
            Some("tcp") => Protocol::Tcp,
            Some("udp") => Protocol::Udp,
            _ => return Err(spec(format!("{path}.protocol must be tcp or udp"))),
        };
        let to = match fields.shift_remove("to") {
            Some(value) => Audience::parse(value, &format!("{path}.to"))?,
            None => Audience::All,
        };
        if to == Audience::None {
            return Err(spec(format!(
                "{path}.to: none opens the port to nobody; remove the entry"
            )));
        }
        Ok(Self { port, protocol, to })
    }
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    #[serde(rename(deserialize = "port", serialize = "guestPort"))]
    guest_port: Value,
    #[serde(rename = "hostIP")]
    host_ip: Value,
    #[serde(rename = "hostPort")]
    host_port: Value,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    protocol: Option<Value>,
}

#[derive(Clone, Default)]
struct Policy {
    peers: Option<Audience>,
    expose: Option<Vec<Expose>>,
    egress: Option<Egress>,
    capture: Option<Capture>,
    down: Option<Number>,
    up: Option<Number>,
    ports: Option<Vec<Publish>>,
}

impl Policy {
    fn same_settings(&self, other: &Self) -> bool {
        let rate = |value: &Option<Number>| value.as_ref().and_then(Number::as_f64);
        self.peers == other.peers
            && self.expose == other.expose
            && self.egress == other.egress
            && self.capture == other.capture
            && rate(&self.down) == rate(&other.down)
            && rate(&self.up) == rate(&other.up)
            && self.ports == other.ports
    }

    fn parse(value: Value, path: &str, group: bool) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let mut fields = object(value, path, &["peers", "expose", "egress", "capture", "bandwidthMbps", "publish"])?;
        let peers = fields.shift_remove("peers")
            .map(|value| Audience::parse(value, &format!("{path}.peers")))
            .transpose()?;
        let expose = fields.shift_remove("expose")
            .map(|value| {
                let ports = match value {
                    Value::Array(ports) if !ports.is_empty() => ports,
                    _ => {
                        return Err(spec(format!(
                            "{path}.expose must be a non-empty list of {{port, protocol, to}}"
                        )))
                    }
                };
                ports
                    .into_iter()
                    .enumerate()
                    .map(|(index, port)| Expose::parse(port, &format!("{path}.expose[{index}]")))
                    .collect()
            })
            .transpose()?;
        let egress = fields.shift_remove("egress")
            .map(|value| Egress::parse(value, &format!("{path}.egress")))
            .transpose()?;
        let capture = fields.shift_remove("capture")
            .map(|value| match value.as_str() {
                Some("connections") => Ok(Capture::Connections),
                Some("requests") => Ok(Capture::Requests),
                Some("content") => Ok(Capture::Content),
                _ => Err(spec(format!(
                    "{path}.capture must be connections, requests or content"
                ))),
            })
            .transpose()?;
        let mut down = None;
        let mut up = None;
        if let Some(value) = fields.shift_remove("bandwidthMbps") {
            if !value.is_object() {
                return Err(spec(format!(
                    "{path}.bandwidthMbps is {{down, up}} in Mbps (for example {{down: 20}})"
                )));
            }
            let bandwidth = object(value, &format!("{path}.bandwidthMbps"), &["down", "up"])?;
            let rate = |key| bandwidth.get(key).map(|v| {
                fleet::checked_number(v.as_number(), &format!("{path}.bandwidthMbps.{key}"), 0.001, false).cloned()
            }).transpose();
            up = rate("up")?;
            down = rate("down")?;
        }
        let ports = fields.shift_remove("publish")
            .map(|value| {
                if !group {
                    return Err(spec(format!(
                        "{path}.publish belongs to one group (spec.network.groups.<name>.publish)"
                    )));
                }
                let Value::Array(ports) = value else {
                    return Err(spec(format!(
                        "{path}.publish must be a list of {{port, hostIP, hostPort}}"
                    )));
                };
                ports
                    .into_iter()
                    .enumerate()
                    .map(|(index, port)| decode(port, &format!("{path}.publish[{index}]")))
                    .collect()
            })
            .transpose()?;
        Ok(Self {
            peers,
            expose,
            egress,
            capture,
            down,
            up,
            ports,
        })
    }

    fn validate_audiences(
        &self,
        path: &str,
        check: impl Fn(&str, &str) -> Result<()>,
    ) -> Result<()> {
        let validate = |audience: &Audience, path: &str| {
            if let Audience::Groups(groups) = audience {
                for name in groups.iter().filter(|name| *name != "group") {
                    check(name, path)?;
                }
            }
            Ok(())
        };
        if let Some(peers) = &self.peers {
            validate(peers, &format!("{path}.peers"))?;
        }
        for (index, port) in self.expose.iter().flatten().enumerate() {
            validate(&port.to, &format!("{path}.expose[{index}].to"))?;
        }
        Ok(())
    }

    fn over(self, default: &Self) -> Self {
        Self {
            peers: self.peers.or_else(|| default.peers.clone()),
            expose: self.expose.or_else(|| default.expose.clone()),
            egress: self.egress.or_else(|| default.egress.clone()),
            capture: self.capture.or(default.capture),
            down: self.down.or_else(|| default.down.clone()),
            up: self.up.or_else(|| default.up.clone()),
            ports: self.ports,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct VmNetwork {
    internet: bool,
    capture: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_content: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bandwidth_mbps: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upload_mbps: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ports: Option<Vec<Publish>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    groups: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<Audience>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    expose: Vec<Expose>,
}

pub(super) fn lower<'a>(
    value: Value,
    vms: impl Iterator<Item = &'a str>,
    owners: &IndexMap<String, String>,
    homes: &IndexMap<String, Vec<String>>,
    agent_groups: &HashSet<String>,
    vm_groups: &IndexMap<String, Vec<String>>,
) -> Result<(Vec<VmNetwork>, bool)> {
    let value = if value.is_null() {
        empty_object()
    } else {
        value
    };
    if !value.is_object() {
        return Err(spec("spec.network must be an object {default, groups}"));
    }
    check_moved(
        &value,
        "spec.network",
        &[
            ("peerNetwork", "spec.network.default.peers (all | none)"),
            ("shared", "spec.storage.shared.scope (fleet | vm)"),
            ("messaging", "spec.permissions.default.message (all | none)"),
        ],
    )?;
    let mut fields = object(value, "spec.network", &["default", "groups"])?;
    let default = Policy::parse(fields.shift_remove("default").unwrap_or_default(), "spec.network.default", false)?;
    let Value::Object(groups) = fields.shift_remove("groups").unwrap_or_else(empty_object) else {
        return Err(spec("spec.network.groups must map group names to settings"));
    };
    let homed: HashSet<_> = homes.values().flatten().map(String::as_str).collect();
    let check_group = |name: &str, path: &str, setting: &str| {
        if !vm_groups.contains_key(name) {
            if !agent_groups.contains(name) {
                return Err(spec(format!(
                    "{path}: no agent group or VM group is named {name}"
                )));
            }
            if !homed.contains(name) {
                return Err(spec(format!("{path}: agent group {name} has no VM (vm: none), so it has no network {setting}")));
            }
        }
        Ok(())
    };
    let mut overrides = IndexMap::new();
    for (name, entry) in groups {
        let path = format!("spec.network.groups.{name}");
        check_group(&name, &path, "settings")?;
        overrides.insert(name, Policy::parse(entry, &path, true)?);
    }
    default.validate_audiences("spec.network.default", |name, path| {
        check_group(name, path, "address")
    })?;
    for (name, policy) in &overrides {
        policy.validate_audiences(&format!("spec.network.groups.{name}"), |name, path| {
            check_group(name, path, "address")
        })?;
    }

    let mut networks = Vec::new();
    for id in vms {
        let owner = owners.get(id);
        let groups = homes.get(id).map(Vec::as_slice).unwrap_or(&[]);
        let chosen = if let Some(name) = owner.filter(|name| overrides.contains_key(*name)) {
            Some((name, &overrides[name]))
        } else {
            let candidates: Vec<_> = groups
                .iter()
                .filter_map(|name| overrides.get(name).map(|value| (name, value)))
                .collect();
            if let Some(&(name, policy)) = candidates.first() {
                if candidates
                    .iter()
                    .any(|(_, other)| !other.same_settings(policy))
                {
                    let conflicts: Vec<_> =
                        candidates.iter().map(|(name, _)| name.as_str()).collect();
                    return Err(spec(format!("VM {id} hosts agent groups {} with different spec.network.groups settings; give them the same settings or a VM group of their own", conflicts.join(", "))));
                }
                Some((name, policy))
            } else {
                None
            }
        };
        let label = || {
            chosen.map_or_else(
                || "spec.network.default".to_owned(),
                |(name, _)| format!("spec.network.groups.{name}"),
            )
        };
        let settings = chosen
            .map(|(_, policy)| policy.clone())
            .unwrap_or_default()
            .over(&default);
        let egress = settings.egress.unwrap_or(Egress::None);
        let is_allow = matches!(egress, Egress::Allow(_));
        let capture = settings.capture.unwrap_or(if is_allow {
            Capture::Requests
        } else {
            Capture::Connections
        });
        let internet = egress != Egress::None;
        if capture != Capture::Connections && !internet {
            let mode = if capture == Capture::Content {
                "content"
            } else {
                "requests"
            };
            return Err(spec(format!(
                "{}: capture: {mode} needs egress (internet or an allowlist)",
                label()
            )));
        }
        if is_allow && capture == Capture::Connections {
            return Err(spec(format!("{}: egress {{allow}} goes through the egress proxy; capture is requests or content", label())));
        }
        let tags: Vec<_> = owner
            .into_iter()
            .chain(groups.iter().filter(|name| Some(*name) != owner))
            .cloned()
            .collect();
        let peers = settings.peers.unwrap_or_default().resolve(&tags);
        let mut expose = settings.expose.unwrap_or_default();
        for port in &mut expose {
            port.to = port.to.resolve(&tags);
        }
        networks.push(VmNetwork {
            internet,
            capture: if capture == Capture::Connections {
                "connections"
            } else {
                "proxy"
            },
            capture_content: (capture == Capture::Content).then_some(true),
            allow: if let Egress::Allow(hosts) = egress {
                Some(hosts)
            } else {
                None
            },
            bandwidth_mbps: settings.down,
            upload_mbps: settings.up,
            ports: settings.ports,
            groups: Some(tags),
            peers: Some(peers),
            expose,
        });
    }
    let uniform = |audience| {
        !networks.is_empty()
            && networks
                .iter()
                .all(|net| net.expose.is_empty() && net.peers.as_ref() == Some(&audience))
    };
    let peers_off = uniform(Audience::None);
    if peers_off || uniform(Audience::All) {
        for net in &mut networks {
            net.groups = None;
            net.peers = None;
        }
    }
    Ok((networks, peers_off))
}
