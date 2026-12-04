//! The link between a node and its control plane: one persistent WebSocket the node dials,
//! proving its identity by signing the server's challenge, and the one-time join.
//!
//! What both ends agree on is here (the paths, the protocol's name, the limits and the
//! times, the challenge's signed bytes), with the node's half: the dialer. The control
//! plane's half, its hub, is the control plane's own. Standalone nodes never start a link
//! (no link.json).
pub mod ed25519;
pub mod websocket;

use crate::websocket::{is_closed, Message, WebSocket};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use multiplet_spec::sealed::{b64decode, Entropy, SystemEntropy};
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    net::TcpStream,
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

pub const CONNECT_PATH: &str = "/cp/v1/nodes/connect";
pub const JOIN_PATH: &str = "/cp/v1/nodes/join";
/// Set an explicit User-Agent so upstream proxies and WAFs do not reject generic HTTP clients.
pub const USER_AGENT: &str = "multiplet-node";
pub const PROTOCOL: &str = "multiplet-node-link/1";
pub const MAX_BODY: usize = 16 * 1024 * 1024;
pub const MAX_MESSAGE: usize = MAX_BODY * 4 / 3 + 1024 * 1024;
pub const BULK_CODE: &str = "bulk_transfer_required";
pub const HEARTBEAT_S: f64 = 20.0;
pub const DEAD_S: f64 = 75.0;
pub const HANDSHAKE_S: f64 = 30.0;
/// 32 workers took a 128-message burst in four waves. Waiting belongs at node intake.
pub const WORKERS: usize = 128;

/// HTTP headers, in order.
pub type Headers = Vec<(String, String)>;

/// A control-plane request to open a raw TCP tunnel to a fleet's declared ingress endpoint.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TunnelOpen {
    pub id: String,
    pub fleet_id: String,
    pub ingress: String,
    #[serde(default)]
    pub caller_org_matched: bool,
    #[serde(default)]
    pub link_verified: bool,
}

/// Why the node refused to open an ingress tunnel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunnelRefusal {
    pub status: u16,
    pub error: String,
}

/// The node as the link reaches it.
pub trait Node: Send + Sync {
    /// Answer one request of the control plane.
    fn dispatch(&self, request: &Request) -> Result<Response>;
    /// What a heartbeat carries (`info`, `capacity`).
    fn heartbeat(&self) -> Result<Map<String, Value>>;
    /// Open a raw TCP stream to a guest VM's declared ingress port.
    fn open_tunnel(&self, _req: &TunnelOpen) -> std::result::Result<TcpStream, TunnelRefusal> {
        Err(TunnelRefusal {
            status: 501,
            error: "ingress tunnels are not supported by this node".into(),
        })
    }
}

/// The node API's error answer (``{"error": {code, message, details}}``).
pub fn error_response(status: u16, code: &str, message: &str) -> Response {
    let body = json!({"error": {"code": code, "message": message, "details": {}}});
    Response { status, headers: vec![("Content-Type".into(), "application/json".into())], body: body.to_string().into_bytes() }
}

/// A node API answer carried back over the link.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
}

/// A request the control plane sends over the link (``type: request``); `body` is the
/// decoded bytes of the message's base64 ``body``.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Option<Vec<u8>>,
    pub content_type: String,
    pub accept_encoding: String,
}

/// What the control plane says in the handshake: its challenge (`nonce`), then a welcome
/// or a refusal with its reason.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Greeting {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

impl Greeting {
    fn read(bytes: &[u8]) -> serde_json::Result<Self> {
        if let Ok(greeting) = serde_json::from_slice(bytes) {
            return Ok(greeting);
        }
        // Extension fields are ignored, repeated keys use the last value, and field
        // errors describe the decoded value without a byte position.
        let mut message: Value = serde_json::from_slice(bytes)?;
        if let Some(fields) = message.as_object_mut() {
            fields.retain(|key, _| matches!(key.as_str(), "type" | "nonce" | "reason"));
        }
        Self::deserialize(message)
    }
}

#[derive(Deserialize)]
struct RequestMessage {
    method: String,
    path: String,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    accept_encoding: Option<String>,
}

impl RequestMessage {
    fn request(self) -> Result<Request> {
        Ok(Request {
            body: self.body.as_deref().map(unb64).transpose()?,
            method: self.method,
            path: self.path,
            query: self.query.unwrap_or_default(),
            content_type: self.content_type.unwrap_or_default(),
            accept_encoding: self.accept_encoding.unwrap_or_default(),
        })
    }
}

pub fn challenge_message(nonce: &[u8], node_id: &str) -> Vec<u8> {
    [PROTOCOL.as_bytes(), b"\n", nonce, b"\n", node_id.as_bytes()].concat()
}

pub fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

pub fn unb64(text: &str) -> Result<Vec<u8>> {
    b64decode(text).map_err(|e| Error::invalid(e.message))
}

/// The link's WebSocket URL for a control plane URL (http -> ws, https -> wss).
pub fn link_url(url: &str) -> Result<String> {
    let url = url.trim_end_matches('/');
    let (scheme, rest) = url.split_once("://").ok_or_else(|| Error::invalid("the control plane URL is http:// or https://"))?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" => "ws",
        "https" => "wss",
        _ => return Err(Error::invalid("the control plane URL is http:// or https://")),
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    Ok(format!("{scheme}://{rest}{CONNECT_PATH}"))
}

/// A flag threads wait on: a set wakes every waiter, even one whose
/// flag was cleared again before it ran.
#[derive(Default)]
pub struct Event {
    state: Mutex<(bool, u64)>,
    cond: Condvar,
}
impl Event {
    pub fn is_set(&self) -> bool {
        self.state.lock().unwrap().0
    }
    pub fn set(&self) {
        let mut state = self.state.lock().unwrap();
        *state = (true, state.1.wrapping_add(1));
        self.cond.notify_all();
    }
    pub fn clear(&self) {
        self.state.lock().unwrap().0 = false;
    }
    /// Whether it was set within `timeout` seconds.
    pub fn wait(&self, timeout: f64) -> bool {
        self.wait_locked(self.state.lock().unwrap(), timeout)
    }
    fn wait_locked(&self, state: std::sync::MutexGuard<'_, (bool, u64)>, timeout: f64) -> bool {
        if state.0 {
            return true;
        }
        if !(timeout > 0.) {
            return false;
        }
        let generation = state.1;
        let timeout = Duration::try_from_secs_f64(timeout).unwrap_or(Duration::MAX);
        let (state, _) = self.cond.wait_timeout_while(state, timeout, |s| s.1 == generation).unwrap();
        state.1 != generation
    }
}

/// FIFO jobs with idle-worker accounting: a submission starts a worker only when none is idle.
struct WorkerQueue<J> {
    state: Mutex<(VecDeque<J>, usize, bool)>,
    ready: Condvar,
}
impl<J> WorkerQueue<J> {
    fn new() -> Self {
        Self { state: Mutex::new((VecDeque::new(), 0, false)), ready: Condvar::new() }
    }
    /// True when no idle worker covers this job.
    fn submit(&self, job: J) -> bool {
        let mut s = self.state.lock().unwrap();
        s.0.push_back(job);
        self.ready.notify_one();
        if s.1 == 0 {
            true
        } else {
            s.1 -= 1;
            false
        }
    }
    fn next(&self) -> Option<J> {
        let mut s = self.state.lock().unwrap();
        if s.0.is_empty() && !s.2 {
            s.1 += 1;
            s = self.ready.wait_while(s, |s| s.0.is_empty() && !s.2).unwrap();
        }
        s.0.pop_front()
    }
    fn finish(&self) {
        self.state.lock().unwrap().2 = true;
        self.ready.notify_all();
    }
}

/// ``POST`` over HTTP(S) (the join): the body of a 2xx answer, or the status and body of another.
fn post(url: &str, headers: &Headers, data: &[u8], timeout: f64) -> Result<std::result::Result<Vec<u8>, (u16, Vec<u8>)>> {
    use kernel::fetch;
    let request = fetch::Request { url: url.into(), method: "POST".into(), headers: headers.iter().cloned().collect(), data: Some(data.to_vec()), deadline: None };
    let timeout = Duration::try_from_secs_f64(timeout).map_err(|e| Error::invalid(e.to_string()))?;
    match fetch::urlopen(&request, timeout, None) {
        Ok(mut response) => Ok(Ok(response.read_bytes(Some(65536)).map_err(|e| Error::os(&e, None))?)),
        Err(mut err) => match err.response.take() {
            Some(mut response) => Ok(Err((response.status, response.read_bytes(Some(65536)).map_err(|e| Error::os(&e, None))?))),
            None => Err(Error::unavailable(format!("{url}: {}", err.message))),
        },
    }
}

/// Register with the control plane: its answer, or a refusal with its message.
pub fn join(control_url: &str, request: &impl Serialize, timeout: f64, headers: &Headers) -> Result<Value> {
    let mut all: Headers = vec![("Content-Type".into(), "application/json".into()), ("User-Agent".into(), USER_AGENT.into())];
    all.extend(headers.iter().cloned());
    let url = format!("{}{JOIN_PATH}", control_url.trim_end_matches('/'));
    match post(&url, &all, &serde_json::to_vec(request)?, timeout)? {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err((status, data)) => {
            let message = serde_json::from_slice::<Value>(&data[..data.len().min(65536)])
                .ok()
                .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| format!("HTTP {status}"));
            Err(Error::control(format!("the control plane refused the join: {message}")))
        }
    }
}

/// A uniform draw from [low, high) (the reconnect jitter).
fn uniform(low: f64, high: f64) -> f64 {
    let r = SystemEntropy.bytes(8).expect("OS entropy");
    let n = u64::from_ne_bytes(r.try_into().unwrap()) >> 11;
    low + (high - low) * (n as f64 / 9007199254740992.0)
}

type Job = Box<dyn FnOnce() + Send>;
struct Pool {
    limit: usize,
    queue: Arc<WorkerQueue<Job>>,
    threads: Mutex<usize>,
}
impl Pool {
    fn new(limit: usize) -> Self {
        Self { limit, queue: Arc::new(WorkerQueue::new()), threads: Mutex::new(0) }
    }
    fn submit(&self, job: Job) -> Result<()> {
        let mut threads = self.threads.lock().unwrap();
        if self.queue.submit(job) && *threads < self.limit {
            let queue = self.queue.clone();
            thread::Builder::new()
                .name(format!("node-link_{}", *threads))
                .spawn(move || {
                    while let Some(job) = queue.next() {
                        job();
                    }
                })
                .map_err(|e| Error::os(&e, None))?;
            *threads += 1;
        }
        Ok(())
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.queue.finish();
    }
}

#[derive(Deserialize)]
struct TunnelDataFrame {
    id: String,
    #[serde(default)]
    data: String,
}

#[derive(Deserialize)]
struct TunnelCloseFrame {
    id: String,
}

#[derive(Serialize)]
struct TunnelOpenedFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

#[derive(Serialize)]
struct TunnelDataOut<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    data: String,
}

#[derive(Serialize)]
struct TunnelCloseOut<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
}

type TunnelTable = Arc<Mutex<HashMap<String, mpsc::SyncSender<Vec<u8>>>>>;

fn max_ingress_tunnels() -> usize {
    multiplet_config::get().api.max_ingress_tunnels as usize
}
fn tunnel_chunk_bytes() -> usize {
    multiplet_config::get().api.tunnel_chunk_bytes as usize
}
fn tunnel_channel_depth() -> usize {
    multiplet_config::get().api.tunnel_channel_depth as usize
}

fn refused(reason: &str) -> Error {
    Error::refused(reason, "link_refused")
}

pub struct Dialer {
    pub url: String,
    pub headers: Headers,
    pub node_id: String,
    seed: Vec<u8>,
    node: Arc<dyn Node>,
    pub heartbeat_s: f64,
    pub stop: Event,
    pub connected: Event,
    pub last_error: Mutex<Option<String>>,
    ws: Mutex<Option<Arc<WebSocket>>>,
    pool: Pool,
}
impl Dialer {
    pub fn new(
        url: &str,
        node_id: String,
        seed: Vec<u8>,
        node: Arc<dyn Node>,
        heartbeat_s: f64,
        headers: &Headers,
    ) -> Result<Arc<Self>> {
        let mut all: Headers = vec![("User-Agent".into(), USER_AGENT.into())];
        all.extend(headers.iter().cloned());
        Ok(Arc::new(Self {
            url: link_url(url)?,
            node_id,
            seed,
            node,
            heartbeat_s,
            headers: all,
            stop: Event::default(),
            connected: Event::default(),
            last_error: Mutex::default(),
            ws: Mutex::default(),
            pool: Pool::new(WORKERS),
        }))
    }
    /// Connect, and connect again after a failure (a refusal waits 30 s), until stopped.
    pub fn run(self: &Arc<Self>) {
        let mut delay: f64 = 1.0;
        while !self.stop.is_set() {
            if let Err(e) = self.connection() {
                if e.kind == kernel::Kind::Refused {
                    delay = 30.0;
                }
                let message = e.to_string();
                let mut last_error = self.last_error.lock().unwrap();
                if last_error.as_ref() != Some(&message) {
                    eprintln!("node-link: {message}");
                    *last_error = Some(message);
                }
            }
            if self.connected.is_set() {
                self.connected.clear();
                delay = 0.5;
            }
            self.stop.wait(delay * uniform(0.5, 1.0));
            delay = (delay * 2.0).min(30.0);
        }
    }
    pub fn start(self: &Arc<Self>) -> Result<thread::JoinHandle<()>> {
        let s = self.clone();
        thread::Builder::new().name("node-link".into()).spawn(move || s.run()).map_err(|e| Error::os(&e, None))
    }
    pub fn close(&self) {
        self.stop.set();
        self.drop_connection()
    }
    pub fn drop_connection(&self) {
        let ws = self.ws.lock().unwrap().clone();
        if let Some(ws) = ws {
            ws.close()
        }
    }
    /// One connection: the challenge signed, then requests answered until it closes.
    pub fn connection(self: &Arc<Self>) -> Result<()> {
        let ws = Arc::new(websocket::connect(&self.url, MAX_MESSAGE, HANDSHAKE_S, &self.headers)?);
        *self.ws.lock().unwrap() = Some(ws.clone());
        let result = (|| {
            ws.settimeout(Some(HANDSHAKE_S))?;
            let challenge: Greeting = Greeting::read(ws.receive()?.as_bytes())?;
            let nonce = unb64(challenge.nonce.as_deref().ok_or_else(|| Error::invalid("the link challenge has no nonce"))?)?;
            let signature = ed25519::sign(&self.seed, &challenge_message(&nonce, &self.node_id))?;
            let hello = json!({"type": "hello", "node_id": self.node_id, "signature": b64(&signature)});
            ws.send(&Message::Text(hello.to_string()))?;
            let answer: Greeting = Greeting::read(ws.receive()?.as_bytes())?;
            if answer.kind != "welcome" {
                return Err(refused(answer.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or("refused")));
            }
            ws.settimeout(Some(DEAD_S))?;
            self.send_heartbeat(ws.as_ref())?;
            self.connected.set();
            *self.last_error.lock().unwrap() = None;
            eprintln!("node-link: connected");
            let (dialer, beat) = (self.clone(), ws.clone());
            thread::Builder::new()
                .name("node-link-heartbeat".into())
                .spawn(move || dialer.beat(beat.as_ref()))
                .map_err(|e| Error::os(&e, None))?;
            let tunnels: TunnelTable = Arc::new(Mutex::new(HashMap::new()));
            let tunnels_cleanup = tunnels.clone();
            let loop_res: Result<()> = (|| {
                loop {
                    let raw = ws.receive()?;
                    let mut message: Value = serde_json::from_slice(raw.as_bytes())?;
                    match message["type"].as_str() {
                        Some("request") => {
                            let (s, ws) = (self.clone(), ws.clone());
                            self.pool.submit(Box::new(move || {
                                let id = message.get_mut("id").map(Value::take).unwrap_or_default();
                                let request = serde_json::from_value::<RequestMessage>(message).map_err(Error::from).and_then(RequestMessage::request);
                                let _ = s.answer(ws.as_ref(), id, request);
                            }))?;
                        }
                        Some("tunnel_open") => {
                            let Ok(req) = serde_json::from_value::<TunnelOpen>(message) else { continue };
                            if tunnels.lock().unwrap().len() >= max_ingress_tunnels() {
                                #[derive(Serialize)]
                                struct Refused<'a> {
                                    #[serde(rename = "type")]
                                    kind: &'static str,
                                    id: &'a str,
                                    ok: bool,
                                    status: u16,
                                    error: &'static str,
                                }
                                if let Ok(text) = serde_json::to_string(&Refused { kind: "tunnel_opened", id: &req.id, ok: false, status: 503, error: "node tunnel limit reached" }) {
                                    let _ = ws.send(&Message::Text(text));
                                }
                                continue;
                            }
                            let (s, ws, tunnels) = (self.clone(), ws.clone(), tunnels.clone());
                            // Run ingress tunnels on dedicated threads, never self.pool, so long-lived
                            // SSE/WS connections cannot starve control-plane RPC workers.
                            let _ = thread::Builder::new()
                                .name("node-tunnel".into())
                                .spawn(move || s.serve_tunnel(ws, tunnels, req));
                        }
                        Some("tunnel_data") => {
                            if let Ok(frame) = serde_json::from_value::<TunnelDataFrame>(message) {
                                if let Ok(bytes) = unb64(&frame.data) {
                                    let tx = tunnels.lock().unwrap().get(&frame.id).cloned();
                                    if let Some(tx) = tx {
                                        // Never block the shared WS receive loop on a slow tunnel consumer;
                                        // drop only the stalled tunnel if its bounded buffer overflows.
                                        if tx.try_send(bytes).is_err() {
                                            tunnels.lock().unwrap().remove(&frame.id);
                                            #[derive(Serialize)]
                                            struct Close<'a> {
                                                #[serde(rename = "type")]
                                                kind: &'static str,
                                                id: &'a str,
                                            }
                                            if let Ok(text) = serde_json::to_string(&Close { kind: "tunnel_close", id: &frame.id }) {
                                                let _ = ws.send(&Message::Text(text));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some("tunnel_close") => {
                            if let Ok(frame) = serde_json::from_value::<TunnelCloseFrame>(message) {
                                tunnels.lock().unwrap().remove(&frame.id);
                            }
                        }
                        _ => {}
                    }
                }
            })();
            tunnels_cleanup.lock().unwrap().clear();
            loop_res
        })();
        ws.close();
        result
    }
    /// A heartbeat now, on the connection that is up.
    pub fn heartbeat_now(&self) -> Result<()> {
        let ws = self.ws.lock().unwrap().clone().ok_or_else(|| Error::unavailable("the node link is not connected"))?;
        self.send_heartbeat(&ws)
    }
    pub fn send_heartbeat(&self, ws: &WebSocket) -> Result<()> {
        let mut beat = Map::from_iter([("type".into(), Value::from("heartbeat"))]);
        beat.extend(self.node.heartbeat()?);
        ws.send(&Message::Text(serde_json::to_string(&beat)?))
    }
    /// Heartbeats every `heartbeat_s` until the connection closes or the dialer stops.
    pub fn beat(&self, ws: &WebSocket) {
        while !ws.closed() && !self.stop.wait(self.heartbeat_s) {
            if let Err(e) = ws.ping().and_then(|_| self.send_heartbeat(ws)) {
                if is_closed(&e) {
                    return;
                }
                *self.last_error.lock().unwrap() = Some(format!("heartbeat: {e}"));
            }
        }
    }
    /// Answer one request message (a closed connection drops the answer).
    fn answer(&self, ws: &WebSocket, id: Value, parsed: Result<Request>) -> Result<()> {
        let result = parsed.and_then(|r| self.node.dispatch(&r));
        let mut answer = result.unwrap_or_else(|e| error_response(500, "internal", &format!("node link dispatch failed: {e}")));
        if answer.body.len() > MAX_BODY {
            let message = format!(
                "the answer is {} bytes; the node link carries at most {MAX_BODY}: bulk data moves by object-store URL",
                answer.body.len()
            );
            answer = error_response(413, BULK_CODE, &message);
        }
        let headers: std::collections::BTreeMap<String, String> = answer.headers.into_iter().collect();
        #[derive(Serialize)]
        struct ResponseFrame<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            id: &'a Value,
            status: u16,
            headers: std::collections::BTreeMap<String, String>,
            body: String,
        }
        let message = serde_json::to_string(&ResponseFrame {
            kind: "response",
            id: &id,
            status: answer.status,
            headers,
            body: b64(&answer.body),
        })?;
        match ws.send(&Message::Text(message)) {
            Err(e) if is_closed(&e) => Ok(()),
            r => r,
        }
    }

    fn serve_tunnel(&self, ws: Arc<WebSocket>, tunnels: TunnelTable, req: TunnelOpen) {
        let id = req.id.clone();
        let stream = match self.node.open_tunnel(&req) {
            Ok(s) => s,
            Err(refusal) => {
                let frame = TunnelOpenedFrame {
                    kind: "tunnel_opened",
                    id: &id,
                    ok: false,
                    status: Some(refusal.status),
                    error: Some(&refusal.error),
                };
                if let Ok(text) = serde_json::to_string(&frame) {
                    let _ = ws.send(&Message::Text(text));
                }
                return;
            }
        };
        let _ = stream.set_nodelay(true);
        let Ok(mut reader) = stream.try_clone() else {
            let frame = TunnelOpenedFrame {
                kind: "tunnel_opened",
                id: &id,
                ok: false,
                status: Some(502),
                error: Some("could not clone tunnel socket"),
            };
            if let Ok(text) = serde_json::to_string(&frame) {
                let _ = ws.send(&Message::Text(text));
            }
            return;
        };
        let mut writer = stream;
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(tunnel_channel_depth());
        tunnels.lock().unwrap().insert(id.clone(), tx);

        let opened = TunnelOpenedFrame {
            kind: "tunnel_opened",
            id: &id,
            ok: true,
            status: None,
            error: None,
        };
        if let Ok(text) = serde_json::to_string(&opened) {
            if ws.send(&Message::Text(text)).is_err() {
                tunnels.lock().unwrap().remove(&id);
                return;
            }
        }

        // Writer thread: drains CP -> guest bytes from the channel until tunnel closes.
        let writer_handle = thread::Builder::new()
            .name("node-tunnel-w".into())
            .spawn(move || {
                while let Ok(chunk) = rx.recv() {
                    if writer.write_all(&chunk).is_err() {
                        break;
                    }
                }
                let _ = writer.shutdown(std::net::Shutdown::Both);
            })
            .ok();

        // Reader loop on this worker thread: pumps guest -> CP bytes back over node-link.
        let mut buf = vec![0u8; tunnel_chunk_bytes()];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let frame = TunnelDataOut {
                        kind: "tunnel_data",
                        id: &id,
                        data: b64(&buf[..n]),
                    };
                    let Ok(text) = serde_json::to_string(&frame) else { break };
                    if ws.send(&Message::Text(text)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        tunnels.lock().unwrap().remove(&id);
        let _ = reader.shutdown(std::net::Shutdown::Both);
        if let Ok(text) = serde_json::to_string(&TunnelCloseOut { kind: "tunnel_close", id: &id }) {
            let _ = ws.send(&Message::Text(text));
        }
        if let Some(h) = writer_handle {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_wakes_a_waiter_even_when_cleared_before_it_runs() {
        let event = Event::default();
        let guard = event.state.lock().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                event.set();
                event.clear();
            });
            assert!(event.wait_locked(guard, 1.));
        });
        assert!(!event.is_set());
    }

    #[test]
    fn a_saturated_worker_pool_keeps_pending_jobs() {
        use std::sync::mpsc;
        let pool = Pool::new(2);
        let (started, seen) = mpsc::channel();
        let mut release = Vec::new();
        for n in 0..2 {
            let (send, gate) = mpsc::channel();
            release.push(send);
            let started = started.clone();
            pool.submit(Box::new(move || {
                started.send(n).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
            }))
            .unwrap();
            assert_eq!(seen.recv_timeout(Duration::from_secs(3)).unwrap(), n);
        }
        for n in 2..4 {
            let started = started.clone();
            pool.submit(Box::new(move || started.send(n).unwrap())).unwrap();
        }
        assert!(matches!(seen.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release[0].send(()).unwrap();
        assert_eq!(seen.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
        assert_eq!(seen.recv_timeout(Duration::from_secs(3)).unwrap(), 3);
        release[1].send(()).unwrap();
    }

    #[test]
    fn greeting_extensions_duplicate_fields_and_errors_match_the_wire() {
        let challenge = Greeting::read(br#"{"type":"challenge","nonce":false,"extra":{},"nonce":"YQ=="}"#).unwrap();
        assert_eq!(challenge.nonce.as_deref(), Some("YQ=="));
        assert_eq!(Greeting::read(br#"["welcome",null,"hi"]"#).unwrap().kind, "welcome");
        assert_eq!(Greeting::read(br#"{"type":false}"#).unwrap_err().to_string(), "invalid type: boolean `false`, expected a string");
        for bytes in [br#"{"type":"welcome","ext":"\uDC00"}"#.as_slice(), b"{", b"{\"ext\":\"\xff\"}"] {
            let expected = serde_json::from_slice::<Value>(bytes).unwrap_err().to_string();
            assert_eq!(Greeting::read(bytes).unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn the_link_url_follows_the_control_plane_scheme() {
        assert_eq!(link_url("https://cp.example/").unwrap(), format!("wss://cp.example{CONNECT_PATH}"));
        assert_eq!(link_url("http://127.0.0.1:8080/base").unwrap(), format!("ws://127.0.0.1:8080/base{CONNECT_PATH}"));
        assert!(link_url("ftp://cp.example").is_err());
    }

    #[test]
    fn stalled_tunnel_channel_overflow_returns_full_without_blocking() {
        let tunnels: TunnelTable = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = mpsc::sync_channel::<Vec<u8>>(2);
        tunnels.lock().unwrap().insert("t1".into(), tx);
        let sender = tunnels.lock().unwrap().get("t1").cloned().unwrap();
        assert!(sender.try_send(vec![1]).is_ok());
        assert!(sender.try_send(vec![2]).is_ok());
        // Third send must fail immediately with Full instead of blocking the shared WS loop.
        assert!(matches!(sender.try_send(vec![3]), Err(mpsc::TrySendError::Full(_))));
        tunnels.lock().unwrap().remove("t1");
        assert!(tunnels.lock().unwrap().is_empty());
    }
}
