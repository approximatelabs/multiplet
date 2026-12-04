//! `multiplet view` as a browser sees it: pages, the API, and what it refuses.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

struct View(Child, String);

impl Drop for View {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn view() -> (tempfile::TempDir, View) {
    let run = tempfile::tempdir().unwrap();
    std::fs::create_dir(run.path().join("agents")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_multiplet"))
        .args(["view", "--live", "--port", "0"])
        .arg(run.path())
        .env("MULTIPLET_CONFIG_DIR", run.path())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let address = loop {
        let line = lines.next().expect("the viewer says where it listens").unwrap();
        if let Some((_, url)) = line.split_once(" at http://") {
            break url.trim_end_matches('/').to_owned();
        }
    };
    std::thread::spawn(move || lines.for_each(drop));
    (run, View(child, address))
}

/// (status, lower-cased head, body) of one request.
fn send(view: &View, request: &str, headers: &str) -> (u16, String, Vec<u8>) {
    let mut socket = TcpStream::connect(&view.1).unwrap();
    socket.write_all(format!("{request} HTTP/1.1\r\n{headers}\r\n").as_bytes()).unwrap();
    let mut wire = Vec::new();
    socket.read_to_end(&mut wire).unwrap();
    let split = wire.windows(4).position(|w| w == b"\r\n\r\n").expect("a response head");
    let head = String::from_utf8_lossy(&wire[..split]).to_ascii_lowercase();
    (head.split_whitespace().nth(1).unwrap().parse().unwrap(), head, wire[split + 4..].to_vec())
}

#[test]
fn the_viewer_serves_its_pages_and_api_to_requests_addressed_to_it() {
    let (_run, view) = view();
    let host = format!("Host: {}\r\n", view.1);
    let (status, head, page) = send(&view, "GET /", &host);
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&page).contains("<html"), "{head}");
    for line in ["content-type: text/html; charset=utf-8", "cache-control: no-cache", "content-security-policy: default-src 'self'", "x-content-type-options: nosniff", "x-frame-options: deny", &format!("content-length: {}", page.len())] {
        assert!(head.contains(line), "{line}: {head}");
    }
    // The same page compressed for a browser that takes gzip, and its head alone.
    let (status, head, packed) = send(&view, "GET /", &format!("{host}Accept-Encoding: gzip, br\r\n"));
    assert!(status == 200 && head.contains("content-encoding: gzip") && packed.len() < page.len(), "{head}");
    let mut unpacked = Vec::new();
    flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut unpacked).unwrap();
    assert_eq!(unpacked, page);
    let (status, head, body) = send(&view, "HEAD /", &host);
    assert!(status == 200 && body.is_empty() && head.contains(&format!("content-length: {}", page.len())), "{head}");
    // A path outside the pages (or unknown: the page routes in the browser) is the index.
    for path in ["/../../../../etc/passwd", "/%2e%2e/secret", "/agents/7"] {
        assert_eq!(send(&view, &format!("GET {path}"), &host).2, page, "{path}");
    }
    // The API answers JSON; a name it does not have is an error, not a page.
    let (status, head, body) = send(&view, "GET /api/no-such-thing?x=1", &host);
    assert!(matches!(status, 404 | 503) && head.contains("content-type: application/json"), "{status} {head}");
    assert!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"].is_string());
}

#[test]
fn the_viewer_refuses_other_hosts_methods_and_targets() {
    let (_run, view) = view();
    let host = format!("Host: {}\r\n", view.1);
    let refused = |request: &str, headers: &str| {
        let (status, _, body) = send(&view, request, headers);
        (status, serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"].as_str().unwrap().to_owned())
    };
    // A page on another site that resolves its own name to this address is not answered.
    for headers in ["Host: evil.example\r\n".to_owned(), String::new(), format!("{host}Host: localhost\r\n"), "Host: user@localhost\r\n".to_owned()] {
        assert_eq!(refused("GET /", &headers), (403, "this viewer answers requests addressed to it".into()), "{headers:?}");
    }
    assert_eq!(send(&view, "GET /", "Host: localhost:1\r\n").0, 200);
    assert_eq!(refused("POST /api/map", &format!("{host}Content-Length: 0\r\n")), (405, "use GET or HEAD".into()));
    assert_eq!(refused("GET //evil.example/x", &host), (400, "invalid request target".into()));
}
