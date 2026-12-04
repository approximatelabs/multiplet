//! Forward the fleet's HTTP and HTTPS under the recorded per-VM policy. DNS is
//! resolved and checked once per upstream connection, and the TLS hostname is
//! retained when the socket dials that checked address directly.

use crate::{
    egress::{self, EgressLog},
    mp_addon::{
        capture_for, Allowlist, Audit, Client, Flow, Message, Policy, Request as AuditedRequest,
        Response as AuditedResponse, Server, UpstreamGuard,
    },
    proxy_http::{self as http, Buffered, Framing, Headers},
    proxy_relay::{self, Io},
    proxy_tls::{self, FleetCa},
};
use openssl::ssl::SslConnector;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use url::{Host, Url};

/// Clients served at once. Kept a constant: runs confined without the store; its only input is the policy file.
const CLIENTS: usize = 512;
/// Connect timeout outside a tunnel. Kept a constant: runs confined without the store; its only input is the policy file.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
/// Read and write timeout of a stream. Kept a constant: runs confined without the store; its only input is the policy file.
const STREAM_TIMEOUT: Duration = Duration::from_secs(600);
const NO_EXIT: &str = "Multiplet egress: this VM has no WireGuard tunnel assigned";
const NO_TUNNEL: &str = "Multiplet egress: no healthy WireGuard tunnel is left for this VM; its internet traffic is refused, never sent by the node's address";

struct Turns(Arc<AtomicUsize>);
impl Drop for Turns {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[derive(Clone, Eq, PartialEq)]
struct Origin {
    tls: bool,
    host: String,
    port: u16,
}

impl Origin {
    fn from_url(url: &Url) -> io::Result<Self> {
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(io_error("invalid proxy destination"));
        }
        let tls = match url.scheme() {
            "http" | "ws" => false,
            "https" | "wss" => true,
            _ => return Err(io_error("unsupported proxy URL scheme")),
        };
        let host = match url
            .host()
            .ok_or_else(|| io_error("proxy destination has no host"))?
        {
            Host::Domain(host) => host.trim_end_matches('.').to_owned(),
            Host::Ipv4(ip) => ip.to_string(),
            Host::Ipv6(ip) => ip.to_string(),
        };
        if host.is_empty() {
            return Err(io_error("proxy destination has no host"));
        }
        let port = url
            .port_or_known_default()
            .filter(|&port| port != 0)
            .ok_or_else(|| io_error("invalid destination port"))?;
        Ok(Self { tls, host, port })
    }

    fn authority(text: &str, tls: bool) -> io::Result<Self> {
        if text.is_empty()
            || text
                .bytes()
                .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
        {
            return Err(io_error("invalid proxy authority"));
        }
        Self::from_url(
            &Url::parse(&format!("{}://{text}/", if tls { "https" } else { "http" }))
                .map_err(io_error)?,
        )
    }

    fn header(&self) -> String {
        let mut authority = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port != if self.tls { 443 } else { 80 } {
            authority.push_str(&format!(":{}", self.port));
        }
        authority
    }

    fn url(&self, target: &str) -> String {
        format!(
            "{}://{}{target}",
            if self.tls { "https" } else { "http" },
            self.header()
        )
    }
}

fn websocket_accept(request: &http::Request) -> io::Result<String> {
    if request.method != "GET"
        || !http::upgrades_websocket(&request.headers)?
        || http::one(&request.headers, "sec-websocket-version")? != Some(b"13")
        || !matches!(
            http::framing(&request.headers, false)?,
            Framing::Empty | Framing::Bytes(0)
        )
    {
        return Err(io_error("invalid WebSocket request"));
    }
    let nonce = http::one(&request.headers, "sec-websocket-key")?
        .ok_or_else(|| io_error("missing WebSocket nonce"))?;
    let nonce = std::str::from_utf8(nonce).map_err(io_error)?;
    if nonce.len() != 24
        || openssl::base64::decode_block(nonce)
            .map_err(io_error)?
            .len()
            != 16
    {
        return Err(io_error("invalid WebSocket nonce"));
    }
    let challenge = format!("{nonce}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    Ok(openssl::base64::encode_block(&openssl::sha::sha1(
        challenge.as_bytes(),
    )))
}

fn destination(request: &http::Request, tunnel: Option<&Origin>) -> io::Result<(Origin, String)> {
    let (origin, target) = if request.target.starts_with('/') {
        let origin = tunnel
            .ok_or_else(|| io_error("a forward proxy request needs an absolute URL"))?
            .clone();
        (origin, request.target.clone())
    } else {
        let parsed = Url::parse(&request.target).map_err(io_error)?;
        let origin = Origin::from_url(&parsed)?;
        let mut target = parsed.path().to_owned();
        if let Some(query) = parsed.query() {
            target.push('?');
            target.push_str(query);
        }
        (origin, target)
    };
    if tunnel.is_some_and(|tunnel| tunnel != &origin)
        || http::one(&request.headers, "host")?
            .map(|header| {
                let text = std::str::from_utf8(header).map_err(io_error)?;
                Origin::authority(text, origin.tls)
            })
            .transpose()?
            .is_some_and(|header_origin| header_origin != origin)
    {
        return Err(io_error(
            "HTTP host differs from the requested proxy destination",
        ));
    }
    Ok((origin, target))
}

struct Proxy {
    policy: Mutex<Policy>,
    audit: Mutex<Audit>,
    issuer: Mutex<Option<FleetCa>>,
    confdir: std::path::PathBuf,
    upstream: SslConnector,
    source: Option<IpAddr>,
    capture: bool,
    next: AtomicU64,
    /// Where tunnel failures are reported for the host (`wireguard::SUSPECT_DIR`).
    record_dir: Option<std::path::PathBuf>,
}

fn local_addresses() -> io::Result<HashSet<String>> {
    let mut first = std::ptr::null_mut();
    // The linked list and all its sockaddr values are owned by libc until freed.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut addresses = HashSet::new();
    let mut next = first;
    unsafe {
        while let Some(entry) = next.as_ref() {
            if let Some(addr) = entry.ifa_addr.as_ref() {
                let address = match i32::from(addr.sa_family) {
                    libc::AF_INET => {
                        let addr = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                        Some(Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()).to_string())
                    }
                    libc::AF_INET6 => {
                        let addr = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                        Some(Ipv6Addr::from(addr.sin6_addr.s6_addr).to_string())
                    }
                    _ => None,
                };
                addresses.extend(address);
            }
            next = entry.ifa_next;
        }
        libc::freeifaddrs(first);
    }
    Ok(addresses)
}

fn audit_headers(headers: &Headers) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(key, _)| key == "content-length")
        .map(|(key, value)| (key.clone(), String::from_utf8_lossy(value).into_owned()))
        .collect()
}

/// A failed tunnel returns 503 at either stage of the exchange.
fn refuse(out: &mut impl Write, kind: Option<kernel::Kind>, fallback: (u16, &str, &str)) -> io::Result<()> {
    let (status, reason, body) = match kind {
        Some(kernel::Kind::Unavailable) => (503, "Service Unavailable", NO_TUNNEL),
        _ => fallback,
    };
    reply(out, status, reason, body)
}

fn reply(out: &mut impl Write, status: u16, reason: &str, body: &str) -> io::Result<()> {
    write!(out, "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
    out.flush()
}

impl Proxy {
    fn flow(
        &self,
        client: &Client,
        request: &http::Request,
        origin: &Origin,
        target: &str,
    ) -> Flow {
        Flow {
            client_conn: client.clone(),
            request: Some(AuditedRequest {
                method: request.method.clone(),
                host: origin.host.clone(),
                pretty_host: origin.host.clone(),
                pretty_url: origin.url(target),
                timestamp_start: Some(kernel::clock::wall_time()),
                message: Message {
                    headers: audit_headers(&request.headers),
                    raw_content: None,
                },
            }),
            ..Flow::default()
        }
    }

    fn log_result(&self, flow: &Flow) {
        let result = if flow.response.is_some() {
            let mut policy = self.policy.lock().unwrap();
            self.audit.lock().unwrap().response(&mut policy, flow)
        } else {
            self.audit.lock().unwrap().error(flow, kernel::clock::wall_time())
        };
        if let Err(err) = result {
            eprintln!("egress audit: {err}");
        }
    }

    fn log_connection(&self, client: &Client, server: &Server) {
        let mut audit = self.audit.lock().unwrap();
        let result = if server.peername.is_some() && server.error.is_none() {
            audit.server_disconnected(client, server, kernel::clock::wall_time())
        } else {
            audit.server_connect_error(client, server, kernel::clock::wall_time())
        };
        if let Err(err) = result {
            eprintln!("egress audit: {err}");
        }
    }

    fn checked(&self, client: &Client, origin: &Origin) -> io::Result<Server> {
        let ip = client.peername.as_ref().map(|peer| peer.0.as_str());
        // The tunnel a lookup timed out through: the VM moves and the lookup is retried once.
        let mut failed: Option<String> = None;
        loop {
            let host = Some(origin.host.clone());
            let port = i64::from(origin.port);
            let mut server = Server {
                address: Some((host.clone(), port)),
                timestamp_start: Some(kernel::clock::wall_time()),
                ..Server::default()
            };
            let connect_s = {
                let mut policy = self.policy.lock().unwrap();
                Allowlist::server_connect(&mut policy, client, &mut server).map_err(io_error)?;
                server.exit = policy.exit(ip);
                if policy.tunnels && server.exit.is_none() && server.error.is_none() {
                    server.error = Some(kernel::Error::control(NO_EXIT));
                }
                policy.connect_s()
            };
            if server.error.is_some() {
                return Ok(server);
            }
            if failed.is_some() && server.exit.as_ref().map(|e| &e.device) == failed.as_ref() {
                server.error = Some(kernel::Error::unavailable(NO_TUNNEL));
                return Ok(server);
            }
            let found = match &server.exit {
                Some(exit) => match crate::wireguard::resolve_io(exit, &origin.host, connect_s) {
                    Ok(Ok(found)) => Ok(found),
                    Ok(Err(error)) if crate::wireguard::tunnel_failure(&error) => {
                        self.suspect(exit, &format!("name lookup: {error}"));
                        if failed.is_none() {
                            failed = Some(exit.device.clone());
                            continue;
                        }
                        Err(crate::error::Error::Gai(format!("lookup through {}: {error}", exit.tunnel)))
                    }
                    Ok(Err(error)) => Err(crate::error::Error::Gai(format!("lookup through {}: {error}", exit.tunnel))),
                    Err(error) => Err(error),
                },
                None => crate::effects::getaddrinfo(host.as_deref(), Some(port), true),
            };
            let local = local_addresses()?;
            UpstreamGuard {
                local,
                read_at: kernel::clock::monotonic(),
            }
            .resolved(&mut server, host, port, found)
            .map_err(io_error)?;
            return Ok(server);
        }
    }

    /// The tunnel `exit` failed: VMs leave by the fleet's other tunnels from now on, and
    /// the host's next observation probes it (and replaces it when the probe fails too).
    fn suspect(&self, exit: &crate::wireguard::Exit, reason: &str) {
        self.policy.lock().unwrap().suspect(&exit.device);
        eprintln!("egress: tunnel {} failed ({reason}); its VMs move to the fleet's other tunnels", exit.tunnel);
        if let Some(dir) = &self.record_dir {
            if let Err(error) = crate::wireguard::report_suspect(dir, &exit.device, reason) {
                eprintln!("egress: tunnel {} not reported: {error}", exit.tunnel);
            }
        }
    }

    /// Dial the checked upstream. When it fails through the VM's tunnel (`tunnel_failure`:
    /// nothing was sent yet), the tunnel is suspect, the VM moves to another healthy tunnel
    /// of the fleet and the connection is tried there once; with none left it fails closed.
    fn open(&self, peer: &Client, origin: &Origin, server: &mut Server) -> io::Result<Buffered<Box<dyn Io>>> {
        let error = match self.dial(origin, server) {
            Ok(upstream) => return Ok(upstream),
            Err(error) => error,
        };
        let Some(exit) = server.exit.clone().filter(|_| crate::wireguard::tunnel_failure(&error)) else {
            return Err(error);
        };
        self.suspect(&exit, &format!("connect: {error}"));
        // The first attempt is a failed connection of its own in the log.
        server.error = Some(kernel::Error::other(error.to_string()));
        server.timestamp_end = Some(kernel::clock::wall_time());
        self.log_connection(peer, server);
        let retry = self.checked(peer, origin)?;
        let moved = retry.error.is_none() && retry.exit.as_ref().is_some_and(|e| e.device != exit.device);
        *server = retry;
        if !moved {
            let refusal = server.error.get_or_insert_with(|| kernel::Error::unavailable(NO_TUNNEL));
            return Err(io_error(refusal));
        }
        let dialed = self.dial(origin, server);
        if let (Err(error), Some(exit)) = (&dialed, &server.exit) {
            if crate::wireguard::tunnel_failure(error) {
                self.suspect(exit, &format!("connect: {error}"));
            }
        }
        dialed
    }

    fn dial(&self, origin: &Origin, server: &mut Server) -> io::Result<Buffered<Box<dyn Io>>> {
        let address = server
            .address
            .as_ref()
            .and_then(|(ip, _)| ip.as_ref())
            .ok_or_else(|| io_error("missing checked address"))?;
        let address = SocketAddr::new(address.parse().map_err(io_error)?, origin.port);
        let socket = Socket::new(
            Domain::for_address(address),
            Type::STREAM,
            Some(Protocol::TCP),
        )?;
        if let Some(exit) = &server.exit {
            // Fail closed: a socket bound to a missing or down tunnel cannot connect.
            socket.bind_device(Some(exit.device.as_bytes()))?;
        } else if let Some(source) = self.source {
            socket.bind(&SocketAddr::new(source, 0).into())?;
        }
        let timeout = match &server.exit {
            Some(_) => Duration::from_secs_f64(self.policy.lock().unwrap().connect_s()),
            None => CONNECT_TIMEOUT,
        };
        socket.connect_timeout(&address.into(), timeout)?;
        socket.set_read_timeout(Some(STREAM_TIMEOUT))?;
        socket.set_write_timeout(Some(STREAM_TIMEOUT))?;
        let tcp: TcpStream = socket.into();
        let upstream: Box<dyn Io> = if origin.tls {
            Box::new(self.upstream.connect(&origin.host, tcp).map_err(io_error)?)
        } else {
            Box::new(tcp)
        };
        server.peername = Some((address.ip().to_string(), i64::from(address.port())));
        Ok(Buffered::new(upstream))
    }

    fn exchange(
        &self,
        client: &mut (impl BufRead + Io),
        upstream: &mut (impl BufRead + Io),
        request: &http::Request,
        target: &str,
        origin: &Origin,
        flow: &mut Flow,
        accept: Option<&str>,
    ) -> io::Result<()> {
        let request_framing = http::framing(&request.headers, false)?;
        let ip = flow
            .client_conn
            .peername
            .as_ref()
            .map(|(ip, _)| ip.as_str());
        let capture = capture_for(&mut self.policy.lock().unwrap(), ip)
            .map_err(io_error)?
            .unwrap_or(self.capture);
        if http::one(&request.headers, "expect")?
            .is_some_and(|value| value.eq_ignore_ascii_case(b"100-continue"))
        {
            client.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            client.flush()?;
        }
        http::write_head(
            upstream,
            &format!("{} {target} HTTP/1.1", request.method),
            &request.headers,
            request_framing,
            Some(&origin.header()),
            false,
            accept.is_some(),
        )?;
        flow.request
            .as_mut()
            .expect("request recorded")
            .message
            .raw_content = http::transfer(client, upstream, request_framing, capture)?;
        let answer = loop {
            let response = http::response(upstream)?;
            if response.status == 101 || response.status >= 200 {
                break response;
            }
        };
        if answer.status == 101 {
            if !http::upgrades_websocket(&answer.headers)?
                || accept.is_none()
                || http::one(&answer.headers, "sec-websocket-accept")? != accept.map(str::as_bytes)
                || !matches!(
                    http::framing(&answer.headers, false)?,
                    Framing::Empty | Framing::Bytes(0)
                )
            {
                return Err(io_error("invalid upstream WebSocket upgrade"));
            }
            http::write_head(
                client,
                "HTTP/1.1 101 Switching Protocols",
                &answer.headers,
                Framing::Empty,
                None,
                false,
                true,
            )?;
            flow.response = Some(AuditedResponse {
                status_code: 101,
                timestamp_end: Some(kernel::clock::wall_time()),
                message: Message {
                    headers: audit_headers(&answer.headers),
                    raw_content: None,
                },
            });
            return proxy_relay::websocket(client, upstream, STREAM_TIMEOUT);
        }
        let framed = http::framing(&answer.headers, true)?;
        let bodyless = request.method == "HEAD" || matches!(answer.status, 204 | 304);
        let framing = if bodyless { Framing::Empty } else { framed };
        flow.response = Some(AuditedResponse {
            status_code: i64::from(answer.status),
            timestamp_end: None,
            message: Message {
                headers: audit_headers(&answer.headers),
                raw_content: None,
            },
        });
        http::write_head(
            client,
            &format!("HTTP/1.1 {} {}", answer.status, answer.reason),
            &answer.headers,
            framing,
            None,
            bodyless,
            false,
        )?;
        let content = http::transfer(upstream, client, framing, capture)?;
        let observed = flow.response.as_mut().expect("response recorded");
        observed.timestamp_end = Some(kernel::clock::wall_time());
        observed.message.raw_content = content;
        Ok(())
    }

    fn http(
        &self,
        client: &mut (impl BufRead + Io),
        peer: &Client,
        request: http::Request,
        tunnel: Option<&Origin>,
    ) -> io::Result<()> {
        let (origin, target) = match destination(&request, tunnel) {
            Ok((origin, target)) => (origin, target),
            Err(_) => return reply(client, 400, "Bad Request", "Invalid proxy destination"),
        };
        if http::framing(&request.headers, false).is_err() {
            return reply(client, 400, "Bad Request", "Invalid HTTP request framing");
        }
        let accept = match http::one(&request.headers, "upgrade")? {
            Some(upgrade) if upgrade.eq_ignore_ascii_case(b"websocket") => {
                match websocket_accept(&request) {
                    Ok(accept) => Some(accept),
                    Err(_) => {
                        return reply(client, 400, "Bad Request", "Invalid WebSocket upgrade")
                    }
                }
            }
            Some(_) => {
                return reply(
                    client,
                    501,
                    "Not Implemented",
                    "HTTP protocol upgrade is unavailable",
                )
            }
            None => None,
        };
        let mut flow = self.flow(peer, &request, &origin, &target);
        Allowlist::requestheaders(&mut self.policy.lock().unwrap(), &mut flow).map_err(io_error)?;
        if flow.response.is_some() {
            self.log_result(&flow);
            return reply(client, 403, "Forbidden", crate::mp_addon::DENIED);
        }
        let mut server = self.checked(peer, &origin)?;
        if let Some(error) = &server.error {
            flow.error = Some(error.message.clone());
            self.log_connection(peer, &server);
            self.log_result(&flow);
            return refuse(client, Some(error.kind), (403, "Forbidden", "The upstream destination is unavailable under the egress policy"));
        }
        let exchanged = match self.open(peer, &origin, &mut server) {
            Ok(mut upstream) => self.exchange(
                client,
                &mut upstream,
                &request,
                &target,
                &origin,
                &mut flow,
                accept.as_deref(),
            ),
            Err(error) => {
                if server.error.as_ref().is_none_or(|e| e.kind != kernel::Kind::Unavailable) {
                    server.error = Some(kernel::Error::other(error.to_string()));
                }
                Err(error)
            }
        };
        server.timestamp_end = Some(kernel::clock::wall_time());
        self.log_connection(peer, &server);
        if let Err(error) = &exchanged {
            flow.error = Some(error.to_string());
        }
        self.log_result(&flow);
        if let (Err(error), Some(exit)) = (&exchanged, &server.exit) {
            // An established upstream died with a tunnel-level error: not replayed, but the
            // VM's next connections leave by another tunnel.
            if server.peername.is_some() && crate::wireguard::tunnel_failure(error) {
                self.suspect(exit, &format!("established connection: {error}"));
            }
        }
        if exchanged.is_err() && flow.response.is_none() {
            refuse(client, server.error.as_ref().map(|e| e.kind),
                (502, "Bad Gateway", "The proxy could not connect to the upstream service"))?;
        }
        exchanged
    }

    fn serve(&self, stream: TcpStream, peer: SocketAddr) -> io::Result<()> {
        stream.set_read_timeout(Some(STREAM_TIMEOUT))?;
        stream.set_write_timeout(Some(STREAM_TIMEOUT))?;
        let observed = Client {
            id: Some(
                format!(
                    "{}-{}",
                    std::process::id(),
                    self.next.fetch_add(1, Ordering::Relaxed)
                )
                .into(),
            ),
            peername: Some((peer.ip().to_string(), i64::from(peer.port()))),
            timestamp_start: Some(kernel::clock::wall_time()),
        };
        let mut client = Buffered::new(stream);
        let Some(request) = http::request(&mut client)? else {
            return Ok(());
        };
        if request.method != "CONNECT" {
            return self.http(&mut client, &observed, request, None);
        }
        let origin = match Origin::authority(&request.target, true) {
            Ok(origin) => origin,
            Err(_) => {
                return reply(
                    &mut client,
                    400,
                    "Bad Request",
                    "Invalid CONNECT destination",
                )
            }
        };
        if !matches!(
            http::framing(&request.headers, false),
            Ok(Framing::Empty | Framing::Bytes(0))
        ) {
            return reply(
                &mut client,
                400,
                "Bad Request",
                "CONNECT has no request body",
            );
        }
        let mut flow = self.flow(&observed, &request, &origin, "/");
        Allowlist::http_connect(&mut self.policy.lock().unwrap(), &mut flow).map_err(io_error)?;
        if flow.response.is_some() {
            self.log_result(&flow);
            return reply(&mut client, 403, "Forbidden", crate::mp_addon::DENIED);
        }
        let server = self.checked(&observed, &origin)?;
        if let Some(error) = &server.error {
            flow.error = Some(error.message.clone());
            self.log_connection(&observed, &server);
            self.log_result(&flow);
            return refuse(&mut client, Some(error.kind), (403, "Forbidden", "The CONNECT destination is unavailable under the egress policy"));
        }
        let tls = {
            let mut guard = self.issuer.lock().unwrap();
            if guard.is_none() {
                *guard = Some(FleetCa::open(&self.confdir)?);
            }
            guard.as_ref().unwrap().server(&origin.host).map_err(io_error)?
        };
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
        client.flush()?;
        let mut tunnel = Buffered::new(tls.accept(client).map_err(io_error)?);
        let Some(request) = http::request(&mut tunnel)? else {
            return Ok(());
        };
        self.http(&mut tunnel, &observed, request, Some(&origin))
    }
}

fn variable(key: &str) -> io::Result<OsString> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io_error(format!("missing {key}")))
}

pub fn run(confdir: &Path, listen: &str, port: u16) -> io::Result<()> {
    let policy = variable(egress::EGRESS_POLICY_ENV)?;
    let path = variable("MULTIPLET_EGRESS_RECORD_DIR")?;
    let fleet = variable("MULTIPLET_EGRESS_FLEET")?;
    let fleet = fleet
        .to_str()
        .ok_or_else(|| io_error("invalid egress fleet name"))?;
    let capture = std::env::var("MULTIPLET_EGRESS_CAPTURE_CONTENT").as_deref() == Ok("1");
    let source = std::env::var(egress::EGRESS_SOURCE_IP_ENV).unwrap_or_default();
    let source = if source.trim().is_empty() {
        None
    } else {
        Some(source.trim().parse().map_err(io_error)?)
    };
    let issuer = if confdir.join(egress::CA_COMBINED).is_file() {
        Some(FleetCa::open(confdir)?)
    } else {
        None
    };
    let proxy = Arc::new(Proxy {
        policy: Mutex::new(Policy::new(&policy)),
        audit: Mutex::new(Audit {
            log: EgressLog::new(Path::new(&path), fleet, capture).map_err(io_error)?,
        }),
        issuer: Mutex::new(issuer),
        confdir: confdir.to_path_buf(),
        upstream: proxy_tls::upstream().map_err(io_error)?,
        source,
        capture,
        next: AtomicU64::new(0),
        record_dir: Some(std::path::PathBuf::from(&path)),
    });
    let listener = TcpListener::bind((listen, port))?;
    let active = Arc::new(AtomicUsize::new(0));
    // A WireGuard fleet (its policy says so at start): the relay and the resolver too.
    if proxy.policy.lock().unwrap().tunnels() {
        transparent(&proxy, listen, port, &active)?;
    }
    for incoming in listener.incoming() {
        let mut stream = incoming?;
        let peer = stream.peer_addr()?;
        if active
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < CLIENTS).then_some(count + 1)
            })
            .is_err()
        {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let _ = reply(
                &mut stream,
                503,
                "Service Unavailable",
                "The fleet egress proxy is busy",
            );
            continue;
        }
        let turn = Turns(active.clone());
        let service = proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("egress-http".into())
            .spawn(move || {
                let _turn = turn;
                if let Err(error) = service.serve(stream, peer) {
                    eprintln!("egress connection: {error}");
                }
            });
        if let Err(error) = spawned {
            eprintln!("egress connection: {error}");
        }
    }
    Ok(())
}


// ---- WireGuard fleets: the transparent relay and the resolver ---------------------------
//
// On a WireGuard node a fleet's internet VMs that do not use the proxy explicitly have no
// route out at all: the fleet's nftables table (wireguard::rules) sends their TCP, to any
// port, to the relay, and every VM's DNS (UDP 53, to any address) to the resolver, both on
// the fleet's own address. The relay connects to the connection's original destination
// through the VM's tunnel (a socket bound to its link), and the resolver forwards each
// query through it to the tunnel's own resolver, with the same failover as the proxy. Every
// connection and query is a record of the connection log, with its `exit`. TLS is relayed
// as it is (no interception: these VMs do not trust the fleet CA); its name is read from
// the client's first bytes (TLS SNI or the HTTP Host header) for the log only.

const RELAY_REFUSED: &str = "Multiplet egress: this VM may not use the transparent relay";
const NOT_REDIRECTED: &str = "Multiplet egress: a connection to the relay port itself is refused";
/// How long the relay waits for a client's first bytes (for the log's host name) before it
/// relays anyway (protocols where the server speaks first).
// How long the relay peeks for a client's first bytes, only to name the host in the log.
const HINT_WAIT_MS: i32 = 300;
/// Resolver queries answered at once. Kept a constant: runs confined without the store; its only input is the policy file.
const DNS_INFLIGHT: usize = 256;
const DNS_REFUSED: u8 = 5;
const DNS_SERVFAIL: u8 = 2;

/// The destination a redirected connection was addressed to (SO_ORIGINAL_DST).
fn original_destination(stream: &TcpStream) -> io::Result<SocketAddr> {
    use std::os::fd::AsRawFd;
    let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // The socket is ours and open; the kernel writes at most `length` bytes.
    let answer = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_IP, libc::SO_ORIGINAL_DST, (&mut address as *mut libc::sockaddr_in).cast(), &mut length)
    };
    if answer != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SocketAddr::from((Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)), u16::from_be(address.sin_port))))
}

/// The host name a client's first bytes carry: a TLS ClientHello's server name, or an
/// HTTP request's Host header. For the log only; never trusted for routing.
pub(crate) fn hint(bytes: &[u8]) -> Option<String> {
    let name = |raw: &[u8]| -> Option<String> {
        let text = std::str::from_utf8(raw).ok()?.trim().trim_end_matches('.').to_ascii_lowercase();
        (!text.is_empty() && text.len() <= 253 && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._:[]".contains(&b))).then_some(text)
    };
    if bytes.first() == Some(&0x16) {
        let at = |i: usize| bytes.get(i).copied().map(usize::from);
        let word = |i: usize| Some(at(i)? << 8 | at(i + 1)?);
        if at(5)? != 1 {
            return None;
        }
        let mut i = 5 + 4 + 2 + 32;
        i += 1 + at(i)?;
        i += 2 + word(i)?;
        i += 1 + at(i)?;
        let end = (i + 2 + word(i)?).min(bytes.len());
        i += 2;
        while i + 4 <= end {
            let (kind, length) = (word(i)?, word(i + 2)?);
            if kind == 0 {
                let length = word(i + 7)?;
                return name(bytes.get(i + 9..i + 9 + length)?);
            }
            i += 4 + length;
        }
        return None;
    }
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let head = text.split("\r\n\r\n").next()?;
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    if !first.ends_with("HTTP/1.1") && !first.ends_with("HTTP/1.0") {
        return None;
    }
    lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case("host").then(|| name(value.as_bytes())).flatten()
    })
}

/// The name a DNS query asks for (for the log), as dotted text.
pub(crate) fn question(query: &[u8]) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut i = 12;
    loop {
        let length = usize::from(*query.get(i)?);
        if length == 0 {
            return Some((labels.join("."), i + 1 + 4));
        }
        if length & 0xc0 != 0 || labels.len() > 127 {
            return None;
        }
        labels.push(String::from_utf8_lossy(query.get(i + 1..i + 1 + length)?).into_owned());
        i += 1 + length;
    }
}

/// An answer to `query` carrying only `rcode` (and its question, when it has one).
pub(crate) fn refusal(query: &[u8], rcode: u8) -> Vec<u8> {
    let end = question(query).map(|(_, end)| end).filter(|&end| end <= query.len()).unwrap_or(12);
    let mut answer = query.get(..end).map(<[u8]>::to_vec).unwrap_or_else(|| vec![0; 12]);
    answer.resize(end.max(12), 0);
    answer[2] = 0x80 | (answer[2] & 0x79); // a response, opcode and RD kept
    answer[3] = 0x80 | rcode; // recursion available
    let questions: u16 = if end > 12 { 1 } else { 0 };
    answer[4..6].copy_from_slice(&questions.to_be_bytes());
    answer[6..12].fill(0);
    answer
}

impl Proxy {
    fn client(&self, peer: SocketAddr) -> Client {
        Client {
            id: Some(format!("{}-{}", std::process::id(), self.next.fetch_add(1, Ordering::Relaxed))),
            peername: Some((peer.ip().to_string(), i64::from(peer.port()))),
            timestamp_start: Some(kernel::clock::wall_time()),
        }
    }

    fn log_relayed(&self, client: &Client, server: &Server, bytes: (u64, u64)) {
        if let Err(err) = self.audit.lock().unwrap().relayed(client, server, bytes, kernel::clock::wall_time()) {
            eprintln!("egress audit: {err}");
        }
    }

    /// One redirected TCP connection: to its original destination, through the VM's tunnel.
    fn relay(&self, stream: TcpStream, peer: SocketAddr) -> io::Result<()> {
        let client = self.client(peer);
        let ip = peer.ip().to_string();
        let original = original_destination(&stream)?;
        let host = original.ip().to_string();
        let port = original.port();
        let mut server = Server {
            address: Some((Some(host.clone()), i64::from(port))),
            timestamp_start: Some(kernel::clock::wall_time()),
            ..Server::default()
        };
        {
            let mut policy = self.policy.lock().unwrap();
            if Some(original) == stream.local_addr().ok() {
                server.error = Some(kernel::Error::control(NOT_REDIRECTED));
            } else if !policy.relay(Some(&ip)) {
                server.error = Some(kernel::Error::control(RELAY_REFUSED));
            } else {
                server.exit = policy.exit(Some(&ip));
                if server.exit.is_none() {
                    server.error = Some(kernel::Error::control(NO_EXIT));
                }
            }
        }
        if server.error.is_none() {
            UpstreamGuard { local: local_addresses()?, read_at: kernel::clock::monotonic() }
                .resolved(&mut server, Some(host.clone()), i64::from(port), Ok(vec![host.clone()]))
                .map_err(io_error)?;
        }
        if server.error.is_some() {
            server.timestamp_end = Some(kernel::clock::wall_time());
            self.log_relayed(&client, &server, (0, 0));
            return Ok(());
        }
        // The client's first bytes, when it speaks first, name the host for the log.
        let mut first = [0u8; 4096];
        let mut fds = [libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(&stream), events: libc::POLLIN, revents: 0 }];
        // The descriptor is the stream's and stays open during poll.
        let named = if unsafe { libc::poll(fds.as_mut_ptr(), 1, HINT_WAIT_MS) } > 0 {
            stream.peek(&mut first).ok().and_then(|n| hint(&first[..n]))
        } else {
            None
        };
        let origin = Origin { tls: false, host: host.clone(), port };
        let opened = self.open(&client, &origin, &mut server);
        server.sni = named;
        let bytes = match opened {
            Ok(mut upstream) => {
                stream.set_read_timeout(None)?;
                let mut client_side = Buffered::new(stream.try_clone()?);
                match proxy_relay::splice(&mut client_side, &mut upstream, STREAM_TIMEOUT) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        if crate::wireguard::tunnel_failure(&error) {
                            if let Some(exit) = &server.exit {
                                self.suspect(exit, &format!("established connection: {error}"));
                            }
                        }
                        (0, 0)
                    }
                }
            }
            Err(error) => {
                server.error.get_or_insert_with(|| kernel::Error::other(error.to_string()));
                let _ = stream.shutdown(std::net::Shutdown::Both);
                (0, 0)
            }
        };
        server.timestamp_end = Some(kernel::clock::wall_time());
        self.log_relayed(&client, &server, bytes);
        Ok(())
    }

    /// One DNS query of a guest: forwarded through the VM's tunnel to the tunnel's resolver
    /// (moving to another tunnel once when it fails there). Refused for a VM that may not
    /// use the relay (a proxy-mode VM keeps its allowlist: no lookups of its own).
    fn dns_answer(&self, query: &[u8], peer: SocketAddr) -> Option<Vec<u8>> {
        if query.len() < 12 || query[2] & 0x80 != 0 {
            return None;
        }
        let client = self.client(peer);
        let ip = peer.ip().to_string();
        let name = question(query).map(|(name, _)| name).unwrap_or_default();
        let (relay, connect_s) = {
            let mut policy = self.policy.lock().unwrap();
            (policy.relay(Some(&ip)), policy.connect_s())
        };
        let mut server = Server {
            address: Some((Some(name.clone()), 53)),
            timestamp_start: Some(kernel::clock::wall_time()),
            ..Server::default()
        };
        if !relay {
            server.error = Some(kernel::Error::control(RELAY_REFUSED));
            self.log_relayed(&client, &server, (0, 0));
            return Some(refusal(query, DNS_REFUSED));
        }
        let mut failed: Option<String> = None;
        loop {
            server.exit = self.policy.lock().unwrap().exit(Some(&ip));
            let Some(exit) = server.exit.clone() else {
                server.error = Some(kernel::Error::control(NO_EXIT));
                break;
            };
            if failed.as_deref() == Some(exit.device.as_str()) {
                server.error = Some(kernel::Error::unavailable(NO_TUNNEL));
                break;
            }
            server.peername = Some((exit.dns.to_string(), 53));
            match forward(&exit, query, connect_s) {
                Ok(answer) => {
                    server.timestamp_end = Some(kernel::clock::wall_time());
                    self.log_relayed(&client, &server, (query.len() as u64, answer.len() as u64));
                    return Some(answer);
                }
                Err(error) if crate::wireguard::tunnel_failure(&error) && failed.is_none() => {
                    self.suspect(&exit, &format!("name lookup: {error}"));
                    failed = Some(exit.device.clone());
                }
                Err(error) => {
                    if crate::wireguard::tunnel_failure(&error) {
                        self.suspect(&exit, &format!("name lookup: {error}"));
                    }
                    server.error = Some(kernel::Error::other(format!("lookup through {}: {error}", exit.tunnel)));
                    break;
                }
            }
        }
        server.timestamp_end = Some(kernel::clock::wall_time());
        self.log_relayed(&client, &server, (query.len() as u64, 0));
        Some(refusal(query, DNS_SERVFAIL))
    }
}

/// Send `query` to the tunnel's resolver from a socket bound to its link; its reply.
fn forward(exit: &crate::wireguard::Exit, query: &[u8], wait_s: f64) -> io::Result<Vec<u8>> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind_device(Some(exit.device.as_bytes()))?;
    socket.set_read_timeout(Some(Duration::from_secs_f64(wait_s.max(0.05))))?;
    socket.connect(&SocketAddr::from((exit.dns, 53)).into())?;
    let socket: std::net::UdpSocket = socket.into();
    socket.send(query)?;
    let mut reply = vec![0u8; 4096];
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(wait_s.max(0.05));
    loop {
        match socket.recv(&mut reply) {
            Ok(n) if n >= 12 && reply[..2] == query[..2] => {
                reply.truncate(n);
                return Ok(reply);
            }
            Ok(_) if std::time::Instant::now() < deadline => continue,
            Ok(_) => return Err(io::ErrorKind::TimedOut.into()),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Err(io::ErrorKind::TimedOut.into()),
            Err(e) => return Err(e),
        }
    }
}


/// The resolver's socket answers from the address each query was sent to (IP_PKTINFO): a
/// redirected query's reply must come from the redirect's target for connection tracking
/// to hand it back to the guest as from the resolver it asked, and the host has several
/// addresses on the guest's path.
fn pktinfo_on(socket: &std::net::UdpSocket) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let on: libc::c_int = 1;
    // A valid socket and an int option.
    let answer = unsafe {
        libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_IP, libc::IP_PKTINFO, (&on as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t)
    };
    if answer == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

const CONTROL_BYTES: usize = 64;

/// One datagram: its length, sender and the local address it was sent to.
fn receive(socket: &std::net::UdpSocket, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr, Option<libc::in_addr>)> {
    use std::os::fd::AsRawFd;
    let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec { iov_base: buffer.as_mut_ptr().cast(), iov_len: buffer.len() };
    let mut control = [0u8; CONTROL_BYTES];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_name = (&mut from as *mut libc::sockaddr_in).cast();
    message.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;
    // Every pointer refers to a live local buffer of the stated length.
    let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut local = None;
    // The kernel filled `control` with well-formed headers within msg_controllen.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::IPPROTO_IP && (*header).cmsg_type == libc::IP_PKTINFO {
                let info: libc::in_pktinfo = std::ptr::read_unaligned(libc::CMSG_DATA(header).cast());
                local = Some(info.ipi_addr);
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    let sender = SocketAddr::from((Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)), u16::from_be(from.sin_port)));
    Ok((n as usize, sender, local))
}

/// Send `bytes` to `to` from the local address `local` (when known).
fn send_from(socket: &std::net::UdpSocket, bytes: &[u8], to: SocketAddr, local: Option<libc::in_addr>) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let SocketAddr::V4(to) = to else { return Err(io::ErrorKind::InvalidInput.into()) };
    let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address.sin_port = to.port().to_be();
    address.sin_addr = libc::in_addr { s_addr: u32::from(*to.ip()).to_be() };
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    let mut control = [0u8; CONTROL_BYTES];
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_name = (&mut address as *mut libc::sockaddr_in).cast();
    message.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    if let Some(local) = local {
        message.msg_control = control.as_mut_ptr().cast();
        // One IP_PKTINFO header, built in `control`, which is large enough for it.
        unsafe {
            message.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<libc::in_pktinfo>() as u32) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::IPPROTO_IP;
            (*header).cmsg_type = libc::IP_PKTINFO;
            (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::in_pktinfo>() as u32) as _;
            let info = libc::in_pktinfo { ipi_ifindex: 0, ipi_spec_dst: local, ipi_addr: libc::in_addr { s_addr: 0 } };
            std::ptr::write_unaligned(libc::CMSG_DATA(header).cast(), info);
        }
    }
    // Every pointer refers to a live local buffer of the stated length.
    if unsafe { libc::sendmsg(socket.as_raw_fd(), &message, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The relay's and the resolver's listeners, beside the proxy's (`egress::relay_port`,
/// `egress::dns_port`: fixed offsets from its port).
fn transparent(proxy: &Arc<Proxy>, listen: &str, port: u16, active: &Arc<AtomicUsize>) -> io::Result<()> {
    let offset = |by: i64| u16::try_from(i64::from(port) + by).map_err(io_error);
    let relay = TcpListener::bind((listen, offset(egress::RELAY_PORT_OFFSET)?))?;
    let resolver = Arc::new(std::net::UdpSocket::bind((listen, offset(egress::DNS_PORT_OFFSET)?))?);
    pktinfo_on(&resolver)?;
    let (service, active) = (proxy.clone(), active.clone());
    std::thread::Builder::new().name("egress-relay".into()).spawn(move || {
        for incoming in relay.incoming() {
            let Ok(stream) = incoming else { continue };
            let Ok(peer) = stream.peer_addr() else { continue };
            if active.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| (count < CLIENTS).then_some(count + 1)).is_err() {
                continue; // dropped: the guest sees its connection reset
            }
            let turn = Turns(active.clone());
            let service = service.clone();
            let _ = std::thread::Builder::new().name("egress-relayed".into()).spawn(move || {
                let _turn = turn;
                if let Err(error) = service.relay(stream, peer) {
                    eprintln!("egress relay: {error}");
                }
            });
        }
    })?;
    let service = proxy.clone();
    std::thread::Builder::new().name("egress-dns".into()).spawn(move || {
        let inflight = Arc::new(AtomicUsize::new(0));
        let mut buffer = [0u8; 4096];
        loop {
            let Ok((n, peer, local)) = receive(&resolver, &mut buffer) else { continue };
            if inflight.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| (count < DNS_INFLIGHT).then_some(count + 1)).is_err() {
                continue;
            }
            let (query, turn, service, resolver) = (buffer[..n].to_vec(), Turns(inflight.clone()), service.clone(), resolver.clone());
            let _ = std::thread::Builder::new().name("egress-query".into()).spawn(move || {
                let _turn = turn;
                if let Some(answer) = service.dns_answer(&query, peer) {
                    let _ = send_from(&resolver, &answer, peer, local);
                }
            });
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::{ssl::SslMethod, x509::X509};
    use std::io::Read;

    const WS_HEAD: &[u8] = b"GET /echo HTTP/1.1\r\nHost: localhost\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
    const CLIENT_FRAME: [u8; 8] = [0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2];
    const SERVER_FRAME: [u8; 4] = [0x81, 2, b'o', b'k'];

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        for socket in [&peer, &accepted] {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        (peer, accepted)
    }

    #[test]
    fn validates_websocket_requests_before_dialing_an_origin() {
        let request = http::request(&mut &WS_HEAD[..]).unwrap().unwrap();
        assert_eq!(websocket_accept(&request).unwrap(), ACCEPT);
        let mut request = request;
        request
            .headers
            .push(("content-length".into(), b"1".to_vec()));
        assert!(websocket_accept(&request).is_err());
    }

    #[test]
    fn relays_websocket_frames_in_both_directions_over_tcp_and_tls() {
        let tmp = tempfile::tempdir().unwrap();
        let files = egress::generate_native_ca(tmp.path()).unwrap();
        let cert = X509::from_pem(&std::fs::read(files.cert).unwrap()).unwrap();
        let mut client = SslConnector::builder(SslMethod::tls_client()).unwrap();
        client.cert_store_mut().add_cert(cert).unwrap();
        let client = client.build();
        let issuer = FleetCa::open(tmp.path()).unwrap();
        let server = issuer.server("localhost").unwrap();
        let proxy = Proxy {
            policy: Mutex::new(Policy::new(tmp.path().join("policy.json"))),
            audit: Mutex::new(Audit {
                log: EgressLog::new(tmp.path(), "test", false).unwrap(),
            }),
            issuer: Mutex::new(Some(issuer)),
            confdir: tmp.path().to_path_buf(),
            upstream: proxy_tls::upstream().unwrap(),
            source: None,
            capture: false,
            next: AtomicU64::new(0),
            record_dir: None,
        };
        for tls in [false, true] {
            let (outside, downstream) = pair();
            let (upstream, inside) = pair();
            std::thread::scope(|scope| {
                let connect = |socket: TcpStream| -> Box<dyn Io> {
                    if tls {
                        Box::new(client.connect("localhost", socket).unwrap())
                    } else {
                        Box::new(socket)
                    }
                };
                let accept = |socket: TcpStream| -> Box<dyn Io> {
                    if tls {
                        Box::new(server.accept(socket).unwrap())
                    } else {
                        Box::new(socket)
                    }
                };
                let front = scope.spawn(move || {
                    let mut peer = Buffered::new(connect(outside));
                    let message = [WS_HEAD, &CLIENT_FRAME].concat();
                    peer.write_all(&message).unwrap();
                    let answer = http::response(&mut peer).unwrap();
                    assert_eq!(answer.status, 101);
                    assert_eq!(
                        http::one(&answer.headers, "sec-websocket-accept").unwrap(),
                        Some(ACCEPT.as_bytes())
                    );
                    let mut frame = [0; SERVER_FRAME.len()];
                    peer.read_exact(&mut frame).unwrap();
                    assert_eq!(frame, SERVER_FRAME);
                    let mut close = [0; 2];
                    peer.read_exact(&mut close).unwrap();
                    assert_eq!(close, [0x88, 0]);
                    peer.write_all(&[0x88, 128, 1, 2, 3, 4]).unwrap();
                });
                let back = scope.spawn(move || {
                    let mut peer = Buffered::new(accept(inside));
                    let request = http::request(&mut peer).unwrap().unwrap();
                    assert_eq!(websocket_accept(&request).unwrap(), ACCEPT);
                    let headers = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {ACCEPT}\r\n\r\n");
                    peer.write_all(&[headers.as_bytes(), &SERVER_FRAME].concat()).unwrap();
                    let mut frame = [0; CLIENT_FRAME.len()];
                    peer.read_exact(&mut frame).unwrap();
                    assert_eq!(frame, CLIENT_FRAME);
                    peer.write_all(&[0x88, 0]).unwrap();
                    let mut close = [0; 6];
                    peer.read_exact(&mut close).unwrap();
                    assert_eq!(close, [0x88, 128, 1, 2, 3, 4]);
                });
                let mut downstream = Buffered::new(accept(downstream));
                let mut upstream = Buffered::new(connect(upstream));
                let request = http::request(&mut downstream).unwrap().unwrap();
                let origin = Origin::authority("localhost", tls).unwrap();
                let mut flow = proxy.flow(&Client::default(), &request, &origin, "/echo");
                let outcome = proxy.exchange(
                    &mut downstream,
                    &mut upstream,
                    &request,
                    "/echo",
                    &origin,
                    &mut flow,
                    Some(ACCEPT),
                );
                front.join().unwrap();
                back.join().unwrap();
                assert_eq!(flow.response.unwrap().status_code, 101);
                // Closing a TLS test peer may omit TLS close_notify after the WebSocket close.
                if !tls {
                    outcome.unwrap();
                }
            });
        }
    }

    #[test]
    fn routes_origin_form_inside_the_tunnel_and_rejects_a_changed_host() {
        let origin = Origin::authority("example.test:443", true).unwrap();
        let mut request = http::Request {
            method: "GET".into(),
            target: "/x?q=a".into(),
            headers: vec![("host".into(), b"Example.Test".to_vec())],
        };
        assert_eq!(destination(&request, Some(&origin)).unwrap().1, "/x?q=a");
        request.headers[0].1 = b"elsewhere.test".to_vec();
        assert!(destination(&request, Some(&origin)).is_err());
    }

    #[test]
    fn the_relay_reads_a_host_name_from_tls_or_http_for_the_log_only() {
        // A ClientHello as curl sends it for https://api.example.com/ (built by OpenSSL).
        let (client, _) = pair();
        let (raw, mut server) = pair();
        let connector = SslConnector::builder(openssl::ssl::SslMethod::tls_client()).unwrap().build();
        let hello = std::thread::spawn(move || {
            let mut first = [0u8; 4096];
            let n = server.read(&mut first).unwrap();
            first[..n].to_vec()
        });
        std::thread::spawn(move || { let _ = connector.connect("api.example.com", raw); });
        let first = hello.join().unwrap();
        drop(client);
        assert_eq!(hint(&first).as_deref(), Some("api.example.com"));
        assert_eq!(hint(b"GET / HTTP/1.1\r\nUser-Agent: x\r\nHost: Example.COM:8080\r\n\r\n").as_deref(), Some("example.com:8080"));
        assert_eq!(hint(b"SSH-2.0-OpenSSH_9.6\r\n"), None);
        assert_eq!(hint(&[0x16, 3, 1, 0, 5, 1]), None, "a truncated hello names nothing");
        assert_eq!(hint(b"GET / HTTP/1.1\r\nHost: a b;c\r\n\r\n"), None, "never a name that is not one");
    }

    #[test]
    fn the_resolver_refuses_with_the_question_kept_and_reads_the_name() {
        let query = crate::wireguard::query(0x4242, "api.example.com").unwrap();
        assert_eq!(question(&query), Some(("api.example.com".to_string(), query.len())));
        let refused = refusal(&query, DNS_REFUSED);
        assert_eq!(refused.len(), query.len());
        assert_eq!(&refused[..2], &[0x42, 0x42]);
        assert_eq!(refused[2] & 0x80, 0x80, "a response");
        assert_eq!(refused[3] & 0x0f, DNS_REFUSED);
        assert_eq!(&refused[4..12], &[0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(refusal(&[1, 2, 3], DNS_SERVFAIL).len(), 12, "a header even for garbage");
    }

    #[test]
    fn a_tunnel_failure_moves_the_vm_retries_once_and_fails_closed_with_none_left() {
        // Two tunnels whose links do not exist: binding to either fails as a gone link.
        let tmp = tempfile::tempdir().unwrap();
        egress::generate_native_ca(tmp.path()).unwrap();
        let record_dir = tmp.path().join("egress");
        let policy_path = tmp.path().join("policy.json");
        let proxy = Proxy {
            policy: Mutex::new(Policy::new(&policy_path)),
            audit: Mutex::new(Audit { log: EgressLog::new(&record_dir, "test", false).unwrap() }),
            issuer: Mutex::new(Some(FleetCa::open(tmp.path()).unwrap())),
            confdir: tmp.path().to_path_buf(),
            upstream: proxy_tls::upstream().unwrap(),
            source: None,
            capture: false,
            next: AtomicU64::new(0),
            record_dir: Some(record_dir.clone()),
        };
        let (d0, d1) = ("mpwgtestprx00", "mpwgtestprx01");
        let exit = |tunnel: &str, device: &str| serde_json::json!({"tunnel": tunnel, "device": device, "dns": "10.64.0.1"});
        let write_policy = |connect_s: f64| std::fs::write(&policy_path, serde_json::json!({
            "schema": egress::POLICY_SCHEMA, "tunnels": true, "connect_s": connect_s,
            "exits": [exit("t0", d0), exit("t1", d1)],
            "vms": {"127.0.0.1": {"vm": "vm-0", "allow": null, "content": false, "exit": exit("t0", d0)}},
        }).to_string()).unwrap();
        write_policy(0.5);
        let client = Client { peername: Some(("127.0.0.1".into(), 40000)), ..Client::default() };
        let origin = Origin { tls: false, host: "1.1.1.1".into(), port: 80 };
        let device = |server: &Server| server.exit.as_ref().map(|e| e.device.clone());

        let mut server = proxy.checked(&client, &origin).unwrap();
        assert_eq!(device(&server).as_deref(), Some(d0));
        let error = proxy.open(&client, &origin, &mut server).err().expect("no link: no connection");
        // t0 failed and is suspect; the one retry went by t1, which failed too.
        assert_eq!(device(&server).as_deref(), Some(d1));
        assert!(crate::wireguard::tunnel_failure(&error), "{error}");
        let reported: Vec<String> = crate::wireguard::suspects(&record_dir).into_iter().map(|s| s.device).collect();
        assert_eq!(reported, [d0, d1]);

        // Both suspect, none left: the VM's connection is refused, never made another way.
        let mut server = proxy.checked(&client, &origin).unwrap();
        assert_eq!(device(&server).as_deref(), Some(d0), "a suspect exit with no other left stays bound to its tunnel");
        let error = proxy.open(&client, &origin, &mut server).err().unwrap();
        assert_eq!(error.to_string(), NO_TUNNEL);
        let unavailable = server.error.as_ref().unwrap();
        assert_eq!(unavailable.kind, kernel::Kind::Unavailable);
        assert_eq!(unavailable.message, NO_TUNNEL);
        let mut refused = Vec::new();
        refuse(&mut refused, Some(unavailable.kind), (403, "Forbidden", "")).unwrap();
        assert!(String::from_utf8(refused).unwrap().starts_with("HTTP/1.1 503 Service Unavailable"));

        let mut ordinary = Vec::new();
        refuse(&mut ordinary, Some(kernel::Error::control(NO_TUNNEL).kind), (403, "Forbidden", "denied")).unwrap();
        assert!(ordinary.starts_with(b"HTTP/1.1 403 Forbidden"));

        // The host rewrote the policy after its probe: the proxy forgets its suspects.
        write_policy(0.6);
        assert_eq!(device(&proxy.checked(&client, &origin).unwrap()).as_deref(), Some(d0));
        assert!(proxy.policy.lock().unwrap().exit(Some("127.0.0.1")).is_some_and(|e| e.device == d0));
        let log = std::fs::read_to_string(record_dir.join(egress::CONNECTION_LOG)).unwrap();
        assert!(log.lines().all(|line| line.contains("\"exit\":\"t0\"") || line.contains("\"exit\":\"t1\"")), "every attempt is logged with its tunnel");
    }
}
