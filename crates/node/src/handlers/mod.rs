//! The node API's HTTP interface: routes, request checks and handlers (`/node/v1`).
pub use multiplet_spec::Code;
use regex::Regex;
use resources::Kind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use crate::api::Node;
use ::store::builds::BuildPhase;
use ::store::operations::{Operation, OperationStatus};
use ::store::intents::Requested;
use ::store::phases::Phase;
use nodecore::fleet_view::{FleetView, Usage};
use controller::orchestration::views::{Counts, FleetRow};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

pub use multiplet_spec::wire::{API_VERSION, PREFIX};
pub const MAX_PAGE: i64 = 100;
pub const DEFAULT_PAGE: i64 = 50;
pub const MAX_EVENTS: i64 = 500;
pub const DEFAULT_EVENTS: i64 = 100;
pub const MAX_DIR_ENTRIES: i64 = 1000;
pub const MAX_CONTENT: i64 = 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 64 * 1024;
pub const NETWORK_SLOTS: usize = 112; // The host driver's /16 lease pool (C7).
pub const CALLER_STOP_REASONS: &[&str] = &["requested", "operator", "credits"];
pub const TENANT_ROUTES: &[&str] = &[
    "get_fleet",
    "events",
    "build_log",
    "metrics",
    "agents",
    "messages",
    "outbox",
    "outbox_request",
    "transcript",
    "vms",
    "files",
    "file_content",
    "view",
];
pub const PUBLIC_CAPABILITIES: &[&str] = &[
    "vm_startup",
    "vm_ports",
    "cold_stop",
    "message",
    "outbox",
    "internet",
    "proxy_capture",
    "bandwidth_limit",
    "memory_burst",
    "coordination",
    "app_config",
    "agent_apps",
    "agent_adapters",
    "agent_models",
    "peer_policy",
    "egress_allowlist",
    "upload_limit",
    "capture_per_vm",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ErrorDetails {
    Empty {},
    Fields { unknown: Vec<String>, missing: Vec<String> },
    Reconcile { reconciliation_required: bool },
    Applying { state: &'static str },
    Dataset { digest: Value },
    Archived { archive: Option<String> },
    Reason { reason: String },
    Retry { retry_after_s: Value },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApiError {
    #[serde(skip)]
    pub status: u16,
    pub code: Code,
    pub message: String,
    pub details: ErrorDetails,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Api(ApiError),
    Dependency(resources::Error),
    NotResumable(String, String),
    ProviderFailure(String),
    InternalAddress {
        source: String,
        message: String,
    },
    Conflict(String),
    Unsupported(String),
    /// A named error kind propagated from a dependency crate (for example `TransferError`).
    External(&'static str, String),
    FleetFailures {
        what: String,
        failures: std::collections::BTreeMap<String, String>,
        result: Value,
        message: String,
    },
}
impl From<resources::Error> for Error {
    fn from(e: resources::Error) -> Self {
        Self::Dependency(e)
    }
}
impl Error {
    pub fn is_control(&self) -> bool {
        match self {
            Self::Dependency(e) => e.is(Kind::Control),
            Self::FleetFailures { .. }
            | Self::NotResumable(..)
            | Self::ProviderFailure(_)
            | Self::Conflict(_)
            | Self::Unsupported(_) => true,
            _ => false,
        }
    }
    pub fn message(&self) -> &str {
        match self {
            Self::FleetFailures { message, .. } | Self::InternalAddress { message, .. } => message,
            Self::Api(e) => &e.message,
            Self::Dependency(e) => &e.message,
            Self::NotResumable(m, _)
            | Self::ProviderFailure(m)
            | Self::Conflict(m)
            | Self::Unsupported(m)
            | Self::External(_, m) => m,
        }
    }
    /// Full diagnostic detail for node logs and privileged operator routes (`OperatorRouteCap`).
    /// Never serializes directly onto tenant HTTP responses.
    pub fn operator_detail(&self) -> kernel::OperatorText {
        let detail = match self {
            Self::Dependency(e) => format!("{:?}: {}", e.kind, e.message),
            Self::External(class, m) => format!("{class}: {m}"),
            Self::Api(e) => format!("api {}: {}", e.status, e.message),
            other => other.message().to_owned(),
        };
        kernel::OperatorText::new(detail)
    }
    /// Tenant-safe public message for HTTP error envelopes (checked by Verus visibility types).
    pub fn public_message(&self) -> kernel::PublicText {
        match self {
            Self::Api(e) if e.status < 500 => {
                kernel::PublicText::from_scrubbed(e.message.clone(), kernel::ScrubWitness::audited())
            }
            Self::NotResumable(m, _)
            | Self::ProviderFailure(m)
            | Self::Conflict(m)
            | Self::Unsupported(m) => {
                kernel::PublicText::from_scrubbed(m.clone(), kernel::ScrubWitness::audited())
            }
            Self::Dependency(e) if e.is(Kind::Capacity) || e.is(Kind::Unavailable) || e.is(Kind::Control) => {
                kernel::PublicText::from_scrubbed(e.message.clone(), kernel::ScrubWitness::audited())
            }
            Self::Dependency(e) if e.kind == Kind::Invalid => {
                kernel::PublicText::from_scrubbed(format!("invalid request: {}", e.message), kernel::ScrubWitness::audited())
            }
            Self::FleetFailures { message, .. } => {
                kernel::PublicText::from_scrubbed(message.clone(), kernel::ScrubWitness::audited())
            }
            _ => kernel::PublicText::static_msg("internal node failure; inspect operator incidents"),
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;
pub fn api_error(code: Code, msg: impl Into<String>, details: ErrorDetails) -> Error {
    error_with_status(code.status(), code, msg, details)
}

fn error_with_status(status: u16, code: Code, message: impl Into<String>, details: ErrorDetails) -> Error {
    Error::Api(ApiError {
        status,
        code,
        message: message.into(),
        details,
    })
}
pub fn bad(msg: impl Into<String>) -> Error {
    api_error(Code::BadRequest, msg, ErrorDetails::Empty {})
}
pub fn not_found(msg: impl Into<String>) -> Error {
    api_error(Code::NotFound, msg, ErrorDetails::Empty {})
}
/// A JSON number: `i64` when the value is an integer, `f64` when it is a fraction.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(untagged)]
enum Num {
    I(i64),
    F(f64),
}

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: serde::Deserializer<'de>>(source: D) -> std::result::Result<Self, D::Error> {
        Self::from_number(&Number::deserialize(source)?).map_err(|e| serde::de::Error::custom(e.message()))
    }
}

impl Num {
    fn from_number(n: &Number) -> Result<Num> {
        n.as_i64().map(Num::I).or_else(|| n.as_f64().map(Num::F))
            .ok_or_else(|| resources::Error::invalid(format!("expected a number, got {n}")).into())
    }

    fn to_f64(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }
    fn value(self) -> Value {
        match self {
            Num::I(i) => json!(i),
            Num::F(f) => json!(f),
        }
    }
    fn add(self, other: Num) -> Num {
        match (self, other) {
            (Num::I(a), Num::I(b)) => a
                .checked_add(b)
                .map(Num::I)
                .unwrap_or(Num::F(a as f64 + b as f64)),
            _ => Num::F(self.to_f64() + other.to_f64()),
        }
    }
    fn sub(self, other: Num) -> Num {
        match (self, other) {
            (Num::I(a), Num::I(b)) => a
                .checked_sub(b)
                .map(Num::I)
                .unwrap_or(Num::F(a as f64 - b as f64)),
            _ => Num::F(self.to_f64() - other.to_f64()),
        }
    }
    fn mul(self, other: Num) -> Num {
        match (self, other) {
            (Num::I(a), Num::I(b)) => a
                .checked_mul(b)
                .map(Num::I)
                .unwrap_or(Num::F(a as f64 * b as f64)),
            _ => Num::F(self.to_f64() * other.to_f64()),
        }
    }
    fn div(self, other: Num) -> Result<Num> {
        let divisor = other.to_f64();
        if divisor == 0.0 {
            return Err(resources::Error::other("division by zero").into());
        }
        Ok(Num::F(self.to_f64() / divisor))
    }
    fn trunc(self) -> Result<Num> {
        match self {
            Num::I(i) => Ok(Num::I(i)),
            Num::F(f) if f.is_nan() => {
                Err(resources::Error::invalid("cannot convert float NaN to integer").into())
            }
            Num::F(f) if !f.is_finite() || f < i64::MIN as f64 || f >= 9223372036854775808.0 => {
                Err(resources::Error::other("integer out of range").into())
            }
            Num::F(f) => Ok(Num::I(f.trunc() as i64)),
        }
    }
    fn whole(self) -> Result<i64> {
        match self.trunc()? {
            Num::I(i) => Ok(i),
            Num::F(_) => unreachable!("trunc yields an integer"),
        }
    }
    fn min(self, other: Num) -> Num {
        if other < self { other } else { self }
    }
}

impl PartialEq for Num {
    fn eq(&self, other: &Num) -> bool {
        self.partial_cmp(other) == Some(std::cmp::Ordering::Equal)
    }
}
impl PartialOrd for Num {
    fn partial_cmp(&self, other: &Num) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Num::I(a), Num::I(b)) => Some(a.cmp(b)),
            (Num::F(a), Num::F(b)) => a.partial_cmp(b),
            (Num::I(a), Num::F(b)) => (*a as f64).partial_cmp(b),
            (Num::F(a), Num::I(b)) => a.partial_cmp(&(*b as f64)),
        }
    }
}

fn json_int(v: &Value) -> bool {
    matches!(v, Value::Number(n) if !n.is_f64())
}
fn num(v: &Value) -> Option<Num> {
    match v {
        Value::Bool(b) => Some(Num::I(i64::from(*b))),
        Value::Number(n) => Num::from_number(n).ok(),
        _ => None,
    }
}
fn numeric(v: &Value) -> Result<Num> {
    num(v).ok_or_else(|| resources::Error::invalid(format!("expected a number, got {v}")).into())
}
fn whole(v: &Value) -> Result<i64> {
    if let Some(text) = v.as_str() {
        return text.trim().parse().map_err(|_| {
            resources::Error::invalid(format!("invalid integer {text:?}")).into()
        });
    }
    numeric(v)?.whole()
}
fn round_n(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{:.*}", digits, x).parse().unwrap_or(x)
}
fn rounded(n: Num, digits: usize) -> Value {
    match n {
        Num::F(f) => json!(round_n(f, digits)),
        Num::I(i) => json!(i),
    }
}
fn sum_values(values: impl IntoIterator<Item = Result<Value>>) -> Result<Num> {
    let mut total = Num::I(0);
    for value in values {
        total = total.add(numeric(&value?)?);
    }
    Ok(total)
}
fn subtract(left: &Value, right: &Value) -> Result<Num> {
    Ok(numeric(left)?.sub(numeric(right)?))
}
fn get_num(v: &Value, key: &str, default: Num) -> Result<Num> {
    match v.as_object() {
        Some(map) => match map.get(key) {
            Some(value) => numeric(value),
            None => Ok(default),
        },
        None => Err(resources::Error::other("expected a JSON object").into()),
    }
}

impl Num {
    fn iso(self) -> Result<String> {
        let (mut sec, micro) = match self {
            Num::F(f) => {
                if f.is_nan() {
                    return Err(resources::Error::invalid("Invalid value NaN (not a number)").into());
                }
                if !f.is_finite() || f >= 9223372036854775808.0 || f < -9223372036854775808.0 {
                    return Err(resources::Error::other(
                        "timestamp out of range for platform time_t",
                    )
                    .into());
                }
                let frac = (f.fract() * 1e6).round_ties_even() as i64;
                (f.trunc() as i64, frac)
            }
            Num::I(i) => (i, 0),
        };
        sec = sec.checked_add(micro.div_euclid(1_000_000)).ok_or_else(|| {
            resources::Error::other("timestamp out of range for platform time_t")
        })?;
        let us = micro.rem_euclid(1_000_000) as u32;
        match kernel::clock::utc_text(sec, us) {
            Ok(text) => Ok(text),
            Err(kernel::clock::UtcError::Os(e)) => Err(resources::Error::from(e).into()),
            Err(kernel::clock::UtcError::Year(year)) => Err(resources::Error::invalid(format!("year must be in 1..9999, not {year}")).into()),
        }
    }
}

pub fn iso(epoch: Option<f64>) -> Result<Option<String>> {
    epoch.filter(|at| at.is_finite()).map(|at| Num::F(at).iso()).transpose()
}

fn required_time(at: f64) -> Result<f64> {
    if at.is_finite() { Ok(at) } else { Err(resources::Error::invalid("expected a number, got null").into()) }
}

fn wire_timestamp(epoch: &Value) -> Result<Option<String>> {
    if epoch.is_null() { Ok(None) } else { numeric(epoch)?.iso().map(Some) }
}

pub type Params = crate::viewer::Query;
#[derive(Debug, Clone, PartialEq)]
pub struct Raw {
    pub data: Vec<u8>,
    pub headers: indexmap::IndexMap<String, String>,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Payload {
    Json(Value),
    Raw(Raw),
}
pub type Answer = (u16, Payload);
pub type Wire = (u16, indexmap::IndexMap<String, String>, Vec<u8>);
pub(crate) fn headers() -> indexmap::IndexMap<String, String> {
    indexmap::IndexMap::from_iter([("Content-Type".into(), "application/json".into())])
}
#[derive(Serialize)]
struct WireApiError<'a> {
    code: Code,
    message: kernel::PublicText,
    details: &'a ErrorDetails,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: WireApiError<'a>,
}

fn wire_error(mut error: ApiError, retry: bool) -> Result<Wire> {
    let mut h = headers();
    if retry {
        let retry_after_s = multiplet_config::get().api.retry_after_s;
        error.details = ErrorDetails::Retry { retry_after_s: retry_after_s.into() };
        h.insert("Retry-After".into(), retry_after_s.to_string().into());
    }
    let body = ErrorBody {
        error: WireApiError {
            code: error.code,
            message: kernel::PublicText::from_scrubbed(error.message, kernel::ScrubWitness::audited()),
            details: &error.details,
        },
    };
    Ok((error.status, h, encode_json(&body)?.into_bytes()))
}
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub root: &'a Path,
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub body: &'a [u8],
    pub content_type: &'a str,
    pub accept_encoding: &'a str,
}
pub enum Body<'a> {
    Json(Value),
    Bytes(&'a [u8]),
}
/// One request to the node at `req.root`: its status, headers and body. Its time is counted
/// (metric multiplet_api_request_seconds).
pub fn handle(req: Request<'_>) -> Result<Wire> {
    let start = kernel::clock::monotonic();
    let mut steps = StepTimer::default();
    let result = handle_inner(req, &mut steps);
    let route = route_name(req.method, req.path);
    let took = kernel::clock::monotonic() - start;
    kernel::metrics::API_REQUESTS.observe(&[&route], took);
    if took > SLOW_REQUEST_S {
        eprintln!("{}", slow_line(&route, start, took, &steps.0));
    }
    result
}

/// A request of the node's API answers within this long. One that does not is said in the
/// node's log with its route and the steps it marked: the control plane's "slow-path" line
/// names the node call that was slow, and nothing on this side said why.
pub const SLOW_REQUEST_S: f64 = 1.0;

/// Explicit per-request step recorder for slow-request logging (no ambient thread-local state).
#[derive(Default)]
pub struct StepTimer(Vec<(&'static str, f64)>);

impl StepTimer {
    pub fn mark(&mut self, name: &'static str) {
        self.0.push((name, kernel::clock::monotonic()));
    }
}

/// `node api: slow: GET /fleets/{id}/files took 4.21 s (fleet 0.01, volume 4.15, listing 0.05)`.
fn slow_line(route: &str, start: f64, took: f64, steps: &[(&'static str, f64)]) -> String {
    let mut line = format!("node api: slow: {route} took {took:.2} s");
    let mut from = start;
    let parts: Vec<String> = steps
        .iter()
        .map(|(name, at)| {
            let part = format!("{name} {:.2}", at - from);
            from = *at;
            part
        })
        .collect();
    if !parts.is_empty() {
        line.push_str(&format!(" ({})", parts.join(", ")));
    }
    line
}
// The driver is down or restarting: a node condition the caller
// should retry, not a 400 it would treat as a permanent client error.
//
// A locked database or a stalled host: retry shortly, not a client error.
fn handle_inner(req: Request<'_>, steps: &mut StepTimer) -> Result<Wire> {
    let reply = dispatch_with_steps(req, steps).and_then(|(s, v)| match v {
        Payload::Raw(r) => Ok((s, r.headers, r.data)),
        Payload::Json(j) => Ok((s, headers(), encode_json(&j)?.into_bytes())),
    });
    reply.or_else(|e| error_reply(e, &route_name(req.method, req.path)))
}
/// A request's failure as the wire error body: its status and code, and a retry hint where the
/// caller should retry shortly. Faults of the node itself are counted and logged under `route`.
pub fn error_reply(err: Error, route: &str) -> Result<Wire> {
    let (code, message) = match &err {
        Error::Api(error) => return wire_error(error.clone(), false),
        Error::NotResumable(m, _) => (Code::NotResumable, m.clone()),
        Error::Dependency(e) if e.is(Kind::Capacity) => (Code::Capacity, e.message.clone()),
        Error::Dependency(e) if e.is(Kind::Unavailable) => (Code::Unavailable, e.message.clone()),
        Error::FleetFailures { message, .. } => (Code::Unavailable, message.clone()),
        Error::ProviderFailure(m) => (Code::ProviderFailure, m.clone()),
        Error::Conflict(m) => (Code::Conflict, m.clone()),
        Error::Unsupported(m) => (Code::Unsupported, m.clone()),
        Error::Dependency(e) if e.is(Kind::Control) && e.message.starts_with("unknown fleet") => (Code::NotFound, "unknown fleet".into()),
        Error::Dependency(e) if e.is(Kind::Control) => (Code::BadRequest, e.message.clone()),
        Error::Dependency(e) if e.kind == Kind::Invalid => (Code::BadRequest, format!("invalid request: {}", e.message)),
        Error::Dependency(e) if e.is(Kind::Denied) || matches!(e.errno, Some(libc::EACCES | libc::EPERM)) => {
            crate::api::fault(&format!("node-api {route}"), &err);
            (Code::Internal, format!("permission denied on this node: {}", e.message))
        }
        _ if crate::api::is_transient_fault(&err) => (Code::Unavailable, "node is busy; retry shortly".into()),
        _ => {
            crate::api::fault(&format!("node-api {route}"), &err);
            (Code::Internal, "internal node failure; inspect operator incidents".into())
        }
    };
    let details = match err {
        Error::NotResumable(_, reason) => ErrorDetails::Reason { reason },
        _ => ErrorDetails::Empty {},
    };
    let retry = code == Code::Unavailable;
    wire_error(ApiError { status: code.status(), code, message, details }, retry)
}
pub fn route_name(method: &str, path: &str) -> String {
    let name = multiplet_spec::wire::route_of(method, path).unwrap_or("other");
    format!("{method} {name}")
}
pub fn dispatch(req: Request<'_>) -> Result<Answer> {
    let mut steps = StepTimer::default();
    dispatch_with_steps(req, &mut steps)
}
fn dispatch_with_steps(req: Request<'_>, steps: &mut StepTimer) -> Result<Answer> {
    let mut allowed = vec![];
    for (verb, pattern, name) in multiplet_spec::wire::routes() {
        let Some(m) = pattern.captures(req.path) else {
            continue;
        };
        allowed.push(*verb);
        if *verb != req.method {
            continue;
        }
        let args = m
            .iter()
            .skip(1)
            .map(|v| v.unwrap().as_str())
            .collect::<Vec<_>>();
        let params = query(req.query)?;
        let body = match req.method {
            "POST" => Body::Json(json_body(req.body, req.content_type)?),
            "DELETE" if *name == "forget" && !req.body.is_empty() => Body::Json(json_body(req.body, req.content_type)?),
            "PUT" => Body::Bytes(req.body),
            _ if name.starts_with("view") => {
                Body::Json(json!({"gzip":req.accept_encoding.contains("gzip")}))
            }
            _ => Body::Json(Value::Null),
        };
        let c = crate::api::open(req.root)?;
        // The fleet list is answered outside every fence (each listed fleet's own fence is
        // taken inside the page).
        if *name == "list_fleets" {
            return route(&c, name, &params, body, &[], steps);
        }
        // Include stale node-link requests already dispatched before the control
        // plane fenced views/resume. Even a failed withdraw can journal the ID.
        let mut fid = if !args.is_empty() && req.path.starts_with(&format!("{PREFIX}/fleets/")) {
            Value::from(args[0])
        } else {
            Value::Null
        };
        if *name == "create_fleet" {
            fid = match &body { Body::Json(Value::Object(b)) => b.get("fleet_id").cloned().unwrap_or(Value::Null), _ => Value::Null };
        }
        let work = match fid.as_str() {
            Some(f) if *name != "forget" && multiplet_spec::fleet::canonical_uuid(f).is_some() => Some(req.root.join("projects").join(f)),
            _ => None,
        };
        return c.deletion_writer(work.as_deref(), || {
            let result = route(&c, name, &params, body, &args, steps)?;
            if TENANT_ROUTES.contains(name) {
                guarded(&c, name, &args, &params, result)
            } else {
                Ok(result)
            }
        });
    }
    if allowed.is_empty() {
        Err(not_found("unknown endpoint"))
    } else {
        Err(error_with_status(405, Code::BadRequest,
            format!("method not allowed; use {}", allowed.join(", ")),
            ErrorDetails::Empty {},
        ))
    }
}
fn unquote(s: &str) -> String {
    percent_encoding::percent_decode_str(&s.replace('+', " ")).decode_utf8_lossy().into_owned()
}
pub fn query(s: &str) -> Result<Params> {
    let mut parsed = Params::new();
    if !s.is_empty() {
        for part in s.split('&') {
            let (k, v) = part.split_once('=').ok_or_else(|| {
                bad(format!("invalid query string: bad query field: {part:?}"))
            })?;
            match parsed.entry(unquote(k)) {
                std::collections::btree_map::Entry::Vacant(entry) => { entry.insert(unquote(v)); }
                std::collections::btree_map::Entry::Occupied(entry) => return Err(bad(format!("query parameter {} given more than once", entry.key()))),
            }
        }
    }
    Ok(parsed)
}
pub fn json_body(bytes: &[u8], ctype: &str) -> Result<Value> {
    if ctype.split(';').next().unwrap().trim() != "application/json" {
        return Err(error_with_status(415, Code::BadRequest,
            "application/json required",
            ErrorDetails::Empty {},
        ));
    }
    let object: Value = serde_json::from_slice(bytes)
        .map_err(|e| bad(format!("body is not JSON: {e}")))?;
    if !object.is_object() {
        return Err(bad("body must be a JSON object"));
    }
    Ok(object)
}
fn unknown<'a>(d: &'a Params, allowed: &[&str]) -> Vec<&'a str> {
    d.keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect()
}
pub fn params(d: &Params, allowed: &[&str]) -> Result<()> {
    let u = unknown(d, allowed);
    if !u.is_empty() {
        return Err(bad(format!("unknown query parameters {}", format_args!("{u:?}"))));
    }
    Ok(())
}
pub fn fields(body: &Value, allowed: &[&str], required: &[&str], label: &str) -> Result<()> {
    let object = body.as_object().ok_or_else(|| bad(format!("{label} must be a JSON object")))?;
    let extras: BTreeSet<_> = object.keys().map(String::as_str).filter(|k| !allowed.contains(k)).collect();
    let missing: BTreeSet<_> = required.iter().copied().filter(|k| !object.contains_key(*k)).collect();
    if !extras.is_empty() || !missing.is_empty() {
        let extras: Vec<_> = extras.into_iter().map(str::to_owned).collect();
        let missing: Vec<_> = missing.into_iter().map(str::to_owned).collect();
        return Err(api_error(Code::BadRequest,
            format!(
                "{label}: unknown fields {}, missing fields {}",
                format_args!("{extras:?}"),
                format_args!("{missing:?}")
            ),
            ErrorDetails::Fields { unknown: extras, missing },
        ));
    }
    Ok(())
}
pub fn int_param(d: &Params, name: &str, default: i64, min: i64, max: i64) -> Result<i64> {
    let Some(raw) = d.get(name) else {
        return Ok(default);
    };
    let invalid = || bad(format!("{name} must be an integer"));
    let outside = || bad(format!("{name} must be between {min} and {max}"));
    let v = raw.trim().parse::<i64>().map_err(|e| {
        use std::num::IntErrorKind::{NegOverflow, PosOverflow};
        if matches!(e.kind(), PosOverflow | NegOverflow) { outside() } else { invalid() }
    })?;
    if !(min..=max).contains(&v) {
        return Err(outside());
    }
    Ok(v)
}
/// A fleet id or request id as the canonical lowercase UUID text, if it is one.
fn uuid_field(value: Option<&str>, label: &str) -> Result<String> {
    value.and_then(multiplet_spec::fleet::canonical_uuid).map(str::to_owned).ok_or_else(|| {
        bad(format!(
            "{label} must be a canonical lowercase UUID string (UUIDv7 preferred)"
        ))
    })
}
// The controller name of a fleet_id, or 404, without decoding the fleet (a message
// needs only the name; decoding a 1,024-agent spec per request serialized bursts).
pub fn resolve_name(c: &Node, id: &str) -> Result<String> {
    Ok(fleet_location(c, id)?.name)
}
/// The row needed to locate a run (name, workspace, phase), without
/// reading its spec or sampling its meter; 404 when no fleet has this id.
pub fn fleet_location(c: &Node, id: &str) -> Result<::store::fleets::Listed> {
    if multiplet_spec::fleet::canonical_uuid(id).is_none() {
        return Err(not_found("unknown fleet"));
    }
    use ::store::fleets::Which;
    let mut found = c.fleets_listed(Which::Named(id))?;
    if found.is_empty() {
        // A fleet from before a fleet's id was its name: found by its uid.
        found = c.fleets_listed(Which::Uid(&id.replace('-', "")))?;
        found.retain(|fleet| multiplet_spec::fleet::canonical_uuid(&fleet.name).is_none());
    }
    found.into_iter().next().ok_or_else(|| not_found("unknown fleet"))
}
fn located_workspace(c: &Node, fleet: &::store::fleets::Listed) -> Result<PathBuf> {
    let relative = fleet.workspace.as_deref().ok_or_else(|| crate::api::from_controller(crate::env::err("MissingKey", "'workspace'".into())))?;
    Ok(c.c.workspace(relative))
}
pub fn resolve(c: &Node, id: &str) -> Result<FleetView> {
    c.get(&resolve_name(c, id)?)
}

fn field<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    Ok(mapping(v)?.get(key))
}
fn get<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
    Ok(field(v, key)?.unwrap_or(&Value::Null))
}
pub(crate) fn item<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
    field(v, key)?.ok_or_else(|| resources::Error::invalid(format!("missing field {key:?}")).into())
}
fn array(v: &Value) -> Result<&[Value]> {
    v.as_array().map(Vec::as_slice)
        .ok_or_else(|| resources::Error::invalid("expected a JSON array").into())
}
fn or_empty(v: &Value) -> &Value {
    static EMPTY: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| Value::Object(Map::new()));
    if v.is_null() { &EMPTY } else { v }
}

fn nonempty_text(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !s.is_empty())
}
fn nonempty_object(v: &Value) -> bool {
    v.as_object().is_some_and(|m| !m.is_empty())
}
fn nonempty_array(v: &Value) -> bool {
    v.as_array().is_some_and(|a| !a.is_empty())
}
fn nonzero_number(v: &Value) -> bool {
    v.as_f64().is_some_and(|n| n != 0.0)
}
fn display_value(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}
fn text(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| resources::Error::invalid("expected a JSON string").into())
}
fn json_error(e: serde_json::Error) -> Error {
    resources::Error::invalid(e.to_string()).into()
}
fn encode_json(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(json_error)
}
fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
// Request hashes already stored in SQLite must remain comparable on replay.
fn request_digest(body: &Value) -> Result<String> {
    let text = kernel::json::canonical_text(body)
        .map_err(|e| resources::Error::invalid(e.to_string()))?;
    Ok(sha(text.as_bytes()))
}
fn digest_ok(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn positive_int(v: &Value) -> bool {
    json_int(v) && num(v).is_some_and(|n| n > Num::I(0))
}
pub fn fleet_id(name: &str, uid: Option<&str>) -> Result<String> {
    if let Some(id) = multiplet_spec::fleet::canonical_uuid(name) {
        return Ok(id.to_owned());
    }
    let raw = uid.ok_or_else(|| resources::Error::invalid("fleet has no legacy UUID"))?;
    let hex = raw
        .replace("urn:", "")
        .replace("uuid:", "")
        .trim_matches(['{', '}'])
        .replace('-', "");
    if hex.chars().count() != 32 {
        return Err(resources::Error::invalid("badly formed hexadecimal UUID string").into());
    }
    let normalized = hex.as_str();
    let digits = normalized
        .trim()
        .strip_prefix('+')
        .unwrap_or(normalized.trim());
    let digits = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .map(|s| s.strip_prefix('_').unwrap_or(s))
        .unwrap_or(digits);
    let valid = !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.bytes().all(|d| d.is_ascii_hexdigit() || d == b'_');
    let n = valid
        .then(|| u128::from_str_radix(&digits.replace('_', ""), 16).ok())
        .flatten()
        .ok_or_else(|| {
            resources::Error::invalid(format!(
                "invalid hex value: {}",
                format_args!("{hex:?}")
            ))
        })?;
    let h = format!("{n:032x}");
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}
// A non-number compared here is an invalid value, same as any other bad number.
fn ordered(left: &Value, right: &Value, op: &str) -> Result<bool> {
    use std::cmp::Ordering::*;
    let cmp = if let (Some(a), Some(b)) = (left.as_str(), right.as_str()) {
        Some(a.cmp(b))
    } else {
        numeric(left)?.partial_cmp(&numeric(right)?)
    };
    Ok(match op {
        "<" => cmp == Some(Less),
        ">" => cmp == Some(Greater),
        ">=" => matches!(cmp, Some(Greater | Equal)),
        "<=" => matches!(cmp, Some(Less | Equal)),
        _ => unreachable!(),
    })
}
// The controller operations keyed ``<prefix>:<uid>:<g>`` for ``g >= generation``,
// newest generation first. These are the operations a node request caused:
// ``converge`` (start/reconcile) for create and resume, ``stop`` for stop.
fn keyed_operations(c: &Node, fleet: &FleetView, prefix: &str, generation: Num) -> Result<Vec<Operation>> {
    let uid = &fleet.uid;
    let prefix = format!("{prefix}:{uid}:");
    let rows = c.operation_rows(&::store::operations::Filter {
        fleet: Some(&fleet.name), ..Default::default()
    }, ::store::operations::Order::Queued, None)?;
    let mut found = Vec::new();
    for row in rows {
        let Some(key) = row.request_key.as_deref() else { continue };
        if !key.get(..prefix.len()).is_some_and(|s| s.eq_ignore_ascii_case(&prefix)) { continue }
        if !row.created.is_finite() {
            return Err(resources::Error::invalid("invalid type: null, expected a JSON number").into());
        }
        let Some(g) = key.rsplit(':').next().and_then(|n| n.parse::<i64>().ok()) else { continue };
        if Num::I(g) >= generation {
            found.push((g, row));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.created.total_cmp(&a.1.created)));
    Ok(found.into_iter().map(|(_, op)| op).collect())
}
// The error of a build this fleet needs that failed for good, else None.
//
// The controller re-drives a build while buildqueue.redrive_at returns a time.
// A placement refusal remains retryable when the failure budget is exhausted.
// A failure note on the fleet alone is not enough: _step_build sets one on
// transient retries too.
//
// Another fleet's attempt (maybe another org's): its class only.
pub fn build_failure(c: &Node, fleet: &FleetView) -> Result<Option<String>> {
    let tags = c.resolve_tags(inner_spec(fleet)?)?;
    for tag in tags.values().collect::<BTreeSet<_>>() {
        let Some(build) = c.build_row(tag)? else { continue };
        if build.phase != BuildPhase::Failed || c.c.effects.buildqueue_redrive_at(build.error.as_deref(), build.attempts, 0.0).is_some() {
            continue;
        }
        let own = build.submitted_by.as_deref() == Some(fleet.name.as_str());
        return Ok(Some(match build.error.filter(|e| !e.is_empty()) {
            Some(error) => nodecore::failures::FAILURES.shared_reason(&error, own),
            None => format!("build {tag} failed"),
        }));
    }
    Ok(keyed_operations(c, fleet, "build", Num::I(fleet.generation))?
        .into_iter().next().filter(|op| op.status == OperationStatus::Failed).and_then(|op| op.error))
}
struct State {
    status: OperationStatus,
    result: Value,
    error: Value,
}
fn state(status: OperationStatus) -> State {
    State { status, result: Value::Null, error: Value::Null }
}
fn failed(error: Value) -> State {
    State { error, ..state(OperationStatus::Failed) }
}

#[derive(Default, Deserialize, Serialize)]
pub struct OperationTarget {
    #[serde(default, rename = "_accepted", skip_serializing_if = "std::ops::Not::not")]
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<String>,
    control_epoch: Option<Number>,
    control_sequence: Option<Number>,
}

use ::store::requests::Outcome as RequestOutcome;

use ::store::requests;

use ::store::requests::RequestStatus;

pub fn request_target(row: &requests::Request) -> Result<OperationTarget> {
    match row.target.as_deref().filter(|s| !s.is_empty()) {
        Some(text) => serde_json::from_str(text).map_err(json_error),
        None => Ok(OperationTarget::default()),
    }
}

fn request_response(row: &requests::Request) -> Result<Value> {
    let response = row.response.as_deref()
        .ok_or_else(|| resources::Error::invalid("request has no recorded response"))?;
    serde_json::from_str(response).map_err(json_error)
}

fn response_or_empty(row: &requests::Request) -> Result<Value> {
    if row.response.as_deref().is_none_or(str::is_empty) { Ok(json!({})) } else { request_response(row) }
}

fn request_operation_state(row: &requests::Request, c: &Node) -> Result<State> {
    let status = match row.status {
        RequestStatus::Done => OperationStatus::Done,
        RequestStatus::Failed => OperationStatus::Failed,
        _ => return operation_state(c, &row.kind, row.fleet.as_deref().unwrap_or_default(), &request_target(row)?),
    };
    Ok(State {
        status,
        result: get(&response_or_empty(row)?, "result")?.clone(),
        error: json!(row.error),
    })
}

// The stop operation this request caused, parked as failed after its
// retries, fails the request instead of leaving it running forever.
//
// Only this request's own start (or, for create, a build it needs)
// decides failure, never an unrelated failed operation or a transient note.
fn operation_state(c: &Node, kind: &str, name: &str, target: &OperationTarget) -> Result<State> {
    if let Some(op) = &target.operation {
        let Some(op) = c.operation_row(op)? else {
            return Ok(failed("operation record is missing".into()));
        };
        let status = match op.status {
            OperationStatus::Running => OperationStatus::Running,
            OperationStatus::Done | OperationStatus::Superseded => OperationStatus::Done,
            OperationStatus::Failed => OperationStatus::Failed,
            _ => OperationStatus::Pending,
        };
        let result = op.result.as_deref().filter(|s| !s.is_empty()).map(serde_json::from_str).transpose().map_err(json_error)?;
        let error = if status == OperationStatus::Failed { op.error.into() } else { Value::Null };
        return Ok(State { status, result: result.unwrap_or_default(), error });
    }
    if c.fleet(name)?.is_none() {
        return Ok(failed("fleet no longer exists".into()));
    }
    let f = c.get(name)?;
    let phase = f.phase;
    let desired = controller::fleet::Fleet::desired_in(&f).map_err(|e| crate::api::from_controller(e.into()))?;
    let generation = target.generation.as_ref().map(Num::from_number).transpose()?.unwrap_or(Num::I(0));
    let moved = Num::I(f.generation) > generation;
    let observed = f.stored.as_ref().is_some_and(|stored| Num::I(stored.observed_generation) >= generation);
    let (prefix, kinds, reason, otherwise) = match kind {
        "extend" => return Ok(state(OperationStatus::Done)),
        "stop" => {
            if phase == Phase::Stopped || (moved && desired == Requested::Running) {
                return Ok(state(OperationStatus::Done));
            }
            (
                "stop",
                &[][..],
                "stop failed",
                if phase == Phase::Stopping {
                    OperationStatus::Running
                } else {
                    OperationStatus::Pending
                },
            )
        }
        "resume" | "create" => {
            if !f.stored.as_ref().is_some_and(|stored| stored.prepared != 0) {
                if let Some(error) = build_failure(c, &f)? {
                    return Ok(failed(error.into()));
                }
            }
            let v = c.c.lifecycle(&f, None).map_err(|e| crate::api::from_controller(e.into()))?;
            if let Some(stop) = v.stop {
                if CALLER_STOP_REASONS.contains(&stop.reason.as_str()) {
                    return Ok(state(OperationStatus::Done));
                }
                return Ok(failed(stop.error.unwrap_or(stop.reason).into()));
            }
            if phase == Phase::Running && observed {
                return Ok(state(OperationStatus::Done));
            }
            (
                "converge",
                &["start", "reconcile"][..],
                "start failed",
                if moved && desired == Requested::Stopped {
                    OperationStatus::Done
                } else if phase == Phase::Starting {
                    OperationStatus::Running
                } else {
                    OperationStatus::Pending
                },
            )
        }
        _ => return Ok(state(OperationStatus::Pending)),
    };
    // Only this request's operations decide its outcome, never the fleet's last error.
    let matching = keyed_operations(c, &f, prefix, generation)?
        .into_iter()
        .find(|op| kinds.is_empty() || kinds.contains(&op.kind.as_str()));
    if let Some(op) = matching.filter(|op| op.status == OperationStatus::Failed) {
        return Ok(failed(op.error.filter(|s| !s.is_empty()).unwrap_or_else(|| reason.to_owned()).into()));
    }
    Ok(state(otherwise))
}

// Controllers are per request. Only this process knows whether an applying
// request is alive. An interrupted stop can be adopted from the fleet's intent.
static APPLY_IN_FLIGHT: LazyLock<Mutex<HashSet<(std::ffi::OsString, String)>>> =
    LazyLock::new(Mutex::default);
fn apply_key(c: &Node, id: &str) -> (std::ffi::OsString, String) {
    (c.root().as_os_str().to_owned(), id.into())
}
fn apply_in_flight(c: &Node, id: &str) -> bool {
    APPLY_IN_FLIGHT.lock().unwrap().contains(&apply_key(c, id))
}
fn mark_apply(c: &Node, id: &str) {
    APPLY_IN_FLIGHT.lock().unwrap().insert(apply_key(c, id));
}
fn unmark_apply(c: &Node, id: &str) {
    APPLY_IN_FLIGHT.lock().unwrap().remove(&apply_key(c, id));
}
fn requested_stop(fleet: &FleetView) -> Result<bool> {
    let fallback = item(inner_spec(fleet)?, "state")?;
    Ok(match &fleet.control {
        Some(control) => control.requested == Some(Requested::Stopped),
        None => fallback == "stopped",
    })
}
fn requested_stopped(c: &Node, name: &str) -> Result<bool> {
    match c.get(name) {
        Ok(f) => Ok(requested_stop(&f)?),
        Err(e) if e.is_control() => Ok(false),
        Err(e) => Err(e),
    }
}
// The stop commit landed and the process died before the row was recorded.
//
// Mark this same request recorded from the live fleet (applying it again would
// be harmless: a stop of a stopped fleet appends no intent).
// Caller holds the writer lock.
fn adopt_stop_intent(c: &Node, id: &str, name: &str) -> Result<Option<Value>> {
    if !requested_stopped(c, name)? {
        return Ok(None);
    }
    let fleet = c.get(name)?;
    c.ensure_stop_intent(&fleet.name)?;
    let target = OperationTarget { generation: Some(fleet.generation.into()), ..OperationTarget::default() };
    let response = json!({"operation_id":id,"status":operation_state(c, "stop", name, &target)?.status});
    c.request_finish(id, Some(RequestStatus::Applying), &RequestOutcome { status: RequestStatus::Recorded, response: &encode_json(&response)?, target: Some(&encode_json(&target)?), error: None })?;
    Ok(Some(response))
}
fn check_claim(row: &requests::Request, digest: &str, fleet: Option<&str>, kind: &str) -> Result<()> {
    if row.body_sha256 != digest || row.fleet.as_deref() != fleet || row.kind != kind {
        return Err(api_error(Code::Conflict,
            "request_id was already used with a different request",
            ErrorDetails::Empty {},
        ));
    }
    Ok(())
}
enum Claim {
    Apply,
    Wait,
    Replay(Value),
}
// Claim or replay under the writer lock. Returns ``(action, payload)``.
//
// ``apply`` means this caller owns the effect and must run it off the lock.
// ``replay`` is a finished or adopted response. ``wait`` means another thread
// in this process is still applying a non-stop op.
fn idempotent_claim(
    c: &Node,
    id: &str,
    fleet: Option<&str>,
    kind: &str,
    digest: &str,
    stop_body: Option<&Value>,
) -> Result<Claim> {
    c.write_lock(||{
        if let Some(row) = c.request(id)? {
            if row.status == RequestStatus::Withdrawn {
                return Err(api_error(Code::Withdrawn, "this create was withdrawn by its caller and will not be applied", ErrorDetails::Empty {}));
            }
            let stored_digest = row.body_sha256.as_str();
            let mut expected = digest;
            if let Some(body) = stop_body.filter(|_| stored_digest != digest) {
                // A control plane can redeliver an accepted stop after dropping its old field.
                let mut old = body.clone();
                for mode in ["graceful", "fast", "immediate"] {
                    old["args"]["mode"] = mode.into();
                    if request_digest(&old)? == stored_digest {
                        expected = stored_digest;
                        break;
                    }
                }
            }
            check_claim(&row, expected, fleet, kind)?;
            if row.status != RequestStatus::Applying {
                let mut response = request_response(&row)?;
                if kind == "build" && response.get("phase").is_some() {
                    response = anchored_build_view(&response)?;
                }
                return Ok(Claim::Replay(response))
            }
            if apply_in_flight(c,id){
                return Ok(if kind=="stop"{Claim::Replay(json!({"operation_id":id,"status":"pending"}))}else{Claim::Wait})
            }
            if request_target(&row)?.accepted {
                let mut response = request_response(&row)?;
                if kind=="build"{response=anchored_build_view(&response)?}
                c.request_finish(id, None, &RequestOutcome { status: if kind=="build"{RequestStatus::Done}else{RequestStatus::Recorded}, response: &encode_json(&response)?, target: None, error: None })?;
                if let Some(name) = fleet.filter(|n| !n.is_empty()) { c.c.mark_dirty(name); }
                return Ok(Claim::Replay(response))
            }
            if kind=="stop"{
                if let Some(response)=adopt_stop_intent(c,id,fleet.unwrap_or_default())?{return Ok(Claim::Replay(response))}
                mark_apply(c,id);return Ok(Claim::Apply)
            }
            return Err(api_error(Code::OutcomeUnknown,"request was interrupted without an acceptance anchor; reconcile it before releasing ownership",ErrorDetails::Reconcile { reconciliation_required: true }))
        }
        c.request_insert(id, fleet, kind, digest, RequestStatus::Applying, None)?;
        mark_apply(c,id);Ok(Claim::Apply)
    })
}
fn interrupted() -> Error {
    api_error(Code::Conflict,"request_id was interrupted while applying; inspect the fleet and retry with a new request_id",ErrorDetails::Empty {})
}
fn idempotent_wait(
    c: &Node,
    id: &str,
    fleet: Option<&str>,
    kind: &str,
    digest: &str,
) -> Result<Option<Value>> {
    let deadline = kernel::clock::monotonic() + 30.;
    while kernel::clock::monotonic() < deadline {
        let outcome = c.write_lock(|| {
            let Some(row) = c.request(id)? else {
                return Ok(Some(None));
            };
            check_claim(&row, digest, fleet, kind)?;
            if row.status != RequestStatus::Applying {
                let v = request_response(&row)?;
                return Ok(Some((!v.is_null()).then_some(v)));
            }
            Ok((!apply_in_flight(c, id)).then_some(None))
        })?;
        if let Some(v) = outcome {
            return Ok(v);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(interrupted())
}
// Apply once per request_id; replay the stored response for the same body.
//
// The writer lock covers the claim and the recorded row only. ``apply`` runs
// outside it, so one fleet's project fsync cannot pin every other mutation.
// A stop left ``applying`` by a dead process is adopted when the requested
// state is already stopped, and re-applied when the commit never landed.
// Other ops keep the interrupted-apply conflict so they are not run twice.
pub fn idempotent(
    c: &Node,
    id: &str,
    fleet: Option<&str>,
    kind: &str,
    body: &Value,
    apply: impl FnOnce() -> Result<(Value, Value, RequestStatus)>,
) -> Result<(Value, bool)> {
    let digest = request_digest(body)?;
    for _ in 0..3 {
        match idempotent_claim(c, id, fleet, kind, &digest, (kind == "stop").then_some(body))? {
            Claim::Replay(v) => {
                c.publish()?;
                return Ok((v, true));
            }
            Claim::Wait => {
                if let Some(v) = idempotent_wait(c, id, fleet, kind, &digest)? {
                    return Ok((v, true));
                }
            }
            Claim::Apply => {
                let (response, target, status) = match c.accepting_request(id, apply) {
                    Ok(r) => r,
                    Err(e) => {
                        c.write_lock(||{c.request_release(id)?;
                            unmark_apply(c,id);Ok(())})?;
                        return Err(e);
                    }
                };
                c.write_lock(||{c.request_finish(id, None, &RequestOutcome { status, response: &encode_json(&response)?, target: Some(&encode_json(&target)?), error: None })?;
                    unmark_apply(c,id);Ok(())})?;
                return Ok((response, false));
            }
        }
    }
    Err(interrupted())
}

pub type JsonReply = Result<(u16, Value)>;
// A build's public view. Times are ISO-8601; ``duration_s`` is the build VM's
// running time for a finished attempt (finished_at - started_at; 0 when it never
// ran asynchronously), else null. ``enqueued`` (submit
// only) says whether this request started the attempt.
//
// Whom the latest attempt ran for: the control plane shows ``error`` only to
// that attempt's org and never passes this field on.
#[derive(Deserialize)]
struct AnchoredBuild {
    tag: String,
    phase: Option<String>,
    #[serde(default)]
    error: Value,
    submitted_by: Option<String>,
    metadata: Option<BuildMetadata>,
    queued_at: Option<Number>,
    started_at: Option<Number>,
    finished_at: Option<Number>,
    enqueued: Option<bool>,
    execution: Option<Map<String, Value>>,
    duration_s: Option<Number>,
}

#[derive(Deserialize)]
struct BuildMetadata {
    built_by: Option<String>,
}

pub fn anchored_build_view(record: &Value) -> Result<Value> {
    let status = AnchoredBuild::deserialize(record).map_err(json_error)?;
    let has_execution = status.execution.as_ref().is_some_and(|e| !e.is_empty());
    let duration = if has_execution {
        json!(status.duration_s)
    } else if let Some(finished) = &status.finished_at {
        match &status.started_at {
            Some(started) => {
                let elapsed = Num::from_number(finished)?.sub(Num::from_number(started)?);
                if elapsed > Num::I(0) { rounded(elapsed, 3) } else { json!(0.0) }
            }
            None => json!(0.0),
        }
    } else {
        Value::Null
    };
    let mut view = json!({
        "tag": status.tag,
        "status": status.phase,
        "error": status.error,
        "submitted_by": status.submitted_by.filter(|s| !s.is_empty())
            .or_else(|| status.metadata.and_then(|m| m.built_by)),
        "queued_at": status.queued_at.as_ref().map(|n| Num::from_number(n)?.iso()).transpose()?,
        "started_at": status.started_at.as_ref().map(|n| Num::from_number(n)?.iso()).transpose()?,
        "finished_at": status.finished_at.as_ref().map(|n| Num::from_number(n)?.iso()).transpose()?,
        "duration_s": duration,
    });
    if record.get("enqueued").is_some() {
        view["enqueued"] = status.enqueued.unwrap_or(false).into();
    }
    if has_execution {
        view["execution"] = json!(status.execution);
    }
    Ok(view)
}
fn build_view(status: &controller::orchestration::builds::BuildStatus) -> Result<Value> {
    let row = status.row.as_ref();
    let times = &status.times;
    let duration = if status.execution.is_some() {
        status.duration_s
    } else {
        times.finished_at.filter(|t| t.is_finite()).map(|end| {
            let elapsed = times.started_at.filter(|t| t.is_finite()).map_or(0.0, |start| (end - start).max(0.0));
            round_n(elapsed, 3)
        })
    };
    let mut view = json!({
        "tag":status.tag, "status":status.phase, "error":row.and_then(|b| b.error.as_deref()),
        "submitted_by":row.and_then(|b| b.submitted_by.as_deref()).filter(|s| !s.is_empty())
            .or_else(|| status.metadata.as_ref()?.built_by.as_deref()),
        "queued_at":iso(times.queued_at)?, "started_at":iso(times.started_at)?, "finished_at":iso(times.finished_at)?,
        "duration_s":duration,
    });
    if let Some(enqueued) = status.enqueued { view["enqueued"] = enqueued.into() }
    if let Some(execution) = &status.execution {
        view["execution"] = json!({"mode":execution.mode, "operation_id":execution.operation_id, "retired":execution.retired,
            "usage_quality":execution.usage_quality, "version":execution.version});
    }
    Ok(view)
}
// {volume: {digest, mount}}: the dataset versions the build VM mounts
// read-only; names, mounts and digests are checked as a fleet's volumes are.

mod builds;
mod files;
mod fleets;
mod metrics_ops;
mod node_ops;
mod storage;

pub use builds::*;
pub use files::*;
pub use fleets::*;
pub use metrics_ops::*;
pub use node_ops::*;
pub use storage::*;
