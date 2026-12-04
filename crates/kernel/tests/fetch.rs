#![cfg(feature = "fetch")]
use multiplet_kernel::fetch::{urlopen, ErrorKind, Request};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(3);

fn peer(
    response: Vec<u8>,
) -> (
    TcpListener,
    u16,
    impl FnOnce() -> std::thread::JoinHandle<String>,
) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = listener.try_clone().unwrap();
    (listener, port, move || {
        std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(&mut socket);
            loop {
                let size = reader.read_line(&mut request).unwrap();
                assert_ne!(size, 0);
                if request.ends_with("\r\n\r\n") {
                    break;
                }
            }
            if request.starts_with("POST") {
                let mut body = [0; 2];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
            }
            socket.write_all(&response).unwrap();
            request.to_ascii_lowercase()
        })
    })
}

/// Generate an ephemeral self-signed certificate and private key for `example.test`.
fn ephemeral_tls_pair() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("peer.pem");
    let key = dir.path().join("peer.key");
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=example.test",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-addext",
            "keyUsage=critical,digitalSignature,keyEncipherment",
            "-addext",
            "extendedKeyUsage=serverAuth",
            "-addext",
            "subjectAltName=DNS:example.test",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            cert.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("openssl is required to generate the ephemeral test certificate");
    assert!(status.success(), "openssl req failed: {status}");
    (dir, cert, key)
}

/// Tests that set proxy variables run again in a process of their own; true in that one.
fn isolated(test: &str) -> bool {
    const CHILD: &str = "MULTIPLET_FETCH_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let (_guard, cert, key) = ephemeral_tls_pair();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_string_lossy().to_lowercase().ends_with("_proxy")) {
        child.env_remove(name);
    }
    assert!(
        child
            .args(["--exact", test])
            .env(CHILD, "1")
            .env("SSL_CERT_FILE", &cert)
            .env("MULTIPLET_FETCH_TEST_KEY", &key)
            .status()
            .unwrap()
            .success()
    );
    false
}

#[test]
fn redirects_return_the_response_without_forwarding_credentials() {
    let collector = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let target = collector.local_addr().unwrap();
    let reply =
        format!("HTTP/1.1 302 Found\r\nLocation: http://{target}/\r\nContent-Length: 0\r\n\r\n");
    let (_, port, serve) = peer(reply.into_bytes());
    let handler = serve();
    let mut request = Request::get(format!("http://127.0.0.1:{port}/v1"));
    request.method = "POST".into();
    request.data = Some(b"{}".into());
    request
        .headers
        .insert("Authorization".into(), "Bearer secret".into());
    let error = urlopen(&request, TIMEOUT, Some("127.0.0.1")).err().unwrap();
    assert_eq!(error.kind, ErrorKind::HttpStatus);
    assert_eq!(error.response.unwrap().status, 302);
    assert!(handler
        .join()
        .unwrap()
        .contains("authorization: bearer secret\r\n"));
    collector.set_nonblocking(true).unwrap();
    assert_eq!(
        collector.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn pinned_address_bypasses_proxies_and_retains_the_host() {
    if !isolated("pinned_address_bypasses_proxies_and_retains_the_host") {
        return;
    }
    // Nothing listens where the environment points.
    std::env::set_var("http_proxy", "http://127.0.0.1:1");
    let (_, port, serve) = peer(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
    let handler = serve();
    let request = Request::get(format!("http://name.invalid:{port}/x"));
    let mut response = urlopen(&request, TIMEOUT, Some("127.0.0.1")).unwrap();
    assert_eq!(response.read_bytes(None).unwrap(), b"ok");
    assert!(handler.join().unwrap().contains(&format!("host: name.invalid:{port}\r\n")));
}

#[test]
fn http_proxy_receives_the_absolute_request_url() {
    if !isolated("http_proxy_receives_the_absolute_request_url") {
        return;
    }
    let (_, port, serve) = peer(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno".to_vec());
    let handler = serve();
    std::env::set_var("http_proxy", format!("http://127.0.0.1:{port}"));
    let mut error = urlopen(&Request::get("http://name.invalid/x"), TIMEOUT, None).err().unwrap();
    let response = error.response.as_mut().unwrap();
    assert_eq!(response.status, 403);
    assert_eq!(response.read_bytes(None).unwrap(), b"no");
    assert!(handler.join().unwrap().starts_with("get http://name.invalid/x "));
}

#[test]
fn a_refused_tunnel_is_an_error_and_the_proxy_never_sees_the_request() {
    if !isolated("a_refused_tunnel_is_an_error_and_the_proxy_never_sees_the_request") {
        return;
    }
    for status in [403, 407, 502, 503] {
        let reply = format!("HTTP/1.1 {status} Rejected\r\nContent-Length: 0\r\n\r\n");
        let (_, port, serve) = peer(reply.into_bytes());
        let handler = serve();
        std::env::set_var("https_proxy", format!("http://user:p%40ss@127.0.0.1:{port}"));
        let mut request = Request::get("https://name.invalid:80/x");
        request.headers.insert("Authorization".into(), "Bearer secret".into());
        let error = urlopen(&request, TIMEOUT, None).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Connection, "{error}");
        assert!(error.response.is_none());
        let seen = handler.join().unwrap();
        assert!(seen.starts_with("connect name.invalid:80 http/1.1\r\n"), "{seen}");
        assert!(seen.contains("proxy-authorization: basic dxnlcjpwqhnz\r\n"), "{seen}");
        assert!(!seen.contains("bearer secret"), "{seen}");
    }
}

#[test]
fn malformed_request_headers_and_truncated_bodies_are_errors() {
    let (listener, port, serve) = peer(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi".to_vec());
    let mut request = Request::get(format!("http://127.0.0.1:{port}/"));
    request
        .headers
        .insert("X-Test".into(), "first\r\nsecond".into());
    assert!(urlopen(&request, TIMEOUT, Some("127.0.0.1")).is_err());
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    listener.set_nonblocking(false).unwrap();
    request.headers.clear();
    let handler = serve();
    let mut response = urlopen(&request, TIMEOUT, Some("127.0.0.1")).unwrap();
    assert!(response.read_bytes(None).is_err());
    handler.join().unwrap();
}

#[test]
fn tls_checks_the_url_hostname_with_pinning_and_proxy_tunnels() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    if !isolated("tls_checks_the_url_hostname_with_pinning_and_proxy_tunnels") {
        return;
    }
    let cert = std::env::var("SSL_CERT_FILE").unwrap();
    let key = std::env::var("MULTIPLET_FETCH_TEST_KEY").unwrap();
    let config = std::sync::Arc::new(
        rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_file(&cert).unwrap()],
                PrivateKeyDer::from_pem_file(&key).unwrap(),
            )
            .unwrap(),
    );
    let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = server.local_addr().unwrap().port();
    let worker = std::thread::spawn(move || {
        for (proxied, host, succeeds) in [
            (false, "example.test", true),
            (false, "wrong.test", false),
            (true, "example.test", true),
            (true, "wrong.test", false),
        ] {
            let (mut socket, _) = server.accept().unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            if proxied {
                let mut reader = BufReader::new(&mut socket);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                }
                assert!(
                    head.starts_with(&format!("CONNECT {host}:{port} HTTP/1.1\r\n")),
                    "{head}"
                );
                socket
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .unwrap();
            }
            let session = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut stream = rustls::StreamOwned::new(session, socket);
            let mut request = [0; 512];
            let result = stream.read(&mut request);
            assert_eq!(result.is_ok(), succeeds);
            if succeeds {
                assert!(request[..result.unwrap()].starts_with(b"GET /path?q=2 HTTP/1.1\r\n"));
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n1\r\n!\r\n0\r\n\r\n")
                    .unwrap();
            }
        }
    });
    let request = Request::get(format!("https://example.test:{port}/path?q=2#discarded"));
    assert_eq!(
        urlopen(&request, TIMEOUT, Some("127.0.0.1"))
            .unwrap()
            .read_bytes(None)
            .unwrap(),
        b"ok!"
    );
    let wrong_host = Request::get(format!("https://wrong.test:{port}/"));
    assert!(urlopen(&wrong_host, TIMEOUT, Some("127.0.0.1")).is_err());
    std::env::set_var("https_proxy", format!("http://127.0.0.1:{port}"));
    let mut response = urlopen(&request, TIMEOUT, None).unwrap();
    assert_eq!(response.read_bytes(Some(1)).unwrap(), b"o");
    assert_eq!(response.read_bytes(None).unwrap(), b"k!");
    assert!(urlopen(&wrong_host, TIMEOUT, None).is_err());
    worker.join().unwrap();
}
