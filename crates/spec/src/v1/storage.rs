use super::plan::empty_object;
use crate::fleet::records::object;
use crate::errors::{spec, Result};
use crate::{fleet, volumes};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Fleet,
    Vm,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Volume {
    mount: String,
    read_only: bool,
    scope: Scope,
    archive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<Value>,
}

impl Volume {
    fn parse(name: &str, value: Value) -> Result<Self> {
        let path = format!("spec.storage.{name}");
        fleet::id_text(Some(name), &format!("{path}: a volume name"))?;
        let mut fields = if value.is_null() { Default::default() } else {
            object(value, &path, &["mount", "scope", "seed", "access", "readOnly", "archive"])?
        };
        let default_mount = format!("/{name}");
        let mount = volumes::mount_path(fields.get("mount").map_or(Some(default_mount.as_str()), Value::as_str), &format!("{path}.mount"))?;
        let scope = match fields.get("scope").map_or(Some("fleet"), Value::as_str) {
            Some("fleet") => Scope::Fleet,
            Some("vm") => Scope::Vm,
            Some("team") => return Err(spec(format!("{path}.scope: teams are not part of fleet/v1; scope is fleet, group or vm"))),
            Some("group") => return Err(super::unsupported_error(&format!("{path}.scope"), "scope: group")),
            _ => return Err(spec(format!("{path}.scope must be fleet, group or vm"))),
        };
        let explicit_ro = fields.shift_remove("readOnly")
            .map(|v| v.as_bool().ok_or_else(|| spec(format!("{path}.readOnly must be true or false"))))
            .transpose()?;
        let mut read_only = explicit_ro.unwrap_or(false);
        if let Some(access) = fields.shift_remove("access") {
            if explicit_ro.is_some() {
                return Err(spec(format!("{path}: set either readOnly or access, not both")));
            }
            let mut access = object(access, &format!("{path}.access"), &["read", "write"])?;
            read_only = !access.is_empty();
            if let Some(read) = access.shift_remove("read") {
                if !super::audience_all(read, &format!("{path}.access.read"))? {
                    return Err(super::unsupported_error(&format!("{path}.access.read"), "a volume not every agent reads"));
                }
            }
            if let Some(write) = access.shift_remove("write") {
                read_only = !super::audience_all(write, &format!("{path}.access.write"))?;
            }
        }
        if read_only && scope == Scope::Vm {
            return Err(spec(format!("{path}.scope: vm gives each VM a writable directory of its own; a read-only volume is one dataset")));
        }
        let seed = fields.shift_remove("seed")
            .map(|value| crate::seeds::file_seed(value, &format!("{path}.seed")))
            .transpose()?;
        if seed.is_none() && read_only {
            return Err(spec(format!("{path}: a read-only volume (readOnly: true or access: {{read: all}}) needs a seed: a local directory, {{dataset: name@ref}} or {{fleet}}")));
        }
        let archive = fields.get("archive")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| spec(format!("{path}.archive must be true or false")))
            })
            .transpose()?
            .unwrap_or(!read_only);
        let archive_path = format!("{path}.archive");
        if archive && read_only {
            return Err(super::unsupported_error(&archive_path, "archive: true for a read-only volume (its archive records the dataset's name and digest)"));
        }
        Ok(Self {
            mount,
            read_only,
            scope,
            archive,
            seed,
        })
    }
}

pub(super) fn lower(value: Value) -> Result<(IndexMap<String, Volume>, Option<Value>)> {
    let value = if value.is_null() {
        empty_object()
    } else {
        value
    };
    let Value::Object(mut entries) = value else {
        return Err(spec("spec.storage must map volume names to volumes"));
    };
    let quota = match entries.shift_remove("quota") {
        Some(value) if fleet::disk_quota(&value, "spec.storage.quota")? => Some(value),
        _ => None,
    };
    if entries.is_empty() {
        entries.insert("shared".into(), empty_object());
    }
    let max = *volumes::MAX_VOLUMES as usize;
    if entries.len() > max {
        return Err(spec(format!("spec.storage: at most {max} volumes")));
    }
    let mut named = IndexMap::new();
    let mut mounts = Vec::new();
    for (name, record) in entries {
        let volume = Volume::parse(&name, record)?;
        mounts.push((format!("spec.storage.{name}.mount"), volume.mount.clone()));
        named.insert(name, volume);
    }
    volumes::overlaps(&mounts)?;
    Ok((named, quota))
}
