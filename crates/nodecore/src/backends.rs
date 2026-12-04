//! Backend protocol isolates provider operations from durable controller intent.
//!
//! The command backend is an administrator-installed driver, never a command from a
//! submission.

pub use hostbase::records::PROTOCOL;

// The capabilities receipt, cached per driver argv. A Controller is built per
// HTTP request and per tick, so caching avoids spawning the driver on every
// request just to learn its capabilities. Capabilities change only when the node's
// driver or platform config changes, which a deploy follows with a restart.

use hostbase::hostops::{self, Capabilities, DatasetsAction, Operation, OperationResult, Request};
use crate::{doc, Error, Result};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// The ids of the host jobs that ended after byte `after` of the host's log of ended jobs
/// (none and its end, for a negative `after`), waiting up to `wait_s` for one; with the
/// offset to ask from next. A host that answers with an error refuses ``await``.
pub fn ended(socket: &Path, after: i64, wait_s: f64) -> Result<(Vec<String>, i64)> {
    let until = Instant::now() + Duration::from_secs_f64(wait_s + 5.0);
    let request = Request::Await(hostops::Await { after, wait_s });
    let answer = crate::guest_files::command(socket, wire(&request)?.as_bytes(), until)?;
    if let Some(error) = refusal(&answer) {
        return Err(Error::new("Refused", format!("the host refuses await: {error}")));
    }
    let answer: hostops::AwaitAnswer = contract(&answer)?;
    Ok((answer.ended, answer.next))
}

/// A request as the host reads it: sorted keys, compact (what the host digests and stores).
fn wire(request: &Request) -> Result<String> {
    doc::encode(&serde_json::to_value(request).map_err(kernel::Error::from)?)
}

/// The text of a refusal: an answer whose `error` is set (not null, false or empty).
fn refusal(answer: &Value) -> Option<String> {
    match answer.get("error")? {
        Value::Null | Value::Bool(false) => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// The host's answer, or its refusal as the error its `code` (and `cause`) name.
fn answered(answer: Value) -> Result<Value> {
    if !answer.is_object() {
        return Err(Error::new("ProviderFailure", format!("driver error: {answer}")));
    }
    let Some(message) = refusal(&answer) else { return Ok(answer) };
    let text = |key: &str| answer.get(key).and_then(Value::as_str);
    Err(match (text("code"), text("cause")) {
        (Some("unavailable"), Some("host_timeout")) => Error::new("HostTimeout", message),
        (Some("unavailable"), _) => Error::unavailable(message),
        (Some("gate_refused"), cause) => {
            crate::errors::gate_refused(&message, cause.filter(|c| !c.is_empty()).unwrap_or("refused"))
        }
        (Some("stop_preempted"), _) => Error::stop_preempted(message),
        (Some("not_resumable"), _) => crate::errors::not_resumable(&message, "runtime_incompatible"),
        (Some("capacity"), _) => Error::capacity(message),
        _ => Error::new("ProviderFailure", format!("driver error: {message}")),
    })
}

/// `value` as a type of the host operation contract, or a ContractError naming why not.
fn contract<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    T::deserialize(value).map_err(|e| Error::new("ContractError", e.to_string()))
}

type Cache = Mutex<HashMap<PathBuf, (f64, Capabilities)>>;
static CACHED: LazyLock<Cache> = LazyLock::new(Mutex::default);

/// The host service over the node's Unix socket (`<hostRoot>/control.sock`), the node's
/// one driver: each request is one frame of the host operation contract.
pub struct Command {
    pub socket: PathBuf,
    /// The budget of one request, its retries included; None: each attempt's own wait.
    pub timeout: Option<f64>,
    advertised: Mutex<Option<Capabilities>>,
}
impl Command {
    pub const NAME: &'static str = "command";
    pub fn new(socket: &Path, timeout: Option<f64>) -> Self {
        Self { socket: socket.to_owned(), timeout, advertised: Mutex::new(None) }
    }
    /// The host's capabilities receipt, cached per socket.
    pub fn advertised(&self) -> Result<Capabilities> {
        if let Some(receipt) = self.advertised.lock().unwrap().as_ref() {
            return Ok(receipt.clone());
        }
        let now = kernel::clock::monotonic();
        let cached = CACHED.lock().unwrap().get(&self.socket).filter(|(end, _)| *end > now).map(|(_, r)| r.clone());
        let receipt = match cached {
            Some(receipt) => receipt,
            None => {
                let receipt: Capabilities = self.ask(&Request::Capabilities)?;
                CACHED.lock().unwrap().insert(self.socket.clone(), (now + multiplet_config::get().driver.capabilities_ttl_s, receipt.clone()));
                receipt
            }
        };
        *self.advertised.lock().unwrap() = Some(receipt.clone());
        Ok(receipt)
    }
    /// The capabilities the host advertises, as a set (sorted).
    pub fn capabilities(&self) -> Result<Vec<String>> {
        let names: BTreeSet<String> = self.advertised()?.capabilities.into_iter().collect();
        Ok(names.into_iter().collect())
    }
    /// One request of the host operation contract: the answer, as `A`.
    pub fn ask<A: serde::de::DeserializeOwned>(&self, request: &Request) -> Result<A> {
        contract(&self.exchange(request)?)
    }
    /// One lifecycle operation: its result once the fleet is in the state the operation
    /// ends in (or a newer permission superseded it); Pending while the host still runs it.
    pub fn call(&self, request: &Operation) -> Result<OperationResult> {
        let result: OperationResult = self.ask(&Request::Operation(request.clone()))?;
        let matching = result.operation_id.as_deref() == Some(request.operation_id.as_str());
        let kind = request.operation.kind();
        let completed = match result.status.as_str() {
            "pending" if matching => {
                let detail = result.rest.get("detail").cloned().unwrap_or_else(|| format!("{kind} in progress").into());
                return Err(Error::with_args("Pending", vec![detail]));
            }
            "running" => !matches!(request.operation, hostops::Lifecycle::Stop(_)),
            "stopped" => !matches!(request.operation, hostops::Lifecycle::Start(_) | hostops::Lifecycle::Reconcile(_)),
            _ => false,
        };
        if !matching || (!completed && result.disposition.as_deref() != Some("superseded")) {
            return Err(Error::control("driver response lacks a matching operation receipt or completed state"));
        }
        Ok(result)
    }
    /// A dataset version's export image made, sealed or released. ``image`` and ``seal``
    /// carry an operation id and are replayed on a host timeout: the original handler may
    /// still be making the image, or have finished (even with a real error) after the
    /// adapter timed out. Each attempt carries the socket's deadline (monotonic).
    pub fn datasets(&self, action: DatasetsAction, digest: &str) -> Result<()> {
        let request = |operation_id: Option<&String>| {
            Request::Datasets(hostops::Datasets {
                action,
                digest: digest.to_owned(),
                deadline: operation_id.map(|_| kernel::clock::monotonic() + 10.0),
                operation_id: operation_id.cloned(),
            })
        };
        if action == DatasetsAction::Release {
            return self.exchange(&request(None)).map(drop);
        }
        let id = crate::assets::uuid4_hex()?;
        for delay in [1u64, 2, 4] {
            match self.exchange(&request(Some(&id))) {
                Err(e) if e.class == "HostTimeout" => std::thread::sleep(Duration::from_secs(delay)),
                other => return other.map(drop),
            }
        }
        self.exchange(&request(Some(&id))).map(drop)
    }
    /// One request on the socket and the host's answer. ``observe`` and ``capabilities``
    /// are asked up to three times, 2 s apart: each attempt waits 30 s (a dataset image
    /// 10 s), all of them within the timeout.
    fn exchange(&self, request: &Request) -> Result<Value> {
        let dataset = matches!(request, Request::Datasets(d) if d.operation_id.is_some());
        let attempts = if matches!(request.operation(), "observe" | "capabilities") { 3 } else { 1 };
        let wait = Duration::from_secs(if dataset { 10 } else { 30 });
        let budget = match self.timeout {
            None => (wait + Duration::from_secs(2)) * attempts,
            Some(seconds) => Duration::try_from_secs_f64(seconds)
                .map_err(|_| Error::value("invalid host driver timeout"))?,
        };
        let deadline = Instant::now().checked_add(budget)
            .ok_or_else(|| Error::value("host driver timeout is too large"))?;
        let body = wire(request)?;
        let mut failed = None;
        for attempt in 1..=attempts {
            let until = deadline.min(Instant::now() + wait);
            match crate::guest_files::command(&self.socket, body.as_bytes(), until) {
                Ok(answer) => return answered(answer),
                Err(e) if e.class == "Timeout" || e.errno == Some(libc::ETIMEDOUT) => {
                    failed = Some(Error::new("HostTimeout", format!("host agent did not answer within {} s", wait.as_secs())));
                }
                Err(e)
                    if e.is_connection()
                        || matches!(e.errno, Some(libc::ENOENT | libc::EAGAIN | libc::EALREADY | libc::EINPROGRESS))
                        || matches!(e.class.as_str(), "NotFound" | "WouldBlock") =>
                {
                    failed = Some(Error::unavailable(format!("driver exited 1: host agent unavailable: {e}")));
                }
                Err(e) if matches!(e.kind(), kernel::Kind::Io | kernel::Kind::Timeout) => {
                    return Err(Error::unavailable(format!("driver unavailable: {e}")).from_cause(e));
                }
                Err(e) => return Err(e),
            }
            if attempt < attempts {
                if deadline.saturating_duration_since(Instant::now()) <= Duration::from_secs(2) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        Err(failed.expect("there is at least one attempt"))
    }
}

fn unsupported(msg: impl Into<String>) -> Error {
    Error::new("Unsupported", msg.into())
}

/// Refuse (Unsupported) a fleet that needs a capability the host does not advertise.
pub fn validate_capabilities(doc: &Value, advertised: &Capabilities) -> Result<()> {
    let s = doc.get("spec").ok_or_else(|| Error::control("a fleet document needs a spec"))?;
    let spec: multiplet_spec::normalized::NormalizedFleet =
        serde_json::from_value(s.clone()).map_err(|e| Error::control(format!("fleet spec: {e}")))?;
    let caps: BTreeSet<&str> = advertised.capabilities.iter().map(String::as_str).collect();
    let demand = |needed: bool, cap: &str, msg: &str| -> Result<()> {
        if needed && !caps.contains(cap) { Err(unsupported(msg)) } else { Ok(()) }
    };
    demand(
        spec.vms.iter().any(|v| v.network.ports.as_ref().is_some_and(|p| !p.is_empty())),
        "vm_ports",
        "published VM ports need capability vm_ports",
    )?;
    demand(spec.vms.iter().any(|v| v.startup.is_some()), "vm_startup", "VM startup scripts need capability vm_startup")?;
    demand(true, "cold_stop", "backend must support durable cold_stop before it can accept a fleet")?;
    demand(
        spec.images.values().any(|image| image.setup_asset().is_some()),
        "setup_internet",
        "backend must provide internet during setup independently of worker network policy",
    )?;
    demand(
        spec.lifetime.finish == multiplet_spec::normalized::FinishStrategy::Hot,
        "hot_stop",
        "a hot stop is not implemented by this backend",
    )?;
    // Bursting above the guarantee is only safe where a reclaimer can take it back.
    demand(
        spec.vms.iter().any(|v| v.memory_limit_mib_i64().unwrap_or(v.memory_mib_i64()) > v.memory_mib_i64()),
        "memory_burst",
        "memoryLimitMiB above memoryMiB needs a node with memory reclaim (capability memory_burst)",
    )?;
    let used = multiplet_spec::fleet::profiles_of(s);
    let used: Vec<&str> = used.iter()
        .map(|p| p.as_str().ok_or_else(|| Error::control(format!("a model profile must be a name, not {p}"))))
        .collect::<Result<_>>()?;
    if used.len() > 1 && !caps.contains("agent_models") {
        return Err(unsupported(format!(
            "a fleet using several models ({}) needs a node with capability agent_models", used.join(", "))));
    }
    let models = advertised.models.as_deref().unwrap_or_default();
    fn named(m: &Value) -> Option<&str> {
        m.get("name").and_then(Value::as_str)
    }
    let mut served: Vec<&str> = models.iter().filter_map(named).collect();
    if !served.is_empty() {
        if let Some(name) = used.iter().find(|n| !served.contains(n) && !spec.endpoints.contains_key(**n)) {
            served.sort();
            return Err(unsupported(format!(
                "model {} is not served by this node (serves: {})", doc::repr_str(name), served.join(", "))));
        }
    }
    if spec.agents.iter().any(|a| a.adapter.is_some()) {
        demand(true, "agent_adapters", "per-agent adapters need capability agent_adapters")?;
        for name in &used {
            let requested: Vec<&str> = spec.agents.iter()
                .filter(|a| spec.profile_of(a) == *name)
                .filter_map(|a| a.adapter.as_deref())
                .collect();
            if requested.is_empty() {
                continue;
            }
            let declared = models.iter().find(|m| named(m) == Some(name))
                .and_then(|m| m.get("adapters")).and_then(Value::as_array);
            if !declared.is_some_and(|declared| requested.iter().all(|r| declared.iter().any(|v| v.as_str() == Some(*r)))) {
                return Err(unsupported(format!("requested adapter aliases are not offered by the model {name}")));
            }
        }
    }
    demand(
        spec.network.is_some() || multiplet_spec::session::config_of(s).contains_key("channels"),
        "coordination",
        "spec.network and apps.session.config.channels need a node with capability coordination",
    )?;
    demand(
        !multiplet_spec::fleet::app_configs_of(s).is_empty(),
        "app_config",
        "spec.apps.<name>.config needs a node with capability app_config",
    )?;
    demand(
        spec.agents.iter().any(|a| a.app.is_some() || a.prompt.is_some()),
        "agent_apps",
        "per-agent app and prompt need a node with capability agent_apps",
    )?;
    demand(!spec.volumes.is_empty(), "volumes", "spec.volumes needs a node with capability volumes")?;
    demand(
        !multiplet_spec::fleet::inline_apps_of(s).is_empty(),
        "custom_apps",
        "spec.apps needs a node with capability custom_apps",
    )?;
    let receipt = serde_json::to_value(advertised).map_err(kernel::Error::from)?;
    crate::apps::check(s, &crate::apps::offered(&receipt))?;
    let kinds: BTreeSet<bool> = spec.vms.iter().map(|v| &v.network).filter(|n| n.uses_proxy()).map(|n| n.capture_content).collect();
    let mixed = kinds.len() > 1;
    for net in spec.vms.iter().map(|v| &v.network) {
        let proxy = net.capture == multiplet_spec::normalized::NetworkCapture::Proxy;
        let mut required = BTreeSet::from(["network_isolation", "connection_logging"]);
        for (condition, cap) in [
            (net.internet, "internet"),
            (proxy, "proxy_capture"),
            (net.bandwidth_mbps.is_some(), "bandwidth_limit"),
            (net.groups.is_some() || net.peers.is_some() || net.expose.is_some(), "peer_policy"),
            (net.allow.is_some(), "egress_allowlist"),
            (net.upload_mbps.is_some(), "upload_limit"),
            (proxy && mixed, "capture_per_vm"),
        ] {
            if condition {
                required.insert(cap);
            }
        }
        let absent: Vec<String> = required.into_iter().filter(|r| !caps.contains(r)).map(doc::repr_str).collect();
        if !absent.is_empty() {
            return Err(unsupported(format!("driver is missing network capabilities: [{}]", absent.join(", "))));
        }
    }
    Ok(())
}
