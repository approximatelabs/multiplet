//! What a client of `http::serve` observes: routing inputs, bodies both ways, limits.
#![cfg(feature = "http")]
use multiplet_kernel::http::{serve, BodyError, Limits, Request, Response, Server};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const LIMITS: Limits = Limits { head: Duration::from_secs(30), stall: Duration::from_secs(30), connections: 64 };

fn start(limits: Limits, handler: impl Fn(Request) -> Response + Send + Sync + 'static) -> Server {
    serve(TcpListener::bind("127.0.0.1:0").unwrap(), limits, handler).unwrap()
}

fn echo(mut request: Request) -> Response {
    match request.path() {
        "/refuse" => Response::json(401, &serde_json::json!({"error": "no"})),
        "/big" => Response::stream(200, vec![], Box::new(std::io::repeat(7).take(64 << 20)), 64 << 20),
        "/short" => Response::stream(
            200,
            vec![("Content-Type".into(), "application/octet-stream".into()), ("Content-Encoding".into(), "gzip".into())],
            Box::new(std::io::Cursor::new(b"hi".to_vec())),
            10,
        ),
        "/panic" => panic!("handler bug"),
        "/slow" => {
            std::thread::sleep(Duration::from_millis(300));
            Response::bytes(200, "text/plain", b"slow".to_vec())
        }
        _ => match request.body(8 << 20, Duration::from_secs(5)) {
            Ok(body) => Response::bytes(201, "text/plain", format!("{} {} q={} auth={} bytes={}", request.method, request.path(), request.query(), request.header("authorization").unwrap_or("-"), body.len()).into_bytes())
                .header("X-Seen", "yes")
                .header("X-Bad", "line\r\nbreak")
                .header("Content-Length", "999999")
                .header("Transfer-Encoding", "chunked"),
            Err(BodyError::TooLarge) => Response::json(413, &serde_json::json!({"error": "too large"})),
            Err(BodyError::Incomplete) => Response::json(400, &serde_json::json!({"error": "incomplete"})),
        },
    }
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder().no_proxy().build().unwrap()
}

#[test]
fn a_handler_sees_the_request_and_its_reply_reaches_the_client() {
    let server = start(LIMITS, echo);
    let url = format!("http://{}", server.address);
    let reply = client().put(format!("{url}/a/b?x=1&y=2")).header("Authorization", "Bearer t").body("hello").send().unwrap();
    assert_eq!(reply.status(), 201);
    assert_eq!(reply.headers()["x-seen"], "yes");
    assert_eq!(reply.headers()["content-type"], "text/plain");
    assert!(reply.headers().get("x-bad").is_none() && reply.headers().get("date").is_some());
    assert_eq!(reply.headers().get_all("content-length").iter().count(), 1);
    assert!(reply.headers().get("transfer-encoding").is_none());
    assert_eq!(reply.text().unwrap(), "PUT /a/b q=x=1&y=2 auth=Bearer t bytes=5");
    let head = client().head(format!("{url}/a")).send().unwrap();
    assert_eq!((head.status().as_u16(), head.headers()["content-length"].to_str().unwrap()), (201, "25"));
    assert_eq!(head.bytes().unwrap().len(), 0);
    let short = client().get(format!("{url}/short")).send().unwrap();
    assert_eq!(short.status(), 500);
    assert_eq!(short.headers()["content-type"], "application/json");
    assert!(short.headers().get("content-encoding").is_none());
    assert_eq!(short.text().unwrap(), r#"{"error":"the response body could not be read"}"#);
}

#[test]
fn large_bodies_travel_both_ways_and_the_cap_is_enforced() {
    let server = start(LIMITS, echo);
    let url = format!("http://{}", server.address);
    let reply = client().post(format!("{url}/up")).body(vec![1u8; 8 << 20]).send().unwrap();
    assert!(reply.text().unwrap().ends_with("bytes=8388608"));
    // One byte over: refused from the declared length before any of it is read, and when
    // the length is not declared, as soon as it has been exceeded.
    let raw = |head: &str, body: &[u8]| {
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket.write_all(head.as_bytes()).unwrap();
        socket.write_all(body).unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        reply
    };
    assert!(raw("POST /up HTTP/1.1\r\nHost: x\r\nContent-Length: 8388609\r\n\r\n", b"").starts_with("HTTP/1.1 413"));
    let mut chunk = b"800001\r\n".to_vec();
    chunk.extend(vec![1u8; (8 << 20) + 1]);
    chunk.extend(b"\r\n0\r\n\r\n");
    assert!(raw("POST /up HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n", &chunk).starts_with("HTTP/1.1 413"));
    let mut big = client().get(format!("{url}/big")).send().unwrap();
    assert_eq!(big.content_length(), Some(64 << 20));
    let mut total = 0;
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = big.read(&mut buffer).unwrap();
        if n == 0 { break }
        assert!(buffer[..n].iter().all(|b| *b == 7));
        total += n;
    }
    assert_eq!(total, 64 << 20);
}

#[test]
fn a_refusal_does_not_wait_for_the_body() {
    let server = start(LIMITS, echo);
    let mut socket = TcpStream::connect(server.address).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // The head promises a body that never comes.
    socket.write_all(b"POST /refuse HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000\r\n\r\n").unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 401") && reply.ends_with("{\"error\":\"no\"}"), "{reply}");
    // And a body that stops short is reported, not waited for beyond the handler's limit.
    let mut socket = TcpStream::connect(server.address).unwrap();
    socket.write_all(b"POST /up HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc").unwrap();
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    let mut reply = String::new();
    let _ = socket.read_to_string(&mut reply);
    assert!(!reply.starts_with("HTTP/1.1 201"), "{reply}");
}

#[test]
fn requests_run_concurrently_and_a_panic_is_one_500() {
    let server = start(LIMITS, echo);
    let url = format!("http://{}", server.address);
    let started = Instant::now();
    let slow: Vec<_> = (0..16).map(|_| {
        let url = url.clone();
        std::thread::spawn(move || client().get(format!("{url}/slow")).send().unwrap().text().unwrap())
    }).collect();
    assert_eq!(client().get(format!("{url}/panic")).send().unwrap().status(), 500);
    for worker in slow {
        assert_eq!(worker.join().unwrap(), "slow");
    }
    assert!(started.elapsed() < Duration::from_millis(2000), "{:?}", started.elapsed());
    assert_eq!(client().get(format!("{url}/after")).send().unwrap().status(), 201);
}

#[test]
fn a_silent_connection_is_closed_and_connections_are_capped() {
    // Silent: closed by the head deadline (EOF, not the read timing out).
    let silent = start(Limits { head: Duration::from_millis(500), ..LIMITS }, echo);
    let mut socket = TcpStream::connect(silent.address).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(matches!(socket.read(&mut [0; 64]), Ok(0)));

    // Two connections hold both slots: their requests wait in the handler until released.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let server = start(Limits { connections: 2, ..LIMITS }, move |request| {
        if request.path() == "/hold" {
            held.lock().unwrap().recv().unwrap();
        }
        echo(request)
    });
    let ask = |path: &str| {
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let _ = socket.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes());
        socket
    };
    let answer = |mut socket: TcpStream| {
        let mut answer = Vec::new();
        let _ = socket.read_to_end(&mut answer);
        String::from_utf8_lossy(&answer).into_owned()
    };
    // Accepted in the order they connect: the first two take the slots.
    let holding = [ask("/hold"), ask("/hold")];
    // Over the cap: closed, its request never answered (not kept until a slot frees).
    assert_eq!(answer(ask("/x")), "");
    release.send(()).unwrap();
    release.send(()).unwrap();
    for socket in holding {
        assert!(answer(socket).starts_with("HTTP/1.1 201"));
    }
    // Answered and closed: their slots were given back before the client saw them close.
    assert!(answer(ask("/x")).starts_with("HTTP/1.1 201"));
}

#[test]
fn a_malformed_head_is_a_400_and_a_dropped_server_stops_listening() {
    let server = start(LIMITS, echo);
    let address = server.address;
    let mut socket = TcpStream::connect(address).unwrap();
    socket.write_all(b"NOT HTTP\r\n\r\n").unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(address).is_ok_and(|mut s| s.write_all(b"GET / HTTP/1.1\r\n\r\n").is_ok() && s.read(&mut [0; 1]).unwrap_or(0) > 0) {
        assert!(Instant::now() < deadline, "the listener is still answering");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_handler_may_make_blocking_requests_of_its_own() {
    // The node's handlers fetch from object stores and peers while they answer.
    let inner = start(LIMITS, echo);
    let target = format!("http://{}/inner", inner.address);
    let outer = start(LIMITS, move |_| match client().get(&target).send().and_then(|reply| reply.text()) {
        Ok(text) => Response::bytes(200, "text/plain", text.into_bytes()),
        Err(error) => Response::bytes(502, "text/plain", error.to_string().into_bytes()),
    });
    let reply = client().get(format!("http://{}/outer", outer.address)).send().unwrap();
    assert_eq!((reply.status().as_u16(), reply.text().unwrap()), (200, "GET /inner q= auth=- bytes=0".to_owned()));
}

#[test]
fn a_response_nobody_takes_is_dropped_and_its_connection_freed() {
    let server = start(Limits { stall: Duration::from_millis(300), connections: 1, ..LIMITS }, echo);
    let mut stalled = TcpStream::connect(server.address).unwrap();
    stalled.write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    // The only connection is busy sending 64 MiB to a peer that reads none of it.
    let deadline = Instant::now() + Duration::from_secs(5);
    let answered = |socket: &mut TcpStream| {
        socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        socket.write_all(b"GET /x HTTP/1.1\r\nHost: x\r\n\r\n").is_ok() && socket.read(&mut [0; 16]).unwrap_or(0) > 0
    };
    while !answered(&mut TcpStream::connect(server.address).unwrap()) {
        assert!(Instant::now() < deadline, "the stalled connection still holds the server");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut taken = Vec::new();
    let _ = stalled.read_to_end(&mut taken);
    assert!(taken.len() < 64 << 20);
}
