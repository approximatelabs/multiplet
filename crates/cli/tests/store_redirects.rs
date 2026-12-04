use multiplet_cli::transfer;
use sha2::Digest;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    thread,
};

#[test]
fn store_fetch_follows_bounded_redirects_and_refuses_loops() {
    let cases: &[(&str, &[&str], &[&str], bool)] = &[
        ("follows_location", &["/new"], &["/start", "/new"], false),
        (
            "bounded_cycle",
            &[
                "/0", "/1", "/2", "/3", "/0", "/1", "/2", "/3", "/0", "/1", "/2", "/3",
            ],
            &[
                "/start", "/0", "/1", "/2", "/3", "/0", "/1", "/2", "/3", "/0", "/1", "/2", "/3",
            ],
            false,
        ),
        (
            "infinite_loop",
            &["/repeat", "/repeat", "/repeat", "/repeat", "/repeat"],
            &["/start", "/repeat", "/repeat", "/repeat", "/repeat"],
            true,
        ),
    ];
    for &(name, locations, expected, should_fail) in cases {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let locations: Vec<String> = locations.iter().map(|s| (*s).to_owned()).collect();
        let peer = thread::spawn(move || {
            let mut paths = vec![];
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut line = String::new();
                if stream.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                paths.push(line.split_whitespace().nth(1).unwrap().to_string());
                loop {
                    line.clear();
                    if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if let Some(location) = locations.get(paths.len() - 1) {
                    write!(
                        stream.get_mut(),
                        "HTTP/1.0 302 Moved\r\nLocation: {location}\r\n\r\n",
                    )
                    .unwrap();
                } else {
                    stream
                        .get_mut()
                        .write_all(b"HTTP/1.0 200 OK\r\n\r\nx")
                        .unwrap();
                }
            }
            paths
        });
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("data");
        let result = transfer::fetch(&format!("http://{addr}/start"),
            &path,
            1,
            &mut sha2::Sha256::new(),
        );
        drop(TcpStream::connect(addr).unwrap());
        let got = peer.join().unwrap();
        assert_eq!(got, expected, "{name}");
        if should_fail {
            let err = result.unwrap_err();
            assert!(err.message.contains("redirect"), "{name}: {}", err.message);
        } else {
            result.unwrap();
            assert_eq!(std::fs::read(path).unwrap(), b"x", "{name}");
        }
    }
}

#[test]
fn store_redirect_strips_authorization_headers() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let mut seen_headers: Vec<Vec<String>> = vec![];
        for (idx, stream) in listener.incoming().take(2).enumerate() {
            let mut stream = BufReader::new(stream.unwrap());
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            let mut headers = vec![];
            loop {
                line.clear();
                if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                headers.push(line.trim().to_string());
            }
            seen_headers.push(headers);
            if idx == 0 {
                write!(
                    stream.get_mut(),
                    "HTTP/1.0 302 Found\r\nLocation: http://{addr}/target\r\n\r\n",
                )
                .unwrap();
            } else {
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.0 200 OK\r\n\r\nok")
                    .unwrap();
            }
        }
        seen_headers
    });

    let mut req = transfer::request(&format!("http://{addr}/start")).unwrap();
    req.headers.insert("Authorization".into(), "Bearer secret-token".into());
    req.headers.insert("Proxy-Authorization".into(), "Basic c2VjcmV0".into());
    req.headers.insert("Range".into(), "bytes=0-1".into());
    let mut reply = transfer::open(&req).unwrap();
    assert_eq!(reply.status, 200);
    let body = multiplet_cli::client::read(&mut reply, None).unwrap();
    assert_eq!(body, b"ok");

    let seen = peer.join().unwrap();
    assert_eq!(seen.len(), 2);
    // Initial request carried headers; redirected request stripped Authorization & Proxy-Authorization.
    assert!(seen[0].iter().any(|h| h.to_ascii_lowercase().starts_with("authorization:")));
    assert!(!seen[1].iter().any(|h| h.to_ascii_lowercase().starts_with("authorization:")), "leaked Authorization: {:?}", seen[1]);
    assert!(!seen[1].iter().any(|h| h.to_ascii_lowercase().starts_with("proxy-authorization:")), "leaked Proxy-Authorization: {:?}", seen[1]);
    assert!(seen[1].iter().any(|h| h.to_ascii_lowercase().starts_with("range:")), "Range should be preserved: {:?}", seen[1]);
}
