//! The node's local HTTP server, on a loopback address only: the admin endpoints
//! (`/healthz`, `/metrics`, `/health`, `/v1/commands` for `multiplet node --url`), the public API
//! (`/cp/v1`) and the dashboard, and beside it the reconciler threads.
//!
//! The wire is `kernel::http` (hyper). A linked node is reached through its
//! control plane (`dialin`), not through this listener. The admin endpoints are a local
//! caller: on a standalone node (lifecycle authority `local`) they take every verb; on a
//! managed node (`control-plane`) only read and ops verbs.

use crate::{Error, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use kernel::{fs, http::{self, BodyError, Request, Response}};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Mutex;
use std::{
    io::Read,
    net::{SocketAddr, TcpListener, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// A connection that has not sent its request head within 30 s is closed, as is one that
/// takes none of its response for 300 s, and past 256 open connections a new one is closed
/// at once: no caller holds the server before its credential is checked.
pub const LIMITS: http::Limits = http::Limits { head: Duration::from_secs(30), stall: Duration::from_secs(300), connections: 256 };

// A generated token is 43 characters; anything much shorter was not made here.
pub const MIN_TOKEN: usize = 32;

/// The largest `/v1/commands` body, and the largest `/cp/v1` body (a create with inline assets).
const COMMAND_BODY_MAX: usize = 90 * 1024 * 1024;
pub const PUBLIC_BODY_MAX: usize = 96 * 1024 * 1024;
/// An upload part read before authorization: the client sends 16 MiB parts.
const UPLOAD_PART_MAX: usize = 17 * 1024 * 1024;
/// Any other body read before authorization (the dashboard sign-in's token).
const UNAUTHORIZED_BODY_MAX: usize = 64 * 1024;

/// The admin token's file, made on first use (mode 0600, never replaced once it exists).
pub fn token_file(root: &Path) -> Result<PathBuf> {
    let path = hostbase::system::lexical(&root.join("admin.token"));
    if !path.exists() {
        let mut secret = [0; 32];
        getrandom::getrandom(&mut secret).map_err(|e| Error::new("IoError", e.to_string()))?;
        if let Err(e) = fs::atomic_create(&path, format!("{}\n", URL_SAFE_NO_PAD.encode(secret)).as_bytes(), 0o600) {
            if e.errno != Some(libc::EEXIST) {
                return Err(Error::new(e.class(), e.message));
            }
        }
    }
    if crate::fileio::read_text(&path)?.trim().chars().count() < MIN_TOKEN {
        return Err(Error::control(format!("{} holds no usable token (under {MIN_TOKEN} characters); remove it to generate a new one", path.display())));
    }
    Ok(path)
}

/// Whether an `Authorization` header is `Bearer <token>`, compared in constant time. A
/// token shorter than one made here never matches.
pub fn bearer_matches(header: &str, token: &str) -> bool {
    use subtle::ConstantTimeEq;
    token.len() >= MIN_TOKEN && bool::from(header.as_bytes().ct_eq(format!("Bearer {token}").as_bytes()))
}

pub fn loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

pub trait Controller: Send + Sync {
    fn command(&self, action: &str, payload: &Value, caller: &str) -> Result<Value>;
    fn collect(&self) -> Result<Value>;
    /// The full pass (accounting, upkeep, observation), then every fleet asked of the lane.
    fn pass(&self) -> Result<()>;
    /// A turn of the lifecycle lane over what was woken; `swept`: when it last looked
    /// at every fleet, kept by the lifecycle thread (`controller::Controller::lane`).
    fn lane(&self, woken: crate::wake::Woken, swept: &mut f64) -> Result<()>;
    fn controller_incident(&self, message: &str) -> Result<()>;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    action: String,
    #[serde(default = "empty_payload")]
    payload: Value,
}

fn empty_payload() -> Value {
    Value::Object(serde_json::Map::new())
}

#[derive(Serialize)]
struct CommandResult {
    result: Value,
}

#[derive(Serialize)]
struct ErrorReply<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Option<&'a str>>,
}

/// A request under `/cp/v1` (the node's public API) or for the local dashboard (`/`,
/// `/dashboard/`). The bearer check is made here; capability routes (blob reads, upload
/// parts, export bundles) carry their own key and are told the caller was not authorized.
pub struct PublicRequest {
    pub method: String,
    /// Path and query as sent.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// This server's own origin (`http://127.0.0.1:PORT`), for URLs it hands out.
    pub origin: String,
    pub authorized: bool,
}
impl PublicRequest {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
}
pub struct PublicReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
    pub length: u64,
}
impl PublicReply {
    pub fn bytes(status: u16, content_type: &str, data: Vec<u8>) -> Self {
        let length = data.len() as u64;
        Self { status, headers: vec![("Content-Type".into(), content_type.into())], body: Box::new(std::io::Cursor::new(data)), length }
    }
}

pub trait Host: Send + Sync {
    fn controller(&self, root: &Path) -> Result<Box<dyn Controller>>;
    /// Optional direct HTTP handler for streaming or protocol-upgrade public routes
    /// (`/cp/v1/fleets/:id/stream` SSE and `/cp/v1/fleets/:id/ingress/:name/*` HTTP/SSE/WS).
    /// Returning `None` falls through to the buffered `public()` handler.
    fn public_stream(&self, _root: &Path, _request: &mut Request, _authorized: bool) -> Option<Response> {
        None
    }
    /// The public API (`/cp/v1`) and the dashboard; a node without them answers 404.
    fn public(&self, _root: &Path, _request: PublicRequest) -> PublicReply {
        PublicReply::bytes(404, "application/json", br#"{"error":{"code":"not_found","message":"unknown endpoint","details":{}}}"#.to_vec())
    }
    /// `GET /metrics`: the Prometheus text (docs/health.md); a host may first set the gauges it
    /// reads at scrape time.
    fn metrics(&self, _root: &Path) -> String {
        kernel::metrics::render()
    }
    /// `GET /healthz`: whether this node can work, and why not (crate::healthz).
    fn healthz(&self, _root: &Path) -> crate::healthz::Healthz {
        crate::healthz::Healthz::default()
    }
    fn fault(&self, where_: &str, error: Error) -> Result<()>;
    fn print_exc(&self, error: &Error);
}

fn error(status: u16, message: &str) -> Result<Response> {
    Ok(Response::json(status, &ErrorReply { error: message, code: None, reason: None }))
}

struct Api {
    host: Arc<dyn Host>,
    root: PathBuf,
    origin: String,
    token: String,
}

impl Api {
    fn answer(&self, mut request: Request) -> Response {
        let path = request.path();
        let public = path == "/" || ["/cp/v1", "/dashboard"].iter().any(|p| path.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
        let authorized = bearer_matches(request.header("authorization").unwrap_or_default(), &self.token);
        let reply = if public { self.public(&mut request, authorized) } else { self.admin(&mut request, authorized) };
        reply
            .or_else(|e| {
                self.host.print_exc(&e);
                error(500, "internal error")
            })
            .unwrap_or_else(|_| Response::bytes(500, "text/plain", Vec::new()))
            .default_header("Cache-Control", "no-store")
            .default_header("X-Content-Type-Options", "nosniff")
    }

    fn admin(&self, request: &mut Request, authorized: bool) -> Result<Response> {
        let (method, path) = (request.method.clone(), request.path().to_owned());
        match (method.as_str(), path.as_str()) {
            ("GET", "/healthz") => {
                let healthz = self.host.healthz(&self.root);
                Ok(Response::json(healthz.http_status(), &healthz.wire()))
            }
            ("GET", "/metrics") => Ok(Response::bytes(200, "text/plain; version=0.0.4", self.host.metrics(&self.root).into_bytes())),
            ("GET", "/health") | ("POST", "/v1/commands") if !authorized => error(401, "bearer token required"),
            ("GET", "/health") => match self.host.controller(&self.root).and_then(|c| c.collect()) {
                Ok(health) => Ok(Response::json(200, &health)),
                Err(e) => {
                    self.host.fault("admin /health", e)?;
                    error(500, "health unavailable; see the service journal")
                }
            },
            ("POST", "/v1/commands") => self.command(request),
            ("GET" | "POST", _) => error(404, "unknown endpoint"),
            _ => error(501, "unsupported method"),
        }
    }

    fn command(&self, request: &mut Request) -> Result<Response> {
        if request.header("content-type").and_then(|t| t.split(';').next()) != Some("application/json") {
            return error(415, "application/json required");
        }
        let body = match request.body(COMMAND_BODY_MAX, Duration::from_secs(30)) {
            Ok(body) if !body.is_empty() => body,
            Ok(_) | Err(BodyError::TooLarge) => return error(413, "invalid body length or request exceeds 90 MiB"),
            Err(BodyError::Incomplete) => return error(400, "incomplete request body"),
        };
        let data: Command = match serde_json::from_slice(&body) {
            Ok(data) => data,
            Err(_) => return error(400, "expected an action string and optional payload"),
        };
        let e = match self.host.controller(&self.root).and_then(|c| {
            c.command(&data.action, &data.payload, crate::lifecycle_authority::LOCAL)
        }) {
            Ok(result) => return Ok(Response::json(200, &CommandResult { result })),
            Err(e) => e,
        };
        if e.kind() == kernel::Kind::NotResumable {
            let reason = e.attrs.get("reason").and_then(|v| v.as_str());
            return Ok(Response::json(409, &ErrorReply { error: &e.to_string(), code: Some("not_resumable"), reason: Some(reason) }));
        }
        let status = match e.kind() {
            kernel::Kind::NotAuthority => 403,
            kernel::Kind::Conflict => 409,
            kernel::Kind::Unsupported => 422,
            kernel::Kind::Unavailable => 503,
            _ if e.is_control() || e.is_value() || matches!(e.class.as_str(), "MissingKey" | "InvalidType") => 400,
            _ => return error(500, "internal controller failure; inspect operator incidents"),
        };
        error(status, &e.to_string())
    }

    /// `/cp/v1` and the dashboard: streaming/upgrade routes first, else the body read
    /// (after the bearer check, unless the route carries its own key) and the host's answer streamed.
    fn public(&self, request: &mut Request, authorized: bool) -> Result<Response> {
        if let Some(response) = self.host.public_stream(&self.root, request, authorized) {
            return Ok(response);
        }
        // Nothing is read for a caller without the token, but on the routes that carry their
        // own key (the dashboard's pages and sign-in, upload parts, blobs, export bundles).
        if !authorized && !keyed_route(request.path()) {
            return error(401, "bearer token required");
        }
        // Before authorization only an upload part (its own key, 16 MiB parts) may be large;
        // every other keyed route takes a small body or none.
        let part = request.method == "PUT" && upload_part(request.path());
        let max = if authorized { PUBLIC_BODY_MAX } else if part { UPLOAD_PART_MAX } else { UNAUTHORIZED_BODY_MAX };
        let body = match request.body(max, Duration::from_secs(60)) {
            Ok(body) => body,
            Err(BodyError::TooLarge) => return error(413, &format!("request exceeds {} KiB", max >> 10)),
            Err(BodyError::Incomplete) => return error(400, "incomplete request body"),
        };
        let reply = self.host.public(&self.root, PublicRequest {
            method: request.method.clone(),
            target: request.target.clone(),
            headers: std::mem::take(&mut request.headers),
            body,
            origin: self.origin.clone(),
            authorized,
        });
        Ok(Response::stream(reply.status, reply.headers, reply.body, reply.length))
    }
}

/// The running server; dropping it closes the listener.
pub struct Server {
    pub address: SocketAddr,
    pub stop_reconciler: Arc<crate::link::Event>,
    _http: http::Server,
}
impl Server {
    /// Stop the controller's threads (the lane at once, the pass after its current one).
    pub fn stop(&self) {
        self.stop_reconciler.set();
        crate::wake::interrupt();
    }
}

/// One turn of the controller on `root` (`turn`: its full pass or a lane turn). A
/// failure inside it is recorded as a critical incident; only a failure to record that
/// is returned.
fn reconcile_pass(host: &dyn Host, root: &Path, permissions: &Mutex<HashSet<String>>, turn: impl FnOnce(&dyn Controller) -> Result<()>) -> Result<()> {
    if let Err(e) = host.controller(root).and_then(|c| turn(c.as_ref())) {
        if !e.is_recoverable() {
            return Err(e);
        }
        // A denied lock can recur on every turn of either thread. Keep serving
        // and retrying it, with one incident for each permission failure.
        let error = e.to_string();
        if (e.class == "PermissionDenied" || matches!(e.errno, Some(libc::EACCES | libc::EPERM)))
            && !permissions.lock().unwrap().insert(error.clone())
        {
            return Ok(());
        }
        if let Err(incident) = host.controller(root).and_then(|c| c.controller_incident(&error)) {
            if !incident.is_recoverable() {
                return Err(incident);
            }
            host.print_exc(&incident)
        }
    }
    Ok(())
}
/// The server on `address:port`, answering from now on; with `reconcile`, the
/// controller's two threads beside it: the full pass every `controller.pass_interval_s`,
/// and the lifecycle lane, which serves a fleet as soon as a command or a finished host
/// job wakes it (`wake`) and every fleet after each full pass.
pub fn make_server(host: Arc<dyn Host>, root: &Path, address: &str, port: u16, reconcile: bool, limits: http::Limits) -> Result<Server> {
    if !loopback(address) {
        return Err(Error::control(format!("the node serves no inbound port: --host must be a loopback address, not {address} (the node dials in to its control plane: multiplet node join)")));
    }
    let root = hostbase::system::resolve(root)?;
    let token = crate::fileio::read_text(&token_file(&root)?)?.trim().to_owned();
    let bind = (address, port)
        .to_socket_addrs()
        .map_err(|e| Error::io(e, None))?
        .find(|a| a.is_ipv4() && a.ip().is_loopback())
        .ok_or_else(|| Error::control(format!("{address} has no IPv4 loopback address to listen on")))?;
    let listener = TcpListener::bind(bind).map_err(|e| Error::io(e, None))?;
    let bound = listener.local_addr().map_err(|e| Error::io(e, None))?;
    let api = Api { host: host.clone(), root: root.clone(), origin: format!("http://{bound}"), token };
    let http = http::serve(listener, limits, move |request| api.answer(request)).map_err(|e| Error::io(e, None))?;
    let server = Server { address: bound, stop_reconciler: Default::default(), _http: http };
    if reconcile {
        let permissions = Arc::new(Mutex::new(HashSet::new()));
        let pass_permissions = permissions.clone();
        let interval = || std::time::Duration::from_secs_f64(multiplet_config::get().controller.pass_interval_s);
        let (stop, pass_host, pass_root) = (server.stop_reconciler.clone(), host.clone(), root.clone());
        std::thread::Builder::new()
            .name("Thread (reconcile)".into())
            .spawn(move || {
                // The first pass at once (startup work and every fleet on the lane), then
                // one every controller.pass_interval_s.
                loop {
                    if let Err(e) = reconcile_pass(pass_host.as_ref(), &pass_root, &pass_permissions, |c| c.pass()) {
                        pass_host.print_exc(&e);
                        break;
                    }
                    if stop.wait(interval().as_secs_f64()) {
                        break;
                    }
                }
            })
            .map_err(|e| Error::io(e, None))?;
        let stop = server.stop_reconciler.clone();
        std::thread::Builder::new()
            .name("Thread (lifecycle)".into())
            .spawn(move || {
                // When the lane last looked at every fleet: never, so its first turn does.
                let mut swept = 0.0;
                while !stop.is_set() {
                    let Some(woken) = crate::wake::wait(&root, interval()) else { continue };
                    if let Err(e) = reconcile_pass(host.as_ref(), &root, &permissions, |c| c.lane(woken, &mut swept)) {
                        host.print_exc(&e);
                    }
                }
            })
            .map_err(|e| Error::io(e, None))?;
    }
    Ok(server)
}
/// Public routes that carry their own key instead of the bearer: the dashboard (its pages,
/// sign-in and session-cookie reads), upload parts, blobs and export bundles.
fn upload_part(path: &str) -> bool {
    let p: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    matches!(p.as_slice(), ["cp", "v1", "uploads", _, "parts", _])
}

fn keyed_route(target: &str) -> bool {
    let path = target.split('?').next().unwrap_or_default();
    let p: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    path == "/"
        || p.first() == Some(&"dashboard")
        || matches!(p.as_slice(), ["cp", "v1", "blobs", _] | ["cp", "v1", "uploads", _, "parts", _] | ["cp", "v1", "fleets", _, "exports", _, "content"])
}

#[cfg(test)]
mod reconcile_tests {
    use super::*;

    #[derive(Clone, Default)]
    struct HostWithIncidents(Arc<Mutex<Vec<String>>>);

    impl Host for HostWithIncidents {
        fn controller(&self, _: &Path) -> Result<Box<dyn Controller>> { Ok(Box::new(self.clone())) }
        fn fault(&self, _: &str, _: Error) -> Result<()> { Ok(()) }
        fn print_exc(&self, error: &Error) { panic!("{error}") }
    }

    impl Controller for HostWithIncidents {
        fn command(&self, _: &str, _: &Value, _: &str) -> Result<Value> { unreachable!() }
        fn collect(&self) -> Result<Value> { unreachable!() }
        fn pass(&self) -> Result<()> { Ok(()) }
        fn lane(&self, _: crate::wake::Woken, _: &mut f64) -> Result<()> { Ok(()) }
        fn controller_incident(&self, message: &str) -> Result<()> {
            self.0.lock().unwrap().push(message.to_owned());
            Ok(())
        }
    }

    #[test]
    fn repeated_denials_share_one_incident_and_reconciliation_continues() {
        let host = HostWithIncidents::default();
        let permissions = Mutex::default();
        let root = Path::new("control");
        let lock = root.join("projects/f/runtime/execution-usage.lock");
        for _ in 0..30 {
            reconcile_pass(&host, root, &permissions, |_| Err(Error::os(libc::EACCES, Some(&lock)))).unwrap();
        }
        reconcile_pass(&host, root, &permissions, |controller| controller.pass()).unwrap();
        let written = host.0.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert!(written[0].contains("execution-usage.lock"));
    }
}
