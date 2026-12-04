//! The node's local HTTP server as a client sees it: routes, the bearer token, error
//! statuses, bodies both ways, and the limits on silent and surplus connections.
use nodecore::{api as a, Error, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

struct Host;

impl a::Host for Host {
    fn controller(&self, _: &Path) -> Result<Box<dyn a::Controller>> {
        Ok(Box::new(Host))
    }
    fn fault(&self, _: &str, _: Error) -> Result<()> {
        Ok(())
    }
    fn print_exc(&self, _: &Error) {}
    fn public(&self, _: &Path, r: a::PublicRequest) -> a::PublicReply {
        if r.target == "/cp/v1/blobs/big" {
            let length = 64 << 20;
            return a::PublicReply { status: 200, headers: vec![("Content-Type".into(), "application/octet-stream".into())], body: Box::new(std::io::repeat(7).take(length)), length };
        }
        if r.target == "/cp/v1/blobs/short" {
            return a::PublicReply {
                status: 200,
                headers: vec![
                    ("Content-Type".into(), "application/octet-stream".into()),
                    ("Content-Encoding".into(), "gzip".into()),
                ],
                body: Box::new(std::io::Cursor::new(b"too short".to_vec())),
                length: 100,
            };
        }
        if r.target == "/cp/v1/headers" {
            return a::PublicReply {
                status: 200,
                headers: vec![
                    ("Content-Type".into(), "text/plain".into()),
                    ("X-Content-Type-Options".into(), "nosniff".into()),
                    ("Cache-Control".into(), "no-cache".into()),
                ],
                body: Box::new(std::io::Cursor::new(b"ok".to_vec())),
                length: 2,
            };
        }
        if r.target == "/cp/v1/slow" {
            std::thread::sleep(Duration::from_millis(300));
        }
        let body = if r.body.len() > 64 { format!("{} bytes", r.body.len()) } else { String::from_utf8_lossy(&r.body).into_owned() };
        let echo = format!("{} {} {} {} {}", r.method, r.target, r.authorized, body, r.origin);
        a::PublicReply::bytes(201, "text/plain", echo.into_bytes())
    }
}

impl a::Controller for Host {
    fn collect(&self) -> Result<Value> {
        Ok(json!({"ok": true}))
    }
    /// The action names an error class to fail with, or anything else to succeed.
    fn command(&self, action: &str, payload: &Value, caller: &str) -> Result<Value> {
        match action {
            "echo" => Ok(json!({"payload": payload, "caller": caller})),
            "NotResumable" => {
                let mut e = Error::new("NotResumable", "cannot resume");
                e.attrs.set("reason", "no_snapshot".into());
                Err(e)
            }
            class => Err(Error::new(class, format!("{class} happened"))),
        }
    }
    fn pass(&self) -> Result<()> {
        Ok(())
    }
    fn lane(&self, _: nodecore::wake::Woken, _: &mut f64) -> Result<()> {
        Ok(())
    }
    fn controller_incident(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

struct Node {
    _dir: tempfile::TempDir,
    server: a::Server,
    token: String,
}

fn node_with(limits: kernel::http::Limits) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let server = a::make_server(Arc::new(Host), dir.path(), "127.0.0.1", 0, false, limits).unwrap();
    let token = fs::read_to_string(dir.path().join("admin.token")).unwrap().trim().to_owned();
    Node { _dir: dir, server, token }
}

fn node() -> Node {
    node_with(a::LIMITS)
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// One request on its own connection: `head` lines after the request line, then `body`.
fn send(address: SocketAddr, request: &str, headers: &[String], body: &[u8]) -> Reply {
    let mut socket = TcpStream::connect(address).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut head = format!("{request} HTTP/1.1\r\nHost: node\r\n");
    for line in headers {
        head.push_str(&format!("{line}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    socket.write_all(format!("{head}\r\n").as_bytes()).unwrap();
    socket.write_all(body).unwrap();
    let mut wire = Vec::new();
    socket.read_to_end(&mut wire).unwrap();
    let split = wire.windows(4).position(|w| w == b"\r\n\r\n").expect("a response head");
    let head = String::from_utf8(wire[..split].to_vec()).unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    Reply { status, head: head.to_ascii_lowercase(), body: wire[split + 4..].to_vec() }
}

fn bearer(token: &str) -> Vec<String> {
    vec![format!("Authorization: Bearer {token}")]
}

fn command(node: &Node, body: &str) -> Reply {
    let mut headers = bearer(&node.token);
    headers.push("Content-Type: application/json".into());
    send(node.server.address, "POST /v1/commands", &headers, body.as_bytes())
}

#[test]
fn test_bearer_auth_and_loopback_enforcement() {
    let node = node();
    let address = node.server.address;
    // /healthz is unauthenticated; /health requires the bearer token.
    let healthz = send(address, "GET /healthz", &[], b"");
    assert_eq!(healthz.status, 200);
    assert_eq!(healthz.json(), serde_json::json!({"service": "multiplet", "status": "ok", "apiVersion": "fleet/v1alpha1", "reasons": []}));
    for line in ["content-type: application/json", "cache-control: no-store", "x-content-type-options: nosniff"] {
        assert!(healthz.head.contains(line), "{}", healthz.head);
    }
    // /metrics is unauthenticated too: the Prometheus text format.
    let metrics = send(address, "GET /metrics", &[], b"");
    assert_eq!(metrics.status, 200);
    assert!(metrics.head.contains("content-type: text/plain; version=0.0.4"), "{}", metrics.head);
    assert!(metrics.text().contains("# TYPE multiplet_build_info gauge\nmultiplet_build_info{version=\""), "{}", metrics.text());
    for headers in [vec![], bearer(&"b".repeat(43)), bearer(""), vec![format!("Authorization: {}", node.token)], vec!["Authorization: Bearer \u{e9}\u{ff}".to_string()]] {
        let refused = send(address, "GET /health", &headers, b"");
        assert_eq!(refused.status, 401);
        assert_eq!(refused.json(), serde_json::json!({"error": "bearer token required"}));
        assert!(!refused.text().contains(&node.token));
    }
    // Raw non-UTF-8 Authorization header bytes are rejected cleanly without panicking.
    let mut raw_auth = TcpStream::connect(address).unwrap();
    raw_auth.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw_auth.write_all(b"GET /health HTTP/1.1\r\nHost: node\r\nAuthorization: Bearer \xc3\xa9\xff\r\n\r\n").unwrap();
    let mut raw_reply = String::new();
    raw_auth.read_to_string(&mut raw_reply).unwrap();
    assert!(raw_reply.starts_with("HTTP/1.1 401"), "{raw_reply}");
    let authed = send(address, "GET /health", &bearer(&node.token), b"");
    assert_eq!((authed.status, authed.json()), (200, serde_json::json!({"ok": true})));
    assert!(!authed.head.contains(&node.token));

    // Loopback validation accepts loopback addresses and rejects external addresses.
    for addr in ["localhost", "127.0.0.1", "127.0.1.1", "::1", "::ffff:127.0.0.1"] {
        assert!(a::loopback(addr), "{addr}");
    }
    for addr in ["", "192.0.2.1", "0.0.0.0", "::", "10.0.0.1"] {
        assert!(!a::loopback(addr), "{addr}");
        let error = a::make_server(Arc::new(Host), node._dir.path(), addr, 0, false, a::LIMITS).err().unwrap();
        assert!(error.to_string().contains("loopback"), "{error}");
    }
}

#[test]
fn test_an_empty_token_file_never_authenticates() {
    let t = tempfile::tempdir().unwrap();
    for s in ["", "  \n", "short"] {
        fs::write(t.path().join("admin.token"), s).unwrap();
        let e = a::make_server(Arc::new(Host), t.path(), "127.0.0.1", 0, true, a::LIMITS).err().unwrap();
        assert_eq!(e.class, "ControlError");
        assert!(e.to_string().contains("no usable token"))
    }
    for (h, tok) in [("Bearer ", ""), ("Bearer  ", " "), ("Bearer short", "short")] {
        assert!(!a::bearer_matches(h, tok))
    }
}

#[test]
fn test_a_token_is_created_whole_and_kept() {
    let t = tempfile::tempdir().unwrap();
    let tokens = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..8).map(|_| scope.spawn(|| {
            fs::read_to_string(a::token_file(t.path()).unwrap()).unwrap()
        })).collect();
        writers.into_iter().map(|writer| writer.join().unwrap()).collect::<Vec<_>>()
    });
    let path = t.path().join("admin.token");
    let token = fs::read_to_string(&path).unwrap();
    assert!(tokens.iter().all(|published| published == &token));
    assert!(token.trim().len() >= a::MIN_TOKEN);
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(a::token_file(t.path()).unwrap()).unwrap(), token);
    assert_eq!(fs::read_dir(t.path()).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>(), ["admin.token"]);
    assert!(a::bearer_matches(&format!("Bearer {}", token.trim()), token.trim()))
}

#[test]
fn test_a_silent_connection_is_closed_and_connections_are_capped() {
    let node = node_with(kernel::http::Limits { head: Duration::from_millis(500), connections: 2, ..a::LIMITS });
    let connect = || {
        let stream = TcpStream::connect(node.server.address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream
    };
    let now = Instant::now();
    let idle = [connect(), connect()];
    std::thread::sleep(Duration::from_millis(100));
    let mut b = [0; 64];
    assert_eq!(connect().read(&mut b[..1]).unwrap_or(0), 0);
    assert!(now.elapsed() < Duration::from_millis(450));
    for mut sock in idle {
        assert_eq!(sock.read(&mut b[..1]).unwrap_or(0), 0)
    }
    assert!(now.elapsed() < Duration::from_secs(3));
    assert_eq!(send(node.server.address, "GET /healthz", &[], b"").status, 200);
    node.server.stop()
}

#[test]
fn test_public_routes_reach_the_host_with_their_body_and_bearer_state() {
    let node = node();
    let address = node.server.address;
    let origin = format!("http://{address}");
    // A keyed route is the host's to judge: it arrives without the bearer.
    let out = send(address, "PUT /cp/v1/uploads/x/parts/1?k=1", &[], b"hello");
    assert_eq!((out.status, out.text()), (201, format!("PUT /cp/v1/uploads/x/parts/1?k=1 false hello {origin}").as_str()));
    assert!(out.head.contains("content-type: text/plain") && out.head.contains("cache-control: no-store"), "{}", out.head);
    let out = send(address, "DELETE /cp/v1/fleets/f", &bearer(&node.token), b"");
    let echo = format!("DELETE /cp/v1/fleets/f true  {origin}");
    assert_eq!(out.text(), echo);
    assert!(out.head.contains(&format!("content-length: {}", echo.len())), "{}", out.head);
    for (request, authorized) in [("GET /", false), ("GET /dashboard/", false), ("GET /dashboard", false), ("GET /cp/v1", true)] {
        let headers = if authorized { bearer(&node.token) } else { vec![] };
        assert_eq!(send(address, request, &headers, b"").status, 201, "{request}");
    }
    // Without the bearer, a route without its own key is refused before its body is read.
    let mut socket = TcpStream::connect(address).unwrap();
    socket.write_all(b"POST /cp/v1/fleets HTTP/1.1\r\nHost: node\r\nContent-Length: 1000000\r\n\r\nhello").unwrap();
    let mut out = String::new();
    socket.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 401") && !out.contains("hello"), "{out}");
    // A path that only resembles a public one is not public.
    assert_eq!(send(address, "GET /cp/v10/fleets", &bearer(&node.token), b"").status, 404);
    // HEAD: the head of the same answer, no body.
    let head = send(address, "HEAD /cp/v1/fleets", &bearer(&node.token), b"");
    assert_eq!((head.status, head.body.len()), (201, 0));
    assert!(head.head.contains("content-length: "), "{}", head.head);
    // A short streamed reply falls back to 500 JSON without inheriting the original reply's headers.
    let short = send(address, "GET /cp/v1/blobs/short", &[], b"");
    assert_eq!(short.status, 500);
    assert_eq!(short.json(), serde_json::json!({"error": "the response body could not be read"}));
    assert!(short.head.contains("content-type: application/json"), "{}", short.head);
    assert!(!short.head.contains("application/octet-stream"), "{}", short.head);
    assert!(!short.head.contains("content-encoding:"), "{}", short.head);
    // Default security headers are added only when absent, never duplicated on the wire.
    let dup = send(address, "GET /cp/v1/headers", &bearer(&node.token), b"");
    assert_eq!((dup.status, dup.text()), (200, "ok"));
    assert_eq!(dup.head.matches("x-content-type-options:").count(), 1, "{}", dup.head);
    assert_eq!(dup.head.matches("cache-control:").count(), 1, "{}", dup.head);
}

#[test]
fn test_commands_answer_with_the_status_of_their_outcome() {
    let node = node();
    let address = node.server.address;
    let ok = command(&node, r#"{"action": "echo", "payload": {"name": "f"}}"#);
    assert_eq!((ok.status, ok.json()), (200, serde_json::json!({"result": {"payload": {"name": "f"}, "caller": "local"}})));
    assert_eq!(command(&node, r#"{"action": "echo"}"#).json()["result"]["payload"], serde_json::json!({}));
    for (class, status) in [("NotAuthority", 403), ("ControlError", 400), ("InvalidValue", 400), ("MissingKey", 400), ("Runtime", 500), ("IoError", 500)] {
        let reply = command(&node, &format!(r#"{{"action": "{class}"}}"#));
        assert_eq!(reply.status, status, "{class}");
        if status == 500 {
            assert_eq!(reply.json(), serde_json::json!({"error": "internal controller failure; inspect operator incidents"}));
        }
    }
    let reply = command(&node, r#"{"action": "NotResumable"}"#);
    assert_eq!((reply.status, reply.json()), (409, serde_json::json!({"error": "cannot resume", "code": "not_resumable", "reason": "no_snapshot"})));
    // A body that is not a command.
    assert_eq!(command(&node, "{not json").status, 400);
    let reply = command(&node, r#"{"action": "echo", "extra": 1}"#);
    assert_eq!(reply.status, 400);
    assert!(reply.json()["error"].is_string());
    assert_eq!(command(&node, "").status, 413);
    let reply = send(address, "POST /v1/commands", &bearer(&node.token), b"{}");
    assert_eq!((reply.status, reply.json()), (415, serde_json::json!({"error": "application/json required"})));
    // The token comes first; then the route; then the method.
    assert_eq!(send(address, "POST /v1/commands", &["Content-Type: application/json".into()], b"{}").status, 401);
    let reply = send(address, "GET /node/v1/info", &bearer(&node.token), b"");
    assert_eq!((reply.status, reply.json()), (404, serde_json::json!({"error": "unknown endpoint"})));
    assert_eq!(send(address, "POST /healthz", &bearer(&node.token), b"").status, 404);
    assert_eq!(send(address, "DELETE /v1/commands", &bearer(&node.token), b"").status, 501);
}

#[test]
fn test_large_bodies_and_many_callers_at_once() {
    let node = node();
    let address = node.server.address;
    // A 16 MiB upload part arrives whole; a 64 MiB download is streamed with its length.
    let upload = send(address, "PUT /cp/v1/uploads/u/parts/1", &[], &vec![1u8; 16 << 20]);
    assert!(upload.text().contains(" 16777216 bytes "), "{}", upload.text());
    // Without the token, any other route takes only a small body.
    assert_eq!(send(address, "POST /dashboard/session", &[], &vec![b'x'; 100 << 10]).status, 413);
    let download = send(address, "GET /cp/v1/blobs/big", &[], b"");
    assert!(download.head.contains("content-length: 67108864"), "{}", download.head);
    assert!(download.body.len() == 64 << 20 && download.body.iter().all(|b| *b == 7));
    // More than the public API takes is refused from its declared length.
    let mut socket = TcpStream::connect(address).unwrap();
    socket.write_all(format!("PUT /cp/v1/uploads/u/parts/1 HTTP/1.1\r\nHost: node\r\nContent-Length: {}\r\n\r\n", (17 << 20) + 1).as_bytes()).unwrap();
    let mut out = String::new();
    socket.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 413") && out.ends_with(r#"{"error":"request exceeds 17408 KiB"}"#), "{out}");
    // Slow requests do not queue behind one another.
    let started = Instant::now();
    let token = node.token.clone();
    let callers: Vec<_> = (0..32).map(|_| {
        let token = token.clone();
        std::thread::spawn(move || send(address, "GET /cp/v1/slow", &bearer(&token), b"").status)
    }).collect();
    assert!(callers.into_iter().all(|caller| caller.join().unwrap() == 201));
    assert!(started.elapsed() < Duration::from_millis(2500), "{:?}", started.elapsed());
}
