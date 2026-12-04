//! Per-fleet egress interception: CA generation, proxy launch, and the audit log.
//!
//! Internet is per VM: a VM without it
//! has no route out, and a VM with it reaches the internet directly (capture:
//! connections) or only through this proxy (capture: proxy), which also enforces
//! the VM's host allowlist and keeps bodies for the VMs that capture content (the
//! per-VM egress policy below). When internet is enabled we route all guest egress
//! through a single per-fleet HTTPS-intercepting proxy, trust its generated CA in
//! the guest, log every connection (and, under `capture: proxy`, every request)
//! into the project record, and cap per-node bandwidth (see bandwidth.rs).
//!
//! How egress is *forced* through the proxy (see network.setup): the fleet firewall
//! drops all direct guest->internet forwarding. The only reachable internet path is
//! the proxy, which guests reach at their gateway address and which is permitted to
//! egress from the host. It binds every host address (a large fleet has several
//! gateways), and network.global_rules drops new connections to the proxy ports
//! from anywhere but the mt+ guest taps. Guests are pointed at it with http_proxy/https_proxy (agent-boot)
//! and trust its CA, so TLS can be terminated and inspected. This is an explicit
//! (not transparent) proxy for the first pass: it needs no REDIRECT rules and no
//! network namespace, which matters because this project has NO per-fleet netns --
//! isolation is routed taps + per-project iptables chains in the host namespace
//! (read network.rs). Transparent REDIRECT for proxy-unaware clients is a
//! documented follow-up.
//!
//! What is unit-tested here (no root, no netns): CA generation (openssl), the log
//! record schema and JSONL writer, and the proxy argv builder. Not unit-tested,
//! and checked only on a real node: the proxy actually intercepting TLS, and
//! guests actually trusting the CA end to end.

use crate::deps::{SegmentedLog, CONTENT_BUDGET_BYTES};
use crate::effects::RunOpts;
use crate::error::{Error, Result};
use crate::ip::{collapse, Ip, Net};
use crate::policy::Vm;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// mitmproxy reads its CA from a "confdir". If we pre-seed mitmproxy-ca.pem
// (PEM-encoded key+cert) it reuses ours instead of minting its own, which lets us
// generate a stable, per-fleet CA whose public cert we can ship into the guest.
/// private key + certificate (secret)
pub const CA_COMBINED: &str = "mitmproxy-ca.pem";
/// certificate only (shipped to guests)
pub const CA_CERT: &str = "mitmproxy-ca-cert.pem";
/// < 825d keeps the cert within common UA limits
pub const CA_DAYS: i64 = 825;

// The proxy's records: the directory EGRESS_DIR of the fleet's network/ directory, the
// only place the proxy may write. One JSON object per line.
pub const EGRESS_DIR: &str = "egress";
pub const CONNECTION_LOG: &str = "connections.jsonl";
pub const REQUEST_LOG: &str = "requests.jsonl";
/// request/response bodies when captureContent
pub const CONTENT_DIR: &str = "content";
pub const CONNECTION_SCHEMA: &str = "multiplet.egress.connection/v1";
pub const REQUEST_SCHEMA: &str = "multiplet.egress.request/v1";
// The record that begins a log segment after an older one was dropped.
pub const DROPPED_SCHEMA: &str = "multiplet.egress.dropped/v1";
// A request whose bodies were not stored because the fleet's CONTENT_BUDGET_BYTES is used up.
pub const CONTENT_BUDGET_SPENT: &str = "budget";

// The native proxy runs under an unprivileged account.
pub const PROXY_USER: &str = "multiplet-proxy";

// The proxy listens on a per-fleet TCP port so several fleets can coexist in the
// host namespace. Derived deterministically from the network slot (bandwidth caps
// are per node; the slot keys the fleet).
pub const PROXY_PORT_BASE: i64 = 28000;
// A request or response body larger than this (or of unknown length) is passed through
// as it arrives and never held: buffering full bodies in memory in the shared proxy
// cgroup would let a few large downloads exhaust that group's memory. Such a body is
// not captured: its request record carries its declared length and no `content`.
pub const STREAM_BODY_BYTES: i64 = 1024 * 1024;
/// slots 0-999; network.global_rules guards the whole range
pub const PROXY_PORT_SPAN: i64 = 1000;

/// Stable per-fleet proxy port. Slots are small integers (see network.rs).
pub fn proxy_port(slot: i64) -> Result<i64> {
    if !(0..PROXY_PORT_SPAN).contains(&slot) {
        return Err(Error::control("network slot out of range for proxy port"));
    }
    Ok(PROXY_PORT_BASE + slot)
}

/// On a WireGuard node, the fleet's proxy also runs a transparent TCP relay (guests' TCP to
/// any port, redirected by the fleet's nftables table) and a DNS resolver (guests' UDP 53),
/// at these offsets from its port, inside the guarded range.
pub const RELAY_PORT_OFFSET: i64 = 256;
pub const DNS_PORT_OFFSET: i64 = 512;

/// The fleet's transparent relay port (TCP).
pub fn relay_port(slot: i64) -> Result<i64> {
    offset_port(slot, RELAY_PORT_OFFSET)
}

/// The fleet's resolver port (UDP).
pub fn dns_port(slot: i64) -> Result<i64> {
    offset_port(slot, DNS_PORT_OFFSET)
}

fn offset_port(slot: i64, offset: i64) -> Result<i64> {
    if !(0..256).contains(&slot) {
        return Err(Error::control("network slot out of range for proxy port"));
    }
    Ok(proxy_port(slot)? + offset)
}

/// The dict `generate_ca` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct CaResult {
    pub confdir: PathBuf,
    pub combined: PathBuf,
    pub cert: PathBuf,
    pub fingerprint_sha256: String,
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::from_io(&e, Some(path))
}

use crate::error::unlink_missing_ok;

macro_rules! os_args {
    ($($arg:expr),* $(,)?) => { vec![$(std::ffi::OsString::from($arg)),*] };
}

/// Create or reopen the fleet's CA using the existing on-disk certificate layout.
pub fn generate_native_ca(confdir: &Path) -> Result<CaResult> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    generate_ca(confdir, |key_path, cert_path| {
        let (key, cert) = crate::proxy_tls::make_root("Multiplet Fleet CA").map_err(io(confdir))?;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600)
            .open(key_path).and_then(|mut file| file.write_all(&key)).map_err(io(key_path))?;
        std::fs::write(cert_path, cert).map_err(io(cert_path))
    })
}

fn generate_ca(confdir: &Path, create: impl FnOnce(&Path, &Path) -> Result<()>) -> Result<CaResult> {
    let normalized = crate::files::lexical_path(confdir);
    let confdir = normalized.as_path();
    crate::files::mkdir_parents(confdir)?;
    let combined = confdir.join(CA_COMBINED);
    let cert = confdir.join(CA_CERT);
    if combined.exists() && cert.exists() {
        return ca_result(confdir, &cert);
    }
    static CA_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = CA_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tag = format!("{pid}-{seq}-{nanos:x}");
    let key_tmp = confdir.join(format!("ca-key.{tag}.tmp.pem"));
    let cert_tmp = confdir.join(format!("ca-cert.{tag}.tmp.pem"));
    let tmp_combined = confdir.join(format!("{CA_COMBINED}.{tag}.tmp"));
    let tmp_cert = confdir.join(format!("{CA_CERT}.{tag}.tmp"));
    let made = (|| -> Result<()> {
        create(&key_tmp, &cert_tmp)?;
        let key_text = crate::files::read_text(&key_tmp)?;
        let cert_text = crate::files::read_text(&cert_tmp)?;
        // One PEM with key then cert (proxy_tls reads it); the cert-only file is
        // what we copy into the guest trust store.
        crate::files::write_text(&tmp_combined, &format!("{key_text}{cert_text}"))?;
        chmod(&tmp_combined, 0o600)?;
        crate::error::replace(&tmp_combined, &combined)?;
        crate::files::write_text(&tmp_cert, &cert_text)?;
        crate::error::replace(&tmp_cert, &cert)?;
        Ok(())
    })();
    let cleanup = unlink_missing_ok(&key_tmp)
        .and_then(|_| unlink_missing_ok(&cert_tmp))
        .and_then(|_| unlink_missing_ok(&tmp_combined))
        .and_then(|_| unlink_missing_ok(&tmp_cert));
    crate::error::finish(made, cleanup)?;
    ca_result(confdir, &cert)
}

fn ca_result(confdir: &Path, cert: &Path) -> Result<CaResult> {
    Ok(CaResult {
        confdir: confdir.to_owned(),
        combined: confdir.join(CA_COMBINED),
        cert: cert.to_owned(),
        fingerprint_sha256: ca_fingerprint(cert)?,
    })
}

pub fn ca_fingerprint(cert_path: &Path) -> Result<String> {
    let out = crate::effects::run_os(
        &os_args!["openssl", "x509", "-in", cert_path, "-noout", "-fingerprint", "-sha256"],
        &RunOpts::new().timeout_seconds(30),
    )?;
    // openssl prints e.g. "sha256 Fingerprint=AA:BB:..." -- normalise to lower hex.
    let stripped = out.trim();
    let value = stripped.split_once('=').map(|(_, v)| v).unwrap_or(stripped);
    Ok(value.replace(':', "").to_lowercase())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ConnectionFields {
    pub vm: Option<String>,
    pub src_ip: Option<String>,
    pub dst_host: Option<String>,
    pub dst_ip: Option<String>,
    pub dst_port: i64,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub success: bool,
    pub error: Option<String>,
    pub connection: Option<String>,
    /// The WireGuard tunnel the connection left by.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RequestFields {
    pub vm: Option<String>,
    pub connection: String,
    pub method: String,
    pub url: String,
    pub host: String,
    pub status: Option<i64>,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub request_bytes: u64,
    pub response_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
struct RecordHeader<'a> {
    schema: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    fleet: &'a str,
}

#[derive(Debug, Serialize)]
pub struct RequestRecord {
    schema: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    fleet: String,
    #[serde(flatten)]
    fields: RequestFields,
    content: Option<ContentRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_omitted: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct BodyRef {
    path: PathBuf,
    bytes: usize,
}

#[derive(Debug, Serialize)]
struct ContentRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<BodyRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<BodyRef>,
}

/// Append-only JSONL writer for the per-fleet egress audit.
///
/// One compact object per line. Two streams, in the
/// proxy's directory (network/egress/), each kept as rotating segments. A
/// segment that follows a dropped one begins with a DROPPED_SCHEMA record:
///
///   connections.jsonl -- one record per upstream connection the proxy opened or
///     failed to open, HTTP(S) included (CONNECTION_SCHEMA); its `connection` is
///     the client connection's id, which the request records it carried also hold.
///   requests.jsonl    -- one record per HTTP(S) request (REQUEST_SCHEMA).
///
/// Request/response *content* is written only when captureContent is set;
/// bodies go to content/<id>.{request,response} and the request record
/// references them, so the JSONL stays small and greppable. A body over
/// STREAM_BODY_BYTES is streamed by the proxy, never held, and so never stored.
/// Once the stored bodies reach CONTENT_BUDGET_BYTES no more are stored, and
/// each request record carries `content_omitted: "budget"`.
pub struct EgressLog {
    pub dir: PathBuf,
    pub fleet: String,
    pub capture_content: bool,
    pub connections: PathBuf,
    pub requests: PathBuf,
    pub content_dir: PathBuf,
    /// what content/ holds, counted at the first body
    pub content_bytes: Option<u64>,
    /// Body budget per fleet, a field so a test can reach the bound.
    pub content_budget: u64,
    pub logs: std::collections::HashMap<PathBuf, SegmentedLog>,
}

impl EgressLog {
    /// New log for `record_dir` and `fleet`.
    pub fn new(record_dir: &Path, fleet: &str, capture_content: bool) -> Result<EgressLog> {
        let record_dir = crate::files::lexical_path(record_dir);
        crate::files::mkdir_parents(&record_dir)?;
        Ok(EgressLog {
            dir: record_dir.to_path_buf(),
            fleet: fleet.to_string(),
            capture_content,
            connections: record_dir.join(CONNECTION_LOG),
            requests: record_dir.join(REQUEST_LOG),
            content_dir: record_dir.join(CONTENT_DIR),
            content_bytes: None,
            content_budget: CONTENT_BUDGET_BYTES,
            logs: [CONNECTION_LOG, REQUEST_LOG].into_iter().map(|name| {
                let path = record_dir.join(name);
                let log = SegmentedLog::new(&path);
                (path, log)
            }).collect(),
        })
    }

    fn dropped(&self, bytes: u64) -> Result<Vec<u8>> {
        #[derive(Serialize)]
        struct Dropped<'a> {
            #[serde(flatten)]
            header: RecordHeader<'a>,
            bytes: u64,
            at: f64,
        }
        json_line(&Dropped {
            header: RecordHeader { schema: DROPPED_SCHEMA, kind: "dropped", fleet: &self.fleet },
            bytes,
            at: kernel::clock::wall_time(),
        })
    }

    fn append(&self, path: &Path, record: &impl Serialize) -> Result<()> {
        let log = self.logs.get(path).ok_or_else(|| Error::Key(path.display().to_string()))?;
        log.append(&json_line(record)?, |size| self.dropped(size))
    }

    fn stored_bytes(&mut self) -> Result<u64> {
        if self.content_bytes.is_none() {
            let mut total = 0;
            if self.content_dir.is_dir() {
                for name in crate::files::list_dir(&self.content_dir)? {
                    let path = self.content_dir.join(name);
                    total += std::fs::metadata(&path).map_err(io(&path))?.len();
                }
            }
            self.content_bytes = Some(total);
        }
        Ok(self.content_bytes.unwrap_or(0))
    }

    pub fn write_connection(&self, fields: &ConnectionFields) -> Result<()> {
        #[derive(Serialize)]
        struct Connection<'a> {
            #[serde(flatten)]
            header: RecordHeader<'a>,
            #[serde(flatten)]
            fields: &'a ConnectionFields,
        }
        self.append(&self.connections, &Connection {
            header: RecordHeader { schema: CONNECTION_SCHEMA, kind: "connection", fleet: &self.fleet },
            fields,
        })
    }

    // None means the bodies would exceed the fleet's remaining capture budget.
    fn store_content(
        &mut self,
        id: &str,
        request: Option<&[u8]>,
        response: Option<&[u8]>,
    ) -> Result<Option<ContentRef>> {
        let size = request.map_or(0, <[u8]>::len) as u64 + response.map_or(0, <[u8]>::len) as u64;
        let total = self.stored_bytes()?.saturating_add(size);
        if total > self.content_budget {
            return Ok(None);
        }
        std::fs::create_dir_all(&self.content_dir).map_err(io(&self.content_dir))?;
        let store = |suffix: &str, body: &[u8]| {
            let path = self.content_dir.join(format!("{id}.{suffix}"));
            std::fs::write(&path, body).map_err(io(&path))?;
            Ok(BodyRef {
                path: Path::new(CONTENT_DIR).join(path.file_name().unwrap_or_default()),
                bytes: body.len(),
            })
        };
        let reference = ContentRef {
            request: request.map(|body| store("request", body)).transpose()?,
            response: response.map(|body| store("response", body)).transpose()?,
        };
        self.content_bytes = Some(total);
        Ok(Some(reference))
    }

    /// Write one request record and any bodies captured for its source VM.
    pub fn write_request(
        &mut self,
        fields: &RequestFields,
        request_body: Option<&[u8]>,
        response_body: Option<&[u8]>,
        capture_content: Option<bool>,
    ) -> Result<RequestRecord> {
        let mut record = RequestRecord {
            schema: REQUEST_SCHEMA,
            kind: "request",
            fleet: self.fleet.clone(),
            fields: fields.clone(),
            content: None,
            content_omitted: None,
        };
        record.fields.error = record.fields.error.filter(|error| !error.is_empty());
        if capture_content.unwrap_or(self.capture_content)
            && (request_body.is_some() || response_body.is_some())
        {
            let start = serde_json::to_string(&fields.start).map_err(|e| Error::Value(e.to_string()))?;
            let id = format!("{}:{start}", fields.connection);
            record.content = self.store_content(&id, request_body, response_body)?;
            if record.content.is_none() {
                record.content_omitted = Some(CONTENT_BUDGET_SPENT);
            }
        }
        self.append(&self.requests, &record)?;
        Ok(record)
    }
}

fn json_line(record: &impl Serialize) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(record).map_err(|e| Error::Value(e.to_string()))?;
    line.push(b'\n');
    Ok(line)
}

// --- upstream egress binding ------------------------------------------------
// Optional secondary-NIC binding: when configured, the per-fleet intercepting
// proxy binds its upstream (proxy->internet) sockets to a dedicated source IP
// address so fleet internet egress can be routed out a secondary interface
// independently of the host's primary NIC.
//
// Paired with a host source-based policy route:
//   ip rule add from <SRC_IP> lookup <table>    # only these sockets match
//   ip route add default via <GW> dev <DEV> table <table>
// No SNAT/fwmark/cgroup is needed: the source is already a real address on that
// NIC, so only bound proxy sockets match the rule.
//
// Off by default: binding a source address the host does not have breaks egress.
// A host with a dedicated egress NIC sets config network.egress_source_ip;
// proxy_env passes it to the proxy.
pub const EGRESS_SOURCE_IP_ENV: &str = "MULTIPLET_EGRESS_SOURCE_IP";

/// The configured source address for upstream proxy connections.
pub fn egress_source_ip() -> Option<String> {
    let config = multiplet_config::get();
    let ip = config.network.egress_source_ip.as_deref()?.trim();
    (!ip.is_empty()).then(|| ip.to_owned())
}

/// Drop privileges after the launcher joins the fleet's cgroup.
pub fn proxy_argv(program: &Path, confdir: &Path, listen_host: &str, port: i64) -> Vec<std::ffi::OsString> {
    os_args![
        "setpriv", format!("--reuid={PROXY_USER}"), format!("--regid={PROXY_USER}"),
        "--clear-groups", "--inh-caps=-all", "--bounding-set=-all", "--no-new-privs", "--",
        program, confdir, listen_host, port.to_string()
    ]
}

// --- per-VM egress policy (fleet/v1 network groups) ------------------------
// One proxy serves the whole fleet; what each VM may do through it is in
// network/egress-policy.json, keyed by the VM's address (the proxy sees the
// client's source address; the fleet's source guard keeps it honest, see
// network.guard_rules). The addon rereads the file when it
// changes, so a resize applies to the running proxy. A proxy started with a
// policy file denies every client the file does not list.
pub const POLICY_FILE: &str = "egress-policy.json";
pub const POLICY_SCHEMA: &str = "multiplet.egress.policy/v1";
pub const EGRESS_POLICY_ENV: &str = "MULTIPLET_EGRESS_POLICY";
// Written beside proxy-process.json by a proxy launched with a policy file.
// A proxy from before per-VM policies has none and must be restarted (stop
// and resume) before an allowlist or per-VM content capture can apply.
pub const FEATURES_FILE: &str = "proxy-features.json";

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ProxyPolicy {
    schema: String,
    /// The fleet leaves by WireGuard tunnels: a VM without an exit is refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) tunnels: bool,
    /// Every tunnel the fleet has up: a VM whose own tunnel fails moves to another.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) exits: Vec<crate::wireguard::Exit>,
    /// `network.wireguard_connect_s`: the connect and lookup timeout through a tunnel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connect_s: Option<f64>,
    pub(crate) vms: std::collections::BTreeMap<String, VmPolicy>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct VmPolicy {
    #[serde(default)]
    vm: Option<String>,
    // A missing policy must never be interpreted as unrestricted egress.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub(crate) allow: Option<Vec<String>>,
    pub(crate) content: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) exit: Option<crate::wireguard::Exit>,
    /// The VM reaches the internet by the transparent relay and the resolver (a WireGuard
    /// fleet's internet VM that does not use the proxy explicitly): any destination, no capture.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) relay: bool,
}

/// Per-VM egress policy for the VMs with a proxy address, with the fleet's `tunnels` (the
/// network record's `tunnels`; empty without WireGuard egress).
pub fn proxy_policy(vms: &[Vm], addresses: &crate::network::AddressMap, tunnels: &[crate::wireguard::Exit]) -> Result<ProxyPolicy> {
    let on = addresses.values().any(|a| a.exit.is_some());
    let mut entries = std::collections::BTreeMap::new();
    // With tunnels, every internet VM is the proxy's: the proxy-mode ones explicitly, the
    // others by the relay (their only way out).
    for vm in vms.iter().filter(|vm| vm.network.uses_proxy() || (on && vm.network.internet)) {
        let Some(address) = addresses.get(&vm.id) else { continue };
        let ip = address.ip()?;
        let relay = !vm.network.uses_proxy();
        entries.insert(ip.to_string(), VmPolicy {
            vm: Some(vm.id.clone()),
            allow: if relay { None } else { vm.network.allowlist().map(<[_]>::to_vec) },
            content: Some(!relay && vm.network.capture_content),
            exit: address.exit.clone(),
            relay,
        });
    }
    let mut exits: Vec<crate::wireguard::Exit> = if on { tunnels.to_vec() } else { Vec::new() };
    for exit in addresses.values().filter_map(|a| a.exit.as_ref()) {
        if !exits.iter().any(|e| e.device == exit.device) {
            exits.push(exit.clone());
        }
    }
    let connect_s = on.then(|| multiplet_config::get().network.wireguard_connect_s);
    Ok(ProxyPolicy { schema: POLICY_SCHEMA.into(), tunnels: on, exits, connect_s, vms: entries })
}

/// Whether the proxy must enforce an allowlist or different VM capture settings.
pub fn needs_policy(vms: &[Vm]) -> bool {
    let mut capture = None;
    for vm in vms.iter().filter(|vm| vm.network.uses_proxy()) {
        let content = vm.network.capture_content;
        if vm.network.allowlist().is_some() || capture.is_some_and(|prior| prior != content) {
            return true;
        }
        capture = Some(content);
    }
    false
}

/// Replace the policy file atomically (the running proxy may read it any time).
pub fn write_policy(path: &Path, policy: &impl serde::Serialize) -> Result<()> {
    kernel::fs::atomic_json(path, policy).map_err(|error| match error.errno {
        Some(errno) => Error::Os {
            errno,
            strerror: error.message,
            filename: Some(path.to_path_buf()),
            filename2: None,
        },
        None => Error::Value(error.message),
    })
}

/// Whether `host` matches an allowlist: `example.com` is that host exactly,
/// `*.example.com` any name below it (not example.com itself). `None` allows
/// every host. Case and a trailing dot are ignored.
pub fn host_allowed(host: Option<&str>, patterns: Option<&[String]>) -> bool {
    let Some(patterns) = patterns else { return true };
    let Some(host) = host.filter(|h| !h.is_empty()) else { return false };
    let Some(host) = normalized_host(host) else { return false };
    patterns.iter().any(|pattern| {
        if let Some(suffix) = pattern.strip_prefix("*.").and_then(normalized_host) {
            host.strip_suffix(&suffix).is_some_and(|label| label.ends_with('.') && label.len() > 1)
        } else {
            normalized_host(pattern).is_some_and(|pattern| host == pattern)
        }
    })
}

fn normalized_host(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() || host.starts_with('[') || host.contains(':') {
        return None;
    }
    let normalized = crate::effects::idna_host(host).ok()?;
    Some(normalized.trim_end_matches('.').to_owned())
}

/// Why the proxy must not connect to any of `addresses` (resolved IPs), or
/// None. Only public unicast addresses that are not the host's own are allowed:
/// no loopback, private, link-local, CGNAT/tailnet, multicast or reserved range,
/// and none of the host's addresses, so no fleet reaches the host, the control
/// plane, another fleet or the LAN through its proxy.
pub fn upstream_refusal(addresses: &[String], local: &[String]) -> Option<String> {
    upstream_refusal_with(addresses, &local.iter().cloned().collect())
}

pub(crate) fn upstream_refusal_with(addresses: &[String], local: &std::collections::HashSet<String>) -> Option<String> {
    if addresses.is_empty() {
        return Some("the host name did not resolve".to_string());
    }
    for value in addresses {
        let Ok(ip) = real_address(value) else {
            return Some(format!("{value} is not an IP address"));
        };
        if !is_public(&ip) {
            return Some(format!("{ip} is not a public address"));
        }
        if local.contains(&ip.to_string()) {
            return Some(format!("{ip} is this host"));
        }
    }
    None
}

// IPv6 forms that carry an IPv4 destination in their last 32 bits: IPv4-mapped
// (::ffff:a.b.c.d), IPv4-translated (::ffff:0:a.b.c.d), IPv4-compatible (::a.b.c.d)
// and NAT64 (64:ff9b::a.b.c.d). A host
// or a translator on the path delivers them to that IPv4 address, so that address is
// the one judged. 6to4 and Teredo are not globally routable and are refused as they are.
const EMBEDDED_IPV4: [&str; 4] = ["::ffff:0:0/96", "::ffff:0:0:0/96", "::/96", "64:ff9b::/96"];

/// The address a connection to `value` (an IP literal, a zone allowed) really
/// reaches: the IPv4 address embedded in an IPv6 form that carries one, else itself.
/// Err when `value` is no IP address.
pub fn real_address(value: &str) -> std::result::Result<Ip, String> {
    let ip = Ip::parse(value.split('%').next().unwrap_or(""))?;
    if let Ip::V6(number) = ip {
        if number > 1 && EMBEDDED_IPV4.iter().any(|n| Net::parse(n, true).map(|n| n.contains(&ip)).unwrap_or(false)) {
            return Ok(Ip::V4(number as u32));
        }
    }
    Ok(ip)
}

// The addresses that are not public: the one definition of "public" on a node. Unspecified,
// loopback, private, carrier-grade NAT, link-local, IETF protocol assignments, documentation,
// benchmarking, multicast, reserved and limited broadcast (IPv4); unspecified, loopback,
// local-use NAT64, discard-only, IETF protocol assignments (Teredo among them), documentation,
// 6to4, unique-local, link-local, site-local and multicast (IPv6). The special-purpose
// registries' few globally reachable exceptions inside these blocks are refused too.
pub const NOT_PUBLIC_V4: [&str; 14] = [
    "0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12",
    "192.0.0.0/24", "192.0.2.0/24", "192.168.0.0/16", "198.18.0.0/15", "198.51.100.0/24",
    "203.0.113.0/24", "224.0.0.0/4", "240.0.0.0/4",
];
pub const NOT_PUBLIC_V6: [&str; 12] = [
    "::/128", "::1/128", "64:ff9b:1::/48", "100::/64", "2001::/23", "2001:db8::/32", "2002::/16",
    "3fff::/20", "fc00::/7", "fe80::/10", "fec0::/10", "ff00::/8",
];

/// `{4: [networks], 6: [networks]}`, collapsed: the lists above, and for IPv6 also each
/// form that carries an IPv4 address (EMBEDDED_IPV4) of every IPv4 range, as a packet on the
/// wire has them (a host's own firewall sees no `real_address`). The proxy's guard, the
/// model endpoint check and the harness egress rules (harness_egress.rs) all read this.
pub fn not_public() -> &'static (Vec<Net>, Vec<Net>) {
    static CACHE: OnceLock<(Vec<Net>, Vec<Net>)> = OnceLock::new();
    CACHE.get_or_init(|| {
        let parse = |n: &&str| Net::parse(n, true).expect("a constant network");
        let v4: Vec<Net> = NOT_PUBLIC_V4.iter().map(parse).collect();
        let mut v6: Vec<Net> = NOT_PUBLIC_V6.iter().map(parse).collect();
        for prefix in EMBEDDED_IPV4 {
            let base = parse(&prefix).address.value();
            v6.extend(v4.iter().map(|n| Net::new(Ip::V6(base | n.address.value()), 96 + n.prefix)));
        }
        (collapse(&v4), collapse(&v6))
    })
}

/// `not_public()[version]`
pub fn not_public_of(version: u8) -> &'static [Net] {
    let lists = not_public();
    if version == 4 {
        &lists.0
    } else {
        &lists.1
    }
}

/// Whether `ip` (from `real_address`) is a public unicast address: in none of the
/// `not_public` networks. The egress proxy's upstream guard, the model endpoint check
/// and the harness egress rules all use it.
pub fn is_public(ip: &Ip) -> bool {
    !not_public_of(ip.version()).iter().any(|n| n.contains(ip))
}

/// What the fleet is told (its client's error, its egress records) when the proxy
/// refuses to connect to `host`: one text whatever the reason. Telling "resolved to an
/// internal address" from "did not resolve" would let an agent test which internal names
/// exist; the reason (upstream_refusal) stays in the proxy's own log.
pub fn refusal_shown(host: &str) -> String {
    format!("Multiplet egress: {host} is not a reachable public host")
}

/// Environment handed to the addon so the control plane owns log location.
///
/// When source_ip is set, the addon binds the proxy's upstream connections to it
/// (see egress_source_ip and the mp_addon server_connect hook). The
/// key is always set, empty when binding is off, so the node's own environment
/// never decides it.
pub fn proxy_env(record_dir: &str, fleet: &str, capture_content: bool, source_ip: Option<&str>, policy: Option<&str>) -> Vec<(String, String)> {
    let mut env = vec![
        ("MULTIPLET_EGRESS_RECORD_DIR".to_string(), record_dir.to_string()),
        ("MULTIPLET_EGRESS_FLEET".to_string(), fleet.to_string()),
        ("MULTIPLET_EGRESS_CAPTURE_CONTENT".to_string(), if capture_content { "1" } else { "0" }.to_string()),
        (EGRESS_SOURCE_IP_ENV.to_string(), source_ip.unwrap_or("").to_string()),
    ];
    if let Some(policy) = policy.filter(|p| !p.is_empty()) {
        env.push((EGRESS_POLICY_ENV.to_string(), policy.to_string()));
    }
    env
}

/// Give PROXY_USER exactly what the proxy needs: read access to its CA (the
/// confdir and the key file group PROXY_USER, the confdir still root's, so the
/// proxy can replace nothing root later reads) and a directory of its own to
/// write its records in (`record_dir`, network/egress). Everything else in the
/// fleet's network/ directory (process records, the policy file, the file
/// server's state) stays root's: the proxy only reads the policy file.
pub fn prepare_proxy_files(confdir: &Path, record_dir: &Path) -> Result<()> {
    let Some((uid, gid)) = crate::effects::getpwnam(PROXY_USER) else {
        return Err(Error::ControlWithCause(
            format!("the egress proxy's account {PROXY_USER} does not exist; re-run install.sh"),
            Box::new(Error::Key(PROXY_USER.into())),
        ));
    };
    let normalized_conf = crate::files::lexical_path(confdir);
    let confdir = normalized_conf.as_path();
    let normalized_rec = crate::files::lexical_path(record_dir);
    let record_dir = normalized_rec.as_path();
    let group = |path: &Path| std::os::unix::fs::chown(path, Some(0), Some(gid)).map_err(io(path));
    if confdir.join(CA_COMBINED).exists() {
        group(confdir)?;
        chmod(confdir, 0o750)?;
        group(&confdir.join(CA_COMBINED))?;
        chmod(&confdir.join(CA_COMBINED), 0o640)?;
    }
    crate::files::mkdir_mode(record_dir, 0o755, true)?;
    std::os::unix::fs::lchown(record_dir, Some(uid), Some(gid)).map_err(io(record_dir))
}

fn chmod(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(io(path))
}

/// The keyword arguments of `start_proxy`.
#[derive(Debug, Clone, Default)]
pub struct ProxyStart<'a> {
    pub capture_content: bool,
    pub log_path: PathBuf,
    pub source_ip: Option<&'a str>,
    pub policy: Option<&'a std::ffi::OsStr>,
    pub group: Option<&'a std::ffi::OsStr>,
    /// When true (WireGuard relay-only fleets with no intercepting VMs), do not mint a MITM CA.
    pub skip_ca: bool,
}

/// Run the native proxy under the existing fleet service pool and restricted account, in
/// the cgroup `options.group` through the cgroup `launcher` program.
pub fn start_native_proxy(
    launcher: &Path, program: &Path, confdir: &Path, listen_host: &str, port: i64,
    record_dir: &Path, fleet: &str, options: &ProxyStart,
) -> Result<i64> {
    use std::os::unix::fs::PermissionsExt;
    if !(1..=u16::MAX as i64).contains(&port) {
        return Err(Error::control("invalid egress listener port"));
    }
    let executable = program.metadata().map_err(io(program))?;
    if !executable.is_file() || executable.permissions().mode() & 0o111 == 0 {
        return Err(Error::control("the native egress program is not executable"));
    }
    if !options.skip_ca {
        generate_native_ca(confdir)?;
    }
    prepare_proxy_files(confdir, record_dir)?;
    spawn_proxy(launcher, record_dir.as_os_str(), fleet, options, || proxy_argv(program, confdir, listen_host, port))
}

fn spawn_proxy(
    launcher: &Path, record_dir: &std::ffi::OsStr, fleet: &str, options: &ProxyStart,
    argv: impl FnOnce() -> Vec<std::ffi::OsString>,
) -> Result<i64> {
    // Bind the proxy's upstream connections to source_ip (see egress_source_ip)
    // so host source-based policy routing sends fleet egress out the secondary
    // NIC, leaving the primary NIC untouched.
    let mut env = crate::effects::environ();
    let mut values = proxy_env("", fleet, options.capture_content, options.source_ip, None)
        .into_iter().map(|(k,v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v))).collect::<Vec<_>>();
    values[0].1 = record_dir.into();
    if let Some(policy) = options.policy.filter(|p| !p.is_empty()) {
        values.push((EGRESS_POLICY_ENV.into(), policy.into()));
    }
    for (key, value) in values {
        match env.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => env.push((key, value)),
        }
    }
    let log = crate::effects::open_log(&options.log_path)?;
    let spawned = crate::effects::spawn(&crate::effects::in_group(launcher, options.group, argv()), &env, &log);
    let mut process = crate::error::finish(spawned, crate::files::close_file(log))?;
    // Give it a moment so an immediate failure (port in use, bad CA, addon
    // error) fails the start here instead of leaving proxy-only VMs offline.
    let deadline = kernel::clock::monotonic() + multiplet_config::get().network.proxy_start_check_s;
    loop {
        if let Some(code) = process.poll() {
            let mut message = std::ffi::OsString::from(format!("egress proxy exited at launch with code {code}; see "));
            message.push(options.log_path.as_os_str());
            message.push(format!(": {}", tail(&options.log_path, 1500)?));
            return Err(Error::control(message.to_string_lossy()));
        }
        if kernel::clock::monotonic() >= deadline {
            return Ok(process.pid());
        }
        crate::files::sleep(0.1);
    }
}

/// The last `limit` bytes of the file at `path` as text; empty when it cannot be read.
fn tail(path: &Path, limit: usize) -> Result<String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(limit)..]).into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Err(Error::from_io(&error, Some(path))),
        Err(_) => Ok(String::new()),
    }
}
