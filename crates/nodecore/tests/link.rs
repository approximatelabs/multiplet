//! The node link against a stub control plane on a real loopback socket (the standard
//! WebSocket crate's server side): what the upgrade request asks and carries, the signed
//! hello, the heartbeat and the answers.
use kernel::{Error, Result};
use nodecore::{
    dialin::{self, NodeApi},
    ed25519,
    link::{self, b64, Dialer, Request, Response},
};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    sync::Arc,
};
use tokio_tungstenite::tungstenite;

/// Answers `/info`, `/capacity` and `/echo`; `/fail` is an error.
struct Api;

impl NodeApi for Api {
    fn prefix(&self) -> &str {
        "/node/v1"
    }
    fn handle(&self, _: &Path, r: &Request) -> Result<Response> {
        let body = match r.path.as_str() {
            "/node/v1/info" => r#"{"node":"n1"}"#.to_owned(),
            "/node/v1/capacity" => r#"{"slots":3}"#.to_owned(),
            "/node/v1/echo" => format!(
                "{} {} {} {:?} {} {}",
                r.method, r.path, r.query, r.body.as_deref().map(String::from_utf8_lossy), r.content_type, r.accept_encoding
            ),
            _ => return Err(Error::other("no such route")),
        };
        Ok(Response { status: 200, headers: vec![("Content-Type".into(), "text/plain".into())], body: body.into_bytes() })
    }
}

fn dialer(url: &str, root: &Path, seed: &[u8]) -> Arc<Dialer> {
    let dispatch = dialin::Dispatch { root: root.to_owned(), api: Arc::new(Api) };
    let headers = vec![("X-Access".to_owned(), "token".to_owned())];
    Dialer::new(url, "n1".into(), seed.to_vec(), Arc::new(dispatch), 3600.0, &headers).unwrap()
}

/// The next text message the node sent (its pings are the crate's to answer).
fn text(ws: &mut tungstenite::WebSocket<TcpStream>) -> String {
    loop {
        match ws.read().unwrap() {
            tungstenite::Message::Text(t) => return t.as_str().to_owned(),
            tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_) => {}
            other => panic!("not text: {other:?}"),
        }
    }
}

#[test]
fn the_link_signs_in_beats_and_answers_as_the_control_plane_reads_it() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seed = [7u8; 32];
    let dialer = dialer(&format!("http://127.0.0.1:{port}/"), root.path(), &seed);
    let connection = std::thread::spawn({
        let dialer = dialer.clone();
        move || dialer.connection()
    });

    let (stream, _) = listener.accept().unwrap();
    let mut asked = None;
    let mut ws = tungstenite::accept_hdr(stream, |request: &tungstenite::handshake::server::Request, response| {
        asked = Some((request.uri().to_string(), request.headers().clone()));
        Ok(response)
    })
    .unwrap();
    let (target, headers) = asked.unwrap();
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().to_owned();
    assert_eq!(target, "/cp/v1/nodes/connect");
    assert_eq!((header("host"), header("user-agent"), header("x-access")), (format!("127.0.0.1:{port}"), "multiplet-node".to_owned(), "token".to_owned()));

    let nonce = b"sixteen byte nonce";
    ws.send(tungstenite::Message::text(format!(r#"{{"type":"challenge","nonce":"{}"}}"#, b64(nonce)))).unwrap();
    let signature = ed25519::sign(&seed, &link::challenge_message(nonce, "n1")).unwrap();
    assert!(ed25519::verify(&ed25519::public_from_seed(&seed).unwrap(), &link::challenge_message(nonce, "n1"), &signature));
    assert_eq!(text(&mut ws), format!(r#"{{"type":"hello","node_id":"n1","signature":"{}"}}"#, b64(&signature)));

    ws.send(tungstenite::Message::text(r#"{"type":"welcome"}"#)).unwrap();
    assert_eq!(text(&mut ws), r#"{"type":"heartbeat","info":{"node":"n1"},"capacity":{"slots":3}}"#);
    // The node counts itself connected once its first heartbeat is sent: after the test
    // reads it, not before; wait for it.
    assert!(dialer.connected.wait(link::HANDSHAKE_S), "not connected after the first heartbeat");

    ws.send(tungstenite::Message::text(format!(
        r#"{{"type":"request","id":7,"method":"GET","path":"/echo","query":"a=1","body":"{}","content_type":"text/plain","accept_encoding":"gzip"}}"#,
        b64(b"hi")
    )))
    .unwrap();
    assert_eq!(
        text(&mut ws),
        format!(r#"{{"type":"response","id":7,"status":200,"headers":{{"Content-Type":"text/plain"}},"body":"{}"}}"#, b64(br#"GET /node/v1/echo a=1 Some("hi") text/plain gzip"#))
    );

    ws.send(tungstenite::Message::text(r#"{"type":"request","id":"x","method":"GET","path":"/fail"}"#)).unwrap();
    let failed = br#"{"error":{"code":"internal","message":"node link dispatch failed: no such route","details":{}}}"#;
    assert_eq!(
        text(&mut ws),
        format!(r#"{{"type":"response","id":"x","status":500,"headers":{{"Content-Type":"application/json"}},"body":"{}"}}"#, b64(failed))
    );

    // A write is admitted by the lifecycle authority first: a standalone node refuses it.
    ws.send(tungstenite::Message::text(r#"{"type":"request","id":8,"method":"POST","path":"/fleets/f/stop"}"#)).unwrap();
    let answer: serde_json::Value = serde_json::from_str(&text(&mut ws)).unwrap();
    assert_eq!((answer["id"].as_i64(), answer["status"].as_u64()), (Some(8), Some(403)));
    let body: serde_json::Value = serde_json::from_slice(&link::unb64(answer["body"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "not_authority");

    // A malformed request is answered by its id.
    ws.send(tungstenite::Message::text(r#"{"type":"request","id":9}"#)).unwrap();
    let answer: serde_json::Value = serde_json::from_str(&text(&mut ws)).unwrap();
    assert_eq!((answer["id"].as_i64(), answer["status"].as_u64()), (Some(9), Some(500)));

    let _ = ws.close(None);
    while ws.read().is_ok() {}
    let ended = connection.join().unwrap().unwrap_err();
    assert!(link_closed(&ended), "{ended}");
    dialer.close();
}

fn link_closed(e: &Error) -> bool {
    nodecore::websocket::is_closed(e)
}

fn join(url: &str, request: &serde_json::Value, headers: &link::Headers) -> Result<serde_json::Value> {
    link::join(url, request, 10.0, headers)
}

/// A stub control plane's join endpoint: the request it read (head lines, body) and the
/// answer it gave.
fn join_answering(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<(Vec<String>, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/", listener.local_addr().unwrap().port());
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = vec![];
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            head.push(line.trim_end().to_owned());
        }
        let length: usize = head.iter().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ").map(|n| n.parse().unwrap())).unwrap();
        let mut data = vec![0; length];
        std::io::Read::read_exact(&mut reader, &mut data).unwrap();
        (&stream).write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
        (head, String::from_utf8(data).unwrap())
    });
    (url, handle)
}

#[test]
fn the_join_posts_the_request_and_reads_the_answer_or_the_refusal() {
    let request = serde_json::json!({"token": "t", "node_id": "n1"});
    let headers = vec![("X-Access".to_owned(), "token".to_owned())];
    let (url, stub) = join_answering("200 OK", r#"{"grants":["local"]}"#);
    assert_eq!(join(&url, &request, &headers).unwrap(), serde_json::json!({"grants": ["local"]}));
    let (head, body) = stub.join().unwrap();
    assert_eq!(head[0], "POST /cp/v1/nodes/join HTTP/1.1");
    let lower: Vec<String> = head.iter().map(|l| l.to_ascii_lowercase()).collect();
    for sent in ["content-type: application/json", "user-agent: multiplet-node", "x-access: token"] {
        assert!(lower.iter().any(|l| l == sent), "{sent} not in {head:?}");
    }
    assert_eq!(body, r#"{"token":"t","node_id":"n1"}"#);

    let (url, stub) = join_answering("409 Conflict", r#"{"error":{"message":"this node id is already registered"}}"#);
    let refused = join(&url, &request, &headers).unwrap_err();
    stub.join().unwrap();
    assert_eq!(refused.kind, kernel::Kind::Control);
    assert_eq!(refused.to_string(), "the control plane refused the join: this node id is already registered");

    let (url, stub) = join_answering("502 Bad Gateway", "not json");
    let refused = join(&url, &request, &headers).unwrap_err();
    stub.join().unwrap();
    assert_eq!(refused.to_string(), "the control plane refused the join: HTTP 502");
}
