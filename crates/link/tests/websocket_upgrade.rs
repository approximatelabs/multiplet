//! The two ends of a link through the product's HTTP server: a request that asks to
//! switch is answered `101`, and the connection is served as a WebSocket from then on.
use kernel::http::{serve, Limits, Request, Response};
use std::net::TcpListener;
use std::time::Duration;
use link::websocket::{accept, accept_key, connect, is_closed, Message};

fn limits() -> Limits {
    Limits { head: Duration::from_secs(5), stall: Duration::from_secs(5), connections: 2 }
}

/// A server that echoes each text message in capitals until the peer closes.
fn echo(mut request: Request) -> Response {
    let key = request.header("sec-websocket-key").unwrap_or_default().to_owned();
    let Some(upgrade) = request.upgrade().filter(|_| request.path() == "/link" && !key.is_empty()) else {
        return Response::json(400, &serde_json::json!({"error": "the link is a WebSocket"}));
    };
    let headers = vec![("Upgrade".to_owned(), "websocket".to_owned()), ("Connection".to_owned(), "Upgrade".to_owned()), ("Sec-WebSocket-Accept".to_owned(), accept_key(&key))];
    Response::switching(headers, upgrade, |io| {
        io.uncounted();
        let ws = accept(io, 1 << 20);
        while let Ok(Message::Text(text)) = ws.receive() {
            if ws.send(&Message::Text(text.to_uppercase())).is_err() {
                break;
            }
        }
    })
}

#[test]
fn a_request_that_switches_is_served_as_a_websocket_and_leaves_its_slot() {
    let server = serve(TcpListener::bind("127.0.0.1:0").unwrap(), limits(), echo).unwrap();
    let url = format!("ws://{}/link", server.address);
    // More links than the server has slots: each gives its slot back once it is a link.
    let links: Vec<_> = (0..4).map(|_| connect(&url, 1 << 20, 5.0, &vec![("X-Node".to_owned(), "n1".to_owned())]).unwrap()).collect();
    for (n, ws) in links.iter().enumerate() {
        ws.settimeout(Some(5.0)).unwrap();
        ws.send(&Message::Text(format!("hello {n}"))).unwrap();
        assert_eq!(ws.receive().unwrap(), Message::Text(format!("HELLO {n}")));
    }
    links[0].close();
    assert!(is_closed(&links[0].receive().unwrap_err()));
    // A plain request to the same path is refused in HTTP, and one elsewhere is not a link.
    let refused = connect(&format!("ws://{}/elsewhere", server.address), 1024, 5.0, &vec![]).err().unwrap();
    assert_eq!(refused.to_string(), "the control plane refused the node link: HTTP 400 Bad Request");
}

#[test]
fn a_request_body_is_read_as_it_arrives() {
    use std::io::{Read, Write};
    let server = serve(TcpListener::bind("127.0.0.1:0").unwrap(), limits(), |mut request: Request| {
        let mut total = 0usize;
        let mut chunk = vec![0u8; 64 << 10];
        let mut body = request.reader(Duration::from_secs(5));
        loop {
            match body.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) => return Response::json(400, &serde_json::json!({"error": e.to_string()})),
            }
        }
        Response::json(200, &serde_json::json!({"bytes": total}))
    })
    .unwrap();
    let mut stream = std::net::TcpStream::connect(server.address).unwrap();
    let size = 3 << 20;
    stream.write_all(format!("PUT /upload HTTP/1.1\r\nHost: test\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
    let block = vec![7u8; 1 << 20];
    for _ in 0..3 {
        stream.write_all(&block).unwrap();
    }
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with(&format!("{{\"bytes\":{size}}}")), "{answer}");
}

/// A server that takes a greeting from a peer under a deadline and a small allowance, then
/// lifts both and echoes the size of what it is sent.
fn greeted(mut request: Request) -> Response {
    let key = request.header("sec-websocket-key").unwrap_or_default().to_owned();
    let Some(upgrade) = request.upgrade() else { return Response::json(400, &serde_json::json!({"error": "the link is a WebSocket"})) };
    let headers = vec![("Upgrade".to_owned(), "websocket".to_owned()), ("Connection".to_owned(), "Upgrade".to_owned()), ("Sec-WebSocket-Accept".to_owned(), accept_key(&key))];
    Response::switching(headers, upgrade, |io| {
        let ws = accept(io, 1 << 20);
        ws.limit_input(Some(256));
        ws.set_deadline(Some(std::time::Instant::now() + Duration::from_millis(400)));
        if ws.receive().is_err() {
            return;
        }
        // The welcome goes first and the limit is lifted late: what the peer sends on being
        // welcomed must not be held against its greeting's allowance.
        let _ = ws.send(&Message::Text("welcome".into()));
        std::thread::sleep(Duration::from_millis(150));
        ws.limit_input(None);
        ws.set_deadline(None);
        ws.settimeout(Some(5.0)).unwrap();
        while let Ok(Message::Text(text)) = ws.receive() {
            if ws.send(&Message::Text(text.len().to_string())).is_err() {
                break;
            }
        }
    })
}

#[test]
fn a_peer_that_has_not_proved_itself_has_a_deadline_and_a_small_allowance() {
    let server = serve(TcpListener::bind("127.0.0.1:0").unwrap(), limits(), greeted).unwrap();
    let url = format!("ws://{}/link", server.address);
    let dial = || {
        let ws = connect(&url, 1 << 20, 5.0, &vec![]).unwrap();
        ws.settimeout(Some(5.0)).unwrap();
        ws
    };
    // A greeting within both: welcomed, and then free to send a large message.
    let ws = dial();
    ws.send(&Message::Text("hello".into())).unwrap();
    assert_eq!(ws.receive().unwrap(), Message::Text("welcome".into()));
    ws.send(&Message::Text("x".repeat(100_000))).unwrap();
    assert_eq!(ws.receive().unwrap(), Message::Text("100000".into()));
    ws.close();
    // More than a greeting before the welcome: the connection ends.
    let ws = dial();
    ws.send(&Message::Text("x".repeat(10_000))).unwrap();
    assert!(is_closed(&ws.receive().unwrap_err()));
    // Pings and no greeting: the deadline ends it all the same.
    let ws = std::sync::Arc::new(dial());
    let began = std::time::Instant::now();
    let pinging = std::thread::spawn({
        let ws = ws.clone();
        move || {
            while ws.ping().is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
    assert!(is_closed(&ws.receive().unwrap_err()));
    assert!(began.elapsed() < Duration::from_secs(3), "the deadline did not end a peer that only pings: {:?}", began.elapsed());
    ws.close();
    pinging.join().unwrap();
}
