//! Records the harness reads and writes. Free-form user JSON stays a `serde_json::Value`
//! only where another crate owns the schema (a permission, a release, an app config blob)
//! or the field is an open map the operator wrote.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::errors::Result;

pub type Obj = Map<String, Value>;

pub use multiplet_spec::normalized::{
    AgentSpec as SpecAgent, AgentStart, ImageSpec as Image, ModelRef,
    NormalizedFleet as Fleet, VmSpec as Vm, VolumeScope, VolumeSpec,
};

/// The node's platform document. Unknown fields round-trip so admission still sees them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeConfig {
    #[serde(default, rename = "appView", skip_serializing_if = "Option::is_none")]
    pub app_view: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub apps: Obj,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub models: Obj,
    #[serde(default, rename = "harnessRuntime", skip_serializing_if = "Map::is_empty")]
    pub harness_runtime: Obj,
    #[serde(default, rename = "harnessSummary", skip_serializing_if = "Map::is_empty")]
    pub harness_summary: Obj,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    #[serde(default, rename = "maxNewTokens", deserialize_with = "kernel::lenient::opt_int", skip_serializing_if = "Option::is_none")]
    pub max_new_tokens: Option<i64>,
    #[serde(default, rename = "hostRoot", skip_serializing_if = "Option::is_none")]
    pub host_root: Option<String>,
    #[serde(default, rename = "harnessBinary", skip_serializing_if = "Option::is_none")]
    pub harness_binary: Option<String>,
    #[serde(default, rename = "controlRoot", skip_serializing_if = "Option::is_none")]
    pub control_root: Option<String>,
    #[serde(default, rename = "inferenceCpus", skip_serializing_if = "Vec::is_empty")]
    pub inference_cpus: Vec<i64>,
    #[serde(default, rename = "resourceContract", skip_serializing_if = "Option::is_none")]
    pub resource_contract: Option<Value>,
    #[serde(flatten)]
    pub rest: Obj,
}

/// Where an agent's shell runs. `target` and `known_hosts` are JSON null when the agent has no VM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShellBinding {
    pub target: Option<String>,
    pub key: String,
    pub known_hosts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<Value>,
}

/// The runtime a fleet's journals were written by (its record's `harness.pins`).
pub use resources::harness_record::Pins;

/// A process the node started (shared with every crate that records one).
pub use kernel::process::Identity as ProcessId;

/// One operator request posted into the fleet outbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperatorRequest {
    pub request_id: String,
    pub text: String,
    #[serde(default)]
    pub targets: Vec<String>,
}

/// What an outbox append returns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Posted {
    pub seq: i64,
    pub at: f64,
    pub duplicate: bool,
}

/// `runtime/address-guard.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddressGuard {
    pub at: f64,
}

/// An agent entry written into affordance.json. Absent fields are omitted; the channel hub
/// writes `model: null`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeployedAgent {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    /// Multiplet's own position of the agent; not part of contract 9's instance, never written.
    #[serde(default, skip_serializing)]
    pub index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_new: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_prompt: Option<i64>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub props: Obj,
    #[serde(default)]
    pub machines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_worker: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppRef {
    pub view: String,
    pub entry: String,
    pub tokenizer: String,
}

/// Retry policy written into a model binding. `for_s` is `"forever"` or a number of seconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Retry {
    pub for_s: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_s: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Value>,
}

/// The model client configuration written into affordance.json. Harness-only profile fields
/// (tokenizer, fold, prices, cache) are not part of it; template and context are.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedModel {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<Obj>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<Obj>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_s: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranks: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_s: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<Obj>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, rename = "template_options", skip_serializing_if = "Option::is_none")]
    pub template_options: Option<Obj>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
}

/// The deployment written to runtime/affordance.json, once per start (see `configure`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Affordance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    pub app: AppRef,
    pub model: ResolvedModel,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub models: Obj,
    pub machines: Obj,
    /// Affordance contract 9 names them `instances`; files written before read `agents`.
    #[serde(rename = "instances", alias = "agents")]
    pub agents: Vec<DeployedAgent>,
    pub dir: String,
    pub workers: i64,
    pub model_threads: i64,
    pub exec_threads: i64,
    pub model_inflight: i64,
    pub max_wall_s: i64,
    pub call_timeout_s: i64,
    pub replay: String,
    pub restore_concurrency: i64,
}

/// runtime/models.json. Names a profile's model and tokenizer file, never a secret path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelsFile {
    pub fleet_profile: String,
    pub profiles: Obj,
    pub bindings: Obj,
    pub agents: Obj,
}

/// A build identity sidecar (`<binary>.build.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildIdentity {
    #[serde(default)]
    pub binary_sha256: Option<String>,
    #[serde(default)]
    pub vendor: Option<Vendor>,
    #[serde(flatten)]
    pub rest: Obj,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Vendor {
    #[serde(default)]
    pub runtime_features: Vec<String>,
    #[serde(flatten)]
    pub rest: Obj,
}

/// What `harness_settings` returns for one profile.
#[derive(Clone, Debug, PartialEq)]
pub struct HarnessSettings {
    pub tokenizer: String,
    pub max_new: i64,
    pub template: String,
    pub template_options: Obj,
    pub props: Obj,
    pub max_prompt: Option<i64>,
}

/// Summary render options written into each agent's props.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SummaryProps {
    pub max_new: i64,
    pub sampling: Obj,
}

/// An inline app the spec materializes (`view`, `entry`, `machine`, `props`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InlineApp {
    #[serde(default)]
    pub view: Option<String>,
    #[serde(default)]
    pub entry: String,
    #[serde(default)]
    pub machine: String,
    #[serde(default)]
    pub props: Obj,
    #[serde(flatten)]
    pub rest: Obj,
}

/// An app the node offers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OfferedApp {
    pub view: String,
    pub entry: String,
    pub machine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub props: Obj,
}

/// Server pool sizes fetched from `/get_server_info` or remembered in server.json.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ServerInfo {
    #[serde(default, rename = "tokensPerRank", deserialize_with = "kernel::lenient::opt_int")]
    pub tokens_per_rank: Option<i64>,
    #[serde(default, rename = "prefixTailsPerRank", deserialize_with = "kernel::lenient::opt_int")]
    pub prefix_tails_per_rank: Option<i64>,
    #[serde(default, deserialize_with = "kernel::lenient::opt_int")]
    pub ranks: Option<i64>,
    #[serde(default)]
    pub at: Option<f64>,
    #[serde(flatten)]
    pub rest: Obj,
}

/// A cache reservation or a member's charge, as registry.json stores it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Charge {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_tokens: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_agents: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_rank_tokens: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starter: Option<ProcessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<f64>,
    #[serde(flatten)]
    pub rest: Obj,
}

/// The endpoint registry this crate shares with admission. Unknown fields are kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Registry {
    #[serde(default)]
    pub reservations: Obj,
    #[serde(default)]
    pub members: Obj,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<Value>,
    #[serde(flatten)]
    pub rest: Obj,
}

/// The part of a model grant the cache budget reads.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Grant {
    #[serde(default, rename = "cacheShare")]
    pub cache_share: Option<f64>,
    #[serde(default)]
    pub total: Option<GrantTotal>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct GrantTotal {
    #[serde(default, rename = "cacheShare")]
    pub cache_share: Option<f64>,
}

/// Write a deployment for the runtime's run command, which expands dollars in string values.
pub fn write_run_config(path: &std::path::Path, deployment: &impl Serialize) -> Result<()> {
    fn escape(value: &mut Value) {
        match value {
            Value::String(text) if text.contains('$') => *text = text.replace('$', "$$"),
            Value::Array(items) => items.iter_mut().for_each(escape),
            Value::Object(map) => map.values_mut().for_each(escape),
            _ => {}
        }
    }
    let mut deployment = serde_json::to_value(deployment)?;
    escape(&mut deployment);
    crate::system::atomic_json(path, &deployment)
}

/// Sorted, spaced, ASCII-escaped JSON: the bytes hashed into a runtime pin and the
/// environment block shown to an agent. Same encoder the fleet already has on disk.
pub fn sorted_text(value: &impl Serialize) -> Result<String> {
    let text = serde_json::to_string(value)?;
    multiplet_spec::json::rewrite(&text, true, true, false).map_err(crate::errors::spec_error)
}

/// Compact JSON, ASCII-escaped, for the runtime-config byte budget.
pub fn compact_chars(value: &impl Serialize) -> Result<i64> {
    let text = serde_json::to_string(value)?;
    let dumped = multiplet_spec::json::rewrite(&text, false, true, true).map_err(crate::errors::spec_error)?;
    Ok(dumped.chars().count() as i64)
}

#[cfg(test)]
mod record_contract {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_model_profiles_preserve_partial_rows_and_unknown_values() {
        let record = json!({"fleet_profile":"d","profiles":{"p":{},"q":{"extra":1}},"bindings":{"a":4},"agents":{"b":null}});
        assert_eq!(serde_json::to_value(ModelsFile::deserialize(&record).unwrap()).unwrap(), record);
    }

    #[test]
    fn fleet_resources_and_historical_machine_records_decode_cleanly() {
        let fleet = Fleet::deserialize(&json!({"vms":[{"id":"w","vcpu":2,"memoryMiB":512}],"volumes":{"x":{"readOnly":true,"mount":"/x"}}})).unwrap();
        assert_eq!(fleet.vms[0].vcpu.as_u64(), Some(2));
        assert!(crate::spec::session_intro(1, true, &fleet.volumes).unwrap().1.contains("a read-only dataset"));
        let agent = DeployedAgent::deserialize(&json!({"id":"w","model":{"vendor":1},"capabilities":[]})).unwrap();
        assert_eq!(agent.model, Some(json!({"vendor":1})));
    }
}
