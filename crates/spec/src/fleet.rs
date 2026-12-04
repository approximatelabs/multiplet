//! The fleet file: validation, normalization and readers of the internal form.
//!
//! `normalize` takes a parsed document (however it was read) and returns the normalized
//! document in the internal form (`VERSION`), with defaults filled in and groups expanded
//! into explicit stable identities, or a spec error naming the field. A `fleet/v1` document
//! (`V1`, the one fleet file format) is lowered to the internal form first (`v1::lower`).
//! The readers below (`vcpu_of`, `network_of`, ...) read a normalized or stored spec; a spec
//! stored before a vocabulary change is read through `upgrade::upgrade`.
use crate::errors::{quoted_list, spec, Result};
use crate::units::truthy;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use crate::names::Naming;
use crate::units::Binding;
use std::sync::LazyLock;

pub(crate) mod records;
pub use records::{IngressEntry, SleepPolicy, MAX_INGRESS};
pub(crate) mod shape;
pub use shape::*;

/// The internal form: what normalize returns, what a control plane sends and a node stores
/// and runs. Not a fleet file format.
pub const VERSION: &str = "fleet/v1alpha1";
pub const V1: &str = "fleet/v1";
pub const ID: &str = "^[a-z][a-z0-9-]{0,62}$";
const SHA: &str = "^[0-9a-f]{64}$";
/// A content-addressed image tag produced by the build queue; a fleet may reference one
/// directly as a prebuilt image.
const TAG: &str = "^img-sha256-[0-9a-f]{64}$";
pub const MAX_IMAGE_MIB: i64 = 131072;
/// The most agents (and VMs) any fleet may have: the hard maximum of the registry's
/// max_agents_per_fleet. A node publishes its own value, at most this.
pub static MAX_COUNT: LazyLock<i64> = LazyLock::new(|| crate::limit_registry::limit("max_agents_per_fleet").hard_max as i64);
/// Legacy finite lifetime for older manifests and external API clients.
pub const DEFAULT_LIFETIME_SECONDS: i64 = 3600;
/// spec.diskQuota bounds; a node publishes its own lower maxima (limits max_fleet_disk_mib,
/// max_fleet_inodes) and defaults.
pub const MIN_DISK_MIB: i64 = 1024;
pub static MAX_DISK_MIB: LazyLock<i64> = LazyLock::new(|| crate::limit_registry::limit("max_fleet_disk_mib").hard_max as i64);
pub const MIN_INODES: i64 = 1000;
pub static MAX_INODES: LazyLock<i64> = LazyLock::new(|| crate::limit_registry::limit("max_fleet_inodes").hard_max as i64);
const BINDING_MODES: [&str; 4] = ["oneToOne", "packed", "roundRobin", "none"];
pub const DEFAULT_APP_NAME: &str = "session";
/// Per-VM network policy (fleet/v1 network groups, lowered by v1::lower): `groups` (the
/// group names this VM carries), `peers` (all | none | [group names]: the VMs this VM may
/// open connections to), `expose` ([{port, protocol, to}]: a port opened to an audience
/// whatever its peers say), `allow` ([host patterns]: egress only to these hosts, through
/// the proxy), `uploadMbps` (the guest's upload cap; bandwidthMbps is its download cap).
pub const POLICY_KEYS: [&str; 5] = ["groups", "peers", "expose", "allow", "uploadMbps"];
const HOST: &str = "^(\\*\\.)?([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\\.)*[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$";
const MAX_EXPOSE: usize = 64;
const MAX_ALLOW: usize = 256;
const INLINE_APP_KEYS: [&str; 6] = ["code", "config", "entry", "files", "machine", "props"];
pub const MANUAL_LIFETIME_CONFLICT: &str = "manual lifetime forbids seconds and shutdown warnings";
const SPEC_KEYS: [&str; 18] = [
    "state", "command", "apps", "model", "images", "volumes", "diskQuota", "vms", "agents", "vmGroups", "agentGroups",
    "lifetime", "priority", "network", "tools", "endpoints", "ingress", "sleep",
];

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(ID).unwrap());
static SHA_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(SHA).unwrap());
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(TAG).unwrap());
static HOST_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(HOST).unwrap());
static ENTRY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z_$][A-Za-z0-9_$]*$").unwrap());

/// Whether `value` is an image tag a build produced (`img-sha256-<64 hex>`).
/// Whether `value` is an id (`ID`) in full.
pub fn is_id(value: &str) -> bool {
    static FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"\A(?:{ID})\z")).unwrap());
    FULL.is_match(value)
}
pub fn is_image_tag(value: &str) -> bool {
    TAG_RE.is_match(value)
}

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(spec(message))
}

/// A spec error unless `value` is an object with only `allowed` keys and every `required` one.
pub fn object_keys(value: &Value, allowed: &[&str], required: &[&str], label: &str) -> Result<()> {
    let fields = value.as_object().ok_or_else(|| spec(format!("{label} must be an object")))?;
    let mut unknown: Vec<&str> = fields.keys().map(String::as_str).filter(|k| !allowed.contains(k)).collect();
    let mut missing: Vec<&str> = required.iter().copied().filter(|k| !fields.contains_key(*k)).collect();
    if !unknown.is_empty() || !missing.is_empty() {
        unknown.sort();
        missing.sort();
        return fail(format!("{label}: unknown fields {}, missing fields {}", quoted_list(unknown), quoted_list(missing)));
    }
    Ok(())
}

/// A spec error unless the field is numeric and in its allowed range.
pub fn number(value: &Value, label: &str, minimum: f64, integer: bool) -> Result<()> {
    checked_number(value.as_number(), label, minimum, integer).map(drop)
}

pub(crate) fn checked_number<'a>(value: Option<&'a serde_json::Number>, label: &str, minimum: f64, integer: bool) -> Result<&'a serde_json::Number> {
    let (value, n) = value.and_then(|v| Some((v, v.as_f64()?)))
        .ok_or_else(|| spec(format!("{label} must be a finite number")))?;
    if n < minimum || (integer && value.as_str().contains(['.', 'e', 'E'])) {
        let kind = if integer { "an integer" } else { "a number" };
        let shown = if minimum.fract() == 0.0 { format!("{}", minimum as i64) } else { format!("{minimum}") };
        return fail(format!("{label} must be {kind} >= {shown}"));
    }
    Ok(value)
}

/// The fleet's on-node disk limits `{diskMiB?, inodes?}`: hard limits on everything it keeps
/// on the node (VM disks, its volumes, its run folder). An absent field is the node's default
/// for the fleet's size. Returns whether the block sets anything.
pub fn disk_quota(value: &Value, label: &str) -> Result<bool> {
    object_keys(value, &["diskMiB", "inodes"], &[], label)?;
    for (key, low, high) in [("diskMiB", MIN_DISK_MIB, *MAX_DISK_MIB), ("inodes", MIN_INODES, *MAX_INODES)] {
        if let Some(v) = value.get(key) {
            number(v, &format!("{label}.{key}"), low as f64, true)?;
            if v.as_f64().unwrap() > high as f64 {
                return fail(format!("{label}.{key} must be <= {high}"));
            }
        }
    }
    Ok(truthy(value))
}

/// `value` as an id: lowercase letters, digits and hyphens, starting with a letter.
pub fn ident<'a>(value: &'a Value, label: &str) -> Result<&'a str> {
    id_text(value.as_str(), label)
}

pub(crate) fn id_text<'a>(value: Option<&'a str>, label: &str) -> Result<&'a str> {
    value.filter(|v| ID_RE.is_match(v)).ok_or_else(|| spec(format!("{label} must match {ID}")))
}

/// A stored script reference `{asset: sha256}`.
pub fn asset(value: &Value, label: &str) -> Result<()> {
    object_keys(value, &["asset"], &["asset"], label)?;
    if !value["asset"].as_str().is_some_and(|a| SHA_RE.is_match(a)) {
        return fail(format!("{label}.asset must be a SHA256 digest"));
    }
    Ok(())
}

/// `spec.volumes` (fleet/v1 `spec.storage`; `volumes`): `{name: {mount, readOnly, archive,
/// scope, seed?}}`, every field but `seed` stored. A read-only volume is a dataset version
/// served from the node's cache, not archived (its archive records the reference); a
/// writable one is the fleet's own directory `volumes/<name>` in its run folder, empty or a
/// copy of a dataset version, archived. `scope`: `fleet` (one directory every VM mounts) or,
/// for a writable volume, `vm` (each VM its own). No name is special: `shared` is the volume
/// the fleet-file defaults give every fleet. An empty block is no block.
fn normalize_volumes(body: &mut Map<String, Value>) -> Result<()> {
    let block = body.get_mut("volumes").unwrap();
    let Some(volumes) = block.as_object_mut() else { return fail("volumes must map volume names to volumes") };
    if volumes.is_empty() {
        body.shift_remove("volumes");
        return Ok(());
    }
    if volumes.len() > *crate::volumes::MAX_VOLUMES as usize {
        return fail(format!("a fleet has at most {} volumes", *crate::volumes::MAX_VOLUMES));
    }
    let mut mounts = Vec::new();
    for (name, vol) in volumes.iter_mut() {
        id_text(Some(name), "volume name")?;
        let label = format!("volumes.{name}");
        if name == "quota" {
            return fail(format!("{label}: quota is not a volume name (storage.quota is the fleet's disk quota)"));
        }
        object_keys(vol, &["mount", "readOnly", "archive", "scope", "seed"], &["mount"], &label)?;
        mounts.push((format!("{label}.mount"), crate::volumes::mount_path(vol["mount"].as_str(), &format!("{label}.mount"))?));
        let fields = vol.as_object_mut().unwrap();
        let read_only = fields.entry("readOnly").or_insert(json!(false)).clone();
        let Some(read_only) = read_only.as_bool() else { return fail(format!("{label}.readOnly must be true or false")) };
        match fields.get_mut("seed") {
            Some(seed) => crate::seeds::volume_seed(seed, &format!("{label}.seed"))?,
            None if read_only => return fail(format!("{label}: a read-only volume needs seed: {{dataset: name@ref}} or {{fleet}}")),
            None => {}
        }
        let archive = fields.entry("archive").or_insert(json!(!read_only)).clone();
        let Some(archive) = archive.as_bool() else { return fail(format!("{label}.archive must be true or false")) };
        if read_only && archive {
            return fail(format!("{label}.archive must be false: a read-only volume's archive records its dataset's name and digest"));
        }
        let scope = fields.entry("scope").or_insert(json!("fleet"));
        if scope != "fleet" && scope != "vm" {
            return fail(format!("{label}.scope must be fleet or vm"));
        }
        if scope == "vm" && read_only {
            return fail(format!("{label}.scope: vm gives each VM a writable directory of its own; a read-only volume is one dataset"));
        }
    }
    crate::volumes::overlaps(&mounts)
}

/// `{name: volume}` of a normalized or stored spec body, in name order.
pub fn volumes_of(spec_body: &Value) -> Map<String, Value> {
    let mut volumes = spec_body.get("volumes").and_then(Value::as_object).cloned().unwrap_or_default();
    volumes.sort_keys();
    volumes
}

/// The names of a spec's writable volumes, in name order: those in its run folder
/// (`volumes/<name>`), archived and exported.
pub fn writable_volumes(spec_body: &Value) -> Vec<String> {
    volumes_of(spec_body).into_iter().filter(|(_, v)| !v.get("readOnly").is_some_and(truthy)).map(|(k, _)| k).collect()
}

/// The volume a files or export request without `volume` names: the fleet's first writable
/// volume in name order (`shared` under the fleet-file defaults), or None.
pub fn default_volume(spec_body: &Value) -> Option<String> {
    writable_volumes(spec_body).into_iter().next()
}

/// The writable volumes whose scope is `vm` (each VM its own directory), in name order. A
/// fleet with any is a fleet of independent VMs: each VM's registry lists only itself
/// (node/api/SPEC.md "Volumes").
pub fn private_volumes(spec_body: &Value) -> Vec<String> {
    volumes_of(spec_body).into_iter().filter(|(_, v)| v.get("scope") == Some(&json!("vm"))).map(|(k, _)| k).collect()
}

/// The normalized internal form of a `fleet/v1` document or an internal one. `bounds=false`
/// for an internal document already stored (its bounds were checked where it entered, or it
/// was stored before a bound existed): a bound never blocks an existing fleet's stop or
/// resume. A `fleet/v1` document is new input and always checked.
pub fn normalize(document: &Value, bounds: bool) -> Result<Value> {
    if document.get("apiVersion") == Some(&json!(V1)) {
        let (lowered, _) = crate::v1::lower(document)?;
        return normalize_internal(lowered, true).map_err(|error| {
            if error.is_validation() {
                spec(crate::v1::translate(&error.message)).during(error, true)
            } else {
                error
            }
        });
    }
    normalize_internal(crate::upgrade::upgrade(document.clone()), bounds)
}

fn normalize_internal(mut doc: Value, bounds: bool) -> Result<Value> {
    if bounds {
        crate::bounds::check(&doc)?;
    }
    object_keys(&doc, &["apiVersion", "kind", "metadata", "spec"], &["apiVersion", "kind", "metadata", "spec"], "object")?;
    if doc["apiVersion"] != VERSION || doc["kind"] != "Fleet" {
        return fail(format!("expected apiVersion: {V1}, kind: Fleet"));
    }
    doc["metadata"] = records::metadata(doc["metadata"].take())?;
    if let Some(block) = doc["spec"].get("coordination") {
        return fail(crate::upgrade::moved_message(block));
    }
    object_keys(&doc["spec"], &SPEC_KEYS, &[], "spec")?;
    let body = doc["spec"].as_object_mut().unwrap();
    if !body.contains_key("command") {
        return fail("spec: missing the fleet command intent (spec.command)");
    }
    let state = body.entry("state").or_insert(json!("running"));
    if !state.as_str().is_some_and(|s| crate::phases::STATES.contains(&s)) {
        return fail("spec.state must be running or stopped");
    }
    if !body["command"].as_str().is_some_and(|c| !c.trim().is_empty()) {
        return fail("spec.command must be nonempty text");
    }
    let profile = records::model(body.entry("model").or_insert(json!({"profile": "default"})))?;
    number(body.entry("priority").or_insert(json!(0)), "priority", -100000.0, true)?;
    if body.contains_key("network") {
        validate_network(body)?;
    }
    if let Some(tools) = body.get("tools") {
        if records::publish_enabled(tools, "spec.tools")? {
            body.shift_remove("tools");
        }
    }
    let session = if body.contains_key("apps") { validate_apps(body)? } else { None };
    // A fleet whose agents all run without a VM needs no image.
    let Some(images) = body.entry("images").or_insert(json!({})).as_object_mut() else {
        return fail("images must be a mapping of image names");
    };
    for (name, img) in images.iter_mut() {
        id_text(Some(name), "image name")?;
        let label = format!("image {name}");
        // An image is EITHER a direct reference to a prebuilt content tag OR the base+setup
        // form that the build queue turns into a tag on submit: a tag already names its bytes,
        // so a base or setup beside it is refused.
        if img.get("image").is_some() {
            object_keys(img, &["image"], &["image"], &label)?;
            if !img["image"].as_str().is_some_and(|t| TAG_RE.is_match(t)) {
                return fail(format!("image {name}.image must be a content tag img-sha256-<64 hex>"));
            }
            continue;
        }
        object_keys(img, &["base", "setup", "sizeMiB"], &[], &label)?;
        if *img.as_object_mut().unwrap().entry("base").or_insert(json!("golden")) != "golden" {
            return fail("only the platform golden base is supported initially");
        }
        // The root disk grown before setup runs (the golden disk is 16 GiB); absent, the
        // golden size. The VMs' writable layer follows the image's size.
        if let Some(size) = img.get("sizeMiB") {
            number(size, &format!("image {name}.sizeMiB"), 1024.0, true)?;
            if size.as_f64().unwrap() > MAX_IMAGE_MIB as f64 {
                return fail(format!("image {name}.sizeMiB must be <= {MAX_IMAGE_MIB}"));
            }
        }
        if let Some(setup) = img.get("setup") {
            asset(setup, &format!("image {name} setup"))?;
        }
    }
    if body.contains_key("volumes") {
        normalize_volumes(body)?;
    }
    if let Some(quota) = body.get("diskQuota") {
        // An empty block is the node defaults: byte-identical to no block.
        if !disk_quota(quota, "diskQuota")? {
            body.shift_remove("diskQuota");
        }
    }
    let max = *MAX_COUNT as usize;
    // Keep the slots in their original order while their records are expanded and checked.
    let mut take_list = |key| match body.entry(key).or_insert_with(|| json!([])).take() {
        Value::Array(rows) => Ok(rows),
        _ => fail("vms and agents must be arrays"),
    };
    let mut vms = take_list("vms")?;
    let mut agents = take_list("agents")?;
    let mut groups = HashMap::new();
    let vm_groups = body.shift_remove("vmGroups").unwrap_or(json!([]));
    for group in vm_groups.as_array().into_iter().flatten() {
        object_keys(group, &["name", "count", "template"], &["name", "count", "template"], "vmGroup")?;
        let name = ident(&group["name"], "id")?;
        number(&group["count"], "vmGroup count", 1.0, true)?;
        let size = group["count"].as_u64().unwrap_or(u64::MAX) as usize;
        // Before expanding, as fleet/v1 does: a few bytes of groups must not become 10000s
        // of VM objects.
        if vms.len().saturating_add(size) > max || groups.contains_key(name) {
            return fail("duplicate VM group or more than 10000 VMs");
        }
        let ids: Vec<String> = (0..size).map(|k| format!("{name}-{k:04}")).collect();
        for id in &ids {
            let mut vm = group["template"].clone();
            if let Some(vm) = vm.as_object_mut() {
                vm.insert("id".into(), json!(id));
            }
            vms.push(vm);
        }
        groups.insert(name.to_string(), ids);
    }
    let mut taken: HashSet<String> =
        agents.iter().filter_map(|a| a.get("id").and_then(|v| v.as_str())).map(String::from).collect();
    let mut group_members = HashMap::new();
    let agent_groups = body.shift_remove("agentGroups").unwrap_or(json!([]));
    for group in agent_groups.as_array().into_iter().flatten() {
        object_keys(group, &["name", "count", "binding", "prompt", "app", "adapter", "model", "naming"], &["name", "count", "binding"], "agentGroup")?;
        let name = ident(&group["name"], "id")?;
        number(&group["count"], "agentGroup count", 1.0, true)?;
        let size = group["count"].as_u64().unwrap_or(u64::MAX) as usize;
        if agents.len().saturating_add(size) > max {
            return fail("agentGroup count exceeds 10000");
        }
        let targets = bind(&group["binding"], size, &groups, name)?;
        let ids = naming(group)?.assign(name, size, &mut taken)?;
        for (id, target) in ids.iter().zip(targets) {
            let mut agent = Map::from_iter([("id".to_string(), json!(id)), ("vm".to_string(), json!(target))]);
            for key in ["prompt", "app", "adapter", "model"] {
                if let Some(v) = group.get(key) {
                    agent.insert(key.into(), v.clone());
                }
            }
            agents.push(agent.into());
        }
        group_members.insert(name.to_string(), ids);
    }
    if vms.len() > max || agents.is_empty() || agents.len() > max {
        return fail("a fleet requires 1..10000 agents and at most 10000 VMs");
    }
    if let Some(mut session) = session {
        if let Some(channels) = &mut session.channels {
            let ids = agents.iter().map(|a| a["id"].as_str().map_or_else(|| a["id"].to_string(), String::from)).collect();
            channels.resolve(&ids, &group_members)?;
        }
        body["apps"][DEFAULT_APP_NAME]["config"] = json!(session);
    }
    let images: HashSet<String> = body["images"].as_object().unwrap().keys().cloned().collect();
    let mut seen = HashSet::new();
    let mut published = HashSet::new();
    for vm in &mut vms {
        let (name, mut shape) = records::vm(vm)?;
        if !seen.insert(name.clone()) {
            return fail(format!("duplicate VM {name}"));
        }
        if !images.contains(&shape.image) {
            return fail(format!("VM {name} references unknown image"));
        }
        shape.normalize(&name, bounds)?;
        if let Some(fields) = vm.as_object_mut() {
            fields.entry("vcpu").or_insert_with(|| json!(shape.vcpu));
            if shape.memory_limit_mib.is_none() { fields.shift_remove("memoryLimitMiB"); }
            match &shape.fleet_api {
                Some(records::FleetApiInput::Scopes(scopes)) => {
                    fields.insert("fleetApi".into(), json!(scopes));
                }
                _ => {
                    fields.shift_remove("fleetApi");
                }
            }
            match &shape.sleep {
                Some(sleep) => {
                    fields.insert("sleep".into(), json!(sleep));
                }
                None => {
                    fields.shift_remove("sleep");
                }
            }
        }
        let net = vm.as_object_mut().unwrap().entry("network").or_insert(json!({"internet": false, "capture": "connections"}));
        for binding in vm_network(net, &name)? {
            if !published.insert(binding) {
                return fail("published host port is duplicated within the fleet");
            }
        }
    }
    if published.len() > *crate::publish::MAX_PER_FLEET as usize {
        return fail(format!("a fleet publishes at most {} host ports ({} given)", *crate::publish::MAX_PER_FLEET, published.len()));
    }
    if peer_policy(&vms) && body.get("network").is_some_and(|n| n["peerNetwork"] != true) {
        return fail("network.peers and network.expose replace spec.network.peerNetwork: false; give every VM network.peers: none instead");
    }
    let mut used = HashSet::from([profile.clone()]);
    let mut agent_ids = HashSet::new();
    for agent in &mut agents {
        object_keys(agent, &["id", "vm", "prompt", "app", "adapter", "model", "start"], &["id", "vm"], "agent")?;
        let id = ident(&agent["id"], "agent id")?.to_string();
        if let Some(start) = agent.get("start") {
            match start.as_str() {
                Some("active") => {
                    agent.as_object_mut().unwrap().shift_remove("start");
                }
                Some("idle") => {}
                _ => return fail(format!("agent {id} start must be active or idle")),
            }
        }
        if let Some(adapter) = agent.get("adapter") {
            ident(adapter, "agent adapter")?;
        }
        if let Some(model) = agent.get("model") {
            // The agent's own model (a hybrid fleet); the fleet's model is normalized away so
            // a single-model spec is byte-identical.
            let model = ident(model, &format!("agent {id} model name"))?;
            if model == profile {
                agent.as_object_mut().unwrap().shift_remove("model");
            } else {
                used.insert(model.to_owned());
            }
        }
        agent_options(agent, &id)?;
        if !agent_ids.insert(id.clone()) {
            return fail(format!("duplicate agent {id}"));
        }
        if !agent["vm"].is_null() && !agent["vm"].as_str().is_some_and(|vm| seen.contains(vm)) {
            return fail(format!("agent {id} has unknown VM; use explicit null for no VM"));
        }
    }
    body["vms"] = vms.into();
    body["agents"] = agents.into();
    if let Some(raw_sleep) = body.shift_remove("sleep") {
        if let Some(policy) = records::decode_sleep(&raw_sleep, "spec.sleep")? {
            body.insert("sleep".into(), json!(policy));
        }
    }
    if let Some(raw_ingress) = body.shift_remove("ingress") {
        let entries: Vec<records::IngressEntry> =
            serde_json::from_value(raw_ingress).map_err(|err| spec(format!("spec.ingress: {err}")))?;
        let validated = records::validate_ingress(entries, &seen, "spec.ingress")?;
        if !validated.is_empty() {
            body.insert("ingress".into(), json!(validated));
        }
    }
    let lifetime = records::lifetime(body.get_mut("lifetime").map(std::mem::take))?;
    body.insert("lifetime".into(), lifetime);
    if body.contains_key("endpoints") || used.iter().any(|n| n.starts_with(crate::endpoints::PREFIX)) {
        crate::endpoints::check(body.get("endpoints"), &used)?;
    }
    Ok(doc)
}

/// A VM's `network`, its defaults filled in: internet off, capture of connections, no
/// content capture; published ports and the per-VM policy checked.
fn vm_network(net: &mut Value, name: &str) -> Result<Vec<(std::net::Ipv4Addr, u16)>> {
    let allowed: Vec<&str> = ["internet", "capture", "captureContent", "bandwidthMbps", "ports"].into_iter().chain(POLICY_KEYS).collect();
    object_keys(net, &allowed, &[], "network")?;
    let fields = net.as_object_mut().unwrap();
    fields.entry("internet").or_insert(json!(false));
    fields.entry("capture").or_insert(json!("connections"));
    // Content capture is off by default; connection metadata (capture: connections) and
    // interception (capture: proxy) say what is logged, this toggle whether bodies are kept.
    fields.entry("captureContent").or_insert(json!(false));
    let internet = fields["internet"].as_bool();
    let interception = match (internet, fields["capture"].as_str()) {
        (Some(_), Some("connections")) => false,
        (Some(_), Some("proxy")) => true,
        _ => return fail("network requires boolean internet and capture connections or proxy"),
    };
    let Some(content) = fields["captureContent"].as_bool() else { return fail("network.captureContent must be boolean") };
    if interception && internet == Some(false) {
        return fail("network capture: proxy requires internet: true");
    }
    if content && !interception {
        return fail("network.captureContent requires capture: proxy");
    }
    let mut bindings = Vec::new();
    if let Some(ports) = fields.get_mut("ports") {
        let max = *crate::publish::MAX_PER_FLEET as usize;
        let Some(ports) = ports.as_array_mut().filter(|p| p.len() <= max) else {
            return fail(format!("network.ports must be a list of at most {max} published ports"));
        };
        for port in ports {
            object_keys(port, &["hostIP", "hostPort", "guestPort", "protocol"], &["hostIP", "hostPort", "guestPort"], "published port")?;
            // Addresses no node may publish on (loopback, link-local, the fleet networks, ...).
            // Which addresses and ports a node does publish on is its platform policy.
            let ip = crate::publish::host_ip(&port["hostIP"]).map_err(spec)?;
            if *port.as_object_mut().unwrap().entry("protocol").or_insert(json!("tcp")) != "tcp" {
                return fail("published ports currently support protocol tcp");
            }
            let number = |key: &str| -> Result<u16> {
                checked_number(port[key].as_number(), &format!("published port {key}"), 1.0, true)?
                    .as_u64().and_then(|n| u16::try_from(n).ok()).ok_or_else(|| spec("published port must be1..65535"))
            };
            let host = number("hostPort")?;
            number("guestPort")?;
            bindings.push((ip, host));
        }
    }
    if let Some(bandwidth) = net.get("bandwidthMbps") {
        number(bandwidth, "bandwidthMbps", 0.001, false)?;
    }
    vm_policy(net, name, interception)?;
    Ok(bindings)
}

/// An agent group's `naming`: a naming style (default `ids`) or a list of
/// names to use in order.
fn naming(group: &Value) -> Result<Naming> {
    let Some(value) = group.get("naming") else { return Ok(Naming::Style(crate::names::Style::Ids)) };
    if let Some(names) = value.as_array() {
        if names.is_empty() {
            return fail("agentGroup naming list must not be empty");
        }
        return names.iter().map(|name| ident(name, "agent name").map(str::to_owned)).collect::<Result<_>>().map(Naming::List);
    }
    value.as_str().and_then(Naming::style).ok_or_else(|| spec(format!(
        "agentGroup naming must be one of {}, or a list of names", crate::names::styles()
    )))
}

/// The home VM of each of an agentGroup's `size` agents, in order. `null` or `{mode: none}`:
/// no VM. `oneToOne`: agent i on VM i (the counts must match). `packed` with `perVm: K`:
/// agents i*K .. i*K+K-1 on VM i. `roundRobin`: agent i on VM i mod n.
fn bind(binding: &Value, size: usize, groups: &HashMap<String, Vec<String>>, name: &str) -> Result<Vec<Option<String>>> {
    if binding.is_null() {
        return Ok(vec![None; size]);
    }
    if !binding.is_object() {
        return fail(format!("agentGroup {name}: binding must be an object or null"));
    }
    let Some(mode) = Binding::parse(binding["mode"].as_str(), crate::units::count(&binding["perVm"])) else {
        return fail(format!("agentGroup {name}: binding.mode must be one of {}", BINDING_MODES.join(", ")));
    };
    let keys: &[&str] = match mode {
        Binding::None => {
            object_keys(binding, &["mode"], &["mode"], "binding")?;
            return Ok(vec![None; size]);
        }
        Binding::Packed(_) => &["vmGroup", "mode", "perVm"],
        _ => &["vmGroup", "mode"],
    };
    object_keys(binding, keys, keys, "binding")?;
    let Some(targets) = binding["vmGroup"].as_str().and_then(|g| groups.get(g)) else {
        return fail(format!("agentGroup {name}: binding.vmGroup must name a vmGroup of this spec"));
    };
    match mode {
        Binding::OneToOne if targets.len() != size => {
            return fail(format!("agentGroup {name}: oneToOne needs as many agents as VMs ({size} agents, {} VMs); use packed or roundRobin to share VMs", targets.len()));
        }
        Binding::Packed(_) => {
            let n = checked_number(binding["perVm"].as_number(), "binding.perVm", 1.0, true)?;
            let per = n.as_u64().unwrap_or(u64::MAX) as usize;
            let fits = per.saturating_mul(targets.len());
            if size > fits {
                return fail(format!("agentGroup {name}: packed perVm {per} fits {fits} agents on {} VMs, not {size}", targets.len()));
            }
        }
        _ => {}
    }
    Ok(mode.targets(size, targets))
}

fn agent_options(agent: &mut Value, id: &str) -> Result<()> {
    if let Some(prompt) = agent.get("prompt") {
        if !prompt.as_str().is_some_and(|p| !p.trim().is_empty()) {
            return fail(format!("agent {id}: prompt must be nonempty text"));
        }
    }
    if let Some(app) = agent.get("app") {
        if ident(app, &format!("agent {id} app"))? == DEFAULT_APP_NAME {
            agent.as_object_mut().unwrap().shift_remove("app");
        }
    }
    Ok(())
}

/// The model an agent runs: its own, else the fleet's.
pub fn profile_of(spec_body: &Value, agent: &Value) -> Value {
    agent.get("model").cloned().unwrap_or_else(|| spec_body["model"]["profile"].clone())
}

/// Every model a fleet runs, the fleet's first, without repeats.
pub fn profiles_of(spec_body: &Value) -> Vec<Value> {
    let mut out = vec![spec_body["model"]["profile"].clone()];
    for agent in spec_body.get("agents").and_then(Value::as_array).into_iter().flatten() {
        let profile = profile_of(spec_body, agent);
        if !out.contains(&profile) {
            out.push(profile);
        }
    }
    out
}

/// The app an agent runs.
pub fn app_of(agent: &Value) -> Value {
    agent.get("app").cloned().unwrap_or(json!(DEFAULT_APP_NAME))
}

fn names_list(value: &Value, label: &str) -> Result<()> {
    let Some(names) = value.as_array().filter(|n| !n.is_empty()) else {
        return fail(format!("{label} must be a non-empty list of group names"));
    };
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(ident(name, &format!("{label} entry"))?) {
            return fail(format!("{label} lists a group twice"));
        }
    }
    Ok(())
}

fn audience_of(value: &Value, label: &str) -> Result<()> {
    if value == "all" || value == "none" {
        return Ok(());
    }
    if value.is_array() {
        return names_list(value, label);
    }
    fail(format!("{label} must be all, none or a list of group names"))
}

/// A host name pattern: `example.com` or `*.example.com`, lowercase.
pub(crate) fn host_pattern<'a>(value: Option<&'a str>, label: &str) -> Result<&'a str> {
    let pattern = value.filter(|v| v.chars().count() <= 253 && HOST_RE.is_match(v));
    pattern.ok_or_else(|| spec(format!("{label} must be a lowercase host name such as example.com or *.example.com")))
}

/// A VM's per-VM network policy (`POLICY_KEYS`), its defaults filled in.
fn vm_policy(net: &mut Value, name: &str, interception: bool) -> Result<()> {
    if let Some(groups) = net.get("groups") {
        names_list(groups, &format!("VM {name} network.groups"))?;
    }
    if let Some(peers) = net.get("peers") {
        audience_of(peers, &format!("VM {name} network.peers"))?;
    }
    if let Some(exposed) = net.get_mut("expose") {
        let Some(exposed) = exposed.as_array_mut().filter(|e| e.len() <= MAX_EXPOSE) else {
            return fail(format!("VM {name} network.expose must be a list of at most {MAX_EXPOSE} ports"));
        };
        let mut seen = HashSet::new();
        for port in exposed {
            object_keys(port, &["port", "protocol", "to"], &["port"], &format!("VM {name} network.expose entry"))?;
            let number = checked_number(port["port"].as_number(), &format!("VM {name} network.expose port"), 1.0, true)?
                .as_u64().and_then(|n| u16::try_from(n).ok()).ok_or_else(|| spec(format!("VM {name} network.expose port must be 1..65535")))?;
            let fields = port.as_object_mut().unwrap();
            let protocol = match fields.entry("protocol").or_insert(json!("tcp")).as_str() {
                Some("tcp") => "tcp",
                Some("udp") => "udp",
                _ => return fail(format!("VM {name} network.expose protocol must be tcp or udp")),
            };
            let to = fields.entry("to").or_insert(json!("all"));
            audience_of(to, &format!("VM {name} network.expose to"))?;
            if to == "none" {
                return fail(format!("VM {name} network.expose to none opens nothing; remove the entry"));
            }
            if !seen.insert((number, protocol)) {
                return fail(format!("VM {name} network.expose lists {protocol} port {number} twice"));
            }
        }
    }
    if let Some(allow) = net.get("allow") {
        let Some(patterns) = allow.as_array().filter(|a| !a.is_empty() && a.len() <= MAX_ALLOW) else {
            return fail(format!("VM {name} network.allow must be a non-empty list of at most {MAX_ALLOW} host patterns"));
        };
        for pattern in patterns {
            host_pattern(pattern.as_str(), &format!("VM {name} network.allow entry"))?;
        }
        if !interception {
            return fail("network.allow requires internet: true and capture: proxy (the proxy enforces it)");
        }
    }
    if let Some(upload) = net.get("uploadMbps") {
        number(upload, "uploadMbps", 0.001, false)?;
    }
    Ok(())
}

/// Whether any VM has a per-VM peers or expose policy.
pub fn peer_policy(vms: &[Value]) -> bool {
    vms.iter().any(|vm| vm.get("network").is_some_and(|n| n.get("peers").is_some() || n.get("expose").is_some()))
}

/// The fleet-wide switches and their defaults: a coordinating fleet.
fn network_default() -> Map<String, Value> {
    Map::from_iter([("peerNetwork".to_string(), json!(true)), ("messaging".to_string(), json!(true))])
}

/// `spec.network`: the fleet-wide switches, stored filled in, or not at all when they are
/// the defaults.
fn validate_network(body: &mut Map<String, Value>) -> Result<()> {
    let block = &body["network"];
    object_keys(block, &["peerNetwork", "messaging"], &[], "spec.network")?;
    let switch = |key| block.get(key).map_or(Some(true), Value::as_bool)
        .ok_or_else(|| spec(format!("spec.network.{key} must be true or false")));
    let messaging = switch("messaging")?;
    let peer_network = switch("peerNetwork")?;
    if messaging && peer_network {
        body.shift_remove("network");
    } else {
        body.insert("network".into(), json!({"peerNetwork": peer_network, "messaging": messaging}));
    }
    Ok(())
}

/// The fleet-wide network switches of a normalized or stored spec, defaults filled in.
pub fn network_of(spec_body: &Value) -> Map<String, Value> {
    let mut out = network_default();
    if let Some(Value::Object(net)) = crate::upgrade::upgrade_spec(spec_body).get("network") {
        out.extend(net.clone());
    }
    out
}

/// The agent tools a fleet keeps, defaults filled in (every tool on).
pub fn tools_of(spec_body: &Value) -> Map<String, Value> {
    let mut out = Map::from_iter([("publish".to_string(), json!(true))]);
    if let Some(Value::Object(tools)) = spec_body.get("tools") {
        out.extend(tools.clone());
    }
    out
}

/// `spec.apps`: inline apps checked, the session app's config normalized, empty entries
/// dropped.
fn validate_apps(body: &mut Map<String, Value>) -> Result<Option<crate::session::Session>> {
    let mut session = None;
    if !body["apps"].is_object() {
        return fail("spec.apps must map names to application definitions");
    }
    let messaging = body.get("network").is_none_or(|n| n["messaging"] == true);
    let apps = body["apps"].as_object_mut().unwrap();
    for (name, app) in apps.iter_mut() {
        id_text(Some(name), "app name")?;
        let Some(fields) = app.as_object() else { return fail(format!("app {name} must be an object")) };
        if fields.contains_key("code") {
            inline_app(name, app)?;
        } else {
            let mut extra: Vec<&str> = fields.keys().map(String::as_str).filter(|k| *k != "config").collect();
            if !extra.is_empty() {
                extra.sort();
                return fail(format!("app {name}: {} need code (an inline app); an app the node offers takes only config", quoted_list(extra)));
            }
        }
        let fields = app.as_object_mut().unwrap();
        if let Some(config) = fields.get_mut("config") {
            if name == DEFAULT_APP_NAME {
                let parsed = crate::session::validate(&config.take(), messaging, &format!("apps.{name}.config"))?;
                if !parsed.empty() {
                    session = Some(parsed);
                    continue;
                }
            } else if !config.is_object() {
                return fail(format!("apps.{name}.config must be an object"));
            }
            if !truthy(config) {
                fields.shift_remove("config");
            }
        }
    }
    apps.retain(|_, app| truthy(app));
    if apps.is_empty() {
        body.shift_remove("apps");
    }
    Ok(session)
}

/// An inline (TSX) app, its defaults filled in.
fn inline_app(name: &str, app: &mut Value) -> Result<()> {
    object_keys(app, &INLINE_APP_KEYS, &["code"], &format!("app {name}"))?;
    if !app["code"].as_str().is_some_and(|c| !c.trim().is_empty()) {
        return fail(format!("app {name}.code must be nonempty inline TSX"));
    }
    let Some(files) = app.get("files").map_or(Some(&Map::new()), Value::as_object).cloned() else {
        return fail(format!("app {name}.files must map relative paths to inline source text"));
    };
    for (path, source) in &files {
        let bad = path.is_empty()
            || path == "app.tsx"
            || path.starts_with('/')
            || path.contains('\\')
            || path.split('/').any(|p| matches!(p, "" | "." | ".."))
            || !(path.ends_with(".tsx") || path.ends_with(".tss"))
            || !source.is_string();
        if bad {
            return fail(format!("app {name}.files requires relative .tsx/.tss paths and text"));
        }
    }
    let fields = app.as_object_mut().unwrap();
    if !fields.entry("entry").or_insert(json!("Main")).as_str().is_some_and(|e| ENTRY_RE.is_match(e)) {
        return fail(format!("app {name}.entry must name a component"));
    }
    let machine = fields.entry("machine").or_insert(json!("optional"));
    if !["optional", "required", "none"].iter().any(|m| machine == m) {
        return fail(format!("app {name}.machine must be optional, required or none"));
    }
    if !fields.entry("props").or_insert(json!({})).is_object() {
        return fail(format!("app {name}.props must be an object"));
    }
    crate::inline_apps::validate(app)
}

/// `{name: app}` for the inline (`code`) entries of `spec.apps`.
pub fn inline_apps_of(spec_body: &Value) -> Map<String, Value> {
    let apps = spec_body.get("apps").and_then(Value::as_object).into_iter().flatten();
    apps.filter(|(_, app)| app.get("code").is_some()).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// `{name: config}` of the apps a spec configures.
pub fn app_configs_of(spec_body: &Value) -> Map<String, Value> {
    let spec_body = crate::upgrade::upgrade_spec(spec_body);
    let apps = spec_body.get("apps").and_then(Value::as_object).into_iter().flatten();
    apps.filter_map(|(k, app)| app.get("config").filter(|c| truthy(c)).map(|c| (k.clone(), c.clone()))).collect()
}

/// The fleet's command.
pub fn command_of(spec_body: &Value) -> Value {
    spec_body["command"].clone()
}
