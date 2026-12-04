//! A fleet's record's `harness`: what the node knows of the fleet's harness. Kept here, below
//! every crate that reads it (admission, the cpuset burst, authority, the observer, the
//! launcher, release collection); the harness start, pause and stop write it, under the
//! fleet's lifecycle lock.
use crate::Result;
use multiplet_kernel::{fleet_record, permission::Permission, process::Identity};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Harness {
    /// The harness process last launched (the launcher names itself before it runs it).
    pub process: Option<Identity>,
    /// The permission it was launched under: a later epoch means it must stop.
    pub permission: Option<Permission>,
    /// The current or last pause of that process.
    pub checkpoint: Option<Checkpoint>,
    /// The runtime its agent journals were written by, and the release it ran from.
    pub pins: Option<Pins>,
    /// Its anonymous memory, measured when it was stopped (the next placement's minimum).
    pub memory: Option<Memory>,
    /// The start that widened the harness cpuset: current while that process lives.
    pub burst: Option<Burst>,
    /// The model-admission registry the fleet joined.
    pub admission: Option<Admission>,
}

impl fleet_record::Section for Harness {
    const KEY: &'static str = "harness";
}

/// A pause: the process it is for, the checkpoint's stamp before it, and how it went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Checkpoint {
    pub process: Option<Identity>,
    pub request_id: Option<String>,
    pub checkpoint_before: Option<Value>,
    pub started_monotonic: Option<f64>,
    pub requested: bool,
    pub forced: Option<Value>,
    pub checkpoint_after: Option<Value>,
}

/// `release` is none when the node has no versioned releases.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pins {
    pub identity: String,
    #[serde(default)]
    pub release: Option<String>,
    #[serde(default)]
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    #[serde(rename = "anonMiB", deserialize_with = "multiplet_kernel::lenient::int_or_zero")]
    pub anon_mib: i64,
    #[serde(default)]
    pub at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Burst {
    #[serde(default)]
    pub process: Option<Identity>,
    #[serde(default)]
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Admission {
    pub root: PathBuf,
    pub uid: String,
    pub registration: String,
}

/// The harness section of the fleet record.
pub fn read(work: &Path) -> Result<Harness> {
    Ok(fleet_record::read(work)?)
}

pub fn update<T>(work: &Path, change: impl FnOnce(&mut Harness) -> T) -> Result<T> {
    Ok(fleet_record::update(work, |held| Ok(change(held)))?)
}
