//! Per-VM egress authorization, upstream address checks, and audit logging.

use crate::effects::{run, RunOpts};
use crate::egress::{refusal_shown, upstream_refusal_with, ConnectionFields, EgressLog, RequestFields};
use crate::error::{Error, Result};
use crate::ip::Ip;
use crate::egress::{ProxyPolicy, VmPolicy};
use std::path::Path;

pub const DENIED: &str = "Multiplet egress policy: this host is not on this VM's allowlist";

/// The per-VM policy file, reread when it changes. A client the file does
/// not list, or a missing or unreadable file, is denied.
pub struct Policy {
    pub path: std::path::PathBuf,
    stamp: Option<(i128, u64, u64)>,
    vms: std::collections::BTreeMap<String, VmPolicy>,
    pub(crate) tunnels: bool,
    exits: Vec<crate::wireguard::Exit>,
    connect_s: Option<f64>,
    /// Tunnel devices this proxy failed through since the file last changed: VMs leave by
    /// another tunnel of the fleet until the host rewrites the file (after its probe).
    suspect: std::collections::HashSet<String>,
}

impl Policy {
    /// `_Policy()` reads `MULTIPLET_EGRESS_POLICY` (empty when unset).
    pub fn new(path: impl AsRef<Path>) -> Policy {
        Policy {
            path: path.as_ref().to_owned(),
            stamp: None,
            vms: Default::default(),
            tunnels: false,
            exits: Vec::new(),
            connect_s: None,
            suspect: Default::default(),
        }
    }

    pub(crate) fn entry(&mut self, ip: Option<&str>) -> Option<&VmPolicy> {
        if self.reload().is_err() {
            self.stamp = None;
            self.vms.clear();
            self.exits.clear();
        }
        self.vms.get(ip?)
    }

    /// The tunnel the VM at `ip` leaves by now: its recorded exit, or, while that tunnel is
    /// suspect, another healthy tunnel of the fleet (`wireguard::failover`). A suspect exit
    /// with no other left is answered as it is: it fails again, closed.
    pub(crate) fn exit(&mut self, ip: Option<&str>) -> Option<crate::wireguard::Exit> {
        let recorded = self.entry(ip)?.exit.clone()?;
        if !self.suspect.contains(&recorded.device) {
            return Some(recorded);
        }
        let key = ip.and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok()).map_or(0, |ip| u32::from(ip) as usize);
        Some(crate::wireguard::failover(&recorded.device, &self.exits, &self.suspect, key).cloned().unwrap_or(recorded))
    }

    /// Mark a tunnel suspect: VMs leave by the fleet's other tunnels from now on.
    pub(crate) fn suspect(&mut self, device: &str) {
        self.suspect.insert(device.to_owned());
    }

    /// Whether the VM at `ip` may use the transparent relay and the resolver.
    pub(crate) fn relay(&mut self, ip: Option<&str>) -> bool {
        self.entry(ip).is_some_and(|entry| entry.relay)
    }

    /// Whether the fleet leaves by WireGuard tunnels (as the policy file says now).
    pub(crate) fn tunnels(&mut self) -> bool {
        let _ = self.entry(None);
        self.tunnels
    }

    /// The connect (and lookup) timeout through a tunnel.
    pub(crate) fn connect_s(&self) -> f64 {
        self.connect_s.unwrap_or(2.0)
    }

    fn reload(&mut self) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let file = std::fs::File::open(&self.path)?;
        let stat = file.metadata()?;
        let stamp = (stat.mtime() as i128 * 1_000_000_000 + stat.mtime_nsec() as i128, stat.size(), stat.ino());
        if Some(stamp) != self.stamp {
            let policy: ProxyPolicy = serde_json::from_reader(std::io::BufReader::new(file))?;
            self.vms = policy.vms;
            self.tunnels = policy.tunnels;
            self.exits = policy.exits;
            self.connect_s = policy.connect_s;
            self.suspect.clear();
            self.stamp = Some(stamp);
        }
        Ok(())
    }
}

/// mitmproxy's client connection, as the hooks read it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Client {
    pub id: Option<String>,
    pub peername: Option<(String, i64)>,
    pub timestamp_start: Option<f64>,
}

/// mitmproxy's server connection, as the hooks read and set it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Server {
    pub address: Option<(Option<String>, i64)>,
    pub sni: Option<String>,
    pub peername: Option<(String, i64)>,
    pub timestamp_start: Option<f64>,
    pub timestamp_end: Option<f64>,
    pub error: Option<kernel::Error>,
    /// The client VM's WireGuard tunnel: the connection is bound to it and resolved through it.
    pub exit: Option<crate::wireguard::Exit>,
}

/// An HTTP message: the body mitmproxy holds (None: streamed) and its headers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Message {
    pub raw_content: Option<Vec<u8>>,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Request {
    pub method: String,
    pub host: String,
    pub pretty_url: String,
    pub pretty_host: String,
    pub timestamp_start: Option<f64>,
    pub message: Message,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Response {
    pub status_code: i64,
    pub timestamp_end: Option<f64>,
    pub message: Message,
}

/// An HTTP flow. `request` is None for a flow that has none (a TCP flow).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Flow {
    pub client_conn: Client,
    pub request: Option<Request>,
    pub response: Option<Response>,
    pub error: Option<String>,
}

fn client_ip(client: &Client) -> Option<String> {
    client.peername.as_ref().map(|peer| peer.0.clone())
}

fn is_ip(host: &str) -> bool {
    Ip::parse(host.trim_matches(|c| c == '[' || c == ']')).is_ok()
}

/// A 403 with the message as its text/plain body.
fn deny(flow: &mut Flow) {
    flow.response = Some(Response {
        status_code: 403,
        timestamp_end: Some(kernel::clock::wall_time()),
        message: Message {
            raw_content: Some(DENIED.as_bytes().to_vec()),
            headers: vec![("content-type".into(), "text/plain".into()), ("content-length".into(), DENIED.len().to_string())],
        },
    });
}

/// A VM's `egress: {allow: [hosts]}`: CONNECT targets, request hosts (the
/// destination and the Host header) and every upstream connection must match.
/// The upstream check in server_connect is the enforcement; the others answer
/// the client with a readable 403.
pub struct Allowlist;

impl Allowlist {
    fn allowed(policy: &mut Policy, client: &Client, hosts: &[Option<&str>]) -> Result<bool> {
        let ip = client_ip(client);
        Ok(policy.entry(ip.as_deref()).is_some_and(|entry| {
            hosts.iter().flatten().all(|host| crate::egress::host_allowed(Some(host), entry.allow.as_deref()))
        }))
    }

    pub fn http_connect(policy: &mut Policy, flow: &mut Flow) -> Result<()> {
        let host = flow.request.as_ref().map(|r| r.host.clone());
        if !Allowlist::allowed(policy, &flow.client_conn, &[host.as_deref()])? {
            deny(flow);
        }
        Ok(())
    }

    pub fn requestheaders(policy: &mut Policy, flow: &mut Flow) -> Result<()> {
        // Inside a CONNECT tunnel request.host is the upstream the guard pinned
        // (an address, checked by name in server_connect); the Host header is
        // what the client asked for.
        let Some(request) = flow.request.clone() else { return Ok(()) };
        let mut hosts = vec![Some(request.pretty_host.as_str())];
        if !is_ip(&request.host) {
            hosts.push(Some(request.host.as_str()));
        }
        if flow.response.is_none() && !Allowlist::allowed(policy, &flow.client_conn, &hosts)? {
            deny(flow);
        }
        Ok(())
    }

    pub fn server_connect(policy: &mut Policy, client: &Client, server: &mut Server) -> Result<()> {
        let host = server.address.as_ref().map(|a| a.0.clone());
        match host {
            Some(host) if Allowlist::allowed(policy, client, &[host.as_deref()])? => {}
            _ => server.error = Some(kernel::Error::control(DENIED)),
        }
        Ok(())
    }
}

/// The proxy connects only to public addresses that are not the host's own.
///
/// The proxy runs on the host, so without this a guest could CONNECT to
/// 127.0.0.1, the host's LAN or tailnet address, the control plane or another
/// fleet's VMs. The name is resolved here, every address checked, and the
/// connection pinned to a checked address (a second lookup cannot rebind it);
/// TLS keeps the name as SNI.
pub struct UpstreamGuard {
    pub local: std::collections::HashSet<String>,
    pub read_at: f64,
}

impl Default for UpstreamGuard {
    fn default() -> UpstreamGuard {
        UpstreamGuard { local: Default::default(), read_at: 0.0 }
    }
}

impl UpstreamGuard {
    pub const REFRESH_S: f64 = 30.0;

    fn local(&mut self) -> Result<&std::collections::HashSet<String>> {
        if kernel::clock::monotonic() - self.read_at > UpstreamGuard::REFRESH_S {
            match run(&sv!["ip", "-o", "addr", "show"], &RunOpts::new().timeout_seconds(5).check(false)) {
              Ok(out) => {
                let mut local = std::collections::HashSet::new();
                for line in out.lines() {
                    let words = line.split_whitespace().collect::<Vec<_>>();
                    for (i, w) in words.iter().enumerate() {
                        if i > 0 && (words[i - 1] == "inet" || words[i - 1] == "inet6") {
                            let address = w.split('/').next().unwrap_or("").to_string();
                            local.insert(address);
                        }
                    }
                }
                self.local = local;
              }
              Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_)) || matches!(e,Error::Timeout{..}) => (),
              Err(e) => return Err(e),
            }
            self.read_at = kernel::clock::monotonic();
        }
        Ok(&self.local)
    }

    fn target(server: &Server) -> Result<Option<(Option<String>, i64)>> {
        if server.error.as_ref().is_some_and(|e| !e.message.is_empty()) {
            return Ok(None);
        }
        server
            .address
            .clone()
            .map(Some)
            .ok_or_else(|| Error::Type("missing proxy addon state".into()))
    }

    pub fn server_connect(&mut self, server: &mut Server) -> Result<()> {
        let Some((hostname, port)) = Self::target(server)? else {
            return Ok(());
        };
        let lookup = crate::effects::getaddrinfo(hostname.as_deref(), Some(port), true);
        self.resolved(server, hostname, port, lookup)
    }

    pub(crate) fn resolved(
        &mut self,
        server: &mut Server,
        hostname: Option<String>,
        port: i64,
        lookup: Result<Vec<String>>,
    ) -> Result<()> {
        let host = hostname.unwrap_or_else(|| "None".into());
        let infos = match lookup {
            Ok(infos) => infos,
            Err(e) if matches!(e.underlying(), Error::Os { .. } | Error::Gai(_) | Error::UnicodeEncode(_) | Error::UnicodeDecode(_)) => Vec::new(),
            Err(e) => return Err(e),
        };
        let found: Vec<_> = infos
            .into_iter()
            .collect::<indexmap::IndexSet<_>>()
            .into_iter()
            .collect();
        let local = self.local()?;
        if let Some(refusal) = upstream_refusal_with(&found, local) {
            eprintln!("egress: refused {host}: {refusal}");
            server.error = Some(kernel::Error::control(refusal_shown(&host)));
            return Ok(());
        }
        let ipv4: Vec<&String> = found.iter().filter(|a| !a.contains(':')).collect();
        if server.sni.is_none() && !found.contains(&host) {
            server.sni = Some(host.clone());
        }
        let pinned = ipv4.first().map(|a| a.to_string()).unwrap_or_else(|| found[0].clone());
        server.address = Some((Some(pinned), port));
        Ok(())
    }
}

/// A message's body length: what the proxy holds, or for a body it streamed
/// (egress.STREAM_BODY_BYTES; nothing is held) the length its headers declare, else 0.
fn body_bytes(message: &Message) -> u64 {
    if let Some(held) = &message.raw_content {
        return held.len() as u64;
    }
    let mut lengths = message.headers.iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"));
    match (lengths.next(), lengths.next()) {
        (Some((_, length)), None) if length.bytes().all(|byte| byte.is_ascii_digit()) => {
            length.parse().unwrap_or(0)
        }
        _ => 0,
    }
}

fn connection_id(client: &Client) -> String {
    client.id.clone().or_else(|| client_ip(client)).unwrap_or_else(|| "None".into())
}

pub struct Audit {
    pub log: EgressLog,
}

impl Audit {
    /// One record per intercepted request/response pair.
    pub fn response(&mut self, policy: &mut Policy, flow: &Flow) -> Result<()> {
        let Some(request) = &flow.request else { return Ok(()) };
        let client = &flow.client_conn;
        let src_ip = client_ip(client);
        let capture = capture_for(policy, src_ip.as_deref())?;
        let response = flow.response.as_ref();
        let fields = RequestFields {
            vm: src_ip,
            connection: connection_id(client),
            method: request.method.clone(),
            url: request.pretty_url.clone(),
            host: request.pretty_host.clone(),
            status: response.map(|r| r.status_code),
            start: request.timestamp_start,
            end: response.and_then(|r| r.timestamp_end),
            request_bytes: body_bytes(&request.message),
            response_bytes: response.map_or(0, |r| body_bytes(&r.message)),
            error: None,
        };
        let empty: &[u8] = b"";
        let response_body = match response {
            Some(r) => r.message.raw_content.as_deref(),
            None => Some(empty),
        };
        self.log.write_request(&fields, request.message.raw_content.as_deref(), response_body, capture)?;
        Ok(())
    }

    /// A request that failed before any response (a refused or unreachable upstream,
    /// e.g. a private address) still gets a record, so the audit trail shows it.
    pub fn error(&mut self, flow: &Flow, now: f64) -> Result<()> {
        let Some(request) = &flow.request else { return Ok(()) };
        if flow.response.is_some() {
            return Ok(());
        }
        let client = &flow.client_conn;
        let fields = RequestFields {
            vm: client_ip(client),
            connection: connection_id(client),
            method: request.method.clone(),
            url: request.pretty_url.clone(),
            host: request.pretty_host.clone(),
            start: request.timestamp_start,
            end: Some(now),
            request_bytes: body_bytes(&request.message),
            error: flow.error.clone(),
            ..RequestFields::default()
        };
        self.log.write_request(&fields, None, None, Some(false))?;
        Ok(())
    }

    // One record per upstream connection, whatever it carries (HTTP, HTTPS, other
    // TLS or plain TCP): mitmproxy sends every server connection either
    // server_connected and later server_disconnected, or server_connect_error (a
    // refusal by the allowlist or the upstream guard included). The tcp_* hooks fire
    // for non-HTTP flows only, so HTTP(S) connections had no record.
    pub fn server_disconnected(&mut self, client: &Client, server: &Server, now: f64) -> Result<()> {
        self.connection(client, server, true, now)
    }

    pub fn server_connect_error(&mut self, client: &Client, server: &Server, now: f64) -> Result<()> {
        self.connection(client, server, false, now)
    }

    /// A relayed connection (the transparent relay, or a DNS query), with the bytes it carried.
    pub fn relayed(&mut self, client: &Client, server: &Server, bytes: (u64, u64), now: f64) -> Result<()> {
        self.record(client, server, server.peername.is_some() && server.error.is_none(), bytes, now)
    }

    fn connection(&mut self, client: &Client, server: &Server, success: bool, now: f64) -> Result<()> {
        self.record(client, server, success, (0, 0), now)
    }

    fn record(&mut self, client: &Client, server: &Server, success: bool, bytes: (u64, u64), now: f64) -> Result<()> {
        let peer = server.peername.as_ref();
        let address = server.address.clone().unwrap_or((None, 0));
        let ip = client_ip(client);
        let error = (!success).then(|| server.error.as_ref().map(|e| &e.message).filter(|s| !s.is_empty()).cloned()
            .unwrap_or_else(|| "connection failed".into()));
        self.log.write_connection(&ConnectionFields {
            vm: ip.clone(),
            src_ip: ip,
            connection: Some(connection_id(client)),
            dst_host: server.sni.clone().filter(|s| !s.is_empty()).or(address.0),
            dst_ip: peer.map(|p| p.0.clone()),
            dst_port: peer.map(|p| p.1).unwrap_or(address.1),
            start: server.timestamp_start.filter(|t| *t != 0.0).or(client.timestamp_start),
            end: Some(server.timestamp_end.filter(|t| *t != 0.0).unwrap_or(now)),
            bytes_sent: bytes.0,
            bytes_received: bytes.1,
            success,
            error,
            exit: server.exit.as_ref().map(|exit| exit.tunnel.clone()),
        })?;
        Ok(())
    }
}

pub(crate) fn capture_for(policy: &mut Policy, ip: Option<&str>) -> Result<Option<bool>> {
    Ok(policy.entry(ip).and_then(|entry| entry.content))
}

