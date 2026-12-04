//! Records common to new and previously stored fleet documents.
use super::{canonical_uuid, ident, checked_number, id_text, DEFAULT_LIFETIME_SECONDS, MANUAL_LIFETIME_CONFLICT};
use crate::errors::{spec, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    name: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    profile: String,
}

fn decode<T: DeserializeOwned>(value: &Value, path: &str) -> Result<T> {
    if !value.is_object() {
        return Err(spec(format!("{path} must be an object")));
    }
    T::deserialize(value).map_err(|error| spec(format!("{path}: {error}")))
}

/// The allowed fields of a wire object. Callers consume them into their domain records.
pub(crate) fn object(value: Value, path: &str, keys: &'static [&'static str]) -> Result<Map<String, Value>> {
    let Value::Object(fields) = value else { return Err(spec(format!("{path} must be an object"))) };
    if let Some(key) = fields.keys().find(|key| !keys.contains(&key.as_str())) {
        let error: serde_json::Error = serde::de::Error::unknown_field(key, keys);
        return Err(spec(format!("{path}: {error}")));
    }
    Ok(fields)
}

pub(super) fn metadata(value: Value) -> Result<Value> {
    if !value.is_object() {
        return Err(spec("metadata must be an object"));
    }
    if let Some(labels) = value.get("labels") {
        if !labels.as_object().is_some_and(|l| l.values().all(Value::is_string)) {
            return Err(spec("metadata.labels must map strings to strings"));
        }
    }
    let Metadata { name, labels } = serde_json::from_value(value).map_err(|error| spec(format!("metadata: {error}")))?;
    // Control-plane fleet names can be canonical UUIDs. Local names use the ID pattern.
    if canonical_uuid(&name).is_none() {
        id_text(Some(&name), "metadata.name")?;
    }
    let labels = labels.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
    Ok(Map::from_iter([("name".into(), Value::String(name)), ("labels".into(), Value::Object(labels))]).into())
}

pub(super) fn model(value: &Value) -> Result<String> {
    let Profile { profile } = decode(value, "model")?;
    id_text(Some(&profile), "model name")?;
    Ok(profile)
}

/// `spec.lifetime`, normalized: finite (`seconds`, the default 3600) or manual, its finish
/// strategy, and its shutdown warnings without repeats, longest first.
pub(super) fn lifetime(value: Option<Value>) -> Result<Value> {
    let mut fields = match value {
        Some(value) => object(value, "lifetime", &["mode", "seconds", "finish", "warnings"])?,
        None => return Ok(json!({"seconds": DEFAULT_LIFETIME_SECONDS, "finish": "cold", "warnings": []})),
    };
    let mut out = Map::new();
    match fields.get("mode").map(Value::as_str) {
        Some(Some("manual")) => {
            if super::manual_lifetime_conflict(fields.contains_key("seconds"), fields.get("warnings")) {
                return Err(spec(MANUAL_LIFETIME_CONFLICT));
            }
            out.insert("mode".into(), "manual".into());
        }
        mode @ (Some(Some("finite")) | None) => {
            if mode.is_some() {
                out.insert("mode".into(), "finite".into());
            }
            let seconds = fields.shift_remove("seconds").ok_or_else(|| spec("finite lifetime requires seconds"))?;
            checked_number(seconds.as_number(), "lifetime.seconds", 1.0, false)?;
            out.insert("seconds".into(), seconds);
        }
        _ => return Err(spec("lifetime.mode must be finite or manual")),
    };
    let invalid_finish = || spec("invalid finish strategy or warnings");
    let finish = match fields.get("finish").map(Value::as_str) {
        None | Some(Some("cold")) => "cold",
        Some(Some("hot")) => "hot",
        Some(_) => return Err(invalid_finish()),
    };
    let mut warnings = match fields.shift_remove("warnings") {
        None => Vec::new(),
        Some(Value::Array(warnings)) => warnings,
        Some(_) => return Err(invalid_finish()),
    };
    for warning in &warnings {
        checked_number(warning.as_number(), "warning seconds before end", 0.0, false)?;
    }
    // A stable sort keeps the first spelling of each number, including signed zero.
    warnings.sort_by(|a, b| b.as_f64().partial_cmp(&a.as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    warnings.dedup_by(|a, b| a.as_f64() == b.as_f64());
    out.insert("finish".into(), finish.into());
    out.insert("warnings".into(), Value::Array(warnings));
    Ok(Value::Object(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tools {
    #[serde(default = "enabled", deserialize_with = "tool_switch")]
    publish: bool,
}

fn enabled() -> bool {
    true
}

fn tool_switch<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<bool, D::Error> {
    bool::deserialize(de).map_err(|_| serde::de::Error::custom("publish must be true or false"))
}

/// Whether the fleet allows publishing.
pub(crate) fn publish_enabled(value: &Value, path: &str) -> Result<bool> {
    if !value.is_object() {
        return Err(spec(format!("{path} must be an object, e.g. {{publish: false}}")));
    }
    let switches: Tools = decode(value, path).map_err(|error| {
        if error.message.ends_with("publish must be true or false") {
            spec(format!("{path}.publish must be true or false"))
        } else {
            error
        }
    })?;
    Ok(switches.publish)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum FleetApiInput {
    Enabled(bool),
    Scopes(Vec<String>),
}

const FLEET_API_DEFAULT_SCOPES: [&str; 3] = ["events", "messages", "status"];
const FLEET_API_SCOPES: [&str; 4] = ["events", "messages", "status", "lifecycle"];

const SLEEP_MODES: [&str; 3] = ["off", "idle", "manual"];
pub const DEFAULT_SLEEP_AFTER_S: u64 = 300;
pub const MIN_SLEEP_AFTER_S: u64 = 15;
pub const MAX_SLEEP_AFTER_S: u64 = 86_400;
pub const DEFAULT_SLEEP_CPU_THRESHOLD_PCT: f64 = 2.0;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum SleepAfterInput {
    Seconds(u64),
    Text(String),
}

/// Raw `sleep` policy block accepted on `spec.sleep`, `spec.vms[].sleep`, and inline VM shapes.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SleepInput {
    #[serde(default = "default_sleep_mode")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<SleepAfterInput>,
    #[serde(default, rename = "afterSeconds", skip_serializing_if = "Option::is_none")]
    pub after_seconds: Option<u64>,
    #[serde(default, rename = "cpuThresholdPct", skip_serializing_if = "Option::is_none")]
    pub cpu_threshold_pct: Option<f64>,
}

fn default_sleep_mode() -> String {
    "idle".to_owned()
}

/// Normalized per-VM sleep policy stored in the internal spec.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SleepPolicy {
    pub mode: String,
    #[serde(rename = "afterSeconds")]
    pub after_seconds: u64,
    #[serde(rename = "cpuThresholdPct")]
    pub cpu_threshold_pct: f64,
}

fn parse_duration_s(text: &str, path: &str) -> Result<u64> {
    let s = text.trim();
    if s.is_empty() {
        return Err(spec(format!("{path} must be a duration like 60s, 5m, 1h, or integer seconds")));
    }
    let (digits, mult) = if let Some(d) = s.strip_suffix('s') {
        (d, 1u64)
    } else if let Some(d) = s.strip_suffix('m') {
        (d, 60u64)
    } else if let Some(d) = s.strip_suffix('h') {
        (d, 3600u64)
    } else {
        (s, 1u64)
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| spec(format!("{path} must be a duration like 60s, 5m, 1h, or integer seconds")))?;
    n.checked_mul(mult)
        .ok_or_else(|| spec(format!("{path} duration is too large")))
}

impl SleepInput {
    pub(crate) fn normalize(self, path: &str) -> Result<Option<SleepPolicy>> {
        if !SLEEP_MODES.contains(&self.mode.as_str()) {
            return Err(spec(format!("{path}.mode must be off, idle, or manual")));
        }
        if self.after.is_some() && self.after_seconds.is_some() {
            return Err(spec(format!("{path}: set either after or afterSeconds, not both")));
        }
        let after_seconds = match (self.after, self.after_seconds) {
            (Some(SleepAfterInput::Seconds(s)), None) | (None, Some(s)) => s,
            (Some(SleepAfterInput::Text(t)), None) => parse_duration_s(&t, &format!("{path}.after"))?,
            (None, None) => DEFAULT_SLEEP_AFTER_S,
            (Some(_), Some(_)) => unreachable!(),
        };
        if !(MIN_SLEEP_AFTER_S..=MAX_SLEEP_AFTER_S).contains(&after_seconds) {
            return Err(spec(format!(
                "{path}.after must be between {MIN_SLEEP_AFTER_S}s and {MAX_SLEEP_AFTER_S}s"
            )));
        }
        let cpu_threshold_pct = self.cpu_threshold_pct.unwrap_or(DEFAULT_SLEEP_CPU_THRESHOLD_PCT);
        if !cpu_threshold_pct.is_finite() || !(0.1..=50.0).contains(&cpu_threshold_pct) {
            return Err(spec(format!("{path}.cpuThresholdPct must be between 0.1 and 50")));
        }
        if self.mode == "off" {
            return Ok(None);
        }
        Ok(Some(SleepPolicy {
            mode: self.mode,
            after_seconds,
            cpu_threshold_pct,
        }))
    }
}

pub(crate) fn decode_sleep(raw: impl serde::Serialize, path: &str) -> Result<Option<SleepPolicy>> {
    let encoded = serde_json::to_vec(&raw).map_err(|err| spec(format!("{path}: {err}")))?;
    if encoded == b"null" {
        return Ok(None);
    }
    let mut de = serde_json::Deserializer::from_slice(&encoded);
    let input: SleepInput = serde_path_to_error::deserialize(&mut de).map_err(|err| {
        let field = err.path();
        if field.iter().len() == 0 {
            spec(format!("{path}: {}", err.inner()))
        } else {
            spec(format!("{path}.{field}: {}", err.inner()))
        }
    })?;
    input.normalize(path)
}

pub const MAX_INGRESS: usize = 16;
const INGRESS_AUTHS: [&str; 3] = ["org", "link", "public"];

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IngressEntry {
    pub name: String,
    pub vm: String,
    pub port: u16,
    #[serde(default = "default_ingress_auth")]
    pub auth: String,
}

fn default_ingress_auth() -> String {
    "org".to_owned()
}

pub fn validate_ingress(
    entries: Vec<IngressEntry>,
    vm_ids: &std::collections::HashSet<String>,
    path: &str,
) -> Result<Vec<IngressEntry>> {
    if entries.len() > MAX_INGRESS {
        return Err(spec(format!("{path}: a fleet has at most {MAX_INGRESS} ingress entries")));
    }
    let mut seen = std::collections::HashSet::new();
    for (idx, entry) in entries.iter().enumerate() {
        let p = format!("{path}[{idx}]");
        let name = entry.name.as_str();
        let valid_name = !name.is_empty()
            && name.len() <= 63
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !name.starts_with('-')
            && !name.ends_with('-');
        if !valid_name {
            return Err(spec(format!("{p}.name must be 1..63 lowercase letters, digits, or hyphens (no leading/trailing hyphen)")));
        }
        if !seen.insert(name.to_owned()) {
            return Err(spec(format!("{path}: duplicate ingress name {name}")));
        }
        if !vm_ids.contains(&entry.vm) {
            return Err(spec(format!("{p}.vm: no VM in this fleet has id {}", entry.vm)));
        }
        if entry.port == 0 {
            return Err(spec(format!("{p}.port must be 1..65535")));
        }
        if !INGRESS_AUTHS.contains(&entry.auth.as_str()) {
            return Err(spec(format!("{p}.auth must be org, link, or public")));
        }
    }
    Ok(entries)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VmShape {
    pub(crate) image: String,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(super) vcpu: Option<Number>,
    #[serde(default, rename = "cpuQuota", deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    cpu_quota: Option<Number>,
    #[serde(default, rename = "cpuLimit", deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    cpu_limit: Option<Number>,
    #[serde(rename = "memoryMiB")]
    memory_mib: Number,
    #[serde(default, rename = "memoryLimitMiB", deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(super) memory_limit_mib: Option<Number>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    startup: Option<Value>,
    #[serde(default, rename = "fleetApi", deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(super) fleet_api: Option<FleetApiInput>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub(super) sleep: Option<SleepInput>,
}

pub(crate) fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(de: D) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

/// A VM's id and shape (its `network` aside).
pub(super) fn vm(value: &Value) -> Result<(String, VmShape)> {
    let Value::Object(mut fields) = value.clone() else { return Err(spec("VM must be an object")) };
    let id = fields.shift_remove("id").ok_or_else(|| spec("VM: missing field `id`"))?;
    let id = ident(&id, "VM id")?.to_string();
    fields.shift_remove("network");
    let shape = VmShape::decode(Value::Object(fields), &format!("VM {id}"))?;
    Ok((id, shape))
}

impl VmShape {
    pub(crate) fn decode(value: Value, path: &str) -> Result<Self> {
        if !value.is_object() {
            return Err(spec(format!("{path} must be an object")));
        }
        serde_path_to_error::deserialize(value).map_err(|error| {
            let field = error.path();
            let detail = error.inner();
            if field.iter().len() == 0 {
                spec(format!("{path}: {detail}"))
            } else {
                spec(format!("{path}.{field}: {detail}"))
            }
        })
    }

    /// Apply VM shape rules, filling in `vcpu` and dropping a memory limit equal to
    /// the guarantee.
    pub(super) fn normalize(&mut self, name: &str, bounds: bool) -> Result<()> {
        let (quota, limit) = (self.cpu_quota.as_ref(), self.cpu_limit.as_ref());
        for (label, value) in [("VM cpuQuota", quota), ("VM cpuLimit", limit)] {
            if value.is_some() {
                checked_number(value, label, 0.01, false)?;
            }
        }
        let vcpu = self.vcpu.get_or_insert_with(|| {
            let n = limit.or(quota).and_then(Number::as_f64).unwrap_or(1.0).ceil() as i64;
            n.max(1).into()
        });
        if vcpu.as_f64().is_some_and(|v| v.fract() != 0.0) {
            return Err(spec("VM vcpu is the guest's whole vCPU count; for a fractional CPU reservation set cpuQuota (e.g. 0.25) and omit vcpu (or set vcpu: 1), optionally cpuLimit to allow bursting"));
        }
        checked_number(Some(vcpu), "VM vcpu", 1.0, true)?;
        let f = |v: &Number| v.as_f64().unwrap_or_default();
        if quota.is_some_and(|q| f(q) > f(vcpu)) {
            return Err(spec("VM cpuQuota cannot exceed its guest vCPU count (vcpu)"));
        }
        if let Some(limit) = limit {
            if f(limit) > f(vcpu) {
                return Err(spec("VM cpuLimit cannot exceed its guest vCPU count (vcpu)"));
            }
            if f(limit) < f(quota.unwrap_or(vcpu)) {
                return Err(spec("VM cpuLimit cannot be below its cpuQuota reservation"));
            }
        }
        let guarantee = &self.memory_mib;
        checked_number(Some(guarantee), "VM memoryMiB", crate::limit_registry::default("min_vm_memory_mib") as f64, true)?;
        if let Some(ceiling) = &self.memory_limit_mib {
            checked_number(Some(ceiling), "VM memoryLimitMiB", 1.0, true)?;
            if f(ceiling) < f(guarantee) {
                return Err(spec(format!("VM {name}: memoryLimitMiB cannot be below its memoryMiB guarantee")));
            }
            if f(ceiling) == f(guarantee) {
                self.memory_limit_mib = None;
            } else if bounds {
                if let Some(problem) = super::shape::memory_bounds(guarantee, ceiling) {
                    return Err(spec(format!("VM {name}: {problem}")));
                }
            }
        }
        if let Some(startup) = &self.startup {
            super::asset(startup, &format!("VM {name}.startup"))?;
        }
        if let Some(api) = self.fleet_api.take() {
            match api {
                FleetApiInput::Enabled(false) => {}
                FleetApiInput::Enabled(true) => {
                    self.fleet_api = Some(FleetApiInput::Scopes(
                        FLEET_API_DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
                    ));
                }
                FleetApiInput::Scopes(scopes) => {
                    if scopes.is_empty() {
                        return Err(spec(format!(
                            "VM {name}.fleetApi must be true, false, or a non-empty list of scopes (events, messages, status, lifecycle)"
                        )));
                    }
                    let mut out = std::collections::BTreeSet::new();
                    for scope in scopes {
                        if !FLEET_API_SCOPES.contains(&scope.as_str()) {
                            return Err(spec(format!(
                                "VM {name}.fleetApi: unknown scope {scope:?}; allowed: events, messages, status, lifecycle"
                            )));
                        }
                        out.insert(scope);
                    }
                    self.fleet_api = Some(FleetApiInput::Scopes(out.into_iter().collect()));
                }
            }
        }
        if let Some(sleep) = self.sleep.take() {
            if let Some(policy) = sleep.normalize(&format!("VM {name}.sleep"))? {
                self.sleep = Some(SleepInput {
                    mode: policy.mode,
                    after: None,
                    after_seconds: Some(policy.after_seconds),
                    cpu_threshold_pct: Some(policy.cpu_threshold_pct),
                });
            }
        }
        Ok(())
    }
}
