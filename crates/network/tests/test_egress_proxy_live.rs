//! Exercise the installed egress process and its policy over real sockets.
//! Run the ignored tests as root in a disposable VM with the proxy account present:
//! `MULTIPLET_LIVE_PROXY_TESTS=1 cargo test --test test_egress_proxy_live -- --ignored`.

use network::egress;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

fn enabled() -> bool {
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    let on = std::env::var("MULTIPLET_LIVE_PROXY_TESTS").as_deref() == Ok("1")
        && root && network::effects::getpwnam(egress::PROXY_USER).is_some();
    if !on {
        eprintln!("skipped: set MULTIPLET_LIVE_PROXY_TESTS=1 as root with the proxy account installed");
    }
    on
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

struct Live {
    _tmp: tempfile::TempDir,
    record: PathBuf,
    policy: PathBuf,
    port: u16,
    ca: PathBuf,
    /// the local server's port and the paths it was asked for (`Local.hits`)
    server_port: u16,
    hits: Arc<Mutex<Vec<String>>>,
}

static PROXY_PID: Mutex<i64> = Mutex::new(0);

extern "C" fn stop_proxy() {
    let pid = *PROXY_PID.lock().unwrap_or_else(|p| p.into_inner());
    if pid > 1 {
        // SAFETY: signals the one process this test started.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
}

fn set_policy(policy: &Path, entry: Value, ip: &str) {
    let mut vm = json!({"vm": "v"});
    vm.as_object_mut().unwrap().extend(entry.as_object().unwrap().clone());
    egress::write_policy(policy, &json!({"schema": egress::POLICY_SCHEMA, "vms": {ip: vm}})).unwrap();
    std::thread::sleep(Duration::from_millis(50));
}

/// Shared live proxy, started once. None when these tests must not run here.
fn live() -> Option<MutexGuard<'static, Live>> {
    static STATE: OnceLock<Option<Mutex<Live>>> = OnceLock::new();
    let state = STATE.get_or_init(|| {
        if !enabled() {
            return None;
        }
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap(); // the proxy's account reads the policy below it
        let network = root.join("network");
        let record = network.join(egress::EGRESS_DIR);
        let policy = network.join(egress::POLICY_FILE);
        std::fs::create_dir(&network).unwrap();
        set_policy(&policy, json!({"allow": ["example.com", "*.example.com"], "content": true}), "127.0.0.1");
        let port = free_port();
        let pid = egress::start_native_proxy(
            Path::new("launcher"), Path::new(env!("CARGO_BIN_EXE_multiplet-egress")),
            &root.join("ca"), "127.0.0.1", port as i64, &record, "fleet",
            &egress::ProxyStart {
                capture_content: false,
                log_path: root.join("proxy.log"),
                policy: Some(policy.as_os_str()),
                ..egress::ProxyStart::default()
            },
        )
        .unwrap();
        *PROXY_PID.lock().unwrap() = pid;
        // SAFETY: registers a plain function to run at process exit.
        unsafe { libc::atexit(stop_proxy) };
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        // `Local`: answers every GET with 200 "local" and keeps the path asked for.
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let server_port = server.local_addr().unwrap().port();
        let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = hits.clone();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                if let Some(path) = request.split_whitespace().nth(1) {
                    seen.lock().unwrap().push(path.to_string());
                }
                let _ = stream.write_all(b"HTTP/1.0 200 OK\r\n\r\nlocal");
            }
        });
        Some(Mutex::new(Live { ca: root.join("ca").join(egress::CA_CERT), _tmp: tmp, record, policy, port, server_port, hits }))
    });
    let live = state.as_ref().map(|m| m.lock().unwrap_or_else(|p| p.into_inner()))?;
    set_policy(&live.policy, json!({"allow": ["example.com", "*.example.com"], "content": true}), "127.0.0.1");
    live.hits.lock().unwrap().clear();
    Some(live)
}

impl Live {
    /// `(status, body)`: the status is None when no HTTP answer came back.
    fn fetch(&self, url: &str) -> (Option<i64>, Vec<u8>) {
        let out = Command::new("curl")
            .args([
                "-q",
                "-s",
                "--max-time",
                "20",
                "--noproxy",
                "",
                "--proxy",
                &format!("http://127.0.0.1:{}", self.port),
                "--cacert",
            ])
            .arg(&self.ca)
            .args(["-w", "\n%{http_code}", url])
            .output()
            .expect("curl is needed for the live proxy tests");
        let text = out.stdout;
        let split = text.iter().rposition(|b| *b == b'\n').unwrap_or(0);
        let code: i64 = String::from_utf8_lossy(&text[split..]).trim().parse().unwrap_or(0);
        if code == 0 {
            return (None, out.stderr);
        }
        (Some(code), text[..split].to_vec())
    }

    fn records(&self, name: &str) -> Vec<Value> {
        match std::fs::read_to_string(self.record.join(name)) {
            Ok(text) => text.lines().map(|l| serde_json::from_str(l).unwrap()).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }
}

fn online() -> bool {
    use std::net::ToSocketAddrs;
    ("example.com", 80).to_socket_addrs().is_ok_and(|addresses| any_reachable(addresses, |a| {
        std::net::TcpStream::connect_timeout(&a, Duration::from_secs(5)).is_ok()
    }))
}

fn any_reachable(addresses: impl Iterator<Item=std::net::SocketAddr>, probe: impl FnMut(std::net::SocketAddr)->bool) -> bool {
    addresses.into_iter().any(probe)
}

#[test]
fn online_tries_subsequent_addresses() {
    let addresses = ["192.0.2.1:80", "192.0.2.2:80"].map(|a| a.parse().unwrap());
    let mut attempts = Vec::new();
    assert!(any_reachable(addresses.into_iter(), |a| {
        attempts.push((a.ip().to_string(), a.port()));
        attempts.len() == 2
    }));
    assert_eq!(
        attempts,
        [("192.0.2.1".to_string(), 80), ("192.0.2.2".to_string(), 80)]
    );
}

fn empty_content(row: &Value) -> bool {
    row.get("content") == Some(&Value::Null)
}

#[test]
fn live_capture_distinguishes_missing_and_null_content() {
    assert!(!empty_content(&json!({})));
    assert!(empty_content(&json!({"content": null})));
}

fn contains(body: &[u8], needle: &str) -> bool {
    String::from_utf8_lossy(body).contains(needle)
}

#[test]
#[ignore]
fn test_a_host_off_the_allowlist_is_refused_before_any_connection() {
    let Some(live) = live() else { return };
    let (status, body) = live.fetch("http://example.org/");
    assert_eq!(status, Some(403));
    assert!(contains(&body, "allowlist"));
    let (status, _) = live.fetch(&format!("http://127.0.0.1:{}/x", live.server_port));
    assert_eq!(status, Some(403));
    assert!(live.hits().is_empty());
    let (status, _) = live.fetch("https://example.org/");
    assert_ne!(status, Some(200));
}

#[test]
#[ignore]
fn test_an_unlisted_client_is_refused() {
    let Some(live) = live() else { return };
    set_policy(&live.policy, json!({"allow": null, "content": false}), "10.0.0.9");
    let (status, _) = live.fetch("http://example.com/");
    assert_eq!(status, Some(403));
}

#[test]
#[ignore]
fn test_the_proxy_never_connects_to_this_host_or_a_private_address() {
    let Some(live) = live() else { return };
    set_policy(&live.policy, json!({"allow": null, "content": false}), "127.0.0.1");
    for url in [
        format!("http://127.0.0.1:{}/guard", live.server_port),
        format!("http://localhost:{}/guard", live.server_port),
        "http://10.255.255.1/".to_string(),
        "http://169.254.169.254/latest/meta-data/".to_string(),
    ] {
        let (status, _) = live.fetch(&url);
        assert_ne!(status, Some(200), "{url}");
    }
    assert!(live.hits().is_empty());
}

#[test]
#[ignore]
fn test_every_upstream_connection_has_a_record_a_refused_one_included() {
    let Some(live) = live() else { return };
    set_policy(&live.policy, json!({"allow": null, "content": false}), "127.0.0.1");
    let before = live.records(egress::CONNECTION_LOG).len();
    let (status, body) = live.fetch("http://10.255.255.1/");
    assert_ne!(status, Some(200));
    assert!(!contains(&body, "10.255.255.1 is not a public"));
    std::thread::sleep(Duration::from_millis(500));
    let refused = live.records(egress::CONNECTION_LOG)[before..].to_vec();
    assert!(!refused.is_empty() && refused.last().unwrap()["success"] == false, "{refused:?}");
    if !online() { return; }
    let (status, _) = live.fetch("https://example.com/");
    assert_eq!(status, Some(200));
    std::thread::sleep(Duration::from_secs(1)); // the upstream connection closes after the client's
    let request = live.records(egress::REQUEST_LOG).last().unwrap().clone();
    let carried = carried_records(&request, live.records(egress::CONNECTION_LOG)).unwrap();
    assert!(!carried.is_empty() && carried.last().unwrap()["success"] == true && carried.last().unwrap()["dst_port"] == 443, "{carried:?}");
}

#[test]
#[ignore]
fn test_allowed_hosts_and_content_capture_per_vm() {
    let Some(live) = live() else { return };
    if !online() {
        return;
    }
    let (status, _body) = live.fetch("https://example.com/");
    assert_eq!(status, Some(200));
    let (status, _) = live.fetch("http://www.example.com/");
    assert_eq!(status, Some(200));
    std::thread::sleep(Duration::from_millis(500));
    let requests = live.records(egress::REQUEST_LOG);
    assert!(requests.last().unwrap()["content"].as_object().is_some_and(|content| !content.is_empty()));
    set_policy(&live.policy, json!({"allow": ["example.com"], "content": false}), "127.0.0.1");
    let (status, _) = live.fetch("https://example.com/");
    assert_eq!(status, Some(200));
    std::thread::sleep(Duration::from_millis(500));
    let requests = live.records(egress::REQUEST_LOG);
    assert!(empty_content(requests.last().unwrap()));
}

fn carried_records(request: &Value, records: Vec<Value>) -> network::Result<Vec<Value>> {
    let mut carried = Vec::new();
    for record in records {
        let connection = request.get("connection").ok_or_else(|| network::Error::Key("connection".into()))?;
        if record.get("connection") == Some(connection) {
            carried.push(record);
        }
    }
    Ok(carried)
}

#[test]
fn missing_connection_key_returns_error() {
    assert!(carried_records(&json!({}), vec![json!({"success": true, "dst_port": 443})]).is_err());
}
