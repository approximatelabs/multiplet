//! The fleet-file grammar and its expansion into the stored plan.
use super::{apps, moved, network, permissions, unsupported_error};
use crate::fleet::records::{object, present, VmShape};
use crate::errors::{spec, Result};
use crate::{bounds, endpoints, fleet, names};
use indexmap::IndexMap;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

const VERSION: &str = "fleet/v1";
const GOLDEN: &str = "golden";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FleetFile {
    api_version: String,
    kind: String,
    #[serde(default, rename = "metadata")]
    _metadata: Option<serde::de::IgnoredAny>,
    spec: Value,
}

pub(super) fn empty_object() -> Value {
    Value::Object(Default::default())
}

pub(super) fn decode<T: DeserializeOwned>(value: Value, path: &str) -> Result<T> {
    if !value.is_object() {
        return Err(spec(format!("{path} must be an object")));
    }
    serde_json::from_value(value).map_err(|err| spec(format!("{path}: {err}")))
}

fn encode(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|err| spec(err.to_string()))
}

pub(super) fn identifier(value: Value, path: &str) -> Result<String> {
    fleet::ident(&value, path).map(String::from)
}

fn prompt(value: Option<&str>, path: &str) -> Result<String> {
    value.filter(|s| !s.trim().is_empty()).map(str::to_owned).ok_or_else(|| spec(format!("{path} must be nonempty text")))
}

const MOVED_SPEC: &[(&str, &str)] = &[
    ("vmGroups", "spec.vms (a VM group is {name, count, ...shape}; no template)"),
    ("agentGroups", "spec.agents (every entry is an agent group)"),
    ("shared", "spec.storage.shared"),
    ("coordination", "spec.network.default.peers, spec.storage.shared.scope, spec.permissions.default.message and spec.apps.channels"),
];

pub(super) fn check_moved(value: &Value, path: &str, keys: &[(&str, &str)]) -> Result<()> {
    for (key, location) in keys {
        if value.get(key).is_some() {
            moved(&format!("{path}.{key}"), location)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Model {
    name: Option<String>,
    adapter: Option<String>,
    endpoint: Option<Value>,
}

fn model_of(value: Value, path: &str) -> Result<Model> {
    if value.get("url").is_some() || value.get("mode").is_some() {
        let endpoint = endpoints::parse(value, path)?;
        return Ok(Model {
            name: Some(endpoints::name(&endpoint)),
            endpoint: Some(endpoint),
            ..Model::default()
        });
    }
    if value.is_string() {
        return Ok(Model {
            name: Some(identifier(value, &format!("{path} (a model name)"))?),
            ..Model::default()
        });
    }
    if value.get("profile").is_some() {
        moved(&format!("{path}.profile"), &format!("{path}.name (a model is named: NAME or {{name, adapter}})"))?;
    }
    let mut model = object(value, path, &["name", "adapter"])?;
    Ok(Model {
        name: model.shift_remove("name")
            .map(|value| identifier(value, &format!("{path}.name")))
            .transpose()?,
        adapter: model.shift_remove("adapter")
            .map(|value| identifier(value, &format!("{path}.adapter")))
            .transpose()?,
        endpoint: None,
    })
}

fn vm_shape(mut value: Value, path: &str) -> Result<VmShape> {
    if let Some(fields) = value.as_object_mut() {
        if fields.get("image").is_some_and(|image| !image.is_string()) {
            return Err(spec(format!(
                "{path}.image must name an entry of spec.images"
            )));
        }
        fields
            .entry("image")
            .or_insert_with(|| Value::String(GOLDEN.into()));
        fields
            .entry("memoryMiB")
            .or_insert_with(|| Value::from(2048u32));
    }
    VmShape::decode(value, path)
}

enum VmBinding {
    None,
    Own { shape: Arc<VmShape>, per: usize },
    Group { group: String, per: Option<usize> },
    Id(String),
}

fn vm_binding(mut value: Value, path: &str) -> Result<VmBinding> {
    match value {
        Value::String(ref text) if text == "none" => return Ok(VmBinding::None),
        Value::Null => {
            return Err(spec(format!(
                "{path}: write vm: none for agents without a VM"
            )))
        }
        Value::Object(_) => {}
        _ => {
            return Err(spec(format!(
                "{path} must be a VM shape, {{group}}, {{id}} or none"
            )))
        }
    }
    let per = value
        .get("agentsPerVm")
        .map(|n| {
            positive_integer(n.as_number(), &format!("{path}.agentsPerVm")).map(|n| n.unwrap_or(usize::MAX))
        })
        .transpose()?;
    if value.get("group").is_some() {
        let fields = object(value, path, &["group", "agentsPerVm"])?;
        return Ok(VmBinding::Group {
            group: fleet::ident(&fields["group"], &format!("{path}.group"))?.to_owned(),
            per,
        });
    }
    if value.get("id").is_some() {
        let fields = object(value, path, &["id"])?;
        return Ok(VmBinding::Id(fleet::ident(&fields["id"], &format!("{path}.id"))?.to_owned()));
    }
    check_moved(&value, path, &[("network", "spec.network.groups.<group>")])?;
    value
        .as_object_mut()
        .expect("VM binding object")
        .shift_remove("agentsPerVm");
    Ok(VmBinding::Own {
        shape: Arc::new(vm_shape(value, path)?),
        per: per.unwrap_or(1),
    })
}

pub(super) fn positive_integer(value: Option<&Number>, path: &str) -> Result<Option<usize>> {
    let n = fleet::checked_number(value, path, 1.0, true)?;
    Ok(n.as_u64().map(|n| n as usize))
}

fn group_count(value: Option<&Number>, total: usize, kind: &str, path: &str) -> Result<usize> {
    let max = *fleet::MAX_COUNT as usize;
    positive_integer(value, &format!("{path}.count"))?
        .filter(|count| *count <= max.saturating_sub(total))
        .ok_or_else(|| spec(format!("{path}.count: a fleet has at most {max} {kind}")))
}

fn group_ids(name: &str, count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{name}-{n:04}")).collect()
}

struct Member {
    id: String,
    prompt: Option<String>,
}

enum Members {
    Single,
    Named(Vec<Member>),
    Count { count: usize, naming: names::Naming },
}

impl Members {
    fn len(&self) -> usize {
        match self {
            Self::Single => 1,
            Self::Named(members) => members.len(),
            Self::Count { count, .. } => *count,
        }
    }
}

struct AgentGroup {
    name: String,
    path: String,
    members: Members,
    prompt: Option<String>,
    app: Option<String>,
    model: Model,
    vm: VmBinding,
    start: Option<String>,
}

fn parse_start(value: Option<&str>, path: &str) -> Result<String> {
    match value {
        Some("active") => Ok("active".into()),
        Some("idle") => Ok("idle".into()),
        _ => Err(spec(format!("{path} must be active or idle"))),
    }
}

impl AgentGroup {
    fn parse(value: Value, index: usize, multiple: bool, total: usize) -> Result<Self> {
        let path = format!("spec.agents[{index}]");
        check_moved(&value, &path, &[
            ("id", &format!("{path}.name (an agent group without count is one agent named exactly name)")),
            ("binding", &format!("{path}.vm ({{group: G}}, {{group: G, agentsPerVm: K}} or none)")),
            ("adapter", &format!("{path}.model ({{name, adapter}})")),
        ])?;
        if value.get("teamSize").is_some() {
            return Err(spec(format!("{path}.teamSize: teams are not part of fleet/v1; split the agents into groups and list group names, or use a channel size rule")));
        }
        if value.get("naming").is_some_and(Value::is_array) {
            moved(&format!("{path}.naming (a list)"), &format!("{path}.members"))?;
        }
        let mut fields = object(value, &path, &["name", "count", "members", "naming", "prompt", "app", "model", "vm", "start"])?;
        if multiple && !fields.contains_key("name") {
            return Err(spec(format!(
                "{path}.name is required when there is more than one agent group"
            )));
        }
        let name = fleet::id_text(fields.get("name").map_or(Some("agent"), Value::as_str), &format!("{path}.name"))?.to_owned();
        let members = fields.shift_remove("members");
        let count = fields.shift_remove("count");
        let members = match (members, count) {
            (Some(_), Some(_)) => {
                return Err(spec(format!("{path}: give count or members, not both")))
            }
            (Some(members), None) => {
                if fields.contains_key("naming") {
                    return Err(spec(format!(
                        "{path}: naming applies to count; members are named already"
                    )));
                }
                let members = match members {
                    Value::Array(members) if !members.is_empty() => members,
                    _ => return Err(spec(format!("{path}.members must be a non-empty list of names or {{name, prompt}}"))),
                };
                let members = members
                    .into_iter()
                    .enumerate()
                    .map(|(index, value)| {
                        let path = format!("{path}.members[{index}]");
                        if !value.is_object() {
                            return Ok(Member { id: identifier(value, &path)?, prompt: None });
                        }
                        let mut member = object(value, &path, &["name", "prompt"])?;
                        let name = member.get("name").ok_or_else(|| spec(format!("{path}: missing field `name`")))?;
                        let id = fleet::ident(name, &path)?.to_owned();
                        let prompt = member.shift_remove("prompt").filter(|v| !v.is_null())
                            .map(|v| prompt(v.as_str(), &format!("{path}.prompt"))).transpose()?;
                        Ok(Member { id, prompt })
                    })
                    .collect::<Result<_>>()?;
                Members::Named(members)
            }
            (None, Some(count)) => {
                let count = group_count(count.as_number(), total, "agents", &path)?;
                let naming = fields.get("naming").map_or(Some("ids"), Value::as_str).and_then(names::Naming::style);
                let Some(naming) = naming else {
                    let styles = names::styles();
                    return Err(spec(format!("{path}.naming must be one of {styles}")));
                };
                Members::Count { count, naming }
            }
            (None, None) => {
                if fields.contains_key("naming") {
                    return Err(spec(format!("{path}.naming applies to count; without count the group is one agent named {name}")));
                }
                Members::Single
            }
        };
        let app = fields.shift_remove("app").map(|value| {
            let path = format!("{path}.app");
            if !value.is_object() { return identifier(value, &path); }
            let app = object(value, &path, &["name", "config"])?;
            let name = app.get("name").ok_or_else(|| spec(format!("{path}: missing field `name`")))?;
            if app.get("config").filter(|v| !v.is_null()).is_some_and(|v| v.as_object().is_none_or(|o| !o.is_empty())) {
                return Err(unsupported_error(&format!("{path}.config"), "per-group app config"));
            }
            fleet::ident(name, &path).map(str::to_owned)
        }).transpose()?;
        Ok(Self {
            name,
            path: path.clone(),
            members,
            prompt: fields.shift_remove("prompt")
                .map(|value| prompt(value.as_str(), &format!("{path}.prompt")))
                .transpose()?,
            app,
            model: fields.shift_remove("model")
                .map(|value| model_of(value, &format!("{path}.model")))
                .transpose()?
                .unwrap_or_default(),
            vm: vm_binding(fields.shift_remove("vm").unwrap_or_else(empty_object), &format!("{path}.vm"))?,
            start: fields.shift_remove("start")
                .map(|value| parse_start(value.as_str(), &format!("{path}.start")))
                .transpose()?,
        })
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImageFields {
    #[serde(default, rename(deserialize = "tag", serialize = "image"), deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<Value>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    setup: Option<Value>,
    #[serde(
        default,
        rename = "sizeMiB",
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    size_mib: Option<Number>,
}

fn images(value: Value) -> Result<IndexMap<String, ImageFields>> {
    let Value::Object(images) = value else {
        return Err(spec("spec.images must map image names to images"));
    };
    images.into_iter().map(|(name, image)| {
        fleet::id_text(Some(&name), "image name")?;
        let path = format!("spec.images.{name}");
        if image.get("base").is_some() {
            return Err(spec(format!("{path}.base is not fleet/v1: golden is the only base and is implied; remove it")));
        }
        if image.get("image").is_some() {
            moved(&format!("{path}.image"), &format!("{path}.tag"))?;
        }
        let image: ImageFields = decode(image, &path)?;
        if image.image.is_some() {
            if image.setup.is_some() || image.size_mib.is_some() {
                return Err(spec(format!("{path}: a prebuilt tag excludes setup and sizeMiB")));
            }
        } else if name == GOLDEN && (image.setup.is_some() || image.size_mib.is_some()) {
            return Err(spec(format!("{path}: golden is the built-in base image; give a customized image another name")));
        }
        Ok((name, image))
    }).collect()
}

struct VmPlan {
    id: String,
    shape: Arc<VmShape>,
}

#[derive(Serialize)]
struct AgentPlan<'a> {
    id: &'a str,
    vm: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    adapter: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<&'a str>,
}

#[derive(Serialize)]
struct PlacedVm<'a> {
    id: &'a str,
    #[serde(flatten)]
    shape: &'a VmShape,
    network: network::VmNetwork,
}

#[derive(Default)]
struct Placement {
    declared: IndexMap<String, Vec<String>>,
    owners: IndexMap<String, String>,
    own_ids: HashSet<String>,
    vms: Vec<VmPlan>,
}

impl Placement {
    fn declare(&mut self, entries: Value) -> Result<()> {
        let Value::Array(entries) = entries else {
            return Err(spec("spec.vms must be a list of VM groups"));
        };
        for (index, mut entry) in entries.into_iter().enumerate() {
            let path = format!("spec.vms[{index}]");
            check_moved(
                &entry,
                &path,
                &[
                    (
                        "template",
                        &format!("{path} (the template's fields go on the entry)"),
                    ),
                    (
                        "id",
                        &format!("{path}.name (without count the VM's id is its name)"),
                    ),
                    ("network", "spec.network.groups.<name>"),
                ],
            )?;
            let fields = entry
                .as_object_mut()
                .ok_or_else(|| spec(format!("{path} must be an object")))?;
            let name = fields
                .shift_remove("name")
                .ok_or_else(|| spec(format!("{path}: missing field `name`")))?;
            let name = identifier(name, &format!("{path}.name"))?;
            if self.declared.contains_key(&name) {
                return Err(spec(format!("spec.vms: duplicate name {name}")));
            }
            let ids = match fields.shift_remove("count") {
                Some(count) => group_ids(&name, group_count(count.as_number(), self.vms.len(), "VMs", &path)?),
                None => vec![name.clone()],
            };
            let shape = Arc::new(vm_shape(entry, &path)?);
            for id in &ids {
                self.owners.insert(id.clone(), name.clone());
                self.vms.push(VmPlan {
                    id: id.clone(),
                    shape: shape.clone(),
                });
            }
            self.declared.insert(name, ids);
        }
        Ok(())
    }

    fn targets(&mut self, group: &AgentGroup, count: usize) -> Result<Vec<Option<String>>> {
        let path = format!("{}.vm", group.path);
        match &group.vm {
            VmBinding::None => Ok(vec![None; count]),
            VmBinding::Id(id) => {
                if !self.owners.contains_key(id) {
                    return Err(spec(format!(
                        "{path}.id: no VM of spec.vms has the id {id}"
                    )));
                }
                Ok(vec![Some(id.clone()); count])
            }
            VmBinding::Group { group, per } => {
                let ids = self.declared.get(group).ok_or_else(|| {
                    spec(format!(
                        "{path}.group: no entry of spec.vms is named {group}"
                    ))
                })?;
                let index = match per {
                    Some(per) => {
                        let capacity = per.saturating_mul(ids.len());
                        if count > capacity {
                            return Err(spec(format!("{path}: agentsPerVm {per} fits {capacity} agents on the {} VMs of {group}, not {count}", ids.len())));
                        }
                        (0..count).map(|i| Some(ids[i / per].clone())).collect()
                    }
                    None => (0..count)
                        .map(|i| Some(ids[i % ids.len()].clone()))
                        .collect(),
                };
                Ok(index)
            }
            VmBinding::Own { shape, per } => {
                let ids = if matches!(group.members, Members::Single) {
                    vec![group.name.clone()]
                } else {
                    group_ids(&group.name, count.div_ceil(*per))
                };
                for id in &ids {
                    if self.owners.contains_key(id) || !self.own_ids.insert(id.clone()) {
                        return Err(spec(format!("{path}: the own VM {id} of agent group {} has the id of another VM; rename the group or the VM group", group.name)));
                    }
                    self.vms.push(VmPlan {
                        id: id.clone(),
                        shape: shape.clone(),
                    });
                }
                Ok((0..count).map(|i| Some(ids[i / per].clone())).collect())
            }
        }
    }
}

fn service_groups(apps: &Value, entries: &mut Vec<Value>) -> Result<()> {
    let Some(apps) = apps.as_object() else {
        return Ok(());
    };
    for (name, app) in apps {
        if app.get("code").is_some() && app.get("kind").and_then(Value::as_str) == Some("service") {
            if entries
                .iter()
                .any(|entry| entry.get("name").and_then(Value::as_str) == Some(name))
            {
                return Err(spec(format!("spec.apps.{name}: a service app runs as its own participant {name}; an agent group is already named {name}")));
            }
            entries.push(serde_json::json!({ "name": name, "vm": "none", "app": name }));
        }
    }
    Ok(())
}

/// `(internal, warnings)`: a `fleet/v1` document validated and lowered to the internal form.
pub fn lower(document: &Value) -> Result<(Value, Vec<String>)> {
    bounds::check(document)?;
    if !document.is_object() {
        return Err(spec("a fleet document must be an object"));
    }
    let file: FleetFile = decode(document.clone(), "object")?;
    if file.api_version != VERSION || file.kind != "Fleet" {
        return Err(spec(format!("expected apiVersion: {VERSION}, kind: Fleet")));
    }
    check_moved(&file.spec, "spec", MOVED_SPEC)?;
    if file.spec.get("secrets").is_some() {
        return Err(unsupported_error("spec.secrets", "secrets"));
    }
    let mut fields = object(file.spec, "spec", &["command", "state", "start", "sleep", "model", "lifetime", "priority", "images", "agents", "vms", "ingress", "apps", "storage", "network", "permissions", "tools"])?;
    let mut plan = Map::new();
    for key in ["command", "state", "lifetime", "priority"] {
        if let Some(value) = fields.shift_remove(key) {
            plan.insert(key.into(), value);
        }
    }
    let default_sleep = fields
        .shift_remove("sleep")
        .map(|raw| crate::fleet::records::decode_sleep(&raw, "spec.sleep"))
        .transpose()?
        .flatten();
    if let Some(policy) = &default_sleep {
        plan.insert("sleep".into(), encode(policy)?);
    }
    let default_start = fields.shift_remove("start")
        .map(|value| parse_start(value.as_str(), "spec.start"))
        .transpose()?
        .unwrap_or_else(|| "active".into());
    let mut default_model = fields.shift_remove("model")
        .map(|value| model_of(value, "spec.model"))
        .transpose()?
        .unwrap_or_default();

    let mut images = images(fields.shift_remove("images").unwrap_or_else(empty_object))?;
    let mut placement = Placement::default();
    if let Some(vms) = fields.shift_remove("vms") { placement.declare(vms)?; }
    let apps = fields.shift_remove("apps").unwrap_or_default();

    if !apps.is_object() && !apps.is_null() {
        let empty = apps == false || apps.as_str() == Some("") || apps.as_array().is_some_and(Vec::is_empty);
        return Err(spec(if empty { "spec.apps must map names to apps" } else { "spec.apps must be a mapping of app names to their settings" }));
    }
    let Some(Value::Array(mut entries)) = fields.shift_remove("agents") else {
        return Err(spec("spec.agents must list at least one agent group"));
    };
    service_groups(&apps, &mut entries)?;
    if entries.is_empty() {
        return Err(spec("spec.agents must list at least one agent group"));
    }
    let multiple = entries.len() > 1;
    let mut groups = Vec::with_capacity(entries.len());
    let mut group_names_set = HashSet::new();
    let mut total = 0;
    for (index, entry) in entries.into_iter().enumerate() {
        let group = AgentGroup::parse(entry, index, multiple, total)?;
        if !group_names_set.insert(group.name.clone()) {
            return Err(spec(format!(
                "spec.agents: duplicate group name {}",
                group.name
            )));
        }
        total += group.members.len();
        groups.push(group);
    }

    if !plan.contains_key("command") && groups.iter().all(|g| g.start.as_deref().unwrap_or(&default_start) == "idle") {
        plan.insert(
            "command".into(),
            "Stand by until you receive a message or task from the operator or a teammate, then execute it and publish your results.".into(),
        );
    }

    let mut inline = BTreeMap::new();
    for model in std::iter::once(&mut default_model).chain(groups.iter_mut().map(|group| &mut group.model)) {
        if let (Some(name), Some(endpoint)) = (&model.name, model.endpoint.take()) {
            inline.insert(name.clone(), endpoint);
        }
    }
    let default_name = default_model.name.as_deref().unwrap_or("default");
    let used: HashSet<_> = groups.iter().map(|g| g.model.name.as_deref().unwrap_or(default_name)).collect();
    let primary = if used.contains(default_name) {
        default_name
    } else {
        groups[0].model.name.as_deref().unwrap_or(default_name)
    };
    let primary = primary.to_owned();
    plan.insert("model".into(), json!({"profile": primary}));
    if !inline.is_empty() {
        inline.retain(|name, _| used.contains(name.as_str()));
        plan.insert("endpoints".into(), Value::Object(inline.into_iter().collect()));
    }

    let mut fixed: HashSet<String> = 
        groups
            .iter()
            .flat_map(|group| match &group.members {
                Members::Single => vec![group.name.clone()],
                Members::Named(members) => members.iter().map(|member| member.id.clone()).collect(),
                Members::Count { .. } => Vec::new(),
            })
            .collect();
    let mut agents = Vec::with_capacity(total);
    let mut homes: IndexMap<String, Vec<String>> = IndexMap::new();
    let mut members_of = IndexMap::new();
    let mut without_vm = Vec::new();
    for group in groups {
        let targets = placement.targets(&group, group.members.len())?;
        if matches!(group.vm, VmBinding::None) {
            without_vm.push(group.name.clone());
        }
        let name = group.model.name.as_deref().unwrap_or(default_name);
        let adapter = group.model.adapter.as_deref().or_else(|| {
            if group.model.name.is_none() {
                default_model.adapter.as_deref()
            } else {
                None
            }
        });
        let members = match group.members {
            Members::Single => vec![Member { id: group.name.clone(), prompt: None }],
            Members::Named(members) => members,
            Members::Count { count, naming } => {
                naming.assign(&group.name, count, &mut fixed)?
                    .into_iter()
                    .map(|id| Member { id, prompt: None })
                    .collect()
            }
        };
        members_of.insert(
            group.name.clone(),
            members.iter().map(|member| member.id.clone()).collect(),
        );
        for (member, target) in members.into_iter().zip(targets) {
            let combined;
            let prompt = match (group.prompt.as_deref(), member.prompt.as_deref()) {
                (Some(group), Some(member)) => {
                    combined = format!("{group}\n\n{member}");
                    Some(combined.as_str())
                }
                (group, member) => group.or(member),
            };
            if let Some(target) = &target {
                let groups = homes.entry(target.clone()).or_default();
                if groups.last() != Some(&group.name) {
                    groups.push(group.name.clone());
                }
            }
            let start = group.start.as_deref().unwrap_or(&default_start);
            agents.push(encode(AgentPlan {
                id: &member.id,
                vm: target.as_deref(),
                app: group.app.as_deref(),
                adapter,
                model: (name != primary).then_some(name),
                prompt,
                start: (start == "idle").then_some("idle"),
            })?);
        }
    }

    if placement.vms.iter().any(|vm| vm.shape.image == GOLDEN) {
        images.entry(GOLDEN.into()).or_default();
    }
    plan.insert("images".into(), encode(images)?);

    let explicit_storage = fields.contains_key("storage");
    let (volumes, quota) = super::storage::lower(fields.shift_remove("storage").unwrap_or_default())?;
    plan.insert("volumes".into(), encode(volumes)?);
    if let Some(quota) = quota {
        plan.insert("diskQuota".into(), quota);
    }

    let (networks, peers_off) = network::lower(
        fields.shift_remove("network").unwrap_or_default(),
        placement.vms.iter().map(|vm| vm.id.as_str()),
        &placement.owners,
        &homes,
        &group_names_set,
        &placement.declared,
    )?;
    let vms: Vec<_> = placement
        .vms
        .iter()
        .zip(networks)
        .map(|(vm, network)| {
            let mut val = encode(PlacedVm { id: &vm.id, shape: &vm.shape, network })?;
            if let (Some(policy), Some(obj)) = (&default_sleep, val.as_object_mut()) {
                if !obj.contains_key("sleep") {
                    obj.insert("sleep".into(), encode(policy)?);
                }
            }
            Ok(val)
        })
        .collect::<Result<Vec<_>>>()?;
    plan.insert("vms".into(), encode(vms)?);
    plan.insert("agents".into(), Value::Array(agents));
    if let Some(raw_ingress) = fields.shift_remove("ingress") {
        let entries: Vec<crate::fleet::records::IngressEntry> =
            serde_json::from_value(raw_ingress).map_err(|err| spec(format!("spec.ingress: {err}")))?;
        let vm_ids: HashSet<String> = placement.vms.iter().map(|vm| vm.id.clone()).collect();
        let validated = crate::fleet::records::validate_ingress(entries, &vm_ids, "spec.ingress")?;
        if !validated.is_empty() {
            plan.insert("ingress".into(), encode(validated)?);
        }
    }

    let mut warnings = Vec::new();
    if explicit_storage && !without_vm.is_empty() {
        warnings.push(format!("agent groups {} have vm: none, so they do not mount any volume", without_vm.join(", ")));
    }
    let mut switches = Map::new();
    if peers_off {
        switches.insert("peerNetwork".into(), json!(false));
    }
    let messaging = permissions(fields.shift_remove("permissions").unwrap_or_default(), &group_names_set)?;
    if !messaging {
        switches.insert("messaging".into(), json!(false));
    }
    let apps = apps::lower(apps, &members_of, messaging, &mut warnings)?;
    if !apps.is_empty() {
        plan.insert("apps".into(), Value::Object(apps));
    }
    if let Some(tools) = fields.shift_remove("tools") {
        if !fleet::records::publish_enabled(&tools, "spec.tools")? {
            plan.insert("tools".into(), tools);
        }
    }
    if !switches.is_empty() {
        plan.insert("network".into(), Value::Object(switches));
    }
    let metadata = document.get("metadata").cloned().unwrap_or_else(empty_object);
    let lowered = json!({"apiVersion": fleet::VERSION, "kind": "Fleet", "metadata": metadata, "spec": plan});
    bounds::check(&lowered)?;
    Ok((lowered, warnings))
}
