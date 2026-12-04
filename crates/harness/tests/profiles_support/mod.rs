//! Shared model-profile inputs and configuration helpers.
//!
//! Records cross the harness as `serde_json::Value` until `configure`, which parses a
//! [`NodeConfig`] and a [`Fleet`]. Admission still accepts a model object or a bare
//! endpoint URL, so [`cap`] keeps that argument as JSON.

#![allow(dead_code)]

use crate::common::sibling;
use harness::doc::{Affordance, Fleet, NodeConfig};
use harness::errors::{Error, Result};
use resources::admission;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use harness::doc::OfferedApp;

/// Convert a node-core value to JSON.
fn to_json_value(value: &nodecore::Value) -> Value {
    serde_json::from_str(&hostbase::doc::encode(value).expect("encodable")).expect("JSON")
}

pub mod stock;

pub const SECRET: &str = "sk-test-0123456789abcdef-never-logged";

pub fn inputs() -> Value {
    j(r#"{
  "gpu_node": {
    "service": {"user":"multiplet","port":8118},
    "egressSourceIp": "192.0.2.40",
    "controlRoot": "/data/multiplet/control",
    "hostRoot": "/data/multiplet/host",
    "goldenImage": "/data/multiplet/platform/golden.ext4",
    "kernel": "/data/multiplet/platform/vmlinux",
    "firecracker": "/data/multiplet/platform/firecracker",
    "jailer": "/data/multiplet/platform/jailer",
    "guestBoot": "/data/multiplet/app/platform/guest/agent-boot",
    "harnessBinary": "/data/multiplet/platform/agents",
    "appView": "/data/multiplet/app/runtime/views/multiplet/session.tsx",
    "tokenizer": "/data/multiplet/app/runtime/tokenizers/example-model.json",
    "capacity": {"cpu":64,"memoryMiB":262144,"vms":512},
    "hostReserveMiB": 16384,
    "vmOverheadMiB": 64,
    "memoryReclaim": {"enabled":true,"floorMiB":16384,"hysteresisMiB":4096,"countUnusedReservations":false,"maxTier":3},
    "harnessBaseMiB": 1024,
    "harnessFloorMiB": 512,
    "agentOverheadMiB": 16,
    "maxNewTokens": 12288,
    "harnessAdmission": 1280,
    "models": {"default":{"kind":"sglang","name":"example-model","url":"http://192.0.2.10:30000","ranks":8,"stream":false,"request_timeout_s":5400,"stall_s":5400,"sampling":{"temperature":0.6,"top_p":0.95}}},
    "harnessSummary": {"maxNewTokens":12288},
    "diskModel": "overlay"
  },
  "spec_count2": {"command":"Make the slowest query faster.","images":{"worker":{"base":"golden"}},"state":"running","model":{"profile":"default"},"priority":0,"vms":[{"image":"worker","memoryMiB":512,"id":"vm-0000","vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}},{"image":"worker","memoryMiB":512,"id":"vm-0001","vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"agent-0000","vm":"vm-0000"},{"id":"agent-0001","vm":"vm-0001"}],"lifetime":{"seconds":3600,"finish":"cold","warnings":[]}},
  "spec_count2_fold": {"command":"Make the slowest query faster.","images":{"worker":{"base":"golden"}},"apps":{"session":{"config":{"fold":{"c_hi":250000,"c_lo":40000}}}},"state":"running","model":{"profile":"default"},"priority":0,"vms":[{"image":"worker","memoryMiB":512,"id":"vm-0000","vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}},{"image":"worker","memoryMiB":512,"id":"vm-0001","vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"agent-0000","vm":"vm-0000"},{"id":"agent-0001","vm":"vm-0001"}],"lifetime":{"seconds":3600,"finish":"cold","warnings":[]}},
  "harness_keys": ["tokenizer","template","templateOptions","maxNewTokens","summary","admission","fold","adapters","prices","contextTokens","cache"]
}"#)
}

pub fn j(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().expect("a JSON object")
}

/// Shallow merge: keys in `changes` replace keys in `base`.
pub fn over(base: &Value, changes: &Value) -> Value {
    let mut out = object(base).clone();
    for (key, value) in object(changes) {
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

pub fn without(value: &Value, key: &str) -> Value {
    let mut out = object(value).clone();
    out.remove(key).unwrap_or_else(|| panic!("missing key {key}"));
    Value::Object(out)
}

pub fn except(value: &Value, keys: &[&str]) -> Value {
    Value::Object(
        object(value)
            .iter()
            .filter(|(key, _)| !keys.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

pub fn regex_search(pattern: &str, text: &str) -> bool {
    regex::Regex::new(pattern).unwrap().is_match(text)
}

#[track_caller]
pub fn assert_raises_regex<T: std::fmt::Debug>(result: Result<T>, pattern: &str) -> Error {
    match result {
        Ok(value) => panic!("control error not raised (pattern {pattern:?}); got {value:?}"),
        Err(error) => {
            assert!(error.is_control(), "not a control error: {error}");
            assert!(regex_search(pattern, &error.message), "{pattern:?} does not match {:?}", error.message);
            error
        }
    }
}

#[track_caller]
pub fn assert_raises_control<T: std::fmt::Debug>(result: Result<T>) -> Error {
    match result {
        Ok(value) => panic!("control error not raised; got {value:?}"),
        Err(error) => {
            assert!(error.is_control(), "not a control error: {error}");
            error
        }
    }
}

pub fn key_file(directory: &Path, mode: u32, name: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = directory.join("provider.env");
    std::fs::write(&path, format!("export {name}={SECRET}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path.to_str().unwrap().to_string()
}

pub fn chmod(path: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

pub fn chat_profile(key: &str, changes: &Value) -> Value {
    let mut base = j(r#"{
        "mode": "openai-chat",
        "url": "https://openrouter.ai/api/v1",
        "model": "z-ai/glm-4.6",
        "key_file": null,
        "key_name": "OPENROUTER_API_KEY",
        "request_timeout_s": 300,
        "sampling": {"temperature": 0.6, "top_p": 0.95},
        "provider_options": {"provider": {"order": ["z-ai"], "allow_fallbacks": false}},
        "maxNewTokens": 8192,
        "contextTokens": 1048576,
        "admission": 64
    }"#);
    base.as_object_mut().unwrap().insert("key_file".into(), Value::String(key.to_string()));
    over(&base, changes)
}

pub fn anthropic_profile(key: &str, changes: &Value) -> Value {
    let mut base = j(r#"{
        "mode": "anthropic",
        "model": "claude-sonnet-4-5",
        "key_file": null,
        "key_name": "OPENROUTER_API_KEY",
        "headers": {"anthropic-beta": "extended-thinking-example"},
        "provider_options": {"thinking": {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}},
                             "output_config": {"effort": "high"}},
        "cache_ttl": "5m",
        "maxNewTokens": 16000,
        "contextTokens": 1000000,
        "admission": 8
    }"#);
    base.as_object_mut().unwrap().insert("key_file".into(), Value::String(key.to_string()));
    over(&base, changes)
}

pub fn responses_profile(key: &str, changes: &Value) -> Value {
    let mut base = j(r#"{
        "mode": "responses",
        "model": "gpt-4.1",
        "key_file": null,
        "key_name": "OPENROUTER_API_KEY",
        "provider_options": {"reasoning": {"effort": "high", "context": "all_turns"}, "text": {"verbosity": "low"},
                             "prompt_cache_options": {"ttl": "30m"}},
        "retries": 3,
        "maxNewTokens": 16000,
        "contextTokens": 1000000,
        "prices": {"input": 2.5, "cacheRead": 0.1, "output": 10,
                   "longContext": {"above": 272000, "input": 5, "cacheRead": 0.2, "output": 15}},
        "admission": 8
    }"#);
    base.as_object_mut().unwrap().insert("key_file".into(), Value::String(key.to_string()));
    over(&base, changes)
}

pub fn deepseek() -> Value {
    j(r#"{
        "kind": "sglang",
        "name": "example-model",
        "url": "http://127.0.0.1:30001",
        "ranks": 4,
        "stream": false,
        "request_timeout_s": 5400,
        "stall_s": 5400,
        "sampling": {"temperature": 1.0, "top_p": 1.0},
        "tokenizer": "/data/multiplet/app/runtime/tokenizers/example-model.json",
        "template": "deepseek_v41",
        "templateOptions": {"reasoning_effort": "high"},
        "maxNewTokens": 16384,
        "summary": {"maxNewTokens": 8192},
        "admission": 256
    }"#)
}

/// `admission.cap`. `model` is a resolved model object or an endpoint URL string.
pub fn cap(config: &Value, model: Option<&Value>) -> Result<i64> {
    let capped = admission::cap(config, model).map_err(sibling::err)?;
    capped.as_i64().ok_or_else(|| Error::invalid(format!("admission cap is not an integer: {capped}")))
}

pub fn node_config(value: &Value) -> NodeConfig {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("node config: {error}"))
}

pub fn fleet_of(value: &Value) -> Fleet {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("fleet: {error}"))
}

pub fn encode(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).unwrap()
}

pub struct Env {
    pub tmp: tempfile::TempDir,
    pub work: tempfile::TempDir,
    pub host_root: tempfile::TempDir,
    pub key: String,
    pub host: harness::host::Host,
    pub inputs: Value,
    /// The installed Affordance binary (its build record names its features).
    pub runtime: String,
}

pub use crate::common::runtime;

impl Env {
    pub fn with(features: &[&str]) -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let key = key_file(tmp.path(), 0o600, "OPENROUTER_API_KEY");
        let (host, _) = crate::common::host(tmp.path());
        let runtime = runtime(tmp.path(), features);
        Env { tmp, work: tempfile::tempdir().unwrap(), host_root: tempfile::tempdir().unwrap(), key, host, inputs: inputs(), runtime }
    }

    /// A runtime without provider options.
    pub fn new() -> Env { Env::with(&[]) }

    /// A runtime with provider options.
    pub fn chat() -> Env { Env::with(&["model_provider_options"]) }

    /// A runtime with every feature: provider options, every model binding, run_command
    /// and dedicated workers.
    pub fn anthropic() -> Env { Env::with(&all_features()) }

    /// A node config naming this env's runtime (for the runtime feature checks).
    pub fn runtime_config(&self) -> NodeConfig {
        NodeConfig { harness_binary: Some(self.runtime.clone()), ..NodeConfig::default() }
    }

    pub fn work_name(&self) -> &str { self.work.path().to_str().unwrap() }
    pub fn host_name(&self) -> &str { self.host_root.path().to_str().unwrap() }
    pub fn tmp_name(&self) -> &str { self.tmp.path().to_str().unwrap() }

    pub fn gpu_node(&self) -> &Value { &self.inputs["gpu_node"] }
    pub fn current_profile(&self) -> &Value { &self.gpu_node()["models"]["default"] }

    pub fn platform(&self, profiles: &[(&str, Value)]) -> Value {
        let mut config = object(self.gpu_node()).clone();
        config.insert("hostRoot".into(), Value::String(self.host_name().to_string()));
        config.insert("harnessBinary".into(), Value::String(self.runtime.clone()));
        config.insert("appView".into(), Value::String(format!("{}/views/multiplet/session.tsx", self.work_name())));
        let models = config.get_mut("models").unwrap().as_object_mut().unwrap();
        for (name, profile) in profiles {
            models.insert((*name).to_string(), profile.clone());
        }
        Value::Object(config)
    }

    /// The named input spec with `model.profile` set, and an address for each VM.
    pub fn spec_value(&self, input: &str, profile: &str) -> (Value, Value) {
        let mut spec = self.inputs[input].clone();
        spec.as_object_mut().unwrap().insert("model".into(), serde_json::json!({ "profile": profile }));
        let mut addresses = Map::new();
        for (i, vm) in spec["vms"].as_array().unwrap().iter().enumerate() {
            let id = vm["id"].as_str().unwrap().to_string();
            addresses.insert(id, serde_json::json!({ "ip": format!("10.1.1.{}", i + 2) }));
        }
        (spec, Value::Object(addresses))
    }

    pub fn spec(&self, input: &str, profile: &str) -> (Fleet, Value) {
        let (spec, addresses) = self.spec_value(input, profile);
        (fleet_of(&spec), addresses)
    }

    pub fn configure(&self, config: &Value, profile: &str) -> Result<Affordance> {
        self.configure_in(&self.work.path().join("fleet"), config, profile)
    }

    pub fn configure_in(&self, work: &Path, config: &Value, profile: &str) -> Result<Affordance> {
        let (spec, addresses) = self.spec("spec_count2", profile);
        let parsed = node_config(config);
        std::fs::create_dir_all(work).unwrap();
        harness::harness::configure(&self.host, work, &spec, &serde_json::from_value(addresses.clone()).unwrap(), &parsed, None)
    }

    pub fn written_text(&self, name: &str) -> String {
        std::fs::read_to_string(self.work.path().join("fleet/runtime").join(name)).unwrap()
    }

    pub fn written(&self, name: &str) -> Value {
        serde_json::from_str(&self.written_text(name)).unwrap()
    }
}


fn offered_apps(value: &Value) -> BTreeMap<String, OfferedApp> {
    let Some(map) = value.as_object() else { return BTreeMap::new() };
    map.iter().map(|(name, app)| {
        let machine = app.get("machine").and_then(|item| item.as_str()).unwrap_or("optional").to_string();
        let view = app.get("view").and_then(|item| item.as_str()).unwrap_or("").to_string();
        let entry = app.get("entry").and_then(|item| item.as_str()).unwrap_or("Main").to_string();
        let description = app.get("description").and_then(|item| item.as_str()).map(str::to_string);
        (name.clone(), OfferedApp { view, entry, machine, description, props: Map::new() })
    }).collect()
}


/// Every runtime feature the harness asks about.
pub fn all_features() -> Vec<&'static str> {
    let mut features = vec!["model_provider_options", "run_command", "dedicated_worker"];
    features.extend(["anthropic", "responses"].iter().filter_map(|kind| harness::modelbackend::runtime_feature(kind)));
    features
}

/// Every runtime feature but `missing`.
pub fn all_but(missing: &str) -> Vec<&'static str> {
    all_features().into_iter().filter(|feature| *feature != missing).collect()
}
