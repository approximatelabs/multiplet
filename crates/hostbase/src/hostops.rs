//! The host operation contract: what the node asks the host service (one request type
//! per operation) and what the host answers (one result type per operation).
//!
//! Both sides of the host socket use these types: the controller builds a request and
//! serialises it, and the host checks what it receives against them. The JSON on the wire
//! (a job's `request.json` and `result.json`, written with sorted keys) is what these
//! types serialise to: a request's digest is taken over those bytes.
//!
//! Records the host passes through without reading (an operation's payload, the fleet
//! document) keep any field this contract does not name.

use serde::de::{DeserializeOwned, Error as _};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub use crate::records::PROTOCOL;
pub use kernel::permission::Permission;

/// Wire version of host execution receipts.
pub const CONTROL_VERSION: u64 = 1;

/// How the controller treats a failed host job: transient faults map to `Unavailable`,
/// capacity shortfalls to `Capacity`, preempted/stale grants to `StopPreempted`, and
/// non-resumable fleets to `NotResumable`.
pub fn failure_code(exc: &crate::errors::Error) -> FailureCode {
    if exc.is_transient_fault() {
        return FailureCode::Unavailable;
    }
    match exc.kind() {
        kernel::Kind::Refused => FailureCode::GateRefused,
        kernel::Kind::Capacity => FailureCode::Capacity,
        kernel::Kind::Preempted | kernel::Kind::Stale => FailureCode::StopPreempted,
        kernel::Kind::NotResumable => FailureCode::NotResumable,
        _ => FailureCode::ProviderFailure,
    }
}

/// The fields of an open record this contract does not name, as received.
pub type Rest = Map<String, Value>;

fn take<T: DeserializeOwned, E: serde::de::Error>(fields: &mut Map<String, Value>, key: &'static str) -> Result<T, E> {
    let value = fields.remove(key).unwrap_or(Value::Null);
    serde_json::from_value(value).map_err(|e| E::custom(format!("{key}: {e}")))
}

/// A record whose named fields are typed and whose other fields are kept as received.
/// Fields are read straight from the JSON map: serde's buffered `flatten` loses
/// arbitrary-precision numbers. A named field that is null is left out.
macro_rules! open_record {
    (@field $map:ident, $key:literal, $value:expr) => { $map.serialize_entry($key, &$value)? };
    (@field $map:ident, $key:literal, $value:expr, some) => {
        if let Some(value) = &$value { $map.serialize_entry($key, value)?; }
    };
    (@field $map:ident, $key:literal, $value:expr, finite) => {
        if $value.is_finite() { $map.serialize_entry($key, &$value)?; }
    };
    (@field $map:ident, $key:literal, $value:expr, nonnull) => {
        if let Some(value) = $value.as_ref().filter(|v| !v.is_null()) { $map.serialize_entry($key, value)?; }
    };
    ($(#[$meta:meta])* $name:ident { $($(#[$fmeta:meta])* $field:ident: $ty:ty => $key:literal $(when $present:ident)?),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct $name {
            $($(#[$fmeta])* pub $field: $ty,)+
            pub rest: Rest,
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
                let mut fields = Map::deserialize(input)?;
                Ok(Self {
                    $($field: take(&mut fields, $key)?,)+
                    rest: fields,
                })
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
                let mut map = output.serialize_map(None)?;
                $(open_record!(@field map, $key, self.$field $(, $present)?);)+
                for (key, value) in &self.rest {
                    if !matches!(key.as_str(), $($key)|+) { map.serialize_entry(key, value)?; }
                }
                map.end()
            }
        }
    };
}

/// The run folder's policy record, frozen into every operation. The host stores it with
/// the run; it reads none of its fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub execution_record: Cow<'static, str>,
    pub submission: Cow<'static, str>,
    pub setup_internet: bool,
    pub resume_harness: Cow<'static, str>,
    pub incompatible_resume: Cow<'static, str>,
    pub agent_removal: Cow<'static, str>,
    pub replacement_workspace: Cow<'static, str>,
    pub delivery: Cow<'static, str>,
    pub customer_hardware_restore: bool,
    pub redaction: bool,
    pub retention: Cow<'static, str>,
    pub external_alerts: bool,
}

pub const POLICY: Policy = Policy {
    execution_record: Cow::Borrowed("cumulative"),
    submission: Cow::Borrowed("launch_only"),
    setup_internet: true,
    resume_harness: Cow::Borrowed("current_version_best_effort"),
    incompatible_resume: Cow::Borrowed("start_from_files_on_current_runtime"),
    agent_removal: Cow::Borrowed("cancel_wait_keep_vm_processes"),
    replacement_workspace: Cow::Borrowed("reuse_healthy_vm"),
    delivery: Cow::Borrowed("complete_inspectable_data"),
    customer_hardware_restore: false,
    redaction: false,
    retention: Cow::Borrowed("indefinite"),
    external_alerts: false,
};

open_record!(
    /// The stored fleet document: the normalized spec under `spec`. The host upgrades
    /// and normalizes it itself, so the rest of the document passes through as received.
    FleetDocument { spec: Map<String, Value> => "spec" }
);

// ------------------------------------------------------------------ lifecycle payloads

open_record!(StartPayload {
    /// The fleet ran before: its agents resume their work.
    resume: Option<bool> => "resume" when some,
});

open_record!(StopPayload {
    /// `cold` (the only strategy the host runs) or the spec's `lifetime.finish`.
    strategy: Option<String> => "strategy" when some,
    reason: Option<String> => "reason" when some,
});

open_record!(ReconcilePayload {
    /// `harness`: restart the harness even when nothing else changed.
    restart: Option<String> => "restart" when some,
});

open_record!(RecoverPayload {
    /// The observation the recovery acts on (its `issues`).
    observation: Option<Map<String, Value>> => "observation" when some,
});

open_record!(MessagePayload {
    targets: Option<Vec<String>> => "targets" when some,
    text: Option<String> => "text" when some,
    request_id: Option<Value> => "request_id" when nonnull,
});

open_record!(
    /// One message of a batch: its own operation's id, then its payload.
    BatchedMessage {
        operation_id: String => "operation_id",
        targets: Option<Vec<String>> => "targets" when some,
        text: Option<String> => "text" when some,
        request_id: Option<Value> => "request_id" when nonnull,
    }
);

open_record!(MessagesPayload { messages: Vec<BatchedMessage> => "messages" });

open_record!(
    /// The build VM's size.
    Sizing {
        vcpu: Option<i64> => "vcpu" when some,
        cpu_quota: Option<i64> => "cpuQuota" when some,
        memory_mib: Option<i64> => "memoryMiB" when some,
    }
);

open_record!(
    /// The images of a build: `tags` (image name -> content tag), `build` (the names to
    /// build; the others are copied from the store).
    BuildPayload {
        internet: Option<bool> => "internet" when some,
        tags: BTreeMap<String, String> => "tags",
        build: Vec<String> => "build",
        sizing: Option<Sizing> => "sizing" when some,
    }
);

/// A lifecycle operation's kind and its payload.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Lifecycle {
    Start(StartPayload),
    Stop(StopPayload),
    Reconcile(ReconcilePayload),
    Recover(RecoverPayload),
    Message(MessagePayload),
    Messages(MessagesPayload),
    Build(BuildPayload),
}

impl Lifecycle {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Start(_) => "start",
            Self::Stop(_) => "stop",
            Self::Reconcile(_) => "reconcile",
            Self::Recover(_) => "recover",
            Self::Message(_) => "message",
            Self::Messages(_) => "messages",
            Self::Build(_) => "build",
        }
    }

    /// The payload of an operation of `kind`.
    pub fn of(kind: &str, payload: Value) -> serde_json::Result<Self> {
        use serde_json::from_value as typed;
        Ok(match kind {
            "start" => Self::Start(typed(payload)?),
            "stop" => Self::Stop(typed(payload)?),
            "reconcile" => Self::Reconcile(typed(payload)?),
            "recover" => Self::Recover(typed(payload)?),
            "message" => Self::Message(typed(payload)?),
            "messages" => Self::Messages(typed(payload)?),
            "build" => Self::Build(typed(payload)?),
            other => return Err(serde_json::Error::custom(format!("unknown lifecycle operation {other:?}"))),
        })
    }

}

/// A frozen operation on one fleet: its identity, the inputs frozen when it was queued
/// (workspace, fleet, revision, permission) and its payload.
#[derive(Clone, Debug, PartialEq)]
pub struct Operation {
    pub operation_id: String,
    pub workspace: PathBuf,
    pub fleet_uid: String,
    pub spec: FleetDocument,
    pub operation: Lifecycle,
    pub policy: Policy,
    pub effect_id: Option<String>,
    pub generation: Option<i64>,
    pub permission: Option<Permission>,
}

/// The frozen context of an operation row (canonical JSON): the fields of an `Operation`
/// besides its identity and payload.
#[derive(Deserialize)]
struct Context {
    workspace: PathBuf,
    fleet_uid: String,
    spec: FleetDocument,
    policy: Policy,
    #[serde(default)]
    effect_id: Option<String>,
    #[serde(default)]
    generation: Option<i64>,
    #[serde(default)]
    permission: Option<Permission>,
}

impl Operation {
    /// The operation an operations row stands for: its id, kind, frozen context and
    /// payload (both JSON text).
    /// A policy field missing from the frozen context (a row frozen by a release before
    /// the field existed) is completed with the value it has had since: every release
    /// froze the current values.
    pub fn from_row(id: &str, kind: &str, context: &str, payload: &str) -> serde_json::Result<Self> {
        let mut context: Value = serde_json::from_str(context)?;
        if let (Some(frozen), Value::Object(current)) = (context.get_mut("policy").and_then(Value::as_object_mut), serde_json::to_value(&POLICY)?) {
            for (key, value) in current {
                frozen.entry(key).or_insert(value);
            }
        }
        let context: Context = serde_json::from_value(context)?;
        Ok(Self {
            operation_id: id.to_owned(),
            workspace: context.workspace,
            fleet_uid: context.fleet_uid,
            spec: context.spec,
            operation: Lifecycle::of(kind, serde_json::from_str(payload)?)?,
            policy: context.policy,
            effect_id: context.effect_id,
            generation: context.generation,
            permission: context.permission,
        })
    }
}

impl Serialize for Operation {
    fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        let mut map = output.serialize_map(None)?;
        map.serialize_entry("protocol", PROTOCOL)?;
        map.serialize_entry("operation_id", &self.operation_id)?;
        map.serialize_entry("operation", self.operation.kind())?;
        map.serialize_entry("workspace", &self.workspace)?;
        map.serialize_entry("fleet_uid", &self.fleet_uid)?;
        map.serialize_entry("spec", &self.spec)?;
        map.serialize_entry("payload", &self.operation)?;
        map.serialize_entry("policy", &self.policy)?;
        if let Some(effect_id) = &self.effect_id {
            map.serialize_entry("effect_id", effect_id)?;
        }
        if let Some(generation) = &self.generation {
            map.serialize_entry("generation", generation)?;
        }
        if let Some(permission) = &self.permission {
            map.serialize_entry("permission", permission)?;
        }
        map.end()
    }
}

#[derive(Deserialize)]
struct OperationFields {
    operation_id: String,
    operation: String,
    workspace: PathBuf,
    fleet_uid: String,
    spec: FleetDocument,
    payload: Value,
    policy: Policy,
    #[serde(default)]
    effect_id: Option<String>,
    #[serde(default)]
    generation: Option<i64>,
    #[serde(default)]
    permission: Option<Permission>,
}

impl Operation {
    fn from_fields(fields: OperationFields) -> serde_json::Result<Self> {
        if !fields.generation.is_none_or(|g| g >= 1) {
            return Err(serde_json::Error::custom("driver request generation must be a positive integer"));
        }
        if let Some(permission) = &fields.permission {
            permission.validate().map_err(|e| serde_json::Error::custom(e.message))?;
        }
        Ok(Self {
            operation: Lifecycle::of(&fields.operation, fields.payload).map_err(|e| serde_json::Error::custom(format!("payload: {e}")))?,
            operation_id: fields.operation_id,
            workspace: fields.workspace,
            fleet_uid: fields.fleet_uid,
            spec: fields.spec,
            policy: fields.policy,
            effect_id: fields.effect_id,
            generation: fields.generation,
            permission: fields.permission,
        })
    }
}

// ------------------------------------------------------------------ other requests

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StorageAction {
    Stopped,
    Start,
    Delete,
    Verified,
    Status,
    Forget,
    VerifyForget,
}

/// A fleet's run data: the controller tells the host's record of a stop, a start, a
/// deletion or a verified copy, reads it, or forgets the fleet's files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Storage {
    pub action: StorageAction,
    pub workspace: PathBuf,
    /// The fleet's id in node state file names.
    pub fleet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    /// `verified`: the archive version a copy verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<u64>,
    /// `forget`: count what would go, remove nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    /// `verify-forget`: the host paths a forget removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub former: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportsAction {
    Mount,
    LetGo,
}

/// A stopped fleet's images: mounted for a reader, let go when it is done.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Exports {
    pub action: ExportsAction,
    pub workspace: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatasetsAction {
    Image,
    Seal,
    Release,
}

/// A dataset version's export image: made, sealed read-only, or released before removal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Datasets {
    pub action: DatasetsAction,
    /// The version's SHA256.
    pub digest: String,
    /// `image` and `seal` carry one, so a replay after a host timeout is the same request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// The socket transport's monotonic deadline for a replayed request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImagesAction {
    Evict,
    Status,
}

/// The image store: delete an evicting tag's bytes (as root), or list the evicting tags.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Images {
    pub action: ImagesAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// One observation of a running fleet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Observe {
    pub workspace: PathBuf,
    pub spec: FleetDocument,
    pub fleet_uid: String,
    /// The memory events already seen (their sequence number).
    pub memory_after_seq: i64,
}

/// The jobs that ended after byte `after` of the host's log of ended jobs (none and the
/// log's end for a negative `after`), waiting up to `wait_s` for one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Await {
    pub after: i64,
    pub wait_s: f64,
}

/// Request to sleep one VM or all sleep-enabled VMs of a fleet workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSleep {
    pub workspace: PathBuf,
    #[serde(default)]
    pub uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_id: Option<String>,
    #[serde(default)]
    pub force: bool,
}

/// One VM skipped by a `vm_sleep` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedVm {
    pub vm: String,
    pub reason: String,
}

/// Reply to a `vm_sleep` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSleepAnswer {
    pub ok: bool,
    pub slept: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedVm>,
}

/// Request to wake one or more sleeping VMs of a fleet workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmWake {
    pub workspace: PathBuf,
    #[serde(default)]
    pub uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vm_ids: Vec<String>,
}

/// Reply to a `vm_wake` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmWakeAnswer {
    pub ok: bool,
    pub woke: Vec<String>,
    pub elapsed_ms: u64,
}

/// Request to set (`ttl_s > 0`) or clear (`ttl_s == 0`) an idle-sleep inhibit lease on a VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmInhibit {
    pub workspace: PathBuf,
    pub vm_id: String,
    #[serde(default)]
    pub ttl_s: u64,
    #[serde(default)]
    pub reason: String,
}

/// Reply to a `vm_inhibit` request when setting a lease.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmInhibitAnswer {
    pub expires_at: f64,
    pub reason: String,
}

/// One request to the host service.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Capabilities,
    Await(Await),
    Observe(Observe),
    Storage(Storage),
    Exports(Exports),
    Unmounts,
    Datasets(Datasets),
    Images(Images),
    VmSleep(VmSleep),
    VmWake(VmWake),
    VmInhibit(VmInhibit),
    Operation(Operation),
}

impl Request {
    pub fn operation(&self) -> &'static str {
        match self {
            Self::Capabilities => "capabilities",
            Self::Await(_) => "await",
            Self::Observe(_) => "observe",
            Self::Storage(_) => "storage",
            Self::Exports(_) => "exports",
            Self::Unmounts => "unmounts",
            Self::Datasets(_) => "datasets",
            Self::Images(_) => "images",
            Self::VmSleep(_) => "vm_sleep",
            Self::VmWake(_) => "vm_wake",
            Self::VmInhibit(_) => "vm_inhibit",
            Self::Operation(op) => op.operation.kind(),
        }
    }
}

impl Serialize for Request {
    fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        let fields = match self {
            Self::Operation(op) => return op.serialize(output),
            Self::Capabilities | Self::Unmounts => Ok(Value::Object(Map::new())),
            Self::Await(r) => serde_json::to_value(r),
            Self::Observe(r) => serde_json::to_value(r),
            Self::Storage(r) => serde_json::to_value(r),
            Self::Exports(r) => serde_json::to_value(r),
            Self::Datasets(r) => serde_json::to_value(r),
            Self::Images(r) => serde_json::to_value(r),
            Self::VmSleep(r) => serde_json::to_value(r),
            Self::VmWake(r) => serde_json::to_value(r),
            Self::VmInhibit(r) => serde_json::to_value(r),
        }
        .map_err(serde::ser::Error::custom)?;
        let mut map = output.serialize_map(None)?;
        map.serialize_entry("protocol", PROTOCOL)?;
        map.serialize_entry("operation", self.operation())?;
        for (key, value) in fields.as_object().into_iter().flatten() {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let mut fields = Map::deserialize(input)?;
        let Some(operation) = fields.get("operation").and_then(Value::as_str).map(str::to_owned) else {
            return Err(D::Error::missing_field("operation"));
        };
        let protocol = fields.remove("protocol");
        let sleep_op = matches!(operation.as_str(), "vm_sleep" | "vm_wake" | "vm_inhibit");
        if protocol.as_ref().and_then(Value::as_str) != Some(PROTOCOL) && !(sleep_op && protocol.is_none()) {
            return Err(D::Error::custom("invalid driver protocol"));
        }
        let rest = |mut fields: Map<String, Value>| {
            fields.remove("operation");
            Value::Object(fields)
        };
        use serde_json::from_value;
        match operation.as_str() {
            "capabilities" => Ok(Request::Capabilities),
            "unmounts" => Ok(Request::Unmounts),
            "await" => from_value(rest(fields)).map(Request::Await),
            "observe" => from_value(rest(fields)).map(Request::Observe),
            "storage" => from_value(rest(fields)).map(Request::Storage),
            "exports" => from_value(rest(fields)).map(Request::Exports),
            "datasets" => from_value(rest(fields)).map(Request::Datasets),
            "images" => from_value(rest(fields)).map(Request::Images),
            "vm_sleep" => from_value(rest(fields)).map(Request::VmSleep),
            "vm_wake" => from_value(rest(fields)).map(Request::VmWake),
            "vm_inhibit" => from_value(rest(fields)).map(Request::VmInhibit),
            _ => from_value(fields.into()).and_then(Operation::from_fields).map(Request::Operation),
        }.map_err(D::Error::custom)
    }
}

impl<'de> Deserialize<'de> for Operation {
    /// A request that must be a lifecycle operation (a job's `request.json`).
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        match Request::deserialize(input)? {
            Request::Operation(op) => Ok(op),
            other => Err(D::Error::custom(format!("{} is not a lifecycle operation", other.operation()))),
        }
    }
}

// ------------------------------------------------------------------ results

/// What the host signed for an operation's effect: the operation it ran, a digest of
/// its input, the permission it ran under, and its result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub version: u64,
    pub operation_id: String,
    pub action: String,
    pub uid: String,
    pub input_digest: String,
    pub permission: Option<Permission>,
    pub effect: Map<String, Value>,
    pub at: f64,
}

open_record!(
    /// A lifecycle operation's result (`result.json`): the fleet's state after it, and
    /// the host's receipt. Operation-specific fields (a plan, VM details) are in `rest`.
    OperationResult {
        status: String => "status",
        operation_id: Option<String> => "operation_id" when some,
        /// `superseded`: a newer permission won before the operation ran.
        disposition: Option<String> => "disposition" when some,
        retirement_verified: Option<bool> => "retirement_verified" when some,
        execution_receipt: Option<Receipt> => "execution_receipt" when some,
    }
);

/// A failed operation or request, as the host answers it. `code` says how the
/// controller treats it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<FailureCode>,
    /// `gate_refused`: why; `unavailable`: `host_timeout` for a socket timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    Unavailable,
    GateRefused,
    StopPreempted,
    NotResumable,
    Capacity,
    ProviderFailure,
}

/// A lifecycle job still running: the controller waits (`await`) and collects it later.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub status: String,
    pub operation_id: String,
    pub detail: String,
}

/// A restore's progress, as the storage record reports it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageWait {
    pub ready: Option<bool>,
    pub failed: Option<String>,
}

open_record!(
    /// The storage record's answer: the record (`record`), whether a start may use the
    /// run folder (`wait`), or a forget's counts (`files`, `bytes`, `forgotten`, `pending`, ...).
    StorageAnswer {
        record: Option<Value> => "record" when nonnull,
        wait: Option<StorageWait> => "wait" when some,
    }
);

/// `exports`: `mount` answers what it mounted and why each export still cannot be read
/// (by path); `let-go` answers what it unmounted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExportsAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounted: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmounted: Option<Value>,
}

/// `datasets`: whether the export image changed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DatasetsAnswer {
    pub changed: Value,
}

/// `images`: the evicting tags (`status`) or the bytes an eviction freed (`evict`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImagesAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evicting: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freed_bytes: Option<i64>,
}

/// `await`: the ids of the jobs that ended, and the log offset to ask from next.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AwaitAnswer {
    pub ended: Vec<String>,
    pub next: i64,
}

open_record!(
    /// `capabilities`: what the host offers, in the host's order (kept byte-identical);
    /// the models, apps, storage health and authority it advertises.
    Capabilities {
        capabilities: Vec<String> => "capabilities",
        models: Option<Vec<Value>> => "models" when some,
        apps: Option<Value> => "apps" when nonnull,
        storage: Option<Value> => "storage" when nonnull,
        execution_authority: Option<Value> => "execution_authority" when nonnull,
        resource_contract: Option<Value> => "resource_contract" when nonnull,
    }
);

open_record!(
    /// `observe`: one observation of a fleet.
    Observation {
        at: f64 => "at" when finite,
        healthy: bool => "healthy",
        issues: Vec<Value> => "issues",
        failed_agents: Vec<Value> => "failed_agents",
        vms: Vec<Value> => "vms",
        runtime_alive: bool => "runtime_alive",
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Serialize + DeserializeOwned>(text: &str) -> String {
        serde_json::to_string(&serde_json::from_str::<T>(text).unwrap()).unwrap()
    }

    #[test]
    fn open_records_keep_the_fields_they_do_not_name() {
        let text = r#"{"strategy":"cold","reason":"budget","extra":[1,2.50]}"#;
        assert_eq!(round_trip::<StopPayload>(text), text);
        let made = StopPayload { strategy: Some("cold".into()), ..Default::default() };
        assert_eq!(serde_json::to_string(&made).unwrap(), r#"{"strategy":"cold"}"#);
    }

    #[test]
    fn observations_only_emit_finite_timestamps() {
        for at in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut obs = Observation { at, ..Default::default() };
            obs.rest.insert("at".into(), 17.into());
            let wire = serde_json::to_value(&obs).unwrap();
            assert!(wire.get("at").is_none(), "{wire}");
            assert_eq!(wire["healthy"], false);
        }
        let obs = Observation { at: -0.0, ..Default::default() };
        assert!(serde_json::to_string(&obs).unwrap().starts_with(r#"{"at":-0.0,"healthy":false,"#));
    }

    #[test]
    fn a_request_names_its_protocol_and_operation_first() {
        let request = Request::Images(Images { action: ImagesAction::Evict, tag: Some("t".into()) });
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(text, format!(r#"{{"protocol":"{PROTOCOL}","operation":"images","action":"evict","tag":"t"}}"#));
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        let wrong = text.replace(PROTOCOL, "other");
        assert!(serde_json::from_str::<Request>(&wrong).unwrap_err().to_string().contains("invalid driver protocol"));
    }

    #[test]
    fn await_validates_the_same_first_field_after_reading_the_operation() {
        let raw = format!(r#"{{"operation":"await","after":"bad cursor","wait_s":"bad time","protocol":"{PROTOCOL}"}}"#);
        let error = serde_json::from_str::<Request>(&raw).unwrap_err().to_string();
        assert_eq!(error, r#"invalid type: string "bad time", expected f64"#);
    }

    #[test]
    fn results_and_payloads_refuse_what_lacks_their_named_fields() {
        let result = r#"{"status":"running","operation_id":"op-1","extra_k":7}"#;
        assert_eq!(round_trip::<OperationResult>(result), result);
        assert!(serde_json::from_str::<OperationResult>(r#"{"operation_id":"op-1"}"#).is_err());
        let observation = r#"{"at":123.0,"healthy":true,"issues":[],"failed_agents":[],"vms":[{"id":"vm-0"}],"runtime_alive":true}"#;
        assert_eq!(round_trip::<Observation>(observation), observation);
        assert!(serde_json::from_str::<Observation>(r#"{"at":123.0}"#).is_err());
        let build = r#"{"internet":true,"tags":{"worker":"img-1"},"build":["worker"],"sizing":{"vcpu":16}}"#;
        assert_eq!(round_trip::<BuildPayload>(build), build);
        assert!(serde_json::from_str::<BuildPayload>(r#"{"internet":true}"#).is_err());
        assert!(serde_json::from_str::<BuildPayload>(r#"{"tags":"bad","build":[]}"#).is_err());
        assert!(serde_json::from_str::<Capabilities>(r#"{"capabilities":[123]}"#).is_err());
    }

    #[test]
    fn a_row_frozen_without_a_policy_field_is_completed_with_its_value() {
        let context = r#"{"fleet_uid":"u","generation":2,"policy":{"redaction":false,"retention":"indefinite"},"spec":{"spec":{}},"workspace":"/w"}"#;
        let op = Operation::from_row("a", "stop", context, r#"{"strategy":"cold"}"#).unwrap();
        assert_eq!(op.policy, POLICY);
        assert_eq!(op.operation, Lifecycle::Stop(StopPayload { strategy: Some("cold".into()), ..Default::default() }));
    }

    #[test]
    fn an_operation_refuses_an_invalid_permission_or_generation() {
        let base = |extra: &str| format!(
            r#"{{"protocol":"{PROTOCOL}","operation_id":"{}","operation":"stop","workspace":"/w","fleet_uid":"u","spec":{{"spec":{{}}}},"payload":{{}},"policy":{}{extra}}}"#,
            "a".repeat(32), serde_json::to_string(&POLICY).unwrap());
        assert!(serde_json::from_str::<Request>(&base("")).is_ok());
        assert!(serde_json::from_str::<Request>(&base(r#","generation":0"#)).is_err());
        let listed = base("").replace(r#""payload":{}"#, r#""payload":[]"#);
        assert!(serde_json::from_str::<Request>(&listed).unwrap_err().to_string().contains("payload"));
        let permission = r#","permission":{"epoch":1,"generation":1,"layout_digest":null,"uid":"u","version":2,"workspace":"w"}"#;
        assert!(serde_json::from_str::<Request>(&base(permission)).unwrap_err().to_string().contains("version"));
    }
}
