//! The host driver over a real Unix socket: the bytes each request puts on the wire and
//! what each answer becomes, against a stub host that records what it receives.
use hostbase::doc::DocExt as _;
use hostbase::hostops::{DatasetsAction, Operation, Request};
use nodecore::{backends::Command, Value};
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

const W: &str = "/state/projects/0190aaaa-0000-7000-8000-000000000001";
const F: &str = "0190aaaa-0000-7000-8000-000000000001";
const OP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A host that answers each connection with the next of `answers` (None: never answers,
/// and holds the connection) and records each request body it read.
struct Host {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    worker: std::thread::JoinHandle<Vec<String>>,
}

/// "ECHO" answers the request itself.
fn host(answers: Vec<Option<&'static str>>) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("control.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let worker = std::thread::spawn(move || {
        let mut seen = vec![];
        let mut held = vec![];
        for answer in answers {
            let (mut client, _) = listener.accept().unwrap();
            let mut len = [0u8; 4];
            client.read_exact(&mut len).unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
            client.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            seen.push(body.clone());
            match answer {
                Some(answer) => {
                    let answer = if answer == "ECHO" { &body } else { answer };
                    client.write_all(&(answer.len() as u32).to_be_bytes()).unwrap();
                    client.write_all(answer.as_bytes()).unwrap();
                }
                None => held.push(client),
            }
        }
        if !held.is_empty() {
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        seen
    });
    Host { _dir: dir, socket, worker }
}

fn with_command<T>(socket: &Path, timeout: f64, body: impl FnOnce(&Command) -> T) -> T {
    body(&Command::new(socket, Some(timeout)))
}

/// A request of the host contract read from its fields, as the node's callers read theirs.
fn request(operation: &str, mut fields: serde_json::Value) -> Request {
    fields["protocol"] = json!(hostbase::hostops::PROTOCOL);
    fields["operation"] = json!(operation);
    serde_json::from_value(fields).unwrap()
}

fn failure(e: nodecore::Error) -> String {
    format!("{}: {}", e.class, e)
}

/// Every request the node sends its host, byte for byte (sorted keys, compact).
#[test]
fn each_request_puts_the_same_bytes_on_the_wire() {
    let h = host(vec![Some(r#"{"capabilities":["cold_stop","job_ended"]}"#), Some("{}"), Some("{}"), Some("{}"), Some("{}"),
        Some("{}"), Some("{}"), Some("{}"), Some("{}"), Some("{}"), Some("{}"), Some(r#"{"changed":true}"#),
        Some(r#"{"at":1.0,"healthy":true,"issues":[],"failed_agents":[],"vms":[],"runtime_alive":true}"#),
        Some(r#"{"status":"running","operation_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#)]);
    let digest = "a".repeat(64);
    let operation = json!({"protocol":"fleet-driver/v1alpha1","operation_id":OP,"operation":"start","workspace":W,
        "fleet_uid":"uid-123","spec":{"spec":{"vms":[],"agents":[]},"kind":"Fleet"},"payload":{},
        "policy":hostbase::hostops::POLICY,"generation":3});
    let operation: Operation = serde_json::from_value(operation).unwrap();
    with_command(&h.socket, 300.0, |c| {
        assert_eq!(c.capabilities().unwrap(), vec!["cold_stop", "job_ended"]);
        c.ask::<serde_json::Value>(&request("storage", json!({"action":"stopped","workspace":W,"fleet":F}))).unwrap();
        c.ask::<serde_json::Value>(&request("storage", json!({"action":"verified","workspace":W,"fleet":F,"archive":3}))).unwrap();
        c.ask::<serde_json::Value>(&request("storage", json!({"action":"forget","workspace":W,"fleet":F,"uid":"u-1","dry_run":true}))).unwrap();
        c.ask::<serde_json::Value>(&request("storage", json!({"action":"verify-forget","workspace":W,"fleet":F,"uid":"u-1","former":["/host/a","/host/b"]}))).unwrap();
        c.ask::<serde_json::Value>(&request("exports", json!({"action":"mount","workspace":W}))).unwrap();
        c.ask::<serde_json::Value>(&request("exports", json!({"action":"let-go","workspace":W}))).unwrap();
        c.ask::<serde_json::Value>(&request("images", json!({"action":"evict","tag":"sha256-abc"}))).unwrap();
        c.ask::<serde_json::Value>(&request("images", json!({"action":"status"}))).unwrap();
        c.datasets(DatasetsAction::Release, &digest).unwrap();
        c.datasets(DatasetsAction::Seal, &digest).unwrap();
        c.datasets(DatasetsAction::Image, &digest).unwrap();
        c.ask::<serde_json::Value>(&request("observe", json!({"workspace":W,"spec":{"kind":"Fleet","spec":{"vms":[]}},"fleet_uid":"uid-123","memory_after_seq":-1}))).unwrap();
        c.call(&operation).unwrap();
    });
    let mut sent = h.worker.join().unwrap();
    // `image` and `seal` carry a fresh operation id and the socket's deadline (monotonic).
    for body in &mut sent[10..12] {
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        let id = parsed["operation_id"].as_str().unwrap();
        assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()), "{body}");
        let deadline = parsed["deadline"].to_string();
        let remaining = parsed["deadline"].as_f64().unwrap() - kernel::clock::monotonic();
        assert!((0.0..=10.0).contains(&remaining), "{body}");
        *body = body.replacen(&deadline, "D", 1).replacen(id, "ID", 1);
    }
    // Nested keys sorted too.
    let policy: std::collections::BTreeMap<String, serde_json::Value> = serde_json::from_value(json!(hostbase::hostops::POLICY)).unwrap();
    let policy = serde_json::to_string(&policy).unwrap();
    let expected = [
        r#"{"operation":"capabilities","protocol":"fleet-driver/v1alpha1"}"#.to_owned(),
        format!(r#"{{"action":"stopped","fleet":"{F}","operation":"storage","protocol":"fleet-driver/v1alpha1","workspace":"{W}"}}"#),
        format!(r#"{{"action":"verified","archive":3,"fleet":"{F}","operation":"storage","protocol":"fleet-driver/v1alpha1","workspace":"{W}"}}"#),
        format!(r#"{{"action":"forget","dry_run":true,"fleet":"{F}","operation":"storage","protocol":"fleet-driver/v1alpha1","uid":"u-1","workspace":"{W}"}}"#),
        format!(r#"{{"action":"verify-forget","fleet":"{F}","former":["/host/a","/host/b"],"operation":"storage","protocol":"fleet-driver/v1alpha1","uid":"u-1","workspace":"{W}"}}"#),
        format!(r#"{{"action":"mount","operation":"exports","protocol":"fleet-driver/v1alpha1","workspace":"{W}"}}"#),
        format!(r#"{{"action":"let-go","operation":"exports","protocol":"fleet-driver/v1alpha1","workspace":"{W}"}}"#),
        r#"{"action":"evict","operation":"images","protocol":"fleet-driver/v1alpha1","tag":"sha256-abc"}"#.to_owned(),
        r#"{"action":"status","operation":"images","protocol":"fleet-driver/v1alpha1"}"#.to_owned(),
        format!(r#"{{"action":"release","digest":"{digest}","operation":"datasets","protocol":"fleet-driver/v1alpha1"}}"#),
        format!(r#"{{"action":"seal","deadline":D,"digest":"{digest}","operation":"datasets","operation_id":"ID","protocol":"fleet-driver/v1alpha1"}}"#),
        format!(r#"{{"action":"image","deadline":D,"digest":"{digest}","operation":"datasets","operation_id":"ID","protocol":"fleet-driver/v1alpha1"}}"#),
        format!(r#"{{"fleet_uid":"uid-123","memory_after_seq":-1,"operation":"observe","protocol":"fleet-driver/v1alpha1","spec":{{"kind":"Fleet","spec":{{"vms":[]}}}},"workspace":"{W}"}}"#),
        format!(r#"{{"fleet_uid":"uid-123","generation":3,"operation":"start","operation_id":"{OP}","payload":{{}},"policy":{policy},"protocol":"fleet-driver/v1alpha1","spec":{{"kind":"Fleet","spec":{{"agents":[],"vms":[]}}}},"workspace":"{W}"}}"#),
    ];
    assert_eq!(sent.len(), expected.len());
    for (sent, expected) in sent.iter().zip(&expected) {
        assert_eq!(sent, expected);
    }
}

/// What each refusal the host answers becomes.
#[test]
fn each_refusal_becomes_its_error() {
    let answers = [
        (r#"{"error":"a stop won","code":"stop_preempted"}"#, "StopPreempted: a stop won"),
        (r#"{"error":"NFS down","code":"unavailable"}"#, "Unavailable: NFS down"),
        (r#"{"error":"slow","code":"unavailable","cause":"host_timeout"}"#, "HostTimeout: slow"),
        (r#"{"error":"no","code":"gate_refused","cause":"budget"}"#, "GateRefused: no"),
        (r#"{"error":"no","code":"gate_refused"}"#, "GateRefused: no"),
        (r#"{"error":"old","code":"not_resumable"}"#, "NotResumable: old"),
        (r#"{"error":"full","code":"capacity"}"#, "Capacity: full"),
        (r#"{"error":"odd","code":"other"}"#, "ProviderFailure: driver error: odd"),
        (r#"{"error":"bare"}"#, "ProviderFailure: driver error: bare"),
        (r#"["not","a","mapping"]"#, r#"ProviderFailure: driver error: ["not","a","mapping"]"#),
        ("5", "ProviderFailure: driver error: 5"),
    ];
    let h = host(answers.iter().map(|(a, _)| Some(a.to_owned())).collect());
    with_command(&h.socket, 300.0, |c| {
        for (answer, expected) in answers {
            let e = c.ask::<serde_json::Value>(&request("exports", json!({"action":"mount","workspace":W}))).unwrap_err();
            let cause = e.attrs.get("cause").map(|c| c.str());
            assert_eq!(failure(e), expected, "{answer}");
            if answer.contains("budget") {
                assert_eq!(cause.as_deref(), Some("budget"));
            }
        }
    });
    h.worker.join().unwrap();
}

/// An operation's answer: pending (with its detail, or the operation's), a receipt for
/// another operation or a state the operation does not end in, or superseded.
#[test]
fn an_operation_answer_is_pending_completed_or_refused() {
    let answers = [
        format!(r#"{{"status":"pending","operation_id":"{OP}","detail":"booting"}}"#),
        format!(r#"{{"status":"pending","operation_id":"{OP}"}}"#),
        format!(r#"{{"status":"stopped","operation_id":"{OP}"}}"#),
        r#"{"status":"running","operation_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#.to_owned(),
        r#"{"status":"running"}"#.to_owned(),
        format!(r#"{{"status":"stopped","operation_id":"{OP}","disposition":"superseded","extra":[1,2]}}"#),
        r#"{"operation_id":"x"}"#.to_owned(),
    ];
    let h = host(answers.iter().map(|a| Some(&*a.clone().leak())).collect());
    let start = json!({"protocol":"fleet-driver/v1alpha1","operation_id":OP,"operation":"start","workspace":W,
        "fleet_uid":"uid-123","spec":{"spec":{"vms":[],"agents":[]},"kind":"Fleet"},"payload":{},
        "policy":hostbase::hostops::POLICY,"generation":3});
    let start: Operation = serde_json::from_value(start).unwrap();
    let mismatch = "ControlError: driver response lacks a matching operation receipt or completed state";
    with_command(&h.socket, 300.0, |c| {
        let e = c.call(&start).unwrap_err();
        assert_eq!((e.class.as_str(), e.args.clone()), ("Pending", vec![Value::from("booting")]));
        let e = c.call(&start).unwrap_err();
        assert_eq!((e.class.as_str(), e.args.clone()), ("Pending", vec![Value::from("start in progress")]));
        assert_eq!(failure(c.call(&start).unwrap_err()), mismatch);
        assert_eq!(failure(c.call(&start).unwrap_err()), mismatch);
        assert_eq!(failure(c.call(&start).unwrap_err()), mismatch);
        let done = c.call(&start).unwrap();
        // The answer as the host wrote it (key order aside).
        assert_eq!(serde_json::to_value(&done).unwrap(),
            json!({"status":"stopped","operation_id":OP,"disposition":"superseded","extra":[1,2]}));
        assert_eq!(c.call(&start).unwrap_err().class, "ContractError");
    });
    h.worker.join().unwrap();
}

/// A host that does not answer in time is a host timeout (with the socket's own wait in
/// its text); a socket nobody listens on, an unavailable host.
#[test]
fn a_silent_or_absent_host() {
    let h = host(vec![None]);
    with_command(&h.socket, 1.0, |c| {
        let e = c.ask::<serde_json::Value>(&request("exports", json!({"action":"mount","workspace":W}))).unwrap_err();
        assert_eq!(failure(e), "HostTimeout: host agent did not answer within 30 s");
    });
    h.worker.join().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("control.sock");
    with_command(&absent, 300.0, |c| {
        let e = c.ask::<serde_json::Value>(&request("exports", json!({"action":"mount","workspace":W}))).unwrap_err();
        assert_eq!(failure(e), "Unavailable: driver exited 1: host agent unavailable: [Errno 2] No such file or directory");
    });
}

/// Text and numbers in a request reach the host and come back as written: non-ASCII and
/// control characters, an integer wider than 64 bits.
#[test]
fn text_and_wide_numbers_cross_the_socket_as_written() {
    let h = host(vec![Some("ECHO")]);
    let spec = json!({"kind":"Fleet","spec":{"command":"snow \u{96ea}\n","seed":1237940039285380274899124224u128}});
    let reply = with_command(&h.socket, 10.0, |c| {
        c.ask::<serde_json::Value>(&request("observe", json!({"workspace":W,"spec":spec,"fleet_uid":"u","memory_after_seq":0}))).unwrap()
    });
    h.worker.join().unwrap();
    assert_eq!(reply["spec"], spec);
    assert_eq!(reply["spec"]["spec"]["seed"].to_string(), "1237940039285380274899124224");
    assert_eq!(reply["spec"]["spec"]["command"], "snow \u{96ea}\n");
}
