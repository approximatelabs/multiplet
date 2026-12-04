//! Checks of a submitted fleet document against a node's published limits.
//!
//! This is the "no-spend" check a control plane runs behind `/validate` and
//! before create. It covers only shape and limits, reporting every problem
//! rather than the first: `fleet.normalize` is the full grammar, and the node
//! runs it on create. `limits` are the node's published values (`max_vm_cpu`,
//! `max_vm_memory_mib`, `max_agents_per_fleet`, `max_lifetime_s`,
//! `max_fleet_disk_mib`, `max_fleet_inodes`, `max_published_ports`,
//! `max_endpoint_admission`); an absent limit is not checked.
//!
//! The limits themselves (names, defaults, hard maxima, who may set them) are the rows of
//! `limit_registry.LIMITS`, re-exported here with `resolve`: a number is written there
//! once and read from there.
//!
//! A submitted document has no `metadata.name`: the caller names a fleet
//! separately (`display_name`) and its fleet_id names it on the node.
use crate::errors::{quoted_list, Result};
use crate::bounds::thousands;
use crate::fleet::shape::sum;
use crate::units::count;
use serde_json::{json, Number, Value};

pub const MIB: i64 = 1048576;

/// Disk-quota configuration names and the corresponding fields in published node limits.
pub fn disk_published() -> Vec<(&'static str, &'static str)> {
    multiplet_config::KEYS.iter().filter(|k| k.limit.is_some()).filter_map(|k| {
        Some((k.legacy.first()?.0.strip_prefix("diskQuota.")?, k.name.strip_prefix("limits.")?))
    }).collect()
}

/// Whether a document asks for `lifetime: {mode: manual}` (no fixed end).
pub fn manual_lifetime(doc: &Value) -> bool {
    doc.pointer("/spec/lifetime/mode").and_then(Value::as_str) == Some("manual")
}

/// What the org totals count (`limit_registry::org_totals`), as messages name it.
pub const TOTAL_NAMES: [(&str, &str); 5] = [
    ("cpu", "reserved CPU cores"),
    ("memory_mib", "MiB of memory"),
    ("vms", "VMs"),
    ("agents", "agents"),
    ("fleets", "fleets"),
];

fn total_name(part: &str) -> &str {
    TOTAL_NAMES.iter().find(|(p, _)| *p == part).map_or(part, |(_, name)| name)
}

fn exceeds(a: &Number, b: &Number) -> bool {
    a.as_f64().zip(b.as_f64()).is_some_and(|(a, b)| a > b)
}

/// The VM quantities that contribute to a fleet's totals.
struct VmSize<'a> {
    vcpu: Number,
    memory: &'a Number,
    ceiling: std::result::Result<Option<&'a Number>, &'static str>,
}

impl<'a> VmSize<'a> {
    fn read(vm: &'a Value) -> std::result::Result<Self, &'static str> {
        let memory = vm["memoryMiB"].as_number().ok_or("each VM needs a numeric memoryMiB")?;
        if vm.get("cpu").is_some() {
            return Err("VM cpu is not a supported field; use vcpu");
        }
        let vcpu = match vm.get("vcpu").filter(|v| !v.is_null()) {
            Some(v) => v.as_number().cloned().ok_or("VM vcpu must be a number")?,
            None => crate::units::default_vcpu(vm).ok_or("VM cpuLimit and cpuQuota must be numbers")?.into(),
        };
        if vm.get("cpuQuota").is_some_and(|q| !q.is_number()) {
            return Err("VM cpuQuota must be a number");
        }
        let ceiling = vm.get("memoryLimitMiB").filter(|v| !v.is_null())
            .map(|v| v.as_number().ok_or("VM memoryLimitMiB must be a number")).transpose();
        Ok(Self { vcpu, memory, ceiling })
    }

    fn problems(&self, max_cpu: Option<&Number>, max_mem: Option<&Number>) -> Vec<String> {
        let mut errors = Vec::new();
        let Self { vcpu, memory, ceiling } = self;
        match *ceiling {
            Err(problem) => errors.push(problem.into()),
            Ok(Some(n)) if exceeds(memory, n) => errors.push("VM memoryLimitMiB cannot be below its memoryMiB guarantee".into()),
            Ok(Some(n)) => {
                if let Some(max) = max_mem.filter(|max| exceeds(n, max)) {
                    errors.push(format!("VM memoryLimitMiB {n} exceeds the limit {max}"));
                } else if let Some(problem) = crate::fleet::shape::memory_bounds(memory, n) {
                    errors.push(problem);
                }
            }
            Ok(None) => {}
        }
        if let Some(max) = max_cpu.filter(|max| exceeds(vcpu, max)) {
            errors.push(format!("VM vcpu {vcpu} exceeds the limit {max}"));
        }
        if let Some(max) = max_mem.filter(|max| exceeds(memory, max)) {
            errors.push(format!("VM memoryMiB {memory} exceeds the limit {max}"));
        }
        errors
    }
}

/// The guest CPU count and every sizing problem against the node's advertised limits.
pub fn vm_errors(vm: &Value, limits: &Value) -> (Option<Value>, Vec<String>) {
    match VmSize::read(vm) {
        Ok(size) => {
            let problems = size.problems(limits["max_vm_cpu"].as_number(), limits["max_vm_memory_mib"].as_number());
            (Some(size.vcpu.into()), problems)
        }
        Err(problem) => (None, vec![problem.into()]),
    }
}

/// `(errors, summary)` of a submitted document against a node's published `limits`, every
/// problem rather than the first.
pub fn check(doc: &Value, limits: &Value, lifetime_s: &Value) -> Result<(Vec<String>, Value)> {
    let empty_summary = || json!({"agents": 0, "vms": 0, "cpu": 0, "memory_mib": 0, "standard_units": 0.0});
    if !doc.is_object() {
        return Ok((vec![format!("spec must be an object (a {} manifest)", crate::fleet::V1)], empty_summary()));
    }
    let doc = if doc.get("apiVersion") == Some(&json!(crate::fleet::V1)) {
        // A fleet/v1 document is checked in the internal form it lowers to.
        match crate::v1::lower(doc) {
            Ok((lowered, _)) => lowered,
            Err(error) if error.is_validation() => return Ok((vec![error.message], empty_summary())),
            Err(error) => return Err(error),
        }
    } else {
        crate::upgrade::upgrade(doc.clone())
    };
    let mut errors = Vec::new();
    if doc.get("apiVersion") != Some(&json!(crate::fleet::VERSION)) || doc.get("kind") != Some(&json!("Fleet")) {
        errors.push(format!("expected apiVersion: {} and kind: Fleet", crate::fleet::V1));
    }
    match doc.get("metadata") {
        Some(m) if !m.is_object() => errors.push("metadata must be an object".into()),
        Some(m) if m.get("name").is_some() => errors.push("metadata.name is not allowed; use display_name".into()),
        _ => {}
    }
    let Some(body) = doc.get("spec").filter(|b| b.is_object()) else {
        errors.push("spec.spec must be an object".into());
        return Ok((errors, empty_summary()));
    };
    let list = |key: &str| body.get(key).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let (max_cpu, max_mem) = (limits["max_vm_cpu"].as_number(), limits["max_vm_memory_mib"].as_number());
    let mut vm_problems = Vec::new();
    let (mut n_vms, mut cpu, mut memory, mut ports) = (0u64, Vec::new(), Vec::new(), 0u64);
    let port_limit = limits["max_published_ports"].as_u64();
    let mut include_vm = |vm: &Value, count: u64| {
        if port_limit.is_some() {
            if let Some(published) = vm.pointer("/network/ports").and_then(Value::as_array) {
                ports = ports.saturating_add((published.len() as u64).saturating_mul(count));
            }
        }
        match VmSize::read(vm) {
            Err(problem) => vm_problems.push(problem.into()),
            Ok(size) => {
                vm_problems.extend(size.problems(max_cpu, max_mem));
                n_vms += count;
                cpu.push(scale(&size.vcpu, count));
                memory.push(scale(size.memory, count));
            }
        }
    };
    if body.get("vms").is_some_and(|v| !v.is_array()) {
        errors.push("spec.vms must be an array".into());
    }
    for vm in list("vms") {
        include_vm(vm, 1);
    }
    for group in list("vmGroups") {
        match (group.get("count").and_then(count), group.get("template").filter(|t| t.is_object())) {
            (Some(n), Some(template)) => include_vm(template, n),
            _ => errors.push("each vmGroup needs a positive integer count and a template".into()),
        }
    }
    let mut agents = 0;
    match body.get("agents") {
        None => {}
        Some(Value::Array(items)) => agents += items.len() as u64,
        Some(_) => errors.push("spec.agents must be an array".into()),
    }
    for group in list("agentGroups") {
        match group.get("count").and_then(count) {
            Some(n) => agents += n,
            None => errors.push("each agentGroup needs a positive integer count".into()),
        }
    }
    errors.extend(vm_problems);
    let cpu = sum(cpu);
    let memory = sum(memory);
    if let Some(block) = body.get("coordination") {
        errors.push(crate::upgrade::moved_message(block));
    }
    let network = body.get("network").unwrap_or(&Value::Null);
    errors.extend(network_errors(network));
    errors.extend(app_config_errors(&body["apps"], network["messaging"] != false));
    let mut summary = json!({
        "agents": agents, "vms": n_vms, "cpu": cpu, "memory_mib": memory,
        "standard_units": crate::units::standard_units(body)
    });
    if agents < 1 {
        errors.push("a fleet needs at least one agent".into());
    }
    if let Some(max) = limits["max_agents_per_fleet"].as_number().filter(|m| exceeds(&agents.into(), m)) {
        errors.push(format!("{agents} agents exceeds the limit {max}"));
    }
    errors.extend(disk_quota_errors(body.get("diskQuota").unwrap_or(&Value::Null), limits));
    errors.extend(endpoint_errors(&body["endpoints"], limits["max_endpoint_admission"].as_number()));
    errors.extend(published_port_errors(ports, port_limit));
    let life = &body["lifetime"];
    if manual_lifetime(&doc) {
        if crate::fleet::manual_lifetime_conflict(life.get("seconds").is_some(), life.get("warnings")) {
            errors.push(crate::fleet::MANUAL_LIFETIME_CONFLICT.into());
        }
        if !lifetime_s.is_null() {
            errors.push("manual lifetime forbids lifetime_s".into());
        }
        summary["lifetime_mode"] = "manual".into();
        summary["lifetime_s"] = Value::Null;
    }
    if !lifetime_s.is_null() {
        summary["lifetime_s"] = lifetime_s.clone();
        if let Some(max) = limits["max_lifetime_s"].as_number().filter(|m| lifetime_s.as_number().is_some_and(|n| exceeds(n, m))) {
            errors.push(format!("lifetime {lifetime_s} s exceeds the limit {max} s"));
        }
    }
    // Deduplicate while keeping order: a 4096-VM group should not yield 4096 lines.
    let mut seen = std::collections::HashSet::new();
    errors.retain(|e| seen.insert(e.clone()));
    Ok((errors, summary))
}

fn scale(value: &Number, by: u64) -> Option<Number> {
    match value.as_i64() {
        Some(n) => Some((n * by as i64).into()),
        None => Number::from_f64(value.as_f64().unwrap_or(0.0) * by as f64),
    }
}

/// `spec.diskQuota` (fleet/v1 `storage.quota`) against the node's `max_fleet_disk_mib` and
/// `max_fleet_inodes`; its shape is `normalize`'s.
fn disk_quota_errors(block: &Value, limits: &Value) -> Vec<String> {
    [("diskMiB", "max_fleet_disk_mib"), ("inodes", "max_fleet_inodes")].into_iter().filter_map(|(key, limit)| {
        let (value, top) = (block[key].as_number()?, limits[limit].as_number()?);
        exceeds(value, top).then(|| format!("storage.quota.{key} {value} exceeds the limit {top}"))
    }).collect()
}

/// The fleet's own model endpoints (`spec.endpoints`) against the node's
/// `max_endpoint_admission`: a node never lowers what a fleet asked for, it refuses.
fn endpoint_errors(endpoints: &Value, top: Option<&Number>) -> Vec<String> {
    let (Some(top), Some(endpoints)) = (top, endpoints.as_object()) else {
        return vec![];
    };
    let mut sorted: Vec<_> = endpoints.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted
        .into_iter()
        .filter_map(|(_, ep)| {
            let admission = ep["admission"].as_number().filter(|a| exceeds(a, top))?;
            let url = ep.get("url").map_or("None".into(), |u| u.as_str().map_or_else(|| u.to_string(), String::from));
            Some(format!("model endpoint {url}: admission {admission} exceeds the limit {top} here (max_endpoint_admission); ask for at most that, or leave admission out"))
        })
        .collect()
}

/// The dataset versions copied into a fleet (`copies`: `(label, bytes, files)`, each
/// writable volume's seed) against its disk quota: XFS charges a reflink copy in full to
/// the fleet's project, so a seed larger than the quota fills it before an agent writes a
/// byte. The quota is the fleet's `diskQuota` or, with a node's published `limits`, that
/// node's default; with neither nothing is checked here (the node checks again before it
/// copies).
pub fn seed_quota_errors(body: &Value, limits: &Value, copies: &[(String, u64, u64)]) -> Vec<String> {
    if copies.is_empty() || !body.is_object() {
        return vec![];
    }
    let integer = |key: &str| {
        let value = limits.get(key)?;
        value.as_i64().or_else(|| value.as_u64().map(|_| 0))
    };
    let published = (|| Some([
        (integer("default_fleet_disk_mib")?, integer("default_vm_disk_mib")?, integer("max_fleet_disk_mib")?),
        (integer("default_fleet_inodes")?, integer("default_vm_inodes")?, integer("max_fleet_inodes")?),
    ]))();
    let vms = body["vms"].as_array().map_or(0, Vec::len) as i64;
    let quota = |key: &str, defaults: Option<(i64, i64, i64)>| {
        body["diskQuota"].get(key).map(|v| v.as_i64().unwrap_or(0))
            .or_else(|| defaults.map(|(fleet, per_vm, max)| max.min(fleet + per_vm * vms)))
    };
    let size: u64 = copies.iter().map(|c| c.1).sum();
    let files: u64 = copies.iter().map(|c| c.2).sum();
    let what = if copies.len() == 1 {
        format!("{}: the dataset ({} bytes, {} files) does", copies[0].0, thousands(size), thousands(files))
    } else {
        let each: Vec<_> = copies.iter().map(|c| format!("{} {} bytes", c.0, thousands(c.1))).collect();
        format!("storage: the dataset seeds copied into this fleet ({}; {} bytes, {} files) do", each.join(", "), thousands(size), thousands(files))
    };
    let advice = "or mount the dataset read-only in a volume of its own (a read-only volume is not copied)";
    let mut errors = Vec::new();
    if let Some(disk) = quota("diskMiB", published.map(|[disk, _]| disk)).filter(|n| size as i64 > n * MIB) {
        errors.push(format!("{what} not fit the fleet's disk quota of {} MiB ({} bytes): raise storage.quota.diskMiB, {advice}", thousands(disk), thousands(disk * MIB)));
    }
    if let Some(inodes) = quota("inodes", published.map(|[_, inodes]| inodes)).filter(|n| files as i64 > *n) {
        errors.push(format!("{what} not fit the fleet's quota of {} inodes: raise storage.quota.inodes, {advice}", thousands(inodes)));
    }
    errors
}

/// Published ports against the node's `max_published_ports` (per fleet; 0 on a node with
/// no publish addresses). Which addresses and host ports the node allows is its own check
/// at create and validate: a node does not publish its addresses.
fn published_port_errors(given: u64, top: Option<u64>) -> Vec<String> {
    let Some(top) = top else { return vec![] };
    if given == 0 || given <= top {
        vec![]
    } else if top == 0 {
        vec!["this node does not publish ports (no publish addresses are configured)".into()]
    } else {
        vec![format!("{given} published ports exceeds the limit {top}")]
    }
}

/// Shape of the optional `spec.network` switches (best-of-N). All optional; the defaults
/// (peerNetwork true, messaging true) are a coordinating fleet.
fn network_errors(block: &Value) -> Vec<String> {
    if block.is_null() {
        return vec![];
    }
    let Some(fields) = block.as_object() else { return vec!["spec.network must be an object".into()] };
    let mut errors = Vec::new();
    let mut unknown: Vec<_> = fields.keys().filter(|k| !matches!(k.as_str(), "peerNetwork" | "messaging")).collect();
    unknown.sort();
    if !unknown.is_empty() {
        errors.push(format!("spec.network: unknown fields {}", quoted_list(unknown)));
    }
    for key in ["messaging", "peerNetwork"] {
        if fields.get(key).is_some_and(|v| !v.is_boolean()) {
            errors.push(format!("spec.network.{key} must be true or false"));
        }
    }
    errors
}

/// Shape of `spec.apps.<name>.config`; the session app's is checked in full (fold
/// thresholds, channels). Inline app source is `normalize`'s.
fn app_config_errors(apps: &Value, messaging: bool) -> Vec<String> {
    let mut errors = Vec::new();
    for (name, app) in apps.as_object().into_iter().flatten() {
        let Some(config) = app.get("config") else { continue };
        if name != crate::fleet::DEFAULT_APP_NAME {
            if !config.is_object() {
                errors.push(format!("spec.apps.{name}.config must be an object"));
            }
        } else if let Err(error) = crate::session::validate(config, messaging, &format!("spec.apps.{name}.config")) {
            errors.push(error.message);
        }
    }
    errors
}

/// The resources reserved by a normalized fleet.
#[derive(serde::Serialize)]
pub struct Demand {
    cpu: Option<Number>,
    memory_mib: Option<Number>,
    vms: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    agents: Option<u64>,
}

impl Demand {
    fn reserved(body: &Value) -> Self {
        let vms = body["vms"].as_array().map_or(&[][..], Vec::as_slice);
        let cpu = match sum(vms.iter().map(|vm| match crate::fleet::quota_of(vm) { Value::Number(n) => Some(n), _ => None })) {
            Some(n) if n.is_f64() => n.as_f64().and_then(|n| Number::from_f64((n * 1000.0).round() / 1000.0)),
            other => other,
        };
        Self { cpu, memory_mib: sum(vms.iter().map(|vm| vm["memoryMiB"].as_number())), vms: vms.len(), agents: None }
    }
}

/// The CPU, memory and VM count a normalized spec reserves.
pub fn reservation(body: &Value) -> Value {
    json!(Demand::reserved(body))
}

/// Why a fleet's demand would take its org over its total limits, as messages; empty when
/// within them. `others` is what the org's other fleets that are not stopped hold (`{cpu,
/// memory_mib, vms, agents, fleets}`); `limits` is `limit_registry::org_limits`. With
/// `before` (the demand the fleet has now: a resize) only a part that grows is checked, and
/// the fleet is not a new one: an org over a limit lowered since keeps what it has and may
/// shrink.
pub fn total_errors(demand: &Value, others: &Value, limits: &serde_json::Map<String, Value>, before: Option<&Value>) -> Vec<String> {
    let mut errors = Vec::new();
    for (part, key) in crate::limit_registry::org_totals() {
        let Some(top) = limits.get(key).and_then(|row| row.get("value")).filter(|v| !v.is_null()) else { continue };
        let top = top.as_f64().unwrap_or_default();
        let other = others[part].as_f64().unwrap_or_default();
        if part == "fleets" {
            if before.is_none() && other + 1.0 > top {
                errors.push(format!("this organization may have at most {} fleets at once; it has {} that are not stopped (limit {key}; stop one, or an operator can raise it)", top, other));
            }
            continue;
        }
        let Some(value) = demand.get(part).filter(|v| !v.is_null()) else { continue };
        let need = value.as_f64().unwrap_or_default();
        if before.is_some_and(|b| need <= b[part].as_f64().unwrap_or_default()) {
            continue;
        }
        if other + need > top {
            errors.push(format!("this organization may hold at most {} {} across its fleets; its other fleets hold {} and this fleet needs {} (limit {key}; an operator can raise it)", top, total_name(part), other, need));
        }
    }
    errors
}

/// `spec.lifetime.seconds` if the document declares a positive finite one (whole seconds),
/// else None.
pub fn spec_lifetime(doc: &Value) -> Option<i64> {
    let seconds = doc.pointer("/spec/lifetime/seconds")?.as_number()?;
    let n = seconds.as_f64().filter(|n| n.is_finite() && *n > 0.0)?;
    Some(seconds.as_i64().unwrap_or(n.trunc() as i64))
}

/// `{cpu, memory_mib, vms, agents}`: what a fleet whose normalized internal `spec` is
/// `body` holds of its organization's limits (its reservation and its agents).
pub fn demand_of(body: &Value) -> Demand {
    Demand { agents: Some(body["agents"].as_array().map_or(0, Vec::len) as u64), ..Demand::reserved(body) }
}

/// Why a fleet's demand (`{cpu, memory_mib, vms}`) is over its org's fleet limits
/// (`limit_registry::org_limits`), as messages; empty when it is within them. With `before`
/// (the demand the fleet has now: a resize), only a part that grows is checked: a fleet
/// over a limit lowered since it started keeps what it has and may shrink.
pub fn reservation_errors(demand: &Value, limits: &serde_json::Map<String, Value>, before: Option<&Value>) -> Vec<String> {
    crate::limit_registry::fleet_reservation()
        .into_iter()
        .filter_map(|(part, key)| {
            let top = limits.get(key)?["value"].as_f64()?;
            let need = demand[part].as_f64()?;
            let grows = before.is_none_or(|b| b[part].as_f64().is_some_and(|n| need > n));
            (need > top && grows).then(|| {
                format!(
                    "this organization may reserve at most {} {} per fleet; this fleet needs {} (limit {key}; an operator can raise it)",
                    top,
                    total_name(part),
                    need
                )
            })
        })
        .collect()
}

/// `1.2 TB`, `512 MB`, `0 B`: decimal units, as storage is sold.
pub fn fmt_bytes(bytes: f64) -> String {
    let mut n = bytes;
    for unit in ["B", "kB", "MB", "GB", "TB", "PB"] {
        if n.abs() < 1000.0 || unit == "PB" {
            return if unit == "B" || n == n.trunc() { format!("{n:.0} {unit}") } else { format!("{n:.1} {unit}") };
        }
        n /= 1000.0;
    }
    unreachable!("PB ends the units")
}
