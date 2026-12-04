//! The harness's host in a test: the node's programs as this crate's test binaries,
//! the harness pool and /proc/sys in a temporary directory, the execution authority
//! published there, and the egress rules (the one privileged effect) recorded.

#![allow(dead_code)]

use harness::doc::{Fleet, NodeConfig};
use harness::errors::{Error, Result};
use harness::host::{Egress, Host, Programs};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub mod sibling;

/// The egress rules applied, as `uid group`.
#[derive(Default)]
pub struct Recorded(pub Mutex<Vec<String>>);

impl Egress for Recorded {
    fn apply(&self, uid: &str, group: &Path, _addresses: &network::network::AddressMap, _config: &NodeConfig, _spec: &Fleet) -> Result<()> {
        self.0.lock().unwrap().push(format!("{uid} {}", group.display()));
        Ok(())
    }
}

impl Recorded {
    pub fn calls(&self) -> Vec<String> { self.0.lock().unwrap().clone() }
}

/// A host whose pools and /proc/sys are below `root`.
pub fn host(root: &Path) -> (Host, Arc<Recorded>) {
    let egress = Arc::new(Recorded::default());
    // The node's package: its build record.
    let package = root.join("package");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("build.json"), r#"{"multiplet_commit":"test"}"#).unwrap();
    let host = Host {
        programs: Programs {
            launcher: "launcher".into(),
            vm_exec: "vm_exec".into(),
            outbox: "outbox_post".into(),
            image_worker: "image_validation_worker".into(),
            package,
            release: None,
        },
        harness_cg: root.join("harness"),
        proc_sys: root.join("proc-sys"),
        egress: egress.clone(),
        managed_cgroups: true,
    };
    (host, egress)
}

/// The same host, its executors this crate's own test binaries.
pub fn native(root: &Path) -> (Host, Arc<Recorded>) {
    let (mut host, egress) = host(root);
    host.programs.vm_exec = env!("CARGO_BIN_EXE_harness_vm_exec").into();
    host.programs.outbox = env!("CARGO_BIN_EXE_outbox_post").into();
    (host, egress)
}

/// Publish the fleet's execution authority (running) under the control root above
/// `work` (`<root>/projects/NAME`); the permission a start holds.
pub fn authorize(work: &Path, uid: &str) -> Value {
    let snapshot = json!({
        "version": 1, "mode": "managed", "uid": uid, "workspace": work, "generation": 1, "epoch": 1, "sequence": 1,
        "requested": "running", "effective": "running", "constraints": [], "layout_digest": "a".repeat(64),
        "vms": [], "bindings": {},
    });
    let home = work.parent().unwrap().parent().unwrap().join("fleet-control").join(work.file_name().unwrap());
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("execution-authority.json"), snapshot.to_string()).unwrap();
    json!({"version": 1, "epoch": 1, "generation": 1, "uid": uid, "workspace": work, "layout_digest": "a".repeat(64)})
}

/// A `Kind::Other` error.
pub fn other(message: &str) -> Error { Error::other(message) }

/// Keep the executing inode reachable by helper processes if Cargo relinks the test.
pub fn test_executable() -> PathBuf {
    format!("/proc/{}/exe", std::process::id()).into()
}

/// An Affordance binary in `dir` whose build record names `features`.
pub fn runtime(dir: &Path, features: &[&str]) -> String {
    let binary = dir.join("agents");
    std::fs::write(&binary, "affordance").unwrap();
    let digest = harness::system::sha256_hex(b"affordance");
    std::fs::write(dir.join("agents.build.json"), json!({"binary_sha256": digest, "vendor": {"runtime_features": features}}).to_string()).unwrap();
    binary.to_string_lossy().into_owned()
}

/// One runtime for a test binary's whole run, with provider options only.
pub fn provider_options_runtime() -> &'static str {
    static RUNTIME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        runtime(&dir, &["model_provider_options"])
    })
}

/// One runtime for a test binary's whole run, with every feature the harness asks about.
pub fn full_runtime() -> &'static str {
    static RUNTIME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        let mut features = vec!["model_provider_options", "run_command", "dedicated_worker"];
        features.extend(["anthropic", "responses"].iter().filter_map(|kind| harness::modelbackend::runtime_feature(kind)));
        runtime(&dir, &features)
    })
}

/// A request a stub server took.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub body: Vec<u8>,
}

/// An HTTP server on 127.0.0.1 that answers each request with `answer`: (status, body).
/// Status 0 holds the connection without answering (a server that never replies).
pub struct Stub {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Request>>>,
}

pub fn stub(answer: impl Fn(&Request) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Stub {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
    let (seen, answer) = (requests.clone(), Arc::new(answer));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (seen, answer) = (seen.clone(), answer.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 { return; }
                let mut parts = line.split_whitespace();
                let (method, path) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
                let (mut length, mut authorization) = (0, None);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" { break; }
                    let (name, value) = header.split_once(':').unwrap_or((&header, ""));
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.trim().parse().unwrap_or(0),
                        "authorization" => authorization = Some(value.trim().to_owned()),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let request = Request { method, path, authorization, body };
                seen.lock().unwrap().push(request.clone());
                let (status, reply) = answer(&request);
                if status == 0 {
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    return;
                }
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
                let _ = stream.write_all(&reply);
            });
        }
    });
    Stub { url, requests }
}

pub fn resolve_model(value: &serde_json::Value) -> harness::errors::Result<harness::doc::ResolvedModel> {
    harness::modelbackend::resolve(&harness::modelbackend::parse_profile(value)?)
}

/// Expected interpolation quoting for arbitrary stock-runtime fixtures.
pub fn escaped(value: &Value) -> Value {
    match value {
        Value::String(s) => s.replace('$', "$$").into(),
        Value::Array(a) => Value::Array(a.iter().map(escaped).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), escaped(v))).collect()),
        other => other.clone(),
    }
}
