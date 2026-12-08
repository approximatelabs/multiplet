//! Node API state, guest file access, and request dispatch.
use crate::env::NodeEnv;
use nodecore::fleet_view::FleetView;
use controller::orchestration::views::{Counts, FleetRow};
use driver::filetree::{Dir, Entry, Stat};

/// The node over its state directory, opened for each request.
pub struct Node {
    /// The node's controller; its effects are the node environment.
    pub c: controller::Controller<NodeEnv>,
}

/// Guest-written files read through the host service: requests framed to
/// `<hostRoot>/control.sock`, which opens them as root, confined to the fleet's exports.
pub struct NodeGuest {
    socket: std::path::PathBuf,
    work: std::path::PathBuf,
}

/// A page of one directory: its entries and whether more follow.
pub struct Listing {
    pub entries: Vec<Entry>,
    pub more: bool,
}
/// Why a guest file was not opened: it is not a regular file (its kind), or the error with
/// the host's reason (its strerror).
pub enum FileOpen {
    NotRegular(String),
    Failed(ApiError, Option<String>),
}

impl NodeGuest {
    fn with_files<T>(&self, f: impl FnOnce(&dyn nodecore::guest_files::FileTree) -> kernel::Result<T>) -> kernel::Result<T> {
        let client = nodecore::guest_files::Client { socket_path: self.socket.clone() };
        let files = nodecore::guest_files::Files::new(&client, &self.work);
        f(&files)
    }
    /// A page of directory `parts` after name `after`: the host's answer, or (inside) why
    /// that directory could not be listed.
    pub fn listing(&self, parts: &[String], after: Option<&str>, limit: i64) -> ApiResult<ApiResult<Listing>> {
        let limit = usize::try_from(limit).ok();
        let results = self.with_files(|f| f.listing(&[(parts.to_vec(), None)], after, limit)).map_err(|e| api_error(e.into()))?;
        let listed = results.into_iter().next().ok_or_else(|| resources::Error::other("the host listed no directory"))?;
        Ok(listed.map_err(|e| api_error(e.into())).map(|listed| {
            let (entries, more) = listed.map_or((vec![], false), |l| (l.entries.unwrap_or_default(), l.more));
            Listing { entries, more }
        }))
    }
    /// Regular file `parts`, opened by the host, never through a symlink.
    pub fn open_file(&self, parts: &[String]) -> Result<std::fs::File, FileOpen> {
        let opened = self.with_files(|f| f.open_file(parts)).map_err(|e| {
            if let Some(kind) = e.not_regular_kind() {
                return FileOpen::NotRegular(kind.to_owned());
            }
            let strerror = e.errno.map(driver::errors::strerror);
            FileOpen::Failed(api_error(e.into()), strerror)
        })?;
        let fd = opened.try_clone().map_err(|e| FileOpen::Failed(api_error(driver::errors::Error::io(e, None)), None))?;
        Ok(std::fs::File::from(fd))
    }
    /// The mode of `parts` (not following a symlink).
    pub fn stat(&self, parts: &[String]) -> ApiResult<u32> {
        Ok(self.with_files(|f| f.stat(parts)).map_err(|e| api_error(e.into()))?.mode)
    }
}

impl Node {
    /// Holds the fleet's export images mounted while `path` is read.
    pub fn exports_readable(&self, work: &std::path::Path, path: &std::path::Path) -> ApiResult<nodecore::run_storage::Reading> {
        self.c.readable_exports(work, &[path.to_path_buf()]).map_err(|e| from_controller(e.into()))
    }
    /// The fleet's guest-written files, through the host service's socket.
    pub fn guest_files(&self, work: std::path::PathBuf) -> ApiResult<NodeGuest> {
        let platform = self.c.platform().map_err(from_controller)?;
        let root = platform.get("hostRoot").and_then(Json::as_str).unwrap_or_default();
        let socket = std::path::PathBuf::from(root).join("control.sock");
        Ok(NodeGuest { socket, work })
    }
}

/// A node API error as the driver error class it stands for.
fn driver_error(e: &crate::handlers::Error) -> driver::errors::Error {
    match e {
        crate::handlers::Error::Dependency(inner) => {
            let mut out = driver::errors::Error::new(resource_class(inner.kind), inner.message.clone());
            out.errno = inner.errno;
            out
        }
        other => driver::errors::Error::new("Recoverable", other.message().to_string()),
    }
}

/// A request that failed with an internal fault: counted (metric multiplet_api_faults_total)
/// and said in the node's log through `OperatorText` (never emitted on tenant responses).
pub fn fault(route: &str, error: &crate::handlers::Error) {
    kernel::metrics::API_FAULTS.inc(&[route]);
    let detail = error.operator_detail();
    eprintln!("node api: fault in {route}: {}", detail.as_operator_str());
}

/// A failure the caller retries shortly (a locked database, a host restarting).
pub fn is_transient_fault(error: &crate::handlers::Error) -> bool {
    driver_error(error).is_transient_fault()
}

/// The node over its state directory, as each request opens it.
pub fn open(root: &std::path::Path) -> crate::handlers::Result<Node> {
    let env = NodeEnv::open(root).map_err(|e| crate::handlers::Error::External("ControlError", e.text))?;
    Ok(Node { c: crate::env::controller(env) })
}

/// One node API request: `(status, headers, body)`.
/// The caller is the local user the operating system says ran it.
pub fn handle(root: &std::path::Path, method: &str, path: &str, query: &str, body: &[u8], content_type: &str)
    -> crate::handlers::Result<crate::handlers::Wire> {
    handle_encoded(root, method, path, query, body, content_type, "", &crate::config_cmd::actor())
}

/// `handle` with the caller's Accept-Encoding (the dial-in link passes it), and `actor`,
/// who the transport authenticated: a configuration change is recorded as theirs.
#[allow(clippy::too_many_arguments)]
pub fn handle_encoded(root: &std::path::Path, method: &str, path: &str, query: &str, body: &[u8], content_type: &str,
                      accept_encoding: &str, actor: &str) -> crate::handlers::Result<crate::handlers::Wire> {
    if let Some(reply) = crate::config_cmd::route(root, method, path, body, actor) {
        return Ok(reply);
    }
    if let Some(reply) = usage_route(root, method, path, query) {
        return Ok(reply);
    }
    if let Some(reply) = crate::host_sleep::route(root, method, path, body) {
        return Ok(reply);
    }
    crate::handlers::handle(crate::handlers::Request {
        root, method, path, query, body, content_type, accept_encoding,
    })
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').filter(|s| !s.is_empty()).find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == key && !v.is_empty()).then(|| v.replace('+', " "))
    })
}

/// Derive per-fleet and per-agent usage accounting directly from L2 (`effects/effects.log`).
pub fn usage_json(root: &std::path::Path, fleet: Option<&str>, agent: Option<&str>) -> std::result::Result<Json, String> {
    let meter = multiplet_meter::execution_meter::Meter::new();
    let mut items = if let Some(fid) = fleet {
        // Resolve the fleet in the node store when available so single-fleet queries go straight
        // to that fleet's scoped log without touching any other fleet.
        if let Ok(node) = open(root) {
            if let Ok(listed) = crate::handlers::fleet_location(&node, fid) {
                if let Some(rel) = listed.workspace.as_deref() {
                    let work = node.c.workspace(rel);
                    meter.usage_report(&work, Some(&listed.uid), agent)
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                meter.all_usage_reports(root, Some(fid), agent).map_err(|e| e.to_string())?
            }
        } else {
            meter.all_usage_reports(root, Some(fid), agent).map_err(|e| e.to_string())?
        }
    } else {
        meter.all_usage_reports(root, None, agent).map_err(|e| e.to_string())?
    };
    for item in &mut items {
        if let Some(obj) = item.as_object_mut() {
            let running = obj.get("running").and_then(Json::as_bool).unwrap_or(false);
            let fleet_id = obj.get("uid").and_then(Json::as_str).filter(|s| !s.is_empty()).map(String::from)
                .or_else(|| obj.get("fleet").and_then(Json::as_str).map(|s| s.strip_prefix("projects/").unwrap_or(s).to_string()))
                .unwrap_or_default();
            obj.insert("fleet_id".into(), Json::String(fleet_id));
            obj.insert("kind".into(), Json::String(if running { "periodic" } else { "stop" }.into()));
        }
    }
    Ok(Json::Object([("items".into(), Json::Array(items)), ("next_cursor".into(), Json::Null)].into_iter().collect()))
}

fn usage_route(root: &std::path::Path, method: &str, path: &str, query: &str) -> Option<crate::handlers::Wire> {
    let stripped = path.strip_prefix(crate::handlers::PREFIX).or_else(|| path.strip_prefix("/v1"))?;
    let single_fleet = stripped.strip_prefix("/fleets/")
        .and_then(|rest| rest.strip_suffix("/usage"))
        .filter(|id| !id.is_empty() && !id.contains('/'));
    if stripped != "/usage" && single_fleet.is_none() { return None; }
    let reply = |code, body: Json| Some((code, crate::handlers::headers(), body.to_string().into_bytes()));
    if method != "GET" {
        return reply(405, serde_json::json!({"error": {"code": "method_not_allowed", "message": format!("{method} is not allowed on {path}"), "details": {}}}));
    }
    let (q_fleet, q_agent) = (query_param(query, "fleet_id"), query_param(query, "agent_id"));
    match usage_json(root, single_fleet.or(q_fleet.as_deref()), q_agent.as_deref()) {
        Ok(val) if single_fleet.is_some() => match val.get("items").and_then(Json::as_array).and_then(|a| a.first()) {
            Some(first) => reply(200, first.clone()),
            None => reply(404, serde_json::json!({"error": {"code": "not_found", "message": "fleet usage not found", "details": {}}})),
        },
        Ok(val) => reply(200, val),
        Err(msg) => reply(500, serde_json::json!({"error": {"code": "usage_error", "message": msg, "details": {}}})),
    }
}

use crate::handlers::{Error as ApiError, Result as ApiResult};
use serde_json::Value as Json;

/// Dependency exception classes the node API's handlers match by name (Error::External).
const DEPENDENCY_CLASSES: &[&str] = &["ColdError", "CopyError", "DatasetError", "NoSource", "NotRegular", "TransferError"];

/// A node-core (driver) error as the node API's: the classes the handlers match by name
/// kept, the rest mapped by kind (`typed_api_error`).
pub(crate) fn api_error(e: driver::errors::Error) -> ApiError {
    if let Some(class) = DEPENDENCY_CLASSES.iter().find(|c| **c == e.class) {
        // A typed exception from a dependency the handlers match by class.
        return ApiError::External(class, e.to_string());
    }
    if e.class == "VerificationPending" {
        return crate::handlers::api_error(crate::handlers::Code::VerificationPending, e.to_string(), crate::handlers::ErrorDetails::Empty {});
    }
    if e.class == "Conflict" {
        if let Some(reason) = e.attrs.get("reason").and_then(Json::as_str) {
            return crate::handlers::api_error(crate::handlers::Code::Conflict, e.to_string(),
                crate::handlers::ErrorDetails::Reason { reason: reason.to_owned() });
        }
    }
    let class = resource_kind(&e.class);
    let typed = kernel::Error::from(e);
    use kernel::Kind as K;
    match class {
        Some(kind) if !matches!(typed.kind, K::NotResumable | K::Unsupported | K::Conflict | K::ProviderFailure) => {
            let mut out = resources::Error::new(kind, typed.message);
            out.errno = typed.errno;
            ApiError::Dependency(out)
        }
        _ => typed_api_error(typed),
    }
}

/// A typed error as the node API answers it (node/api/SPEC.md error codes and statuses).
pub(crate) fn typed_api_error(e: kernel::Error) -> ApiError {
    use kernel::Kind as K;
    let class = e.class();
    match e.kind {
        K::NotResumable => ApiError::NotResumable(e.message, e.cause.unwrap_or_else(|| "runtime_incompatible".into())),
        K::Unsupported => ApiError::Unsupported(e.message),
        K::Conflict => ApiError::Conflict(e.message),
        K::ProviderFailure => ApiError::ProviderFailure(e.message),
        K::Capacity => ApiError::Dependency(resources::Error::capacity(e.message)),
        K::Unavailable => ApiError::Dependency(resources::Error::unavailable(e.message)),
        K::Control | K::Pending | K::NotAuthority => ApiError::Dependency(resources::Error::control(e.message)),
        K::Io => {
            let mut out = resources::Error::io(e.message);
            out.errno = e.errno;
            ApiError::Dependency(out)
        }
        _ => match resource_kind(class) {
            Some(kind) => {
                let mut out = resources::Error::new(kind, e.message);
                out.errno = e.errno;
                ApiError::Dependency(out)
            }
            None => ApiError::External("Recoverable", format!("{class}: {}", e.message)),
        },
    }
}

fn resource_class(kind: resources::Kind) -> &'static str {
    use resources::Kind::*;
    match kind {
        Control => "ControlError",
        Capacity => "Capacity",
        ReclaimNeeded => "ReclaimNeeded",
        AwaitingReclaim => "AwaitingReclaim",
        Deferred => "Deferred",
        BurstHeld => "BurstHeld",
        Unavailable => "Unavailable",
        StopPreempted => "StopPreempted",
        PermissionStale => "PermissionStale",
        GateRefused => "GateRefused",
        Busy => "Busy",
        Io => "IoError",
        NotFound => "NotFound",
        WouldBlock => "WouldBlock",
        Denied => "PermissionDenied",
        Invalid => "InvalidValue",
        Other => "Runtime",
    }
}

/// A driver class that names a resources outcome. Subclasses such as HostTimeout
/// stay on the `is_a` fallthrough below this.
fn resource_kind(class: &str) -> Option<resources::Kind> {
    use resources::Kind::*;
    Some(match class {
        "ControlError" => Control,
        "Capacity" => Capacity,
        "ReclaimNeeded" => ReclaimNeeded,
        "AwaitingReclaim" => AwaitingReclaim,
        "Deferred" => Deferred,
        "BurstHeld" => BurstHeld,
        "Unavailable" => Unavailable,
        "StopPreempted" => StopPreempted,
        "PermissionStale" => PermissionStale,
        "GateRefused" => GateRefused,
        "Busy" => Busy,
        "IoError" => Io,
        "NotFound" => NotFound,
        "WouldBlock" => WouldBlock,
        "PermissionDenied" => Denied,
        "InvalidValue" | "MissingKey" | "InvalidType" => Invalid,
        "Runtime" | "Overflow" => Other,
        _ => return None,
    })
}
pub(crate) fn from_controller(e: controller::Error) -> ApiError {
    api_error(crate::env::to_driver(e))
}

/// A typed error at the API edge.
fn kernel_error(e: kernel::Error) -> ApiError {
    api_error(e.into())
}

/// A typed record as the API's JSON.
fn json_of(v: &impl serde::Serialize) -> ApiResult<Json> {
    serde_json::to_value(v).map_err(|e| kernel_error(e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_documents_preserve_wire_numbers_and_order() {
        let deep = |n| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        for text in [r#"{"z":1.00,"a":[{"y":1e-07,"x":-0.0},null,"é",1234567890123456789012345678901234567890]}"#.to_owned(),
                     r#"{"z":1e400,"a":0.10}"#.to_owned(), deep(126)] {
            let document = serde_json::from_str(&text).unwrap();
            let previous = serde_json::from_str::<Json>(&driver::doc::encode(&document).unwrap());
            assert_eq!(wire_document(document).map(|v| v.to_string()).map_err(|e| e.to_string()),
                       previous.map(|v| v.to_string()).map_err(|e| e.to_string()));
        }
        let deep = (0..130).fold(Json::Null, |v, _| Json::Array(vec![v]));
        assert!(wire_document(deep).is_err());
    }

    #[test]
    fn verification_in_progress_tells_the_control_plane_to_poll() {
        let message = "node scoped verification in progress";
        let error = api_error(driver::errors::Error::new("VerificationPending", message));
        assert_eq!(error, crate::handlers::api_error(crate::handlers::Code::VerificationPending, message, crate::handlers::ErrorDetails::Empty {}));
    }

    #[test]
    fn not_resumable_lifetime_spent_preserves_reason_and_maps_to_409() {
        let message = "Its lifetime is spent: extend it first.";
        let err = controller::Error::class("NotResumable", controller::errkind::ErrorKind::Control, message)
            .with_attr("reason", "lifetime_spent".into());
        assert_eq!(
            from_controller(err),
            ApiError::NotResumable(message.into(), "lifetime_spent".into())
        );
    }

    #[test]
    fn resume_not_authority_preserves_reason_through_controller_error() {
        let message = "resume refused: managed node";
        let driver_err = driver::errors::Error::from(kernel::Error::not_resumable(message, "not_this_authority"));
        let controller_err = controller::Error::from(driver_err);
        assert_eq!(
            from_controller(controller_err),
            ApiError::NotResumable(message.into(), "not_this_authority".into())
        );
    }

    #[test]
    fn control_and_unavailable_subclasses_do_not_leak_as_internal_500() {
        let pending = controller::Error::class("Pending", controller::errkind::ErrorKind::Control, "still working");
        assert!(matches!(
            from_controller(pending),
            ApiError::Dependency(ref e) if e.is(resources::Kind::Control)
        ));
        let host_timeout = controller::Error::from(driver::errors::Error::new("HostTimeout", "timed out"));
        assert!(matches!(
            from_controller(host_timeout),
            ApiError::Dependency(ref e) if e.is(resources::Kind::Unavailable)
        ));
        let refused = controller::Error::class("Refused", controller::errkind::ErrorKind::Control, "provider refused");
        assert_eq!(from_controller(refused), ApiError::ProviderFailure("provider refused".into()));
    }
}

/// The command and HTTP wire representation sorts object keys and normalizes decimal numbers.
pub(crate) fn wire_document(mut document: Json) -> serde_json::Result<Json> {
    use driver::doc::DocExt;
    fn order(value: &mut Json, depth: usize) -> Option<()> {
        if depth >= 127 && (value.is_object() || value.is_array()) { return None }
        match value {
            Json::Object(fields) => {
                fields.sort_keys();
                for item in fields.values_mut() { order(item, depth + 1)?; }
            }
            Json::Array(items) => for item in items { order(item, depth + 1)?; },
            Json::Number(_) if value.is_float() => *value = Json::Number(value.str().parse().ok()?),
            _ => (),
        }
        Some(())
    }
    if order(&mut document, 0).is_none() {
        let text = driver::doc::encode(&document).map_err(serde::ser::Error::custom)?;
        return serde_json::from_str(&text);
    }
    Ok(document)
}

fn answer(document: Json) -> ApiResult<Json> {
    wire_document(document).map_err(|e| ApiError::External("InvalidValue", e.to_string()))
}

impl Node {
    pub fn operation_rows(&self, filter: &::store::operations::Filter<'_>, order: ::store::operations::Order, limit: Option<i64>) -> ApiResult<Vec<::store::operations::Operation>> {
        self.c.effects.store.connect(|db| Ok(::store::operations::find(db, filter, order, limit)?)).map_err(api_error)
    }
    /// The id of the failed recovery of a fleet to retry: the selected one, else its newest.
    pub fn failed_recovery(&self, fleet: &str, selected: Option<&str>) -> ApiResult<Option<String>> {
        self.c.effects.store.connect(|db| Ok(::store::operations::failed_recovery(db, fleet, selected)?)).map_err(api_error)
    }
    pub fn operation_row(&self, id: &str) -> ApiResult<Option<::store::operations::Operation>> {
        self.c.effects.store.connect(|db| Ok(::store::operations::get(db, id)?)).map_err(api_error)
    }
    /// Set a setting unless it is set already. Whether it was set now.
    pub fn set_setting_once(&self, key: &str, value: &str) -> ApiResult<bool> {
        self.c.effects.store.connect(|db| Ok(::store::settings::set_once(db, key, value)?)).map_err(api_error)
    }
    /// The API request with this id, if one was recorded.
    pub(crate) fn request(&self, id: &str) -> ApiResult<Option<::store::requests::Request>> {
        self.c.effects.store.connect(|db| Ok(::store::requests::get(db, id)?)).map_err(api_error)
    }
    /// The fleet named `name`, if this node knows it.
    pub fn fleet(&self, name: &str) -> ApiResult<Option<::store::fleets::Identity>> {
        self.c.effects.store.connect(|db| Ok(::store::fleets::identity(db, name)?)).map_err(api_error)
    }
    /// The fleets a read wants, each with its phase.
    pub fn fleets_listed(&self, which: ::store::fleets::Which<'_>) -> ApiResult<Vec<::store::fleets::Listed>> {
        self.c.effects.store.connect(|db| Ok(::store::fleets::list(db, which)?)).map_err(api_error)
    }
    /// The API request with this id about `fleet`, if one was recorded.
    pub(crate) fn request_of_fleet(&self, id: &str, fleet: &str) -> ApiResult<Option<::store::requests::Request>> {
        self.c.effects.store.connect(|db| Ok(::store::requests::of_fleet(db, id, fleet)?)).map_err(api_error)
    }
    /// Record an API request under an id that has none, at the controller's time.
    #[allow(clippy::too_many_arguments)]
    pub fn request_insert(&self, id: &str, fleet: Option<&str>, kind: &str, digest: &str, status: ::store::requests::RequestStatus, response: Option<&str>) -> ApiResult<()> {
        let new = ::store::requests::New { request_id: id, fleet, kind, body_sha256: digest, status, response, target: None, now: self.c.effects.clock() };
        self.c.effects.store.connect(|db| Ok(::store::requests::insert(db, &new)?)).map_err(api_error)
    }
    /// End an API request (only from the status `from`, when one is given), at the
    /// controller's time. Whether it changed.
    pub fn request_finish(&self, id: &str, from: Option<::store::requests::RequestStatus>, outcome: &::store::requests::Outcome<'_>) -> ApiResult<bool> {
        let now = self.c.effects.clock();
        self.c.effects.store.connect(|db| Ok(::store::requests::finish(db, id, from, outcome, now)?)).map_err(api_error)
    }
    /// Give up a claim whose effect did not happen. Whether its row went.
    pub fn request_release(&self, id: &str) -> ApiResult<bool> {
        self.c.effects.store.connect(|db| Ok(::store::requests::release(db, id)?)).map_err(api_error)
    }
    /// A fleet's events after `after`, oldest first, at most `limit`.
    pub fn events_after(&self, fleet: &str, after: i64, limit: i64) -> ApiResult<Vec<::store::events::Event>> {
        self.c.effects.store.connect(|db| Ok(::store::events::of_fleet(db, fleet, after, limit)?)).map_err(api_error)
    }
    pub fn build_row(&self, tag: &str) -> ApiResult<Option<::store::builds::Build>> {
        self.c.effects.store.connect(|db| Ok(::store::builds::get(db, tag)?)).map_err(api_error)
    }
    /// The fleet's decoded view; ControlError for an unknown one.
    pub fn get(&self, name: &str) -> ApiResult<FleetView> {
        self.c.view(name).map_err(kernel_error)
    }
    pub fn root(&self) -> &std::path::Path {
        &self.c.effects.store.root
    }
    /// Reentrant, so the controller's own transitions inside
    /// it (a stop intent adopted under the claim) do not wait on the lock this request holds.
    pub fn write_lock<T>(&self, f: impl FnOnce() -> ApiResult<T>) -> ApiResult<T> {
        let mut failure = None;
        let out = self.c.write_lock(|| match f() {
            Ok(v) => Ok(Some(v)),
            Err(e) => { failure = Some(e); Err(controller::Error::from(driver::errors::Error::new("ApiError", "released"))) }
        });
        match (out, failure) {
            (_, Some(e)) => Err(e),
            (Ok(Some(v)), None) => Ok(v),
            (Ok(None), None) => unreachable!("the body ran"),
            (Err(e), None) => Err(from_controller(e)),
        }
    }
    pub fn deletion_writer<T>(&self, work: Option<&std::path::Path>, f: impl FnOnce() -> ApiResult<T>) -> ApiResult<T> {
        let Some(work) = work else { return f() };
        let mut failure = None;
        let out = nodecore::deletion_fence::writer(work, || match f() {
            Ok(v) => Ok(Some(v)),
            Err(e) => { failure = Some(e); Err(driver::errors::Error::new("ApiError", "released")) }
        });
        match (out, failure) {
            (_, Some(e)) => Err(e),
            (Ok(Some(v)), None) => Ok(v),
            (Ok(None), None) => unreachable!("the body ran"),
            (Err(e), None) => Err(api_error(e)),
        }
    }
}

impl Node {
    pub fn list_phases(&self, phases: &[::store::phases::Phase], physical: bool) -> ApiResult<Vec<FleetView>> {
        self.c.effects.views().list_in(phases, physical).map_err(kernel_error)
    }
    pub fn backend_name(&self) -> ApiResult<String> {
        controller::effects::Backend::name(&self.c.effects).map_err(from_controller)
    }
    pub fn store_root(&self) -> &std::path::Path {
        &self.c.effects.store.root
    }
    /// A missing or unreadable report is empty.
    pub fn read_json(&self, path: &std::path::Path) -> ApiResult<Json> {
        answer(nodecore::storage::read_json(path, Json::Object(Default::default())).map_err(api_error)?)
    }
    pub fn node_disk_status(&self, platform: &Json) -> ApiResult<Json> {
        Ok(multiplet_disk::disk_quota::node_status(Some(platform))
            .map_err(|e| api_error(crate::env::to_driver(crate::env::disk_error(e))))?.unwrap_or(Json::Null))
    }
}

impl Node {
    pub fn setting(&self, key: &str) -> ApiResult<Json> {
        answer(self.c.effects.store.setting(key, Json::Null).map_err(api_error)?)
    }
    pub fn read_text(&self, path: &std::path::Path) -> ApiResult<String> {
        std::fs::read_to_string(path).map_err(|e| api_error(driver::errors::Error::io(e, Some(path))))
    }
    pub fn disk_limits(&self, config: &Json) -> ApiResult<Json> {
        Ok(Json::Object(multiplet_disk::disk_quota::published_limits(Some(config))
            .map_err(|e| api_error(crate::env::to_driver(crate::env::disk_error(e))))?))
    }
    pub fn port_limits(&self, config: &Json) -> ApiResult<Json> {
        let limits = network::ports::published_limits(config)
            .map_err(|e| api_error(driver::errors::Error::new("ControlError", e.to_string())))?;
        serde_json::to_value(limits).map_err(|e| api_error(driver::errors::Error::value(e.to_string())))
    }
}

impl Node {
    pub fn platform(&self) -> ApiResult<&Json> {
        self.c.platform().map_err(from_controller)
    }
}

pub(crate) fn raw_profile(profile: &Json) -> ApiResult<harness::modelbackend::RawProfile> {
    harness::modelbackend::parse_profile(profile)
        .map_err(|error| ApiError::External(harness::errors::public_class(&error), error.message))
}
pub(crate) fn admission_error(e: resources::Error) -> ApiError {
    ApiError::Dependency(e)
}

/// `build.json` beside the executable: the build's identity in `info`.
pub(crate) fn build_json_path() -> &'static std::path::Path {
    static PATH: std::sync::LazyLock<std::path::PathBuf> = std::sync::LazyLock::new(|| {
        std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("build.json")))
            .unwrap_or_else(|| std::path::PathBuf::from("build.json"))
    });
    &PATH
}

impl Node {
    /// The driver's capabilities receipt.
    pub(crate) fn advertised(&self, default: Option<&Json>) -> ApiResult<Json> {
        match controller::effects::Backend::advertised(&self.c.effects) {
            Ok(receipt) => {
                let mut value = json_of(&receipt)?;
                value.sort_all_objects();
                Ok(value)
            }
            Err(e) if default.is_some() && e.class == "NotImplemented" => Ok(default.cloned().unwrap_or(Json::Null)),
            Err(e) => Err(from_controller(e)),
        }
    }
    /// Its endpoint accepts a TCP connection.
    pub(crate) fn model_probe(&self, profile: &Json) -> ApiResult<(bool, Option<String>)> {
        harness::modelbackend::health(&raw_profile(profile)?, 1.0, &harness::modelbackend::real_connect)
            .map_err(|error| ApiError::External(harness::errors::public_class(&error), error.message))
    }
}

/// usage.ZERO: the exact counter of a fleet nothing of which ever ran.
fn usage_zero(uid: &str) -> Json {
    serde_json::json!({"sequence": 0, "quality": "exact", "running": false, "active_seconds": 0.0, "agent_seconds": 0.0,
        "unit_seconds": 0.0, "unit_ticks": "0", "ticks_per_unit_second": 51200i64 * 1_000_000,
        "billable_seconds": 0.0, "billable_agent_seconds": 0.0, "billable_unit_ticks": "0",
        "billable_unit_seconds": 0.0, "multiplet_seconds": 0.0, "epoch": format!("u:{uid}")})
}

impl Node {
    pub fn page_rows(&self, after: i64, limit: usize, active: bool) -> ApiResult<(Vec<FleetRow>, Option<String>)> {
        let views = self.c.effects.views();
        if active {
            views.page_rows_unsettled(after, limit, Some(self.c.effects.clock()))
        } else {
            views.page_rows(after, limit)
        }.map_err(kernel_error)
    }
    pub fn index_page(&self, after: i64, limit: usize) -> ApiResult<(Vec<(FleetView, Counts)>, Option<String>)> {
        self.c.effects.views().index_page(after, limit).map_err(kernel_error)
    }
    pub fn decode_row(&self, row: FleetRow) -> ApiResult<FleetView> {
        self.c.effects.views().decode(row, true).map_err(kernel_error)
    }
    /// Billable counters from the effects fold, or the exact
    /// zero of a fleet never metered, or None.
    /// Computes both counters and accounting from ONE fold snapshot (cached by fold watermark).
    pub fn usage_view(&self, fleet: &FleetView) -> ApiResult<Json> {
        let work = std::path::Path::new(&fleet.project_path);
        let uid = fleet.uid.as_str();
        let (built, never_metered) = self.c.meter.view_and_report(work, Some(uid)).map_err(kernel_error)?;
        let Some(built) = built else {
            return Ok(if uid.is_empty() || !never_metered { Json::Null } else { usage_zero(uid) });
        };
        let mut usage = built.0.clone();
        usage.active_seconds = usage.billable_seconds;
        usage.agent_seconds = usage.billable_agent_seconds;
        usage.unit_ticks.clone_from(&usage.billable_unit_ticks);
        usage.unit_seconds = usage.billable_unit_seconds;
        let mut out = json_of(&usage)?;
        out["counter_scope"] = "billable".into();
        let acc = built.1.clone();
        if let Some(untraced) = acc.get("untraced_seconds").cloned() {
            out["untraced_seconds"] = untraced;
        }
        out["accounting"] = acc;
        Ok(out)
    }
    pub fn build_times(&self, build: &::store::builds::Build) -> ApiResult<controller::orchestration::builds::Times> {
        let created = build.created.is_finite().then_some(build.created);
        let updated = build.updated.is_finite().then_some(build.updated);
        controller::orchestration::builds::times(&self.c.effects.store, &build.tag, Some(build.phase), created, updated).map_err(kernel_error)
    }
    pub fn image_get(&self, tag: &str) -> ApiResult<Option<nodecore::imagestore::ImageRecord>> {
        let store = nodecore::imagestore::ImageStore::new(self.root()).map_err(|e| api_error(e.into()))?;
        store.get(tag).map_err(|e| api_error(e.into()))
    }
    /// Wall-clock seconds.
    pub fn time(&self) -> f64 {
        kernel::clock::wall_time()
    }
}

impl Node {
    /// Image names and their resolved content tags.
    pub fn resolve_tags(&self, spec: &Json) -> ApiResult<std::collections::BTreeMap<String, String>> {
        let images = crate::handlers::item(spec, "images")?;
        let seeds = controller::orchestration::builds::seeds_of(spec).map_err(kernel_error)?;
        let platform = self.c.effects.platform_digests().map_err(from_controller)?;
        controller::orchestration::builds::resolve_tags(&self.c.effects.store, &platform, images.as_object().unwrap_or(&serde_json::Map::new()), &seeds).map_err(kernel_error)
    }
}

impl Node {
    /// An agent id the fleet has.
    pub fn has_agent(&self, name: &str, agent: &str) -> ApiResult<bool> {
        nodecore::inspection::has_agent(&self.c.effects.store, name, agent).map_err(api_error)
    }
    /// Where the fleet's saved runs are kept: `<archive root>/<workspace name>`, or None.
    pub fn archive_root(&self, workspace: &str) -> ApiResult<Option<std::path::PathBuf>> {
        let Some(root) = self.c.archive_root().map_err(kernel_error)? else { return Ok(None) };
        let work = self.c.workspace(workspace);
        Ok(Some(root.join(work.file_name().unwrap_or_default())))
    }
    /// `(n, path)` of the fleet's saved-run folders, oldest first.
    pub fn generations(&self, workspace: &str) -> ApiResult<Vec<(num_bigint::BigInt, std::path::PathBuf)>> {
        let Some(base) = self.archive_root(workspace)? else { return Ok(vec![]) };
        let Ok(entries) = std::fs::read_dir(&base) else { return Ok(vec![]) };
        let mut out: Vec<(num_bigint::BigInt, std::path::PathBuf)> = vec![];
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = base.join(&name);
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) && path.is_dir() {
                out.push((name.parse().unwrap_or_default(), path));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
    /// Why the last stop is to be archived, or None (run_storage::pack_due).
    pub fn needs_pack(&self, work: &std::path::Path) -> ApiResult<Option<String>> {
        let record = nodecore::run_storage::read(work).map_err(typed_api_error)?;
        Ok(nodecore::run_storage::pack_due(&record))
    }
    /// The fleet's storage: its tier, saved version and the last job failure.
    pub fn cold_view(&self, work: &std::path::Path) -> ApiResult<Json> {
        let record = nodecore::run_storage::read(work).map_err(typed_api_error)?;
        let mut view = serde_json::json!({"tier": nodecore::run_storage::tier(&record)});
        if let Some(saved) = record.saved {
            view["source"] = Json::String(saved.archive.to_string());
        }
        if let Some(job) = record.job.as_ref().filter(|j| j.attempt > 0 && j.reason.is_some()) {
            view["error"] = serde_json::json!({"action": format!("{:?}", job.kind).to_lowercase(), "error": job.reason, "parked": job.parked});
        }
        Ok(view)
    }
}

impl Node {
    /// Its errors (the second
    /// element is the summary).
    pub fn limit_errors(&self, doc: &Json, limits: &Json, lifetime: &Json) -> ApiResult<Vec<String>> {
        Ok(multiplet_spec::limits::check(doc, limits, lifetime).map_err(|e| api_error(driver::Error::from(e)))?.0)
    }
}

impl Node {
    pub fn fleet_disk_status(&self, platform: &Json, uid: &str) -> ApiResult<Json> {
        Ok(multiplet_disk::disk_quota::fleet_status(Some(platform), uid)
            .map_err(|e| api_error(crate::env::to_driver(crate::env::disk_error(e))))?.unwrap_or(Json::Null))
    }
}

impl Node {
    /// The incident for a refused answer, once per fleet and route an hour: it names the
    /// route, never the address.
    pub fn report(&self, name: &str, source: &str) -> ApiResult<()> {
        if !nodecore::exposure::should_report(&nodecore::exposure::STATE, name, source, kernel::clock::monotonic()) {
            return Ok(());
        }
        self.c.event(name, nodecore::exposure::INCIDENT, &serde_json::json!({"source": source})).map_err(from_controller)
    }
}

/// A controller command's failure as the node API's: FleetFailures keeps its per-fleet
/// failures and result; anything else keeps its error class.
pub(crate) fn fleet_error(e: controller::effects::FleetError) -> ApiError {
    if e.error.class == "FleetFailures" {
        let failures = e.failures.as_ref().map(|d| d.iter().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect()).unwrap_or_default();
        let what = e.error.attrs.get("what").and_then(Json::as_str).map(str::to_owned).unwrap_or_default();
        return ApiError::FleetFailures { what, failures, result: answer(e.result).unwrap_or(Json::Null), message: e.error.text.clone() };
    }
    from_controller(e.error)
}

impl Node {
    pub fn command(&self, action: &str, payload: &Json) -> ApiResult<Json> {
        answer(crate::env::command(&self.c, action, Some(payload), None).map_err(fleet_error)?)
    }
}

impl Node {
    /// The request id anchors the mutation it makes.
    pub(crate) fn accepting_request<T>(&self, id: &str, f: impl FnOnce() -> ApiResult<T>) -> ApiResult<T> {
        let mut failure = None;
        let out = self.c.accepting_request(id.to_owned(), || match f() {
            Ok(v) => Ok(Some(v)),
            Err(e) => { failure = Some(e); Err(controller::Error::from(driver::errors::Error::new("ApiError", "released"))) }
        });
        match (out, failure) {
            (_, Some(e)) => Err(e),
            (Ok(Some(v)), None) => Ok(v),
            (Ok(None), None) => unreachable!("the body ran"),
            (Err(e), None) => Err(from_controller(e)),
        }
    }
    pub(crate) fn ensure_stop_intent(&self, name: &str) -> ApiResult<()> {
        self.c.ensure_stop_intent(name).map_err(from_controller)
    }
    pub(crate) fn publish(&self) -> ApiResult<()> {
        self.c.publish_dirty().map_err(from_controller)
    }
}

impl Node {
    pub(crate) fn validate_uuid4(&self) -> ApiResult<String> {
        let hex = nodecore::assets::uuid4_hex().map_err(|e| api_error(e.into()))?;
        Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
    }

}

impl Node {
    pub fn observed(&self, f: &FleetView) -> ApiResult<Json> {
        let members = f.spec["spec"].get("agents").map(<Vec<_> as serde::Deserialize>::deserialize).transpose()
            .map_err(|e| api_error(driver::errors::Error::value(e.to_string())))?.unwrap_or_default();
        nodecore::inspection::observed(&self.c.effects, &f.workspace, Some(f.phase), &members).map_err(api_error)
    }
    pub fn profile_of(&self, spec: &Json, agent: &Json) -> ApiResult<String> {
        let p = multiplet_spec::fleet::profile_of(spec, agent);
        Ok(p.as_str().map(str::to_string).unwrap_or_else(|| p.to_string()))
    }
}

impl Node {
    /// `f` with the store's commits waiting for one group fsync after it.
    pub(crate) fn deferred_durability<T>(&self, f: impl FnOnce() -> ApiResult<T>) -> ApiResult<T> {
        self.c.effects.store.deferred_durability(f)
    }
    /// The deferred commits made durable together.
    pub(crate) fn durable(&self) -> ApiResult<()> {
        self.c.effects.store.durable(None).map_err(api_error)
    }

}


/// The message intake's batches: each batch opens the node over its root.
impl Node {
    /// Per item, (response, operation), an error, or a replay.
    pub(crate) fn accept_messages(&self, items: &[controller::MessageItem]) -> ApiResult<Vec<crate::handlers::Accepted>> {
        let accepted = self.c.accept_messages(items).map_err(from_controller)?;
        Ok(accepted.into_iter().map(|item| match item {
            None => crate::handlers::Accepted::Replay,
            Some(Ok((mut response, operation))) => {
                response.sort_all_objects();
                crate::handlers::Accepted::New(response, operation)
            }
            Some(Err(e)) => crate::handlers::Accepted::Error(from_controller(e)),
        }).collect())
    }
    pub(crate) fn deliver_messages(&self) -> ApiResult<()> {
        self.c.deliver_messages().map_err(from_controller)
    }
}

impl Node {
    /// Sweep expired export records and their staged files.
    pub fn sweep_exports(&self) -> ApiResult<()> {
        let now = kernel::clock::wall_time();
        nodecore::transfers::sweep(&self.c.effects.store.root, now).map_err(api_error)
    }

    pub fn export_status(&self, id: &str, fleet: &str) -> ApiResult<Option<nodecore::transfers::ExportView>> {
        nodecore::transfers::status(&self.c.effects.store.root, id, fleet).map_err(api_error)
    }

    pub fn remove_export(&self, id: &str, fleet: &str) -> ApiResult<()> {
        nodecore::transfers::remove(&self.c.effects.store.root, id, fleet)
            .map(drop).map_err(api_error)
    }
}

/// The host service's client for the live viewer.
impl nodecore::guest_files::GuestCall for NodeGuest {
    fn call(&self, req: &nodecore::guest_files::Request) -> driver::errors::Result<nodecore::guest_files::Reply> {
        nodecore::guest_files::Client { socket_path: self.socket.clone() }.call(req)
    }
}

/// The guest's files as node-core's file tree (guest_files::Files over the host service).
impl nodecore::guest_files::FileTree for NodeGuest {
    fn listing(&self, dirs: &[Dir], after: Option<&str>, limit: Option<usize>) -> kernel::Result<nodecore::guest_files::Listings> {
        self.with_files(|f| f.listing(dirs, after, limit))
    }
    fn stat(&self, parts: &[String]) -> kernel::Result<Stat> {
        self.with_files(|f| f.stat(parts))
    }
    fn open(&self, paths: &[Vec<String>]) -> kernel::Result<Vec<kernel::Result<nodecore::guest_files::Opened>>> {
        self.with_files(|f| f.open(paths))
    }
    fn open_file(&self, parts: &[String]) -> kernel::Result<nodecore::guest_files::Opened> {
        self.with_files(|f| f.open_file(parts))
    }
}


impl Node {
    #[allow(clippy::too_many_arguments)]
    pub fn start_export(&self, id: &str, fleet: &str, files: NodeGuest, parts: &[String],
        name: Option<&str>, label: &str, snapshot: bool, limit: Option<u64>,
        reading: nodecore::run_storage::Reading) -> ApiResult<()> {
        nodecore::transfers::start_with_hold(&self.c.effects.store.root, id, fleet,
            Box::new(files), parts, name, label, snapshot, limit, Some(reading)).map_err(api_error)
    }
}

impl Node {
    pub(crate) fn forget(&self, fid: &str, dry: bool, ack: bool, versions: &[String]) -> ApiResult<Json> {
        answer(crate::forget::Forget { c: &self.c }.forget(fid, dry, ack, versions).map_err(api_error)?)
    }
}

impl Node {
    pub fn view_sources(&self, fleet: &FleetView, stopped: bool) -> ApiResult<nodecore::viewing::Sources> {
        let run = crate::viewing::ViewFleet { root: self.root().to_owned(), name: fleet.name.clone(), work: self.c.workspace(&fleet.workspace) };
        nodecore::viewing::sources(&nodecore::viewing::STATE, &run, &crate::viewing::NodeViews, stopped)
            .map_err(|e| api_error(e.into()))
    }
    pub fn viewer(&self, run: crate::viewing::ViewFleet, stopped: bool, source: &str) -> ApiResult<std::sync::Arc<crate::viewer::Viewer>> {
        let no_source = |e: kernel::Error| match e.kind {
            kernel::Kind::NotFound => ApiError::External("NoSource", e.message),
            _ => typed_api_error(e),
        };
        let source = nodecore::viewing::Source::parse(source).map_err(no_source)?;
        nodecore::viewing::viewer(&nodecore::viewing::STATE, std::sync::Arc::new(run), &crate::viewing::NodeViews,
            stopped, source).map_err(no_source)
    }

}

/// The folder of a fleet's saved run `n` (a run version: `manifest.json` and `blobs/`), if
/// the node keeps it.
pub fn saved_run_folder(root: &std::path::Path, fleet_id: &str, n: i64) -> Option<std::path::PathBuf> {
    let api = open(root).ok()?;
    let fleet = api.get(fleet_id).ok()?;
    let folder = api.archive_root(&fleet.workspace).ok()??.join(n.to_string());
    folder.join("manifest.json").is_file().then_some(folder)
}


#[cfg(test)]
mod os_error_text {
    /// An OS error crossing the controller keeps what it was about (its path), so the
    /// node's log and answer say more than "[Errno 13] Permission denied".
    #[test]
    fn an_os_error_keeps_its_path_through_the_controller() {
        let path = std::path::Path::new("/w/projects/f/holds/reader-1-0");
        let e: controller::Error = kernel::Error::errno(libc::EACCES, Some(path)).into();
        let back = kernel::Error::from(crate::env::to_driver(e));
        assert_eq!(back.errno, Some(libc::EACCES));
        assert!(back.message.contains("/w/projects/f/holds/reader-1-0"), "{}", back.message);
        match super::typed_api_error(back) {
            crate::handlers::Error::Dependency(d) => {
                assert_eq!(d.errno, Some(libc::EACCES));
                assert!(d.message.contains("holds/reader-1-0") && !d.message.contains("[Errno 13] [Errno 13]"), "{}", d.message);
            }
            other => panic!("{other:?}"),
        }
    }
}
