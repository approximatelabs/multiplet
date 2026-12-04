use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use num_bigint::BigInt;
use serde::{Deserialize, Serialize};

use crate::amount::{amount, Amount};
use crate::disk_quota::FIRST_PROJECT_ID;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    New,
    Active,
    Idle,
    Stopped,
    Released,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    #[serde(rename = "diskMiB")]
    pub disk_mib: Amount,
    pub inodes: Amount,
    #[serde(rename = "expectedMiB", skip_serializing_if = "Option::is_none")]
    pub expected_mib: Option<Amount>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    #[serde(with = "integer")]
    pub project: BigInt,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "optional_integer")]
    pub overhead: Option<BigInt>,
    #[serde(with = "path")]
    pub work: PathBuf,
    pub state: State,
    pub assigned: bool,
    pub applied: (Amount, Amount),
    #[serde(rename = "diskMiB", skip_serializing_if = "Option::is_none")]
    pub disk_mib: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inodes: Option<Amount>,
    #[serde(rename = "expectedMiB", skip_serializing_if = "Option::is_none")]
    pub expected_mib: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_at: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "final")]
    pub final_usage: Option<FinalUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub growth: Option<Growth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowance: Option<Amount>,
    /// Set while a rollback left tenant directories on the tenant project.
    /// Older records stored the pin time as a JSON float; that still loads,
    /// and the next admission clears the field.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "rollback_pinned")]
    pub rollback_pinned: Option<bool>,
}

impl Project {
    pub(crate) fn new(project: BigInt, overhead: Option<BigInt>, work: &Path) -> Self {
        Self {
            project, overhead, work: work.to_owned(), state: State::New,
            assigned: false, applied: Default::default(), disk_mib: None, inodes: None,
            expected_mib: None, at: None, released_at: None, final_usage: None,
            growth: None, allowance: None, rollback_pinned: None,
        }
    }

    pub(crate) fn split(&self) -> bool {
        self.overhead.is_some()
    }

    pub(crate) fn limits(&self) -> Result<Limits> {
        let incomplete = || Error::Invalid("Quota record is missing its limits".into());
        Ok(Limits {
            disk_mib: self.disk_mib.clone().ok_or_else(incomplete)?,
            inodes: self.inodes.clone().ok_or_else(incomplete)?,
            expected_mib: self.expected_mib.clone(),
        })
    }

    pub(crate) fn set_limits(&mut self, limits: &Limits) {
        self.disk_mib = Some(limits.disk_mib.clone());
        self.inodes = Some(limits.inodes.clone());
        self.expected_mib = limits.expected_mib.clone();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default = "first_project", serialize_with = "integer::serialize", deserialize_with = "integer::deserialize_default")]
    pub next: BigInt,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::or_default")]
    pub fleets: IndexMap<String, Project>,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::or_default")]
    pub builds: IndexMap<String, Project>,
}

fn first_project() -> BigInt {
    FIRST_PROJECT_ID.into()
}

impl Default for Registry {
    fn default() -> Self {
        Self { next: first_project(), fleets: IndexMap::new(), builds: IndexMap::new() }
    }
}

pub type GrowthParts = IndexMap<String, Amount>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Growth {
    pub steps: Amount,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::or_default")]
    pub step_bytes: Amount,
    pub bytes: Amount,
    #[serde(default, deserialize_with = "multiplet_kernel::lenient::or_default")]
    pub parts: GrowthParts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Amount>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FinalUsage {
    pub bytes: Amount,
    pub inodes: Amount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overhead_bytes: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overhead_inodes: Option<Amount>,
}

/// A whole JSON number: an integer, or a float whose fractional part is zero
/// (`1000000.0`). Values past 2^53 stay exact because the text is parsed.
fn whole_bigint(value: &serde_json::Value) -> std::result::Result<BigInt, String> {
    let serde_json::Value::Number(number) = value else {
        return Err(format!("expected an integer, found {value}"));
    };
    let text = number.as_str();
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if !whole.is_empty() && fraction.bytes().all(|byte| byte == b'0') {
        if let Ok(value) = whole.parse::<BigInt>() {
            return Ok(value);
        }
    }
    Err(format!("expected an integer, found {number}"))
}

fn rollback_pinned<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Option<bool>, D::Error> {
    match Option::<serde_json::Value>::deserialize(de)? {
        None => Ok(None),
        Some(serde_json::Value::Bool(pinned)) => Ok(Some(pinned)),
        // Older records wrote a timestamp here; any finite timestamp means pinned.
        Some(serde_json::Value::Number(number)) => {
            let finite = number.as_i64().is_some()
                || number.as_u64().is_some()
                || number.as_f64().is_some_and(|value| value.is_finite());
            if finite {
                Ok(Some(true))
            } else {
                Err(serde::de::Error::custom(format!("rollback_pinned is not a finite timestamp: {number}")))
            }
        }
        Some(other) => Err(serde::de::Error::custom(format!("rollback_pinned must be a bool or a timestamp, found {other}"))),
    }
}

mod integer {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &BigInt, ser: S) -> std::result::Result<S::Ok, S::Error> {
        amount(value).serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<BigInt, D::Error> {
        whole_bigint(&serde_json::Value::deserialize(de)?).map_err(serde::de::Error::custom)
    }

    pub fn deserialize_default<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<BigInt, D::Error> {
        match Option::<serde_json::Value>::deserialize(de)? {
            None => Ok(first_project()),
            Some(value) => whole_bigint(&value).map_err(serde::de::Error::custom),
        }
    }
}

mod optional_integer {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<BigInt>, ser: S) -> std::result::Result<S::Ok, S::Error> {
        value.as_ref().map(amount).serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<BigInt>, D::Error> {
        match Option::<serde_json::Value>::deserialize(de)? {
            None => Ok(None),
            Some(value) => whole_bigint(&value).map(Some).map_err(serde::de::Error::custom),
        }
    }
}

mod path {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Path, ser: S) -> std::result::Result<S::Ok, S::Error> {
        ser.serialize_str(&crate::exports::text::fsdecode(value.as_os_str()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<PathBuf, D::Error> {
        let raw = String::deserialize(de)?;
        let path = crate::exports::text::fsencode(&raw).map_err(serde::de::Error::custom)?;
        Ok(crate::exports::system::lexical_path(Path::new(&path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(raw: &str) -> Project {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn production_records_load_whole_floats_nulls_and_rollback_timestamps() {
        let registry: Registry = serde_json::from_str(
            r#"{"next": 1000002.0, "fleets": null, "builds": null}"#,
        ).unwrap();
        assert_eq!(registry.next, 1_000_002.into());
        assert!(registry.fleets.is_empty() && registry.builds.is_empty());

        let pinned = project(r#"{
            "project": 1000001.0, "overhead": 1000000.0, "work": "/data/projects/a",
            "state": "active", "assigned": false, "applied": [0, 0],
            "rollback_pinned": 1710000000.5
        }"#);
        assert_eq!(pinned.project, 1_000_001.into());
        assert_eq!(pinned.overhead, Some(1_000_000.into()));
        assert_eq!(pinned.rollback_pinned, Some(true));

        let clear = project(r#"{
            "project": 1000001, "work": "/data/projects/a",
            "state": "stopped", "assigned": true, "applied": [1, 2],
            "rollback_pinned": null
        }"#);
        assert_eq!(clear.rollback_pinned, None);

        let growth: Growth = serde_json::from_str(
            r#"{"steps": 3, "step_bytes": null, "bytes": 9, "parts": null}"#,
        ).unwrap();
        assert_eq!(growth.step_bytes, Amount::default());
        assert!(growth.parts.is_empty());
    }

    #[test]
    fn fractional_project_ids_are_refused() {
        let raw = r#"{"project": 1000001.5, "work": "/w", "state": "active", "assigned": true, "applied": [0, 0]}"#;
        assert!(serde_json::from_str::<Project>(raw).is_err());
        assert!(serde_json::from_str::<Registry>(r#"{"next": 1.5}"#).is_err());
    }
}
