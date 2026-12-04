//! Fixed records in both dataset manifest versions.
use super::format::{int_in, sha_of};
use super::PART_FILES;
use crate::errors::{repr, spec, Result};
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::{Number, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Blob {
    pub sha256: String,
    pub size: Number,
}

impl Blob {
    pub fn encode_table(blobs: &[Self]) -> Value {
        encode(blobs)
    }

    pub fn byte_len(&self) -> Option<u64> {
        self.size.as_u64()
    }

    pub fn table(value: &Value) -> Result<Vec<Self>> {
        let rows = value.as_array().ok_or_else(|| spec("manifest blobs must be a list"))?;
        rows.iter()
            .enumerate()
            .map(|(index, value)| decode(value, &format!("blobs[{index}] must be {{sha256, size}}")))
            .collect()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Part {
    pub from: String,
    #[serde(deserialize_with = "nullable_path")]
    pub to: Option<String>,
    pub sha256: String,
    pub size: Number,
    pub files: Number,
    pub bytes: Number,
}

fn nullable_path<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

fn decode<T: DeserializeOwned>(value: &Value, message: &str) -> Result<T> {
    if !value.is_object() {
        return Err(spec(message));
    }
    T::deserialize(value).map_err(|err| spec(format!("{message}: {err}")))
}

pub(super) fn encode(value: impl Serialize) -> Value {
    serde_json::to_value(value).expect("a manifest record serializes")
}

pub(super) fn checked_blobs(value: &Value, max_blob: Option<i64>) -> Result<Vec<Blob>> {
    let blobs = Blob::table(value)?;
    let mut seen = HashSet::new();
    for (index, blob) in blobs.iter().enumerate() {
        sha_of(Some(&blob.sha256), &format!("blobs[{index}].sha256"))?;
        if !seen.insert(&blob.sha256) {
            return Err(spec(format!("blobs[{index}] repeats blob {}", blob.sha256)));
        }
        int_in(Some(&blob.size), &format!("blobs[{index}].size"), 1, max_blob.map(Into::into))?;
    }
    Ok(blobs)
}

pub(super) fn parts(value: &Value) -> Result<Vec<Part>> {
    let rows = value.as_array().filter(|rows| !rows.is_empty());
    let rows = rows.ok_or_else(|| spec("manifest parts must be a non-empty list"))?;
    rows.iter().enumerate().map(|(index, value)| part(value, &format!("parts[{index}]"))).collect()
}

pub(super) fn part(value: &Value, label: &str) -> Result<Part> {
    decode(value, &format!("{label} must be {{from, to, sha256, size, files, bytes}}"))
}

pub(super) fn checked_parts(value: &Value, blobs: &[Blob]) -> Result<Vec<Part>> {
    let parts = parts(value)?;
    let sizes: HashMap<_, _> = blobs.iter().map(|blob| (&blob.sha256, &blob.size)).collect();
    let mut from = "";
    for (index, part) in parts.iter().enumerate() {
        let label = format!("parts[{index}]");
        if part.from != from {
            return Err(spec(format!("{label}.from must be where the part before it ends ({})", repr(from))));
        }
        let last = index + 1 == parts.len();
        if last != part.to.is_none() || part.to.as_deref().is_some_and(|to| to <= from) {
            return Err(spec(format!("{label}.to must be a path after its from (null for the last part)")));
        }
        sha_of(Some(&part.sha256), &format!("{label}.sha256"))?;
        if sizes.get(&part.sha256) != Some(&&part.size) {
            return Err(spec(format!("{label} must be one of the manifest's blobs, with its size")));
        }
        for (key, number, low, high) in [
            ("size", &part.size, 1, None),
            ("files", &part.files, 1, Some(PART_FILES)),
            ("bytes", &part.bytes, 0, None),
        ] {
            int_in(Some(number), &format!("{label}.{key}"), low, high.map(Into::into))?;
        }
        from = part.to.as_deref().unwrap_or_default();
    }
    Ok(parts)
}
