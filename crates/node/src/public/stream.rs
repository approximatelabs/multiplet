//! Standalone `/cp/v1` streaming and ingress parity:
//! - `GET /cp/v1/fleets/:id/stream` (live Server-Sent Events: snapshot, outbox, optional events, phase changes)
//! - `ANY /cp/v1/fleets/:id/ingress/:name[/*]` (direct local HTTP, SSE, and WebSocket proxy with transparent wake)

use kernel::http::{BodyError, Request, Response};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_INGRESS_BODY: usize = 16 * 1024 * 1024;
const MAX_HEADER_LINE: usize = 16 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADER_LINES: usize = 128;
const MAX_CHUNK_LINE: usize = 8 * 1024;
const INGRESS_SANDBOX_CSP: &str = "sandbox allow-forms allow-scripts allow-popups allow-downloads";
const DEFAULT_MAX_POLLS: u64 = 180;

#[derive(Serialize)]
struct WireErr<'a> {
    error: WireErrBody<'a>,
}

#[derive(Serialize)]
struct WireErrBody<'a> {
    code: &'a str,
    message: &'a str,
    details: EmptyObj,
}

#[derive(Serialize)]
struct EmptyObj {}

fn json_err(status: u16, code: &str, message: &str) -> Response {
    Response::json(
        status,
        &WireErr {
            error: WireErrBody {
                code,
                message,
                details: EmptyObj {},
            },
        },
    )
}

fn decode_seg(s: &str) -> String {
    percent_encoding::percent_decode_str(&s.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| decode_seg(v))
        .filter(|v| !v.is_empty())
}

fn url_encode_val(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Dispatch `/cp/v1/fleets/:id/stream` and `/cp/v1/fleets/:id/ingress/:name[/*]`.
/// Returns `None` for all other paths so the normal buffered `/cp/v1` handler serves them.
pub fn handle(root: &Path, request: &mut Request, authorized: bool) -> Option<Response> {
    let target = request.target.clone();
    let (path, raw_query) = target.split_once('?').unwrap_or((&target, ""));
    let rest = path.strip_prefix("/cp/v1/fleets/")?;
    let (fleet_id_raw, after_fleet) = rest.split_once('/')?;
    if fleet_id_raw.is_empty() {
        return None;
    }
    let fleet_id = decode_seg(fleet_id_raw);
    if after_fleet == "stream" {
        if request.method != "GET" {
            return Some(json_err(405, "method_not_allowed", "GET is required for fleet stream"));
        }
        return Some(serve_stream(root, &fleet_id, raw_query, request, authorized));
    }
    if let Some(after_ingress) = after_fleet.strip_prefix("ingress/") {
        let (name_raw, subpath) = match after_ingress.split_once('/') {
            Some((n, tail)) => (n, format!("/{tail}")),
            None => (after_ingress, "/".to_owned()),
        };
        if name_raw.is_empty() {
            return Some(json_err(404, "not_found", "invalid ingress path"));
        }
        let name = decode_seg(name_raw);
        let upstream_uri = if raw_query.is_empty() {
            subpath
        } else {
            format!("{subpath}?{raw_query}")
        };
        return Some(serve_ingress(root, &fleet_id, &name, &upstream_uri, request, authorized));
    }
    None
}

#[derive(Deserialize)]
struct FleetPhaseBrief {
    #[serde(default, rename = "state")]
    fleet_state: String,
    #[serde(default, rename = "phase")]
    fleet_phase: String,
}

#[derive(Serialize)]
struct PhaseNotice<'a> {
    state: &'a str,
    phase: &'a str,
}

#[derive(Deserialize)]
struct ControlRequested {
    #[serde(default)]
    requested: Option<nodecore::intents::Requested>,
}

/// Lightweight `(state, phase)` lookup via `fleet_location` and spec-free `views::joined`,
/// avoiding full `GET /fleets/{id}` (which builds ~1 MB `usage.accounting` and queries disk/datasets).
fn fleet_phase_brief(root: &Path, fleet_id: &str) -> Option<FleetPhaseBrief> {
    let node = crate::api::open(root).ok()?;
    let listed = crate::handlers::fleet_location(&node, fleet_id).ok()?;
    let row = node
        .c
        .effects
        .store
        .connect(|db| Ok(::store::views::joined(db, ::store::views::Which::Named(&listed.name), false)?))
        .ok()?
        .into_iter()
        .next()?;
    let phase = ::store::phases::Phase::of(&row.name, row.phase.as_deref()).ok()?;
    let requested = row
        .control_document
        .as_deref()
        .and_then(|text| serde_json::from_str::<ControlRequested>(text).ok())
        .and_then(|c| c.requested)
        .or_else(|| {
            row.intent_state
                .as_deref()
                .and_then(|text| nodecore::intents::decode_fleet(text).ok())
                .map(|intent| intent.requested)
        });
    let requested_stopped = match requested {
        Some(r) => r == nodecore::intents::Requested::Stopped,
        None => phase == ::store::phases::Phase::Stopped,
    };
    let degraded = row
        .recovery_state
        .as_deref()
        .and_then(|text| serde_json::from_str::<nodecore::recovery::RecoveryState>(text).ok())
        .is_some_and(|s| !s.is_empty());
    let (state, reported_phase, _) = ::store::phases::reported(phase, requested_stopped, degraded);
    Some(FleetPhaseBrief {
        fleet_state: state.to_owned(),
        fleet_phase: reported_phase.to_owned(),
    })
}

fn node_get(root: &Path, path: &str, query: &str) -> Result<(u16, Vec<u8>), String> {
    let full = format!("{}{path}", crate::handlers::PREFIX);
    crate::api::handle_encoded(root, "GET", &full, query, b"", "", "", "local operator (public API)")
        .map(|(code, _, body)| (code, body))
        .map_err(|e| e.message().to_owned())
}

struct FleetSseReader {
    root: PathBuf,
    fleet_id: String,
    after: u64,
    events_after: u64,
    include_events: bool,
    agent: Option<String>,
    kind: Option<String>,
    reply_to: Option<String>,
    wait_s: u64,
    remaining_polls: u64,
    last_fleet_state: String,
    last_fleet_phase: String,
    buf: Vec<u8>,
    pos: usize,
    done: bool,
}

impl FleetSseReader {
    fn refill(&mut self) {
        self.buf.clear();
        self.pos = 0;
        if self.remaining_polls == 0 {
            self.done = true;
            return;
        }
        self.remaining_polls -= 1;
        if self.wait_s == 0 && self.remaining_polls > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }

        let mut qs = format!("after={}&limit=100", self.after);
        if self.wait_s > 0 {
            qs.push_str(&format!("&wait_s={}", self.wait_s));
        }
        if let Some(a) = &self.agent {
            qs.push_str(&format!("&agent={}", url_encode_val(a)));
        }
        if let Some(k) = &self.kind {
            qs.push_str(&format!("&kind={}", url_encode_val(k)));
        }
        if let Some(r) = &self.reply_to {
            qs.push_str(&format!("&reply_to={}", url_encode_val(r)));
        }

        let mut emitted = false;
        let outbox_path = format!("/fleets/{}/outbox", self.fleet_id);
        match node_get(&self.root, &outbox_path, &qs) {
            Ok((200, bytes)) => {
                if let Some((items, next_after)) = crate::fleet_api::parse_paged_items(&bytes) {
                    for (seq, raw) in items {
                        emitted = true;
                        if let Some(s) = seq {
                            if s > self.after {
                                self.after = s;
                            }
                            self.buf.extend_from_slice(format!("id: {s}\n").as_bytes());
                        }
                        self.buf
                            .extend_from_slice(format!("event: outbox\ndata: {raw}\n\n").as_bytes());
                    }
                    if let Some(next) = next_after {
                        if next > self.after {
                            self.after = next;
                        }
                    }
                }
            }
            Ok((401 | 403 | 404, _)) | Err(_) => {
                self.done = true;
                return;
            }
            Ok(_) => {}
        }

        if self.include_events {
            let ev_path = format!("/fleets/{}/events", self.fleet_id);
            let ev_qs = format!("after={}&limit=100", self.events_after);
            if let Ok((200, bytes)) = node_get(&self.root, &ev_path, &ev_qs) {
                if let Some((items, next_after)) = crate::fleet_api::parse_paged_items(&bytes) {
                    for (seq, raw) in items {
                        emitted = true;
                        if let Some(s) = seq {
                            if s > self.events_after {
                                self.events_after = s;
                            }
                        }
                        self.buf
                            .extend_from_slice(format!("event: event\ndata: {raw}\n\n").as_bytes());
                    }
                    if let Some(next) = next_after {
                        if next > self.events_after {
                            self.events_after = next;
                        }
                    }
                }
            }
        }

        if let Some(brief) = fleet_phase_brief(&self.root, &self.fleet_id) {
            if brief.fleet_state != self.last_fleet_state || brief.fleet_phase != self.last_fleet_phase {
                self.last_fleet_state = brief.fleet_state;
                self.last_fleet_phase = brief.fleet_phase;
                if let Ok(text) = serde_json::to_string(&PhaseNotice {
                    state: &self.last_fleet_state,
                    phase: &self.last_fleet_phase,
                }) {
                    emitted = true;
                    self.buf
                        .extend_from_slice(format!("event: phase\ndata: {text}\n\n").as_bytes());
                }
            }
        }

        if !emitted {
            self.buf.extend_from_slice(b": ping\n\n");
        }
    }
}

impl Read for FleetSseReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            if self.done {
                return Ok(0);
            }
            self.refill();
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn serve_stream(
    root: &Path,
    fleet_id: &str,
    raw_query: &str,
    request: &Request,
    authorized: bool,
) -> Response {
    if !authorized {
        return json_err(401, "unauthorized", "bearer token required (the node's admin token)");
    }
    let store = match super::store::Store::open(root) {
        Ok(s) => s,
        Err(e) => return json_err(500, "internal", &e.to_string()),
    };
    if store.fleet(fleet_id).ok().flatten().is_none() {
        if store.deleted(fleet_id).ok().flatten().is_some() {
            return json_err(404, "deleted", &format!("fleet {fleet_id} was deleted"));
        }
        return json_err(404, "not_found", &format!("no fleet {fleet_id}"));
    }

    let max_wait = multiplet_config::get().api.fleet_api_sse_poll_max_s;
    let parse_u64 = |raw: Option<String>, name: &str| -> Result<Option<u64>, Response> {
        match raw {
            None => Ok(None),
            Some(s) => s
                .parse::<u64>()
                .map(Some)
                .map_err(|_| json_err(400, "bad_request", &format!("{name} must be a non-negative integer"))),
        }
    };
    let last_event_id = request.header("last-event-id").map(str::to_owned);
    let after = match parse_u64(query_param(raw_query, "after").or(last_event_id), "after") {
        Ok(v) => v.unwrap_or(0),
        Err(r) => return r,
    };
    let events_after = match parse_u64(query_param(raw_query, "events_after"), "events_after") {
        Ok(v) => v.unwrap_or(0),
        Err(r) => return r,
    };
    let wait_s = match parse_u64(query_param(raw_query, "wait_s"), "wait_s") {
        Ok(Some(v)) if v > max_wait => {
            return json_err(400, "bad_request", &format!("wait_s must be <= {max_wait}"));
        }
        Ok(v) => v.unwrap_or(15).min(max_wait),
        Err(r) => return r,
    };
    let remaining_polls = match parse_u64(query_param(raw_query, "max_polls"), "max_polls") {
        Ok(Some(v)) if v == 0 || v > DEFAULT_MAX_POLLS => {
            return json_err(400, "bad_request", &format!("max_polls must be between 1 and {DEFAULT_MAX_POLLS}"));
        }
        Ok(v) => v.unwrap_or(DEFAULT_MAX_POLLS),
        Err(r) => return r,
    };
    let include_events = query_param(raw_query, "include")
        .is_some_and(|inc| inc.split(',').any(|part| part.trim() == "events"));

    // Verify fleet is readable and capture initial snapshot before returning 200 text/event-stream.
    let initial_bytes = match node_get(root, &format!("/fleets/{fleet_id}"), "") {
        Ok((200, bytes)) => bytes,
        Ok((code, bytes)) => return Response::bytes(code, "application/json", bytes),
        Err(msg) => return json_err(500, "internal", &msg),
    };
    let brief = serde_json::from_slice::<FleetPhaseBrief>(&initial_bytes).unwrap_or(FleetPhaseBrief {
        fleet_state: String::new(),
        fleet_phase: String::new(),
    });
    let mut initial_buf = Vec::with_capacity(initial_bytes.len() + 32);
    initial_buf.extend_from_slice(b"event: snapshot\ndata: ");
    initial_buf.extend_from_slice(&initial_bytes);
    initial_buf.extend_from_slice(b"\n\n");

    let reader = FleetSseReader {
        root: root.to_path_buf(),
        fleet_id: fleet_id.to_owned(),
        after,
        events_after,
        include_events,
        agent: query_param(raw_query, "agent"),
        kind: query_param(raw_query, "kind"),
        reply_to: query_param(raw_query, "reply_to"),
        wait_s,
        remaining_polls,
        last_fleet_state: brief.fleet_state,
        last_fleet_phase: brief.fleet_phase,
        buf: initial_buf,
        pos: 0,
        done: false,
    };
    Response::chunked(
        200,
        vec![
            ("Content-Type".into(), "text/event-stream; charset=utf-8".into()),
            ("Cache-Control".into(), "no-cache".into()),
        ],
        Box::new(reader),
    )
}

fn strip_ingress_header(name: &str, is_ws: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization"
            | "cookie"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "content-length"
    ) {
        return true;
    }
    if !is_ws && matches!(lower.as_str(), "connection" | "upgrade") {
        return true;
    }
    false
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_len: usize,
    out: &mut String,
) -> io::Result<usize> {
    out.clear();
    let n = reader.by_ref().take((max_len + 1) as u64).read_line(out)?;
    if n > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP response header line exceeds limit",
        ));
    }
    Ok(n)
}

fn read_http_response_head<R: Read>(
    reader: &mut BufReader<R>,
) -> io::Result<(u16, Vec<(String, String)>, bool)> {
    let mut total_bytes: usize = 0;
    let mut status_line = String::new();
    let n = read_bounded_line(reader, MAX_HEADER_LINE.min(MAX_HEADER_BYTES), &mut status_line)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty response from ingress target"));
    }
    total_bytes = total_bytes.saturating_add(n);
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP status line"))?;
    let mut headers = Vec::new();
    let mut chunked = false;
    let mut line = String::new();
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_bytes);
        let cap = MAX_HEADER_LINE.min(remaining);
        let n = read_bounded_line(reader, cap, &mut line).map_err(|e| {
            if remaining < MAX_HEADER_LINE && e.kind() == io::ErrorKind::InvalidData {
                io::Error::new(io::ErrorKind::InvalidData, "HTTP response headers exceed limit")
            } else {
                e
            }
        })?;
        total_bytes = total_bytes.saturating_add(n);
        if total_bytes > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceed limit",
            ));
        }
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
            headers.push((key.to_owned(), val.to_owned()));
        }
        if headers.len() > MAX_HEADER_LINES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many response headers"));
        }
    }
    Ok((code, headers, chunked))
}

fn filter_ingress_response_headers(
    resp_headers: Vec<(String, String)>,
) -> (Vec<(String, String)>, Option<u64>) {
    let mut out_headers = Vec::new();
    let mut content_len: Option<u64> = None;
    for (k, v) in resp_headers {
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "set-cookie"
                | "service-worker-allowed"
                | "content-security-policy"
                | "x-content-type-options"
        ) {
            continue;
        }
        if lower == "content-length" {
            content_len = v.parse::<u64>().ok();
            continue;
        }
        out_headers.push((k, v));
    }
    out_headers.push(("Content-Security-Policy".into(), INGRESS_SANDBOX_CSP.into()));
    out_headers.push(("X-Content-Type-Options".into(), "nosniff".into()));
    (out_headers, content_len)
}

struct ChunkedBody<R: BufRead> {
    inner: R,
    remaining: usize,
    done: bool,
}

impl<R: BufRead> ChunkedBody<R> {
    fn new(inner: R) -> Self {
        Self { inner, remaining: 0, done: false }
    }
}

impl<R: BufRead> Read for ChunkedBody<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        while self.remaining == 0 {
            let mut line = String::new();
            let n = read_bounded_line(&mut self.inner, MAX_CHUNK_LINE, &mut line).map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidData {
                    io::Error::new(io::ErrorKind::InvalidData, "chunk size line exceeds limit")
                } else {
                    e
                }
            })?;
            if n == 0 {
                self.done = true;
                return Ok(0);
            }
            let size_hex = line.trim().split(';').next().unwrap_or("").trim();
            if size_hex.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"));
            }
            let size = usize::from_str_radix(size_hex, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
            if size == 0 {
                let mut trailers = 0usize;
                loop {
                    let mut trailer = String::new();
                    let t = read_bounded_line(&mut self.inner, MAX_CHUNK_LINE, &mut trailer)
                        .map_err(|e| {
                            if e.kind() == io::ErrorKind::InvalidData {
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "chunk trailer line exceeds limit",
                                )
                            } else {
                                e
                            }
                        })?;
                    if t == 0 || trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                    trailers += 1;
                    if trailers > MAX_HEADER_LINES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many chunk trailer lines",
                        ));
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let want = out.len().min(self.remaining);
        let n = self.inner.read(&mut out[..want])?;
        if n == 0 {
            self.done = true;
            return Ok(0);
        }
        self.remaining -= n;
        if self.remaining == 0 {
            let mut trailer = String::new();
            let k = read_bounded_line(&mut self.inner, MAX_CHUNK_LINE, &mut trailer).map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidData {
                    io::Error::new(io::ErrorKind::InvalidData, "malformed chunk delimiter")
                } else {
                    e
                }
            })?;
            if k == 0 || (trailer != "\r\n" && trailer != "\n") {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed chunk delimiter"));
            }
        }
        Ok(n)
    }
}

fn serve_ingress(
    root: &Path,
    fleet_id: &str,
    name: &str,
    upstream_uri: &str,
    request: &mut Request,
    authorized: bool,
) -> Response {
    let stream = match crate::link::open_ingress_stream(root, fleet_id, name, authorized, false) {
        Ok(s) => s,
        Err(refusal) => {
            if !authorized && matches!(refusal.status, 401 | 404 | 409) {
                return json_err(401, "unauthorized", "authentication required");
            }
            return json_err(refusal.status, "ingress_error", &refusal.error);
        }
    };
    let _ = stream.set_nodelay(true);
    let Ok(reader_stream) = stream.try_clone() else {
        return json_err(502, "bad_gateway", "could not clone ingress socket");
    };
    let mut writer = stream;

    let is_ws = request
        .header("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let host = request.header("host").unwrap_or("localhost").to_owned();
    let method = request.method.clone();

    if is_ws {
        let Some(upgrade) = request.upgrade() else {
            return json_err(400, "bad_request", "invalid WebSocket upgrade request");
        };
        let mut head = format!("{method} {upstream_uri} HTTP/1.1\r\nHost: {host}\r\n");
        for (k, v) in &request.headers {
            if k.eq_ignore_ascii_case("host") || strip_ingress_header(k, true) {
                continue;
            }
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        if writer.write_all(head.as_bytes()).is_err() {
            return json_err(502, "bad_gateway", "failed to send upgrade to ingress target");
        }
        let mut buf_reader = BufReader::new(reader_stream);
        let (code, resp_headers, _) = match read_http_response_head(&mut buf_reader) {
            Ok(h) => h,
            Err(e) => return json_err(502, "bad_gateway", &format!("ingress upgrade failed: {e}")),
        };
        if code != 101 {
            let mut body = Vec::new();
            let _ = buf_reader.take(65536).read_to_end(&mut body);
            return Response::bytes(code, "text/plain", body);
        }
        let mut out_headers = Vec::new();
        for (k, v) in resp_headers {
            let lower = k.to_ascii_lowercase();
            if !matches!(
                lower.as_str(),
                "content-length" | "set-cookie" | "service-worker-allowed"
            ) {
                out_headers.push((k, v));
            }
        }
        return Response::switching(out_headers, upgrade, move |upgraded| {
            upgraded.uncounted();
            upgraded.bridge(buf_reader, writer);
        });
    }

    let body = match request.body(MAX_INGRESS_BODY, Duration::from_secs(60)) {
        Ok(b) => b,
        Err(BodyError::TooLarge) => return json_err(413, "too_large", "ingress request body exceeds 16 MiB"),
        Err(BodyError::Incomplete) => return json_err(400, "bad_request", "incomplete request body"),
    };
    let mut head = format!("{method} {upstream_uri} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in &request.headers {
        if k.eq_ignore_ascii_case("host") || strip_ingress_header(k, false) {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    if writer.write_all(head.as_bytes()).is_err() || (!body.is_empty() && writer.write_all(&body).is_err()) {
        return json_err(502, "bad_gateway", "failed to write request to ingress target");
    }
    let _ = writer.flush();

    let mut buf_reader = BufReader::new(reader_stream);
    let (code, resp_headers, is_chunked) = match read_http_response_head(&mut buf_reader) {
        Ok(h) => h,
        Err(e) => return json_err(502, "bad_gateway", &format!("ingress target error: {e}")),
    };
    let (out_headers, content_len) = filter_ingress_response_headers(resp_headers);
    if is_chunked {
        Response::chunked(code, out_headers, Box::new(ChunkedBody::new(buf_reader)))
    } else if let Some(len) = content_len {
        Response::stream(code, out_headers, Box::new(buf_reader.take(len)), len)
    } else {
        Response::chunked(code, out_headers, Box::new(buf_reader))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn ingress_request_strips_cookie_and_authorization_case_insensitively() {
        for header in ["Cookie", "cookie", "COOKIE", "Authorization", "authorization"] {
            assert!(strip_ingress_header(header, false), "{header} should be stripped (HTTP)");
            assert!(strip_ingress_header(header, true), "{header} should be stripped (WS)");
        }
        assert!(!strip_ingress_header("Accept", false));
        assert!(!strip_ingress_header("X-Custom-Header", false));
        assert!(strip_ingress_header("Upgrade", false));
        assert!(!strip_ingress_header("Upgrade", true));
    }

    #[test]
    fn ingress_response_strips_dangerous_headers_and_injects_opaque_sandbox_csp() {
        let upstream = vec![
            ("Content-Type".into(), "text/html".into()),
            ("Content-Length".into(), "42".into()),
            ("Set-Cookie".into(), "multiplet-view=evil; Path=/".into()),
            ("set-cookie".into(), "other=1".into()),
            ("Service-Worker-Allowed".into(), "/".into()),
            ("Content-Security-Policy".into(), "default-src * 'unsafe-inline'".into()),
            ("X-Content-Type-Options".into(), "invalid".into()),
            ("Transfer-Encoding".into(), "chunked".into()),
            ("X-Guest-Ok".into(), "yes".into()),
        ];
        let (out, content_len) = filter_ingress_response_headers(upstream);
        assert_eq!(content_len, Some(42));
        assert!(out.iter().any(|(k, v)| k == "Content-Type" && v == "text/html"));
        assert!(out.iter().any(|(k, v)| k == "X-Guest-Ok" && v == "yes"));
        assert!(!out.iter().any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")));
        assert!(!out.iter().any(|(k, _)| k.eq_ignore_ascii_case("service-worker-allowed")));
        assert!(!out.iter().any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding")));

        let csps: Vec<&str> = out
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-security-policy"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(csps, vec![INGRESS_SANDBOX_CSP]);
        assert!(
            !csps[0].contains("allow-same-origin"),
            "guest ingress CSP must NEVER include allow-same-origin: {}",
            csps[0]
        );

        let nosniffs: Vec<&str> = out
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-content-type-options"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(nosniffs, vec!["nosniff"]);
    }

    #[test]
    fn response_head_rejects_oversized_header_line_without_newline() {
        // Oversized single header line with no trailing newline.
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Evil: ".to_vec();
        raw.resize(raw.len() + MAX_HEADER_LINE + 1024, b'A');
        let mut reader = BufReader::new(Cursor::new(raw));
        let err = read_http_response_head(&mut reader).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

        // Oversized status line with no newline.
        let status_bomb = vec![b'X'; MAX_HEADER_LINE + 1024];
        let mut reader = BufReader::new(Cursor::new(status_bomb));
        let err = read_http_response_head(&mut reader).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

        // Total headers exceeding 64 KiB across multiple lines.
        let mut total_bomb = b"HTTP/1.1 200 OK\r\n".to_vec();
        let val = "B".repeat(4000);
        for i in 0..20 {
            total_bomb.extend_from_slice(format!("X-H{i}: {val}\r\n").as_bytes());
        }
        total_bomb.extend_from_slice(b"\r\n");
        let mut reader = BufReader::new(Cursor::new(total_bomb));
        let err = read_http_response_head(&mut reader).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");

        // Valid normal response head parses cleanly.
        let ok = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello";
        let mut reader = BufReader::new(Cursor::new(&ok[..]));
        let (code, headers, chunked) = read_http_response_head(&mut reader).unwrap();
        assert_eq!(code, 200);
        assert!(!chunked);
        assert_eq!(headers.len(), 2);
    }

    #[test]
    fn chunked_body_decodes_normal_chunks_and_trailers() {
        let raw = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Checksum: abc\r\nX-Note: ok\r\n\r\n";
        let mut body = ChunkedBody::new(BufReader::new(Cursor::new(&raw[..])));
        let mut out = Vec::new();
        body.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"hello world");
    }

    #[test]
    fn chunked_body_rejects_oversized_chunk_size_line() {
        let mut raw = b"5;".to_vec();
        raw.resize(raw.len() + MAX_CHUNK_LINE + 1024, b'a');
        let mut body = ChunkedBody::new(BufReader::new(Cursor::new(raw)));
        let mut out = Vec::new();
        let err = body.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }

    #[test]
    fn chunked_body_rejects_oversized_trailer_line() {
        let mut raw = b"5\r\nhello\r\n0\r\nX-Trailer: ".to_vec();
        raw.resize(raw.len() + MAX_CHUNK_LINE + 1024, b'b');
        let mut body = ChunkedBody::new(BufReader::new(Cursor::new(raw)));
        let mut out = Vec::new();
        let err = body.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }

    #[test]
    fn chunked_body_rejects_excessive_trailer_count() {
        let mut raw = b"5\r\nhello\r\n0\r\n".to_vec();
        for i in 0..=MAX_HEADER_LINES {
            raw.extend_from_slice(format!("X-T{i}: v\r\n").as_bytes());
        }
        raw.extend_from_slice(b"\r\n");
        let mut body = ChunkedBody::new(BufReader::new(Cursor::new(raw)));
        let mut out = Vec::new();
        let err = body.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }

    #[test]
    fn chunked_body_rejects_oversized_chunk_delimiter() {
        let mut raw = b"5\r\nhello".to_vec();
        raw.resize(raw.len() + MAX_CHUNK_LINE + 1024, b'x');
        let mut body = ChunkedBody::new(BufReader::new(Cursor::new(raw)));
        let mut out = Vec::new();
        let err = body.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    }
}
