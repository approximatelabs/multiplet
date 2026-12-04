// This integration-test process owns its proxy environment.
use multiplet_cli::client::{self, Client};
use multiplet_kernel::fetch::Request;
use std::{
    env,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::fd::AsRawFd,
    sync::Mutex,
    thread,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn clear_proxy_env() {
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().to_lowercase().ends_with("_proxy") || name == "REQUEST_METHOD" {
            env::remove_var(name);
        }
    }
}

#[test]
fn proxy_selection_respects_cgi_guard_and_no_proxy() {
    let _guard = ENV_LOCK.lock().unwrap();
    let cases: &[(&str, &[(&str, &str)], &str)] = &[
        (
            "127.0.0.1",
            &[("REQUEST_METHOD", "GET"), ("HTTP_PROXY", "@proxy@")],
            "origin",
        ),
        (
            "::1",
            &[("http_proxy", "@proxy@"), ("NO_PROXY", "[::1]")],
            "origin",
        ),
        (
            "::1",
            &[("http_proxy", "@proxy@"), ("NO_PROXY", "::1")],
            "origin",
        ),
        (
            "127.0.0.1",
            &[("http_proxy", "@proxy@"), ("REQUEST_METHOD", "GET")],
            "proxy",
        ),
        (
            "127.0.0.1",
            &[("HTTP_PROXY", "@proxy@"), ("http_proxy", "")],
            "origin",
        ),
        (
            "127.0.0.1",
            &[("HTTP_PROXY", "@proxy@")],
            "proxy",
        ),
    ];
    for &(host, vars, expected) in cases {
        clear_proxy_env();
        let origin = TcpListener::bind((host, 0)).unwrap();
        let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/", origin.local_addr().unwrap());
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        for &(name, val) in vars {
            env::set_var(name, val.replace("@proxy@", &proxy_url));
        }
        let server = thread::spawn(move || {
            let listeners = [origin, proxy];
            let mut fds = listeners.each_ref().map(|l| libc::pollfd {
                fd: l.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            assert_eq!(unsafe { libc::poll(fds.as_mut_ptr(), 2, 5000) }, 1);
            let idx = fds.iter().position(|f| f.revents != 0).unwrap();
            let mut stream = BufReader::new(listeners[idx].accept().unwrap().0);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            write!(
                stream.get_mut(),
                "HTTP/1.0 200 OK\r\n\r\n{}",
                ["origin", "proxy"][idx]
            )
            .unwrap();
        });
        let mut response = client::open(&Request::get(url), 5).unwrap();
        let body = client::read(&mut response, None).unwrap();
        server.join().unwrap();
        assert_eq!(body, expected.as_bytes(), "{vars:?}");
    }
}

#[test]
fn non_loopback_http_target_routes_through_http_proxy() {
    let _guard = ENV_LOCK.lock().unwrap();
    clear_proxy_env();
    let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    env::set_var("HTTP_PROXY", &proxy_url);

    let server = thread::spawn(move || {
        let mut stream = BufReader::new(proxy.accept().unwrap().0);
        let mut first_line = String::new();
        stream.read_line(&mut first_line).unwrap();
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        write!(stream.get_mut(), "HTTP/1.0 200 OK\r\n\r\nproxy").unwrap();
        first_line
    });

    let mut response = client::open(&Request::get("http://example.invalid/ping"), 5).unwrap();
    let body = client::read(&mut response, None).unwrap();
    let first_line = server.join().unwrap();
    assert_eq!(body, b"proxy");
    assert!(
        first_line.starts_with("GET http://example.invalid/ping HTTP/"),
        "expected proxy-form request line, got {first_line:?}"
    );
}

#[test]
fn authenticated_loopback_bypasses_http_proxy() {
    let _guard = ENV_LOCK.lock().unwrap();
    let token = "node-admin-secret-token";

    for (bind_host, endpoint_host) in [
        ("127.0.0.1", "127.0.0.1"),
        ("127.0.0.1", "localhost"),
        ("::1", "[::1]"),
    ] {
        for proxy_var in ["HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
            clear_proxy_env();
            let origin = TcpListener::bind((bind_host, 0)).unwrap();
            let port = origin.local_addr().unwrap().port();
            let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
            env::set_var(proxy_var, &proxy_url);

            let server = thread::spawn(move || {
                let listeners = [origin, proxy];
                let mut fds = listeners.each_ref().map(|l| libc::pollfd {
                    fd: l.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                assert_eq!(unsafe { libc::poll(fds.as_mut_ptr(), 2, 5000) }, 1);
                let idx = fds.iter().position(|f| f.revents != 0).unwrap();
                let mut stream = BufReader::new(listeners[idx].accept().unwrap().0);
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    headers.push(line);
                }
                write!(
                    stream.get_mut(),
                    "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{{\"via\":\"{}\"}}",
                    ["origin", "proxy"][idx]
                )
                .unwrap();
                (idx, headers)
            });

            let base = format!("http://{endpoint_host}:{port}");
            let cli = Client::new(&base, token).unwrap();
            let reply: serde_json::Value = cli.send("GET", "/status", None, &[]).unwrap();
            let (idx, headers) = server.join().unwrap();
            assert_eq!(
                idx, 0,
                "Client sent authenticated loopback request to proxy via {proxy_var} for {base}"
            );
            assert_eq!(reply["via"], "origin");
            assert!(
                headers.iter().any(|h| h
                    .to_ascii_lowercase()
                    .starts_with(&format!("authorization: bearer {token}"))),
                "origin did not receive bearer token: {headers:?}"
            );
        }
    }

    // Defense-in-depth: raw `client::open` with an Authorization header to plaintext loopback
    // must also bypass HTTP_PROXY/http_proxy/ALL_PROXY.
    for proxy_var in ["HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
        clear_proxy_env();
        let origin = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/", origin.local_addr().unwrap());
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        env::set_var(proxy_var, &proxy_url);

        let server = thread::spawn(move || {
            let listeners = [origin, proxy];
            let mut fds = listeners.each_ref().map(|l| libc::pollfd {
                fd: l.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            assert_eq!(unsafe { libc::poll(fds.as_mut_ptr(), 2, 5000) }, 1);
            let idx = fds.iter().position(|f| f.revents != 0).unwrap();
            let mut stream = BufReader::new(listeners[idx].accept().unwrap().0);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            write!(
                stream.get_mut(),
                "HTTP/1.0 200 OK\r\n\r\n{}",
                ["origin", "proxy"][idx]
            )
            .unwrap();
        });

        let mut req = Request::get(url);
        req.headers
            .insert("Authorization".into(), format!("Bearer {token}"));
        let mut response = client::open(&req, 5).unwrap();
        let body = client::read(&mut response, None).unwrap();
        server.join().unwrap();
        assert_eq!(
            body, b"origin",
            "authenticated raw request hit proxy via {proxy_var}"
        );
    }
}
