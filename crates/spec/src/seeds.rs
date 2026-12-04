//! A volume's seed: a dataset version (`{dataset: name@ref}`) or a stopped fleet's files
//! (`{fleet: ID, volume?}`). Git and url seeds are refused (`GIT_URL_SEED_REFUSED`): push the
//! tree as a dataset instead. See spec/DATASETS.md.
use crate::errors::{quoted_list, repr, spec, Result};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

fn anchored(pattern: &str) -> Regex {
    Regex::new(&format!("^(?:{pattern})$")).unwrap()
}
static NAME: LazyLock<Regex> = LazyLock::new(|| anchored(crate::datasets::NAME));
static TAG: LazyLock<Regex> = LazyLock::new(|| anchored(crate::datasets::TAG));
static DIGEST: LazyLock<Regex> = LazyLock::new(|| anchored(crate::datasets::DIGEST));
static VOLUME: LazyLock<Regex> = LazyLock::new(|| anchored(crate::datasets::VOLUME));
const MAX_FLEET_REF: usize = 100;
pub const MAX_PATH: usize = 4096;
pub const MAX_COMPONENT: usize = 255;

/// `(name, ref)` of `name` or `name@ref` (`ref` defaults to latest).
pub fn parse_ref(text: Option<&str>, label: &str) -> Result<(String, String)> {
    let text = text.ok_or_else(|| spec(format!("{label} must be a dataset name, name@tag or name@<digest>")))?;
    let (name, reference) = text.split_once('@').unwrap_or((text, crate::datasets::DEFAULT_TAG));
    if !NAME.is_match(name) {
        return Err(spec(format!("{label}: dataset name must match {}", crate::datasets::NAME)));
    }
    if !TAG.is_match(reference) && !DIGEST.is_match(reference) {
        return Err(spec(format!("{label}: ref must be a tag matching {} or a 64-hex version digest", crate::datasets::TAG)));
    }
    Ok((name.into(), reference.into()))
}

/// Whether `name` is a valid dataset name.
pub fn is_name(name: &str) -> bool {
    NAME.is_match(name)
}

pub fn is_digest(reference: &str) -> bool {
    DIGEST.is_match(reference)
}

/// Whether `value` is an unresolved fleet seed.
pub fn is_source(value: &Value) -> bool {
    value.get("dataset").is_none() && value.get("fleet").is_some()
}

/// A relative path in a dataset (`run`: a run's, whose components may be longer).
pub fn check_path<'a>(value: Option<&'a str>, label: &str, run: bool) -> Result<&'a str> {
    let text = value.filter(|t| !t.is_empty() && (run || t.len() <= MAX_PATH));
    let text = text.ok_or_else(|| spec(format!("{label} must be a relative path of 1..{MAX_PATH} bytes")))?;
    let component = if run { 4 * MAX_COMPONENT } else { MAX_COMPONENT };
    if text.split('/').any(|p| matches!(p, "" | "." | "..") || p.contains('\0') || p.len() > component) {
        return Err(spec(format!("{label} {} must be a relative path without empty, '.' or '..' parts", repr(text))));
    }
    Ok(text)
}

fn unknown_fields(value: &Map<String, Value>, allowed: &[&str]) -> Vec<String> {
    let mut unknown: Vec<String> = value.keys().filter(|k| !allowed.contains(&k.as_str())).cloned().collect();
    unknown.sort();
    unknown
}

/// What a fleet file that names a git or url seed is told. The node no longer fetches
/// sources: push the tree as a dataset and seed from that version.
pub const GIT_URL_SEED_REFUSED: &str = "git and url seeds are not supported: push the directory as a dataset (multiplet dataset push DIR --name NAME) and seed from {dataset: NAME@ref}";

/// Refuse a git or url seed at its source.
fn refuse_git_or_url(fields: &Map<String, Value>, label: &str) -> Result<()> {
    if !fields.contains_key("dataset") && (fields.contains_key("git") || fields.contains_key("url")) {
        return Err(spec(format!("{label}: {GIT_URL_SEED_REFUSED}")));
    }
    Ok(())
}

/// `{fleet: ID or display name, volume?}`: the files a stopped fleet left in its writable
/// volume `volume` (absent: its first writable volume in name order). The control plane
/// registers them once as a version of dataset `fleet_dataset_name(fleet_id, volume)` and the
/// seed becomes that version. A display name means the organization's most recently stopped
/// fleet of that name.
fn fleet_seed(value: &Map<String, Value>, label: &str) -> Result<Value> {
    let unknown = unknown_fields(value, &["fleet", "volume"]);
    if !unknown.is_empty() {
        return Err(spec(format!("{label}: unknown fields {} (a fleet seed is {{fleet: ID, volume?}})", quoted_list(unknown))));
    }
    let reference = value["fleet"].as_str().filter(|r| {
        !r.trim().is_empty() && r.chars().count() <= MAX_FLEET_REF && !r.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
    });
    let reference = reference.ok_or_else(|| spec(format!("{label}.fleet must be a fleet id or display name of 1..{MAX_FLEET_REF} printable characters")))?;
    let mut seed = json!({"fleet": reference.trim()});
    if let Some(volume) = value.get("volume") {
        let name = volume.as_str().filter(|name| VOLUME.is_match(name))
            .ok_or_else(|| spec(format!("{label}.volume must be a volume name matching {}", crate::datasets::VOLUME)))?;
        seed["volume"] = name.into();
    }
    Ok(seed)
}

/// A fleet file's seed: a local directory path, a dataset version `{dataset: name@ref}`,
/// or a fleet seed. A local directory is the CLI's to turn into a dataset
/// version (it pushes the directory, `inputs::local_seeds`) before anything else sees the
/// fleet: lowered as it is, the internal form refuses it.
pub(crate) fn file_seed(value: Value, path: &str) -> Result<Value> {
    if value.is_string() {
        return Ok(value);
    }
    if let Some(fields) = value.as_object() {
        refuse_git_or_url(fields, path)?;
        if is_source(&value) {
            return fleet_seed(fields, path);
        }
        if let Some(dataset) = value.get("dataset") {
            crate::fleet::object_keys(&value, &["dataset"], &["dataset"], path)?;
            let (name, reference) = parse_ref(dataset.as_str(), &format!("{path}.dataset"))?;
            return Ok(json!({"dataset": format!("{name}@{reference}")}));
        }
    }
    Err(spec(format!("{path} must be a local directory path, {{dataset: name@ref}} or {{fleet: ID, volume?}}")))
}

/// An internal volume's seed, in place: a dataset version `{dataset: name@ref, digest?,
/// source?}` (`digest`: the version the control plane resolved the ref to; `source`: where a
/// version fetched by an earlier release came from, kept as it was), or an unresolved fleet
/// seed the control plane will replace.
pub fn volume_seed(value: &mut Value, label: &str) -> Result<()> {
    let missing = || spec(format!("{label} must be a dataset version {{dataset: name@ref}} or {{fleet}}"));
    let fields = value.as_object().ok_or_else(missing)?;
    refuse_git_or_url(fields, label)?;
    if is_source(value) {
        *value = fleet_seed(fields, label)?;
        return Ok(());
    }
    let dataset = fields.get("dataset").ok_or_else(missing)?;
    crate::fleet::object_keys(value, &["dataset", "digest", "source"], &["dataset"], label)?;
    if let Some(source) = value.get("source") {
        if value.get("digest").is_none() {
            return Err(spec(format!("{label}: a fetched version's source comes with its digest")));
        }
        if !source.is_object() {
            return Err(spec(format!("{label}.source must be a mapping")));
        }
    }
    let (name, reference) = parse_ref(dataset.as_str(), &format!("{label}.dataset"))?;
    value["dataset"] = json!(format!("{name}@{reference}"));
    if value.get("digest").is_some_and(|d| !d.as_str().is_some_and(is_digest)) {
        return Err(spec(format!("{label}.digest must be a SHA256 digest")));
    }
    if is_digest(&reference) {
        let digest = value.as_object_mut().unwrap().entry("digest").or_insert_with(|| json!(reference));
        if digest != &json!(reference) {
            return Err(spec(format!("{label}.digest must be the version {label}.dataset names")));
        }
    }
    Ok(())
}
