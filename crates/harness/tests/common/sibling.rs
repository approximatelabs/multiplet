//! The sibling crate `resources` beside the harness, for tests that run admission and
//! the resource tree for real. JSON crosses that boundary; the harness stays typed.

#![allow(dead_code)]

use harness::doc::{Affordance, NodeConfig, ResolvedModel};
use harness::errors::{self, Error, Kind};
use resources::admission;
use resources::model::Profile;
type Id = resources::model::CpuId;
use resources::enforce;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A resources error as a harness error. Capacity stays a capacity refusal.
pub fn err(error: resources::error::Error) -> Error {
    use resources::error::Kind as K;
    if error.is(K::Capacity) {
        return errors::capacity(error.message);
    }
    if error.is(K::Control) {
        return Error::control(error.message);
    }
    if error.is(K::NotFound) {
        let mut out = Error::new(Kind::Io, error.message);
        out.errno = error.errno.or(Some(libc::ENOENT));
        return out;
    }
    if error.is(K::Io) {
        let mut out = Error::new(Kind::Io, error.message);
        out.errno = error.errno;
        return out;
    }
    if error.is(K::Invalid) || matches!(error.kind, K::Invalid) {
        return Error::invalid(error.message);
    }
    Error::other(error.message)
}

fn value_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).expect("record serializes")
}

/// Compute the admission cap for the node config and optional resolved model.
pub fn cap(config: &NodeConfig, model: Option<&ResolvedModel>) -> harness::errors::Result<i64> {
    let config = value_of(config);
    let model = model.map(value_of);
    let capped = admission::cap(&config, model.as_ref()).map_err(err)?;
    capped.as_i64().ok_or_else(|| Error::invalid(format!("admission cap is not an integer: {capped}")))
}

/// Resolve the admission endpoint root for the node config and model.
pub fn endpoint_root(config: &NodeConfig, model: &ResolvedModel) -> harness::errors::Result<Option<PathBuf>> {
    admission::endpoint_root(&value_of(config), &value_of(model)).map_err(err)
}

/// Read the current per-rank load for the endpoint, optionally excluding `work`.
pub fn rank_load(config: &NodeConfig, model: &ResolvedModel, work: Option<&Path>) -> harness::errors::Result<Option<Vec<i64>>> {
    let load = admission::rank_load(&value_of(config), &value_of(model), work).map_err(err)?;
    load.map(|items| items.iter().map(|item| item.as_i64().ok_or_else(|| Error::invalid("rank load is not an integer"))).collect()).transpose()
}

/// Filter active admission members as of `now`.
pub fn live_members(members: &Value, now: f64) -> harness::errors::Result<Map<String, Value>> {
    admission::live_members(members, now).map_err(err)
}

/// Place agents across model ranks using prior assignments, load, and weights.
pub fn place_ranks(agent_ids: &[String], ranks: i64, prior: &BTreeMap<String, i64>, load: Option<&[i64]>, seed: &str, weights: Option<&BTreeMap<String, i64>>) -> harness::errors::Result<BTreeMap<String, i64>> {
    let prior_value = Value::Object(prior.iter().map(|(key, value)| (key.clone(), Value::from(*value))).collect());
    let load_value: Option<Vec<Value>> = load.map(|items| items.iter().copied().map(Value::from).collect());
    let weights_value = weights.map(|map| Value::Object(map.iter().map(|(key, value)| (key.clone(), Value::from(*value))).collect()));
    let placed = admission::place_ranks(agent_ids, ranks, Some(&prior_value), load_value.as_deref(), seed, weights_value.as_ref()).map_err(err)?;
    placed.into_iter().map(|(key, value)| Ok((key, value.as_i64().ok_or_else(|| Error::invalid("placed rank is not an integer"))?))).collect()
}

/// Prepare admission state and return the inflight count the harness should run.
pub fn prepare(uid: &str, work: &Path, config: &NodeConfig, applied: &Affordance, permission: Option<&Value>) -> harness::errors::Result<Option<i64>> {
    let prepared = admission::prepare(uid, work, &value_of(config), &value_of(applied), None, permission).map_err(err)?;
    prepared.map(|value| value.as_i64().ok_or_else(|| Error::invalid("prepared inflight is not an integer"))).transpose()
}

/// Refresh observed admission state under `root`.
pub fn refresh_observed(root: &Path) -> harness::errors::Result<()> { admission::refresh_observed(root).map_err(err) }

/// Summarize cache state from the registry and live members.
pub fn cache_state(registry: &Value, members: &Map<String, Value>) -> harness::errors::Result<Value> {
    admission::cache_state(registry, members).map_err(err)
}

/// Build a resource profile from `config`.
pub fn profile(config: &NodeConfig) -> harness::errors::Result<Profile> {
    Profile::from_config(&value_of(config)).map_err(err)
}

/// The resource layout over a harness root in a temporary directory, and what its files
/// held after the test set them up (``written`` is what changed since).
pub struct ResHost {
    pub host: resources::host::Host,
    pub harness_cg: PathBuf,
    before: Mutex<Vec<(PathBuf, String)>>,
}

fn files(root: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() { found.extend(files(&path)); } else if let Ok(text) = std::fs::read_to_string(&path) { found.push((path, text)); }
    }
    found.sort();
    found
}

impl ResHost {
    /// The files below the harness root that changed since this host was made.
    pub fn written(&self) -> Vec<(PathBuf, String)> {
        let before = self.before.lock().unwrap();
        files(&self.harness_cg).into_iter().filter(|file| !before.contains(file)).collect()
    }
    /// What the test itself wrote is not what the code under test wrote.
    pub fn settled(&self) { *self.before.lock().unwrap() = files(&self.harness_cg); }
}

/// The resource layout over a harness root, and what its files held.
pub fn res_host(tmp: &Path, root: &Path) -> ResHost {
    let cgroup_fs = tmp.join("sysfs-cgroup");
    std::fs::create_dir_all(&cgroup_fs).unwrap();
    std::fs::write(cgroup_fs.join("cpuset.cpus.effective"), "0-255").unwrap();
    let meminfo = tmp.join("meminfo");
    std::fs::write(&meminfo, format!("MemTotal: {} kB\n", 4u64 << 30)).unwrap();
    let host = resources::host::Host { cg: tmp.join("no-vm-pool"), vms_root: tmp.join("no-service"), harness_cg: root.to_path_buf(),
        ..resources::host::Host::under(&cgroup_fs, &meminfo) };
    ResHost { host, harness_cg: root.to_path_buf(), before: Mutex::new(files(root)) }
}

/// Report whether `work` is currently bursting.
pub fn bursting(_res: &ResHost, work: &Path) -> bool { enforce::bursting(work.to_str()) }

/// Write the cgroup hierarchy using a plain writer.
pub fn hierarchy(res: &ResHost, vm_root: &Path, harness_root: &Path, records: &Value, profile: &Profile, memory_nodes: &[i64]) -> harness::errors::Result<()> {
    let nodes: Vec<Id> = memory_nodes.iter().map(|n| Id::try_from(*n).unwrap()).collect();
    let records = records.as_object().ok_or_else(|| Error::invalid("hierarchy records must be an object"))?;
    enforce::hierarchy(&res.host, vm_root, harness_root, records, profile, Some(&nodes)).map_err(err)
}
