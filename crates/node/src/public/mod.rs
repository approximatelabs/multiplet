//! The public API (`/cp/v1`), served by the node itself on its loopback admin listener with
//! the node's admin token (node/api/SPEC.md "Public API"; the open routes). A single machine has one
//! local scope: the caller acts as the node's operator, so writes pass the node's lifecycle
//! authority as a `local` caller (a node joined to a control plane refuses them).
//!
//! Most routes are the node API's own answer (`/node/v1`, node/api/SPEC.md); this layer adds
//! what the node does not keep: display names and create request ids, registered models,
//! secret values, the dataset catalog and its blobs, and exports handed out as local URLs.
mod dashboard;
pub mod copies;
mod datasets;
pub(crate) mod fleets;
pub mod store;
mod stream;

use nodecore::api::{PublicReply, PublicRequest};
use serde_json::{json, Value};
use std::path::Path;
use store::Store;

/// An answer: status and JSON body, or raw bytes the node produced.
pub enum Reply {
    Json(u16, Value),
    Raw(PublicReply),
}
pub type Answer = std::result::Result<Reply, Reply>;

pub fn error(status: u16, code: &str, message: impl Into<String>) -> Reply {
    Reply::Json(status, json!({"error": {"code": code, "message": message.into(), "details": {}}}))
}
pub fn error_with(status: u16, code: &str, message: impl Into<String>, details: Value) -> Reply {
    Reply::Json(status, json!({"error": {"code": code, "message": message.into(), "details": details}}))
}
pub fn bad(message: impl Into<String>) -> Reply {
    error(400, "bad_request", message)
}
pub fn not_found(message: impl Into<String>) -> Reply {
    error(404, "not_found", message)
}
pub fn internal(message: impl std::fmt::Display) -> Reply {
    error(500, "internal", message.to_string())
}

/// One request's context: the state directory, the parsed target and body, the store.
pub struct Ctx<'a> {
    pub root: &'a Path,
    pub method: &'a str,
    pub path: Vec<String>,
    pub query: Vec<(String, String)>,
    pub raw_query: &'a str,
    pub body: &'a [u8],
    pub request: &'a PublicRequest,
    pub store: Store,
}

impl Ctx<'_> {
    pub fn param(&self, k: &str) -> Option<&str> {
        self.query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
    /// Refuses query parameters a route does not take.
    pub fn params(&self, allowed: &[&str]) -> std::result::Result<(), Reply> {
        match self.query.iter().find(|(k, _)| !allowed.contains(&k.as_str())) {
            Some((k, _)) => Err(bad(format!("unknown query parameter {k}"))),
            None => Ok(()),
        }
    }
    pub fn json(&self) -> std::result::Result<Value, Reply> {
        if self.body.is_empty() {
            return Ok(json!({}));
        }
        let v: Value = serde_json::from_slice(self.body).map_err(|e| bad(format!("the body is not JSON: {e}")))?;
        if !v.is_object() {
            return Err(bad("the body must be a JSON object"));
        }
        Ok(v)
    }
    /// A URL on this listener that needs no bearer: `k` proves the node handed it out for
    /// `path` until `e`. Without the node's secret no URL is handed out.
    pub fn capability_url(&self, path: &str) -> std::result::Result<String, Reply> {
        let expires = store::now() as u64 + multiplet_config::get().api.capability_url_s;
        let key = sign(self.root, path, expires).ok_or_else(|| internal("the node's capability key cannot be read"))?;
        Ok(format!("{}{path}?e={expires}&k={key}", self.request.origin))
    }
    /// Refuses a capability route whose URL this node did not hand out (or that expired).
    pub fn capable(&self, path: &str) -> std::result::Result<(), Reply> {
        if verify(self.root, path, self.param("e"), self.param("k")) {
            Ok(())
        } else {
            Err(error(403, "forbidden", "this URL was not handed out by this node, or it expired"))
        }
    }
    pub fn node(&self) -> Node<'_> {
        Node { root: self.root }
    }
}

/// This node's secret for the keys it hands out (`<state>/public/capability.key`, made once,
/// mode 0600); None when it cannot be read or made: nothing is then handed out or accepted.
fn node_secret(root: &Path) -> Option<Vec<u8>> {
    use multiplet_spec::sealed::Entropy;
    let path = root.join("public").join("capability.key");
    nodecore::sealed::key_file(&path, || Ok(multiplet_spec::sealed::SystemEntropy.bytes(32)?)).ok().flatten().filter(|k| k.len() == 32)
}

fn hmac(key: &[u8], message: &[u8]) -> String {
    hmac_raw(key, message).iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-SHA256.
pub(super) fn hmac_raw(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let hashed;
    let key = if key.len() > 64 { hashed = Sha256::digest(key); &hashed[..] } else { key };
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key);
    let pad = |b: u8| block.iter().map(|k| k ^ b).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

/// The key for `path` until `expires` (Unix seconds).
pub(super) fn sign(root: &Path, path: &str, expires: u64) -> Option<String> {
    Some(hmac(&node_secret(root)?, format!("{path}\n{expires}").as_bytes()))
}

/// Whether `key` is this node's for `path` and `expires` has not passed (constant time).
pub(super) fn verify(root: &Path, path: &str, expires: Option<&str>, key: Option<&str>) -> bool {
    use subtle::ConstantTimeEq;
    let (Some(expires), Some(key)) = (expires.and_then(|e| e.parse::<u64>().ok()), key) else { return false };
    if (expires as f64) < store::now() {
        return false;
    }
    sign(root, path, expires).is_some_and(|want| bool::from(want.as_bytes().ct_eq(key.as_bytes())))
}

/// The node API, called in this process: `/node/v1` plus a path.
pub struct Node<'a> {
    pub root: &'a Path,
}
pub struct NodeAnswer {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub data: Vec<u8>,
}
impl NodeAnswer {
    pub fn value(&self) -> Value {
        serde_json::from_slice(&self.data).unwrap_or(Value::Null)
    }
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// The node's answer as this API's: same status, headers and bytes.
    pub fn reply(self) -> Reply {
        let length = self.data.len() as u64;
        Reply::Raw(PublicReply { status: self.status, headers: self.headers, body: Box::new(std::io::Cursor::new(self.data)), length })
    }
    /// A failed answer passed on as it is.
    pub fn check(self) -> std::result::Result<Self, Reply> {
        if self.ok() {
            Ok(self)
        } else {
            Err(self.reply())
        }
    }
}
impl Node<'_> {
    pub fn call(&self, method: &str, path: &str, query: &str, body: &[u8]) -> std::result::Result<NodeAnswer, Reply> {
        let full = format!("{}{path}", crate::handlers::PREFIX);
        let content_type = if body.is_empty() || method == "PUT" { "" } else { "application/json" };
        let run = || crate::api::handle_encoded(self.root, method, &full, query, body, content_type, "", "local operator (public API)");
        let wire = if method == "GET" {
            run()
        } else {
            use nodecore::lifecycle_authority::{self as authority, Class};
            let verb = format!("{method} {path}");
            match authority::admitted(self.root, authority::LOCAL, &verb, None, Some(Class::Lifecycle), None) {
                Err(e) if authority::is_refusal(&e) => return Err(error(403, "not_authority", e.to_string())),
                Err(e) => return Err(internal(e)),
                Ok(_held) => run(),
            }
        };
        let (status, headers, data) = wire.map_err(|e| internal(e.message()))?;
        let content_type = headers.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map_or_else(|| "application/json".to_owned(), |(_, v)| v.clone());
        let headers = headers.into_iter().collect();
        Ok(NodeAnswer { status, content_type, headers, data })
    }
    pub fn json(&self, method: &str, path: &str, body: &Value) -> std::result::Result<NodeAnswer, Reply> {
        self.call(method, path, "", body.to_string().as_bytes())
    }
    pub fn get(&self, path: &str, query: &str) -> std::result::Result<Value, Reply> {
        Ok(self.call("GET", path, query, b"")?.check()?.value())
    }
    /// A controller command as the node's local operator.
    pub fn command(&self, action: &str, payload: Value) -> std::result::Result<Value, Reply> {
        use nodecore::api::Host;
        let c = crate::serve::NodeHost.controller(self.root).map_err(internal)?;
        c.command(action, &payload, nodecore::lifecycle_authority::LOCAL).map_err(|e| {
            match e.kind() {
                kernel::Kind::NotAuthority => error(403, "not_authority", e.to_string()),
                kernel::Kind::Conflict => error(409, "conflict", e.to_string()),
                _ if e.is_control() || e.is_value() || matches!(e.class.as_str(), "MissingKey" | "InvalidType") => {
                    bad(e.to_string())
                }
                _ => internal(e),
            }
        })
    }
}

fn decode(s: &str) -> String {
    percent_encoding::percent_decode_str(&s.replace('+', " ")).decode_utf8_lossy().into_owned()
}

/// Serve streaming or protocol-upgrade `/cp/v1` routes (`/stream`, `/ingress/:name/*`).
pub fn handle_stream(root: &Path, request: &mut kernel::http::Request, authorized: bool) -> Option<kernel::http::Response> {
    stream::handle(root, request, authorized)
}

/// Serve one `/cp/v1` request.
pub fn handle(root: &Path, request: PublicRequest) -> PublicReply {
    let (path, raw_query) = request.target.split_once('?').unwrap_or((&request.target, ""));
    let all: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(decode).collect();
    let public = all.len() >= 2 && all[0] == "cp" && all[1] == "v1";
    let segments = if public { all[2..].to_vec() } else { all };
    let query: Vec<(String, String)> = raw_query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect();
    let reply = match Store::open(root) {
        Err(e) => internal(e),
        Ok(store) => {
            let ctx = Ctx {
                root,
                method: &request.method,
                path: segments,
                query,
                raw_query,
                body: &request.body,
                request: &request,
                store,
            };
            if public { route(&ctx) } else { dashboard::route(&ctx, &ctx.path.iter().map(String::as_str).collect::<Vec<_>>()) }
                .unwrap_or_else(|e| e)
        }
    };
    match reply {
        Reply::Raw(r) => r,
        Reply::Json(status, v) => PublicReply::bytes(status, "application/json", v.to_string().into_bytes()),
    }
}

fn route(c: &Ctx) -> Answer {
    let p: Vec<&str> = c.path.iter().map(String::as_str).collect();
    // Capability routes: the key in the URL, not the bearer.
    match (c.method, p.as_slice()) {
        ("GET" | "HEAD", ["blobs", sha]) => return datasets::serve_blob(c, sha),
        ("PUT", ["uploads", id, "parts", n]) => return datasets::put_part(c, id, n),
        ("GET" | "HEAD", ["fleets", id, "exports", e, "content"]) => return fleets::export_content(c, id, e),
        _ => {}
    }
    if !c.request.authorized {
        return Err(error(401, "unauthorized", "bearer token required (the node's admin token)"));
    }
    match (c.method, p.as_slice()) {
        ("GET", ["fleets"]) => fleets::list(c),
        ("POST", ["fleets"]) => fleets::create(c),
        ("GET", ["fleets", id]) => fleets::get(c, id),
        ("DELETE", ["fleets", id]) => fleets::delete(c, id),
        ("POST", ["fleets", id, "operations"]) => fleets::operate(c, id),
        ("POST", ["fleets", id, "wake"]) => fleets::wake(c, id),
        ("POST", ["fleets", id, "sleep"]) => fleets::sleep(c, id),
        ("GET", ["fleets", id, "live"]) => fleets::live(c, id),
        ("GET", ["fleets", id, "download"]) => copies::download(c, id),
        ("GET", ["fleets", id, "datasets"]) => datasets::fleet_datasets(c, id),
        ("POST", ["fleets", id, "exports"]) => fleets::start_export(c, id),
        ("GET", ["fleets", id, "exports"]) => fleets::list_exports(c, id),
        ("GET", ["fleets", id, "exports", e]) => fleets::get_export(c, id, e),
        ("GET", ["fleets", id, rest @ ..]) if fleets::PASSTHROUGH.contains(&rest[0]) => fleets::passthrough(c, id),
        ("GET", ["queue"]) => fleets::queue(c),
        ("GET", ["limits"]) => fleets::limits(c),
        ("GET", ["capacity"]) => Ok(c.node().call("GET", "/capacity", "", b"")?.reply()),
        ("POST", ["validate"]) => fleets::validate(c),
        ("GET", ["usage"]) => {
            c.params(&["fleet_id", "agent_id", "cursor", "limit"])?;
            Ok(c.node().call("GET", "/usage", c.raw_query, b"")?.reply())
        }
        ("POST", ["builds"]) => fleets::build(c, false),
        ("POST", ["builds", "resolve"]) => fleets::build(c, true),
        ("GET", ["builds", tag]) => Ok(c.node().call("GET", &format!("/builds/{tag}"), "", b"")?.reply()),
        ("GET", ["models"]) => fleets::list_models(c),
        ("POST", ["models", name]) => fleets::set_model(c, name),
        ("DELETE", ["models", name]) => fleets::delete_model(c, name),
        ("GET", ["secrets"]) => fleets::list_secrets(c),
        ("POST", ["secrets", name]) => fleets::set_secret(c, name),
        ("DELETE", ["secrets", name]) => fleets::delete_secret(c, name),
        ("POST", ["uploads"]) => datasets::start_upload(c),
        ("GET", ["uploads", id]) => datasets::get_upload(c, id),
        ("POST", ["uploads", id, "complete"]) => datasets::complete_upload(c, id),
        ("GET", ["datasets"]) => datasets::list(c),
        ("POST", ["datasets"]) => datasets::create(c),
        ("GET", ["datasets", name]) => datasets::get(c, name),
        ("DELETE", ["datasets", name]) => datasets::delete(c, name),
        ("POST", ["datasets", name, "versions"]) => datasets::push_version(c, name),
        ("POST", ["datasets", name, "versions", digest, "complete"]) => datasets::complete_version(c, name, digest),
        ("GET", ["datasets", name, "versions", r]) => datasets::get_version(c, name, r),
        ("DELETE", ["datasets", name, "versions", r]) => datasets::delete_version(c, name, r),
        ("POST", ["datasets", name, "tags"]) => datasets::tag(c, name),
        ("DELETE", ["datasets", name, "tags", tag]) => datasets::delete_tag(c, name, tag),
        ("GET", ["datasets", name, "fleets"]) => datasets::fleets_of(c, name),
        (_, []) => Err(not_found("unknown endpoint")),
        _ => Err(not_found("unknown endpoint")),
    }
}
