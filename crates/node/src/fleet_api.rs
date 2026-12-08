//! The `fleet.internal` service-account bridge: an in-cluster metadata/reflective API that
//! lets designated guest VMs send messages, read outbox/events, and inspect their own fleet
//! WITHOUT embedding any API key inside the VM.
//!
//! Authentication is strictly by the guest's unforgeable source IP (`10.<slot>.<group>.<host>`),
//! already anti-spoofed per tap by the fleet's nftables `guard` chain and admitted to this
//! listener only for VMs that declared `fleetApi` in the fleet spec.

use crate::host_sleep::FleetSpecDoc;
use kernel::http::{self, Limits, Request, Response};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

/// Identity and granted scopes resolved from a peer VM's IP address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub fleet_name: String,
    pub fleet_id: String,
    pub vm_id: String,
    pub scopes: Vec<String>,
}

impl Caller {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }
}

/// Abstract backend so unit tests can verify auth, scopes, routing, and SSE without a live node.
pub trait Backend: Send + Sync + 'static {
    fn resolve(&self, peer_ip: Ipv4Addr) -> Option<Caller>;
    fn dispatch(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: &[u8],
        content_type: &str,
        actor: &str,
    ) -> std::result::Result<(u16, Vec<(String, String)>, Vec<u8>), String>;
    fn inhibit(&self, caller: &Caller, ttl_s: u64, reason: &str) -> std::result::Result<Vec<u8>, (u16, String)>;
    fn clear_inhibit(&self, caller: &Caller) -> std::result::Result<(), (u16, String)>;
    fn sleep_vm(&self, caller: &Caller, vm_id: &str, force: bool) -> std::result::Result<Vec<u8>, (u16, String)>;
    fn wake_vms(&self, caller: &Caller, vm_ids: &[String]) -> std::result::Result<Vec<u8>, (u16, String)>;
    fn group_vms(&self, caller: &Caller, group: &str) -> std::result::Result<Vec<String>, (u16, String)>;
}

struct CachedCaller {
    caller: Caller,
    /// `<controlRoot>/fleet-control/<name>/fleet.json` and its `(ino, mtime)` when cached.
    /// Checking this on hit costs one `stat()` syscall and guarantees instant invalidation
    /// if a fleet stops/releases its IP and another fleet reuses it within `fleet_api_index_ttl_s`.
    record_path: PathBuf,
    record_stamp: Option<(u64, SystemTime)>,
}

struct IpIndex {
    entries: HashMap<Ipv4Addr, CachedCaller>,
    refreshed_at: Option<Instant>,
    last_miss_refresh: Option<Instant>,
}

impl Default for IpIndex {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            refreshed_at: None,
            last_miss_refresh: None,
        }
    }
}

fn file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.ino(), meta.modified().ok()?))
}

/// Live node backend backed by the node's state directory with a live IP -> Caller index.
pub struct NodeBackend {
    root: PathBuf,
    index: RwLock<IpIndex>,
    refresh: Mutex<()>,
}

impl NodeBackend {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            index: RwLock::new(IpIndex::default()),
            refresh: Mutex::new(()),
        }
    }

    fn open_fleet(
        &self,
        caller: &Caller,
    ) -> std::result::Result<(crate::api::Node, PathBuf, FleetSpecDoc), (u16, String)> {
        let node = crate::api::open(&self.root).map_err(|e| (500, e.message().to_owned()))?;
        let fleet = node
            .get(&caller.fleet_name)
            .map_err(|_| (404, "fleet not found".to_owned()))?;
        let work = node.c.workspace(&fleet.workspace);
        let doc: FleetSpecDoc = serde_json::from_value(fleet.spec.clone())
            .map_err(|_| (500, "invalid fleet spec".to_owned()))?;
        Ok((node, work, doc))
    }

    /// Rebuild the full IP -> Caller table by paginating through all non-stopped fleets
    /// (no 1,000-row truncation).
    fn scan_index(&self) -> Option<HashMap<Ipv4Addr, CachedCaller>> {
        let env = crate::env::NodeEnv::open(&self.root).ok()?;
        let node = crate::api::Node { c: crate::env::controller(env) };
        let mut map = HashMap::new();
        let mut after: i64 = 0;
        const PAGE: usize = 500;
        loop {
            let (rows, next_cursor) = node.page_rows(after, PAGE, true).ok()?;
            for row in rows {
                let Ok(fleet) = node.decode_row(row) else { continue };
                if fleet.phase == ::store::phases::Phase::Stopped {
                    continue;
                }
                let work = node.c.workspace(&fleet.workspace);
                let Ok(net) = network::record::read(&work) else { continue };
                if net.lease != network::record::Lease::Leased {
                    continue;
                }
                let Ok(doc) = serde_json::from_value::<FleetSpecDoc>(fleet.spec.clone()) else {
                    continue;
                };
                let record_path = kernel::fleet_record::home(&work)
                    .map(|h| h.join(kernel::fleet_record::NAME))
                    .unwrap_or_else(|_| work.join("fleet.json"));
                let stamp = file_stamp(&record_path);
                for vm in doc.spec.vms {
                    if vm.fleet_api.is_empty() {
                        continue;
                    }
                    if let Some(ip) = net.addresses.get(&vm.id).and_then(|a| a.ip) {
                        map.insert(
                            ip,
                            CachedCaller {
                                caller: Caller {
                                    fleet_name: fleet.name.clone(),
                                    fleet_id: fleet.uid.clone(),
                                    vm_id: vm.id,
                                    scopes: vm.fleet_api,
                                },
                                record_path: record_path.clone(),
                                record_stamp: stamp,
                            },
                        );
                    }
                }
            }
            match next_cursor.and_then(|c| c.parse::<i64>().ok()) {
                Some(next) if next > after => after = next,
                _ => break,
            }
        }
        Some(map)
    }
}

impl Backend for NodeBackend {
    fn resolve(&self, peer_ip: Ipv4Addr) -> Option<Caller> {
        let ttl = Duration::from_secs_f64(multiplet_config::get().api.fleet_api_index_ttl_s);
        let now = Instant::now();
        {
            let guard = self.index.read().unwrap();
            let fresh = guard.refreshed_at.is_some_and(|t| now.duration_since(t) < ttl);
            if fresh {
                if let Some(entry) = guard.entries.get(&peer_ip) {
                    if file_stamp(&entry.record_path) == entry.record_stamp {
                        return Some(entry.caller.clone());
                    }
                } else if guard
                    .last_miss_refresh
                    .is_some_and(|t| now.duration_since(t) < Duration::from_millis(250))
                {
                    return None;
                }
            }
        }
        let _refreshing = self.refresh.lock().unwrap();
        let now = Instant::now();
        {
            let guard = self.index.read().unwrap();
            let fresh = guard.refreshed_at.is_some_and(|t| now.duration_since(t) < ttl);
            if fresh {
                if let Some(entry) = guard.entries.get(&peer_ip) {
                    if file_stamp(&entry.record_path) == entry.record_stamp {
                        return Some(entry.caller.clone());
                    }
                } else if guard
                    .last_miss_refresh
                    .is_some_and(|t| now.duration_since(t) < Duration::from_millis(250))
                {
                    return None;
                }
            }
        }
        // Scan SQLite + workspace files OUTSIDE `self.index.write()` so concurrent cache hits never stall.
        let entries = self.scan_index()?;
        let found = entries.get(&peer_ip).map(|e| e.caller.clone());
        let refreshed = Instant::now();
        let mut guard = self.index.write().unwrap();
        guard.entries = entries;
        guard.refreshed_at = Some(refreshed);
        if found.is_none() {
            guard.last_miss_refresh = Some(refreshed);
        }
        found
    }

    fn dispatch(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: &[u8],
        content_type: &str,
        actor: &str,
    ) -> std::result::Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
        crate::api::handle_encoded(&self.root, method, path, query, body, content_type, "", actor)
            .map(|(status, headers, bytes)| (status, headers.into_iter().collect(), bytes))
            .map_err(|e| e.message().to_owned())
    }

    fn inhibit(&self, caller: &Caller, ttl_s: u64, reason: &str) -> std::result::Result<Vec<u8>, (u16, String)> {
        let (node, work, _doc) = self.open_fleet(caller)?;
        let sock = crate::host_sleep::host_socket_from_node(&node)
            .ok_or_else(|| (503, "host service socket not configured".to_owned()))?;
        let cfg = multiplet_config::get();
        let max_ttl = cfg.sleep.inhibit_max_ttl_s.max(1);
        crate::host_sleep::request_inhibit(&sock, &work, &caller.vm_id, ttl_s.clamp(1, max_ttl), reason, cfg.sleep.rpc_timeout_s)
            .map_err(|e| (500, e.to_string()))
    }

    fn clear_inhibit(&self, caller: &Caller) -> std::result::Result<(), (u16, String)> {
        let (node, work, _doc) = self.open_fleet(caller)?;
        let sock = crate::host_sleep::host_socket_from_node(&node)
            .ok_or_else(|| (503, "host service socket not configured".to_owned()))?;
        let timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
        crate::host_sleep::request_inhibit(&sock, &work, &caller.vm_id, 0, "", timeout_s)
            .map(|_| ())
            .map_err(|e| (500, e.to_string()))
    }

    fn sleep_vm(&self, caller: &Caller, vm_id: &str, force: bool) -> std::result::Result<Vec<u8>, (u16, String)> {
        let (node, work, doc) = self.open_fleet(caller)?;
        if !doc.spec.vms.iter().any(|v| v.id == vm_id) {
            return Err((404, format!("unknown VM {vm_id}")));
        }
        let sock = crate::host_sleep::host_socket_from_node(&node)
            .ok_or_else(|| (503, "host service socket not configured".to_owned()))?;
        let timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
        crate::host_sleep::request_sleep(&sock, &work, &caller.fleet_id, Some(vm_id), force, timeout_s)
            .map_err(|e| (409, e.to_string()))
    }

    fn wake_vms(&self, caller: &Caller, vm_ids: &[String]) -> std::result::Result<Vec<u8>, (u16, String)> {
        let (node, work, doc) = self.open_fleet(caller)?;
        for id in vm_ids {
            if !doc.spec.vms.iter().any(|v| v.id == *id) {
                return Err((404, format!("unknown VM {id}")));
            }
        }
        let sock = crate::host_sleep::host_socket_from_node(&node)
            .ok_or_else(|| (503, "host service socket not configured".to_owned()))?;
        let timeout_s = multiplet_config::get().sleep.rpc_timeout_s;
        crate::host_sleep::request_wake_many(&sock, &work, &caller.fleet_id, None, vm_ids, timeout_s)
            .map_err(|e| {
                let status = if e.kind() == kernel::Kind::Capacity { 503 } else { 500 };
                (status, e.to_string())
            })
    }

    fn group_vms(&self, caller: &Caller, group: &str) -> std::result::Result<Vec<String>, (u16, String)> {
        let (_node, _work, doc) = self.open_fleet(caller)?;
        let matches_group = |id: &str| {
            id == group
                || id
                    .strip_prefix(group)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        };
        let mut out = Vec::new();
        for vm in &doc.spec.vms {
            if matches_group(&vm.id) {
                out.push(vm.id.clone());
            }
        }
        for agent in &doc.spec.agents {
            if matches_group(&agent.id) {
                if let Some(vm) = &agent.vm {
                    if !out.contains(vm) {
                        out.push(vm.clone());
                    }
                }
            }
        }
        if out.is_empty() {
            return Err((404, format!("unknown VM or agent group {group}")));
        }
        Ok(out)
    }
}

#[derive(Serialize)]
struct ApiErr<'a> {
    error: ApiErrInner<'a>,
}

#[derive(Serialize)]
struct ApiErrInner<'a> {
    code: &'a str,
    message: &'a str,
}

fn json_err(status: u16, code: &str, message: &str) -> Response {
    Response::json(status, &ApiErr { error: ApiErrInner { code, message } })
}

#[derive(Deserialize)]
struct MessageInput {
    text: String,
    #[serde(default)]
    targets: Option<Vec<String>>,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Serialize)]
struct OperationBody<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<&'a str>,
    args: MessageArgs<'a>,
}

#[derive(Serialize)]
struct MessageArgs<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    targets: Option<&'a [String]>,
}

#[derive(Serialize)]
struct SelfInfo<'a> {
    fleet_id: &'a str,
    fleet_name: &'a str,
    vm_id: &'a str,
    scopes: &'a [String],
}

#[derive(Default, Deserialize)]
struct InhibitInput {
    #[serde(default = "default_inhibit_ttl")]
    ttl_s: u64,
    #[serde(default)]
    reason: String,
}

fn default_inhibit_ttl() -> u64 {
    300
}

#[derive(Default, Deserialize)]
struct SleepInput {
    #[serde(default)]
    force: bool,
}

#[derive(Default, Deserialize)]
struct StopInput {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Serialize)]
struct StopOpBody<'a> {
    op: &'static str,
    request_id: &'a str,
    args: StopOpArgs<'a>,
}

#[derive(Serialize)]
struct StopOpArgs<'a> {
    reason: &'a str,
}

fn gen_uuid4() -> std::result::Result<String, Response> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b)
        .map_err(|_| json_err(500, "internal", "OS entropy unavailable for request_id"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

fn lifecycle_reply(res: std::result::Result<Vec<u8>, (u16, String)>) -> Response {
    match res {
        Ok(bytes) => Response::bytes(200, "application/json", bytes),
        Err((status, msg)) => {
            let code = match status {
                404 => "not_found",
                409 => "conflict",
                503 => "capacity",
                _ => "internal",
            };
            json_err(status, code, &msg)
        }
    }
}

fn forward_reply(reply: std::result::Result<(u16, Vec<(String, String)>, Vec<u8>), String>) -> Response {
    match reply {
        Ok((status, headers, body)) => {
            let mut resp = Response::bytes(status, "application/json", body);
            for (k, v) in headers {
                if !k.eq_ignore_ascii_case("content-type") {
                    resp = resp.header(&k, &v);
                }
            }
            resp
        }
        Err(msg) => json_err(500, "internal", &msg),
    }
}

#[derive(Deserialize)]
struct SeqOnly {
    #[serde(default)]
    seq: Option<u64>,
}

#[derive(Deserialize)]
struct OutboxPage {
    #[serde(default)]
    items: Vec<Box<serde_json::value::RawValue>>,
    #[serde(default)]
    next_after: Option<u64>,
}

/// Parse an `{"items":[...],"next_after":N}` page preserving each item's raw JSON verbatim.
pub(crate) fn parse_paged_items(bytes: &[u8]) -> Option<(Vec<(Option<u64>, String)>, Option<u64>)> {
    let page: OutboxPage = serde_json::from_slice(bytes).ok()?;
    let items = page
        .items
        .into_iter()
        .map(|raw| {
            let text = raw.get().to_owned();
            let seq = serde_json::from_str::<SeqOnly>(&text).ok().and_then(|s| s.seq);
            (seq, text)
        })
        .collect();
    Some((items, page.next_after))
}

struct SseReader {
    backend: Arc<dyn Backend>,
    caller: Caller,
    after: u64,
    agent: Option<String>,
    kind: Option<String>,
    reply_to: Option<String>,
    wait_s: u64,
    remaining_polls: u64,
    buf: Vec<u8>,
    pos: usize,
    sent_snapshot: bool,
    done: bool,
}

impl SseReader {
    fn refill(&mut self) {
        self.buf.clear();
        self.pos = 0;
        let actor = format!("fleet.internal:{}", self.caller.vm_id);
        if !self.sent_snapshot {
            self.sent_snapshot = true;
            let info = SelfInfo {
                fleet_id: &self.caller.fleet_id,
                fleet_name: &self.caller.fleet_name,
                vm_id: &self.caller.vm_id,
                scopes: &self.caller.scopes,
            };
            if let Ok(text) = serde_json::to_string(&info) {
                self.buf.extend_from_slice(format!("event: snapshot\ndata: {text}\n\n").as_bytes());
                return;
            }
        }
        if self.remaining_polls == 0 {
            self.done = true;
            return;
        }
        self.remaining_polls -= 1;
        if self.wait_s == 0 && self.sent_snapshot && self.remaining_polls > 0 {
            std::thread::sleep(Duration::from_millis(100));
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
        let path = format!("/node/v1/fleets/{}/outbox", self.caller.fleet_name);
        match self.backend.dispatch("GET", &path, &qs, b"", "", &actor) {
            Ok((200, _, bytes)) => {
                if let Ok(page) = serde_json::from_slice::<OutboxPage>(&bytes) {
                    if !page.items.is_empty() {
                        for item in &page.items {
                            let raw = item.get();
                            if let Ok(s) = serde_json::from_str::<SeqOnly>(raw) {
                                if let Some(seq) = s.seq {
                                    if seq > self.after {
                                        self.after = seq;
                                    }
                                    self.buf.extend_from_slice(format!("id: {seq}\n").as_bytes());
                                }
                            }
                            self.buf.extend_from_slice(format!("event: outbox\ndata: {raw}\n\n").as_bytes());
                        }
                        if let Some(next) = page.next_after {
                            if next > self.after {
                                self.after = next;
                            }
                        }
                        return;
                    }
                    self.buf.extend_from_slice(b": ping\n\n");
                    return;
                }
                self.done = true;
            }
            _ => {
                self.done = true;
            }
        }
    }
}

impl Read for SseReader {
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

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

pub fn handle(backend: &Arc<dyn Backend>, mut req: Request) -> Response {
    let IpAddr::V4(peer_ip) = req.peer.ip() else {
        return json_err(403, "forbidden", "fleet.internal requires an authorized VM IPv4 address");
    };
    let Some(caller) = backend.resolve(peer_ip) else {
        return json_err(403, "forbidden", "this VM is not authorized to call fleet.internal");
    };
    let actor = format!("fleet.internal:{}", caller.vm_id);
    let path = req.path().to_owned();
    let query = req.query().to_owned();
    match (req.method.as_str(), path.as_str()) {
        ("GET", "/self") => Response::json(
            200,
            &SelfInfo {
                fleet_id: &caller.fleet_id,
                fleet_name: &caller.fleet_name,
                vm_id: &caller.vm_id,
                scopes: &caller.scopes,
            },
        ),
        ("GET", "/fleet") => {
            if !caller.has_scope("status") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'status'");
            }
            let target = format!("/node/v1/fleets/{}", caller.fleet_name);
            forward_reply(backend.dispatch("GET", &target, "", b"", "", &actor))
        }
        ("GET", "/outbox") => {
            if !caller.has_scope("events") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'events'");
            }
            let target = format!("/node/v1/fleets/{}/outbox", caller.fleet_name);
            forward_reply(backend.dispatch("GET", &target, &query, b"", "", &actor))
        }
        ("GET", "/events") => {
            if !caller.has_scope("events") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'events'");
            }
            let after = query_param(&query, "after")
                .or_else(|| req.header("last-event-id"))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let max_wait = multiplet_config::get().api.fleet_api_sse_poll_max_s;
            let wait_s = query_param(&query, "wait_s")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(15)
                .min(max_wait);
            let remaining_polls = query_param(&query, "max_polls")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(180)
                .clamp(1, 1000);
            let reader = SseReader {
                backend: backend.clone(),
                caller,
                after,
                agent: query_param(&query, "agent").map(str::to_owned),
                kind: query_param(&query, "kind").map(str::to_owned),
                reply_to: query_param(&query, "reply_to").map(str::to_owned),
                wait_s,
                remaining_polls,
                buf: Vec::new(),
                pos: 0,
                sent_snapshot: false,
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
        ("POST", "/messages") => {
            if !caller.has_scope("messages") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'messages'");
            }
            let body = match req.body(1024 * 1024, Duration::from_secs(10)) {
                Ok(b) => b,
                Err(_) => return json_err(400, "bad_request", "invalid or oversized request body"),
            };
            let input: MessageInput = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return json_err(400, "bad_request", &format!("invalid JSON body: {e}")),
            };
            if input.text.trim().is_empty() {
                return json_err(400, "bad_request", "text must be nonempty");
            }
            let rid = match input.request_id {
                Some(r) => r,
                None => match gen_uuid4() {
                    Ok(r) => r,
                    Err(resp) => return resp,
                },
            };
            let op = OperationBody {
                op: "message",
                request_id: Some(&rid),
                args: MessageArgs {
                    text: &input.text,
                    targets: input.targets.as_deref(),
                },
            };
            let encoded = serde_json::to_vec(&op).unwrap_or_default();
            let target = format!("/node/v1/fleets/{}/operations", caller.fleet_name);
            forward_reply(backend.dispatch("POST", &target, "", &encoded, "application/json", &actor))
        }
        ("POST", "/self/inhibit") => {
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            let body = match req.body(64 * 1024, Duration::from_secs(10)) {
                Ok(b) => b,
                Err(_) => return json_err(400, "bad_request", "invalid or oversized request body"),
            };
            let input: InhibitInput = if body.is_empty() {
                InhibitInput { ttl_s: default_inhibit_ttl(), reason: String::new() }
            } else {
                match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => return json_err(400, "bad_request", &format!("invalid JSON body: {e}")),
                }
            };
            lifecycle_reply(backend.inhibit(&caller, input.ttl_s, &input.reason))
        }
        ("DELETE", "/self/inhibit") => {
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            match backend.clear_inhibit(&caller) {
                Ok(()) => Response::bytes(200, "application/json", br#"{"ok":true}"#.to_vec()),
                Err((st, msg)) => json_err(st, "internal", &msg),
            }
        }
        ("POST", "/self/sleep") => {
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            let body = match req.body(64 * 1024, Duration::from_secs(10)) {
                Ok(b) => b,
                Err(_) => return json_err(400, "bad_request", "invalid or oversized request body"),
            };
            let input: SleepInput = if body.is_empty() {
                SleepInput::default()
            } else {
                match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => return json_err(400, "bad_request", &format!("invalid JSON body: {e}")),
                }
            };
            // Sleeping the calling VM synchronously would fail Signal 7a (the caller's own
            // HTTP TCP connection to fleet.internal is still ESTABLISHED!) and cut off the HTTP
            // reply mid-flight. Deduplicate per VM and bound global concurrent self-sleep threads
            // so a guest cannot spawn unbounded OS threads, return 202 immediately, and invoke
            // sleep asynchronously once the caller's socket closes cleanly.
            static SELF_SLEEP_INFLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(String, String)>>> =
                std::sync::LazyLock::new(Default::default);
            let max_self_sleep = multiplet_config::get().sleep.self_sleep_max_threads as usize;
            let key = (caller.fleet_id.clone(), caller.vm_id.clone());
            let should_spawn = {
                let mut set = SELF_SLEEP_INFLIGHT.lock().unwrap();
                if set.contains(&key) {
                    false
                } else if set.len() >= max_self_sleep {
                    return json_err(429, "rate_limited", "too many concurrent self-sleep requests");
                } else {
                    set.insert(key.clone());
                    true
                }
            };
            let vm_id = caller.vm_id.clone();
            if should_spawn {
                let backend = Arc::clone(backend);
                let caller_owned = caller.clone();
                let force = input.force;
                let spawned = std::thread::Builder::new().name("self-sleep".into()).spawn(move || {
                    struct Cleanup((String, String));
                    impl Drop for Cleanup {
                        fn drop(&mut self) {
                            SELF_SLEEP_INFLIGHT.lock().unwrap().remove(&self.0);
                        }
                    }
                    let _cleanup = Cleanup(key);
                    #[derive(Deserialize)]
                    struct SleepReply {
                        #[serde(default)]
                        slept: Vec<String>,
                    }
                    for attempt in 0..8 {
                        std::thread::sleep(Duration::from_millis(if attempt == 0 { 300 } else { 400 }));
                        match backend.sleep_vm(&caller_owned, &caller_owned.vm_id, force) {
                            Ok(bytes) => {
                                let slept = serde_json::from_slice::<SleepReply>(&bytes)
                                    .map(|r| !r.slept.is_empty())
                                    .unwrap_or(false);
                                if slept {
                                    break;
                                }
                                let text = String::from_utf8_lossy(&bytes);
                                if !text.contains("active_tcp_connections") && !text.contains("active_vm_exec") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
                if spawned.is_err() {
                    SELF_SLEEP_INFLIGHT.lock().unwrap().remove(&(caller.fleet_id.clone(), caller.vm_id.clone()));
                    return json_err(503, "unavailable", "could not schedule self-sleep");
                }
            }
            #[derive(Serialize)]
            struct QueuedSleepReply<'a> {
                ok: bool,
                queued: bool,
                vm: &'a str,
            }
            let payload = serde_json::to_vec(&QueuedSleepReply {
                ok: true,
                queued: true,
                vm: &vm_id,
            })
            .unwrap_or_default();
            Response::bytes(202, "application/json", payload)
        }
        ("POST", "/fleet/stop") => {
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            let body = match req.body(64 * 1024, Duration::from_secs(10)) {
                Ok(b) => b,
                Err(_) => return json_err(400, "bad_request", "invalid or oversized request body"),
            };
            let input: StopInput = if body.is_empty() {
                StopInput::default()
            } else {
                match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => return json_err(400, "bad_request", &format!("invalid JSON body: {e}")),
                }
            };
            let rid = match input.request_id {
                Some(r) => r,
                None => match gen_uuid4() {
                    Ok(r) => r,
                    Err(resp) => return resp,
                },
            };
            // Always pin guest-initiated stops to "requested" so a VM cannot forge
            // privileged stop reasons like "operator" or "credits".
            let _ = &input.reason;
            let op = StopOpBody {
                op: "stop",
                request_id: &rid,
                args: StopOpArgs { reason: "requested" },
            };
            let encoded = serde_json::to_vec(&op).unwrap_or_default();
            let target = format!("/node/v1/fleets/{}/operations", caller.fleet_name);
            forward_reply(backend.dispatch("POST", &target, "", &encoded, "application/json", &actor))
        }
        ("POST", p)
            if p.strip_prefix("/vms/")
                .and_then(|s| s.strip_suffix("/sleep"))
                .is_some() =>
        {
            let Some(vm_id) = p.strip_prefix("/vms/").and_then(|s| s.strip_suffix("/sleep")) else {
                return json_err(404, "not_found", "unknown fleet.internal route");
            };
            if vm_id.is_empty() || vm_id.contains('/') {
                return json_err(404, "not_found", "unknown fleet.internal route");
            }
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            let body = match req.body(64 * 1024, Duration::from_secs(10)) {
                Ok(b) => b,
                Err(_) => return json_err(400, "bad_request", "invalid or oversized request body"),
            };
            let input: SleepInput = if body.is_empty() {
                SleepInput::default()
            } else {
                match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => return json_err(400, "bad_request", &format!("invalid JSON body: {e}")),
                }
            };
            lifecycle_reply(backend.sleep_vm(&caller, vm_id, input.force))
        }
        ("POST", p)
            if p.strip_prefix("/vms/")
                .and_then(|s| s.strip_suffix("/wake"))
                .is_some() =>
        {
            let Some(vm_id) = p.strip_prefix("/vms/").and_then(|s| s.strip_suffix("/wake")) else {
                return json_err(404, "not_found", "unknown fleet.internal route");
            };
            if vm_id.is_empty() || vm_id.contains('/') {
                return json_err(404, "not_found", "unknown fleet.internal route");
            }
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            lifecycle_reply(backend.wake_vms(&caller, &[vm_id.to_owned()]))
        }
        ("POST", p)
            if p.strip_prefix("/groups/")
                .and_then(|s| s.strip_suffix("/wake"))
                .is_some() =>
        {
            let Some(group) = p.strip_prefix("/groups/").and_then(|s| s.strip_suffix("/wake")) else {
                return json_err(404, "not_found", "unknown fleet.internal route");
            };
            if group.is_empty() || group.contains('/') {
                return json_err(404, "not_found", "unknown fleet.internal route");
            }
            if !caller.has_scope("lifecycle") {
                return json_err(403, "forbidden", "VM lacks fleetApi scope 'lifecycle'");
            }
            match backend.group_vms(&caller, group) {
                Ok(vms) => lifecycle_reply(backend.wake_vms(&caller, &vms)),
                Err((st, msg)) => lifecycle_reply(Err((st, msg))),
            }
        }
        _ => json_err(404, "not_found", "unknown fleet.internal route"),
    }
}

/// Start the `fleet.internal` HTTP/SSE server bound to `addr` (e.g. `0.0.0.0:8119`).
pub fn start_with(backend: Arc<dyn Backend>, addr: SocketAddr) -> io::Result<http::Server> {
    let listener = TcpListener::bind(addr)?;
    let limits = Limits {
        head: Duration::from_secs(10),
        stall: Duration::from_secs(60),
        connections: multiplet_config::get().api.fleet_api_max_connections as usize,
    };
    http::serve(listener, limits, move |req| handle(&backend, req))
}

/// Start the live `fleet.internal` listener for `root` on `0.0.0.0:FLEET_API_PORT`.
pub fn start(root: &Path) -> io::Result<http::Server> {
    let addr = SocketAddr::from(([0, 0, 0, 0], network::network::FLEET_API_PORT));
    start_with(Arc::new(NodeBackend::new(root.to_path_buf())), addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    use std::sync::Mutex;

    struct FakeBackend {
        callers: HashMap<Ipv4Addr, Caller>,
        calls: Mutex<Vec<(String, String, String, String, String)>>,
        lifecycle_calls: Mutex<Vec<String>>,
    }

    impl FakeBackend {
        fn new(callers: HashMap<Ipv4Addr, Caller>) -> Self {
            Self {
                callers,
                calls: Mutex::new(Vec::new()),
                lifecycle_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl Backend for FakeBackend {
        fn resolve(&self, peer_ip: Ipv4Addr) -> Option<Caller> {
            self.callers.get(&peer_ip).cloned()
        }
        fn dispatch(
            &self,
            method: &str,
            path: &str,
            query: &str,
            body: &[u8],
            _ct: &str,
            actor: &str,
        ) -> std::result::Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
            self.calls.lock().unwrap().push((
                method.into(),
                path.into(),
                query.into(),
                String::from_utf8_lossy(body).into_owned(),
                actor.into(),
            ));
            if path.ends_with("/outbox") {
                return Ok((
                    200,
                    vec![],
                    br#"{"items":[{"seq":1,"agent":"worker-0000","kind":"result","text":"hello"}],"next_after":1}"#.to_vec(),
                ));
            }
            if path.ends_with("/operations") {
                return Ok((200, vec![], br#"{"request_id":"req-1","delivered":1}"#.to_vec()));
            }
            Ok((200, vec![], br#"{"fleet_id":"f-1","state":"running","phase":"running"}"#.to_vec()))
        }
        fn inhibit(&self, caller: &Caller, ttl_s: u64, reason: &str) -> std::result::Result<Vec<u8>, (u16, String)> {
            self.lifecycle_calls
                .lock()
                .unwrap()
                .push(format!("inhibit:{}:{ttl_s}:{reason}", caller.vm_id));
            Ok(br#"{"expires_at":9999999999.0,"reason":"busy"}"#.to_vec())
        }
        fn clear_inhibit(&self, caller: &Caller) -> std::result::Result<(), (u16, String)> {
            self.lifecycle_calls
                .lock()
                .unwrap()
                .push(format!("clear_inhibit:{}", caller.vm_id));
            Ok(())
        }
        fn sleep_vm(&self, _caller: &Caller, vm_id: &str, force: bool) -> std::result::Result<Vec<u8>, (u16, String)> {
            self.lifecycle_calls
                .lock()
                .unwrap()
                .push(format!("sleep:{vm_id}:{force}"));
            Ok(format!(r#"{{"ok":true,"slept":["{vm_id}"]}}"#).into_bytes())
        }
        fn wake_vms(&self, _caller: &Caller, vm_ids: &[String]) -> std::result::Result<Vec<u8>, (u16, String)> {
            self.lifecycle_calls
                .lock()
                .unwrap()
                .push(format!("wake:{}", vm_ids.join(",")));
            Ok(br#"{"ok":true,"woke":["worker-0"],"elapsed_ms":42}"#.to_vec())
        }
        fn group_vms(&self, _caller: &Caller, group: &str) -> std::result::Result<Vec<String>, (u16, String)> {
            if group == "workers" {
                Ok(vec!["worker-0".into(), "worker-1".into()])
            } else {
                Err((404, format!("unknown VM or agent group {group}")))
            }
        }
    }

    fn http_call(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: fleet.internal\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(s);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).unwrap();
        let status: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        (status, rest)
    }

    #[test]
    fn unauthorized_peer_ip_is_rejected_with_403() {
        let backend = Arc::new(FakeBackend::new(HashMap::new()));
        let srv = start_with(backend, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let (status, body) = http_call(srv.address, "GET", "/fleet", "");
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("not authorized"), "{body}");
    }

    #[test]
    fn authorized_vm_scopes_enforced_and_sse_streams() {
        let mut callers = HashMap::new();
        callers.insert(
            Ipv4Addr::LOCALHOST,
            Caller {
                fleet_name: "demo".into(),
                fleet_id: "01900000-0000-7000-8000-000000000001".into(),
                vm_id: "app".into(),
                scopes: vec!["events".into(), "status".into()],
            },
        );
        let backend = Arc::new(FakeBackend::new(callers));
        let srv = start_with(backend.clone(), SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();

        // status scope allowed
        let (st, body) = http_call(srv.address, "GET", "/fleet", "");
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("\"phase\":\"running\""), "{body}");

        // messages scope denied because VM only has [events, status]
        let (st, body) = http_call(srv.address, "POST", "/messages", r#"{"text":"hi"}"#);
        assert_eq!(st, 403, "{body}");
        assert!(body.contains("messages"), "{body}");

        // lifecycle scope denied too
        let (st, body) = http_call(srv.address, "POST", "/self/inhibit", r#"{"ttl_s":60}"#);
        assert_eq!(st, 403, "{body}");
        assert!(body.contains("lifecycle"), "{body}");

        // events SSE allowed and emits snapshot + outbox entry
        let (st, body) = http_call(srv.address, "GET", "/events?wait_s=0&max_polls=1", "");
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("event: snapshot"), "{body}");
        assert!(body.contains("event: outbox"), "{body}");
        assert!(body.contains("\"hello\""), "{body}");
    }

    #[test]
    fn authorized_vm_can_post_messages_with_actor_identity() {
        let mut callers = HashMap::new();
        callers.insert(
            Ipv4Addr::LOCALHOST,
            Caller {
                fleet_name: "demo".into(),
                fleet_id: "01900000-0000-7000-8000-000000000001".into(),
                vm_id: "gateway-vm".into(),
                scopes: vec!["messages".into()],
            },
        );
        let backend = Arc::new(FakeBackend::new(callers));
        let srv = start_with(backend.clone(), SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let (st, body) = http_call(
            srv.address,
            "POST",
            "/messages",
            r#"{"text":"build variant B","targets":["worker-0000"]}"#,
        );
        assert_eq!(st, 200, "{body}");
        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "POST");
        assert_eq!(calls[0].1, "/node/v1/fleets/demo/operations");
        assert_eq!(calls[0].4, "fleet.internal:gateway-vm");
        assert!(calls[0].3.contains("build variant B"));
    }

    #[test]
    fn lifecycle_scope_allows_inhibit_sleep_wake_group_and_fleet_stop() {
        let mut callers = HashMap::new();
        callers.insert(
            Ipv4Addr::LOCALHOST,
            Caller {
                fleet_name: "demo".into(),
                fleet_id: "01900000-0000-7000-8000-000000000001".into(),
                vm_id: "sentinel".into(),
                scopes: vec!["lifecycle".into()],
            },
        );
        let backend = Arc::new(FakeBackend::new(callers));
        let srv = start_with(backend.clone(), SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();

        let (st, body) = http_call(srv.address, "POST", "/self/inhibit", r#"{"ttl_s":120,"reason":"cron"}"#);
        assert_eq!(st, 200, "{body}");
        let (st, body) = http_call(srv.address, "DELETE", "/self/inhibit", "");
        assert_eq!(st, 200, "{body}");
        let (st, body) = http_call(srv.address, "POST", "/self/sleep", r#"{"force":false}"#);
        assert_eq!(st, 202, "{body}");
        assert!(body.contains("\"queued\":true"), "{body}");
        let (st, body) = http_call(srv.address, "POST", "/vms/worker-0/sleep", r#"{"force":true}"#);
        assert_eq!(st, 200, "{body}");
        let (st, body) = http_call(srv.address, "POST", "/vms/worker-0/wake", "");
        assert_eq!(st, 200, "{body}");
        let (st, body) = http_call(srv.address, "POST", "/groups/workers/wake", "");
        assert_eq!(st, 200, "{body}");
        let (st, body) = http_call(srv.address, "POST", "/fleet/stop", r#"{"reason":"operator"}"#);
        assert_eq!(st, 200, "{body}");

        // Wait for the async /self/sleep thread (300ms settle delay) to record its backend call.
        for _ in 0..20 {
            if backend.lifecycle_calls.lock().unwrap().iter().any(|c| c == "sleep:sentinel:false") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let lc = backend.lifecycle_calls.lock().unwrap();
        for expected in [
            "inhibit:sentinel:120:cron",
            "clear_inhibit:sentinel",
            "sleep:sentinel:false",
            "sleep:worker-0:true",
            "wake:worker-0",
            "wake:worker-0,worker-1",
        ] {
            assert!(lc.iter().any(|c| c == expected), "missing {expected} in {lc:?}");
        }
        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "/node/v1/fleets/demo/operations");
        assert!(calls[0].3.contains("\"op\":\"stop\""), "{}", calls[0].3);
        assert!(calls[0].3.contains("\"reason\":\"requested\""), "guest must not forge stop reason: {}", calls[0].3);
    }

    #[test]
    fn parse_paged_items_handles_embedded_items_strings_and_preserves_raw_json() {
        let payload = br#"{"note":"fake \"items\":[{\"seq\":999}]","items":[{"seq":7,"text":"hi \"}\""},{"seq":8,"nested":{"a":[1,2]}}],"next_after":8}"#;
        let (items, next_after) = parse_paged_items(payload).unwrap();
        assert_eq!(next_after, Some(8));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, Some(7));
        assert_eq!(items[0].1, r#"{"seq":7,"text":"hi \"}\""}"#);
        assert_eq!(items[1].0, Some(8));
        assert_eq!(items[1].1, r#"{"seq":8,"nested":{"a":[1,2]}}"#);
    }

    #[test]
    fn malformed_short_lifecycle_paths_return_404_instead_of_panicking() {
        let mut callers = HashMap::new();
        callers.insert(
            Ipv4Addr::LOCALHOST,
            Caller {
                fleet_name: "demo".into(),
                fleet_id: "01900000-0000-7000-8000-000000000001".into(),
                vm_id: "sentinel".into(),
                scopes: vec!["lifecycle".into()],
            },
        );
        let backend = Arc::new(FakeBackend::new(callers));
        let srv = start_with(backend, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        for path in [
            "/vms/sleep",
            "/vms/wake",
            "/groups/wake",
            "/vms//sleep",
            "/vms//wake",
            "/groups//wake",
            "/vms/a/b/sleep",
        ] {
            let (st, body) = http_call(srv.address, "POST", path, "");
            assert_eq!(st, 404, "path {path} should return 404, got {st}: {body}");
        }
    }

    #[test]
    fn gen_uuid4_produces_unique_v4_uuids() {
        let a = gen_uuid4().ok().unwrap();
        let b = gen_uuid4().ok().unwrap();
        assert_eq!(a.len(), 36);
        assert_ne!(a, b);
        assert_eq!(&a[14..15], "4");
        assert_ne!(a, "00000000-0000-4000-8000-000000000000");
    }
}
