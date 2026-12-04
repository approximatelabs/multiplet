//! CA generation, audit logs and the native egress launch.

mod common;

use network::effects::RunOpts;
use network::egress::{self, ConnectionFields, EgressLog, RequestFields};
use network::mp_addon;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

// --------------------------------------------------------------------------- CA generation

/// A CA directory, or none when openssl is not installed.
fn confdir() -> Option<(tempfile::TempDir, PathBuf)> {
    let found = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join("openssl").is_file()))
        .unwrap_or(false);
    if !found {
        eprintln!("skipped: openssl is required for CA generation");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let confdir = dir.path().join("ca");
    Some((dir, confdir))
}

fn text(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn test_generates_a_ca_certificate_and_private_key() {
    use std::os::unix::fs::MetadataExt;
    let Some((_dir, confdir)) = confdir() else { return };
    let result = egress::generate_native_ca(&confdir).unwrap();
    let (combined, cert) = (PathBuf::from(&result.combined), PathBuf::from(&result.cert));
    assert!(combined.exists() && cert.exists());
    // The shipped cert is public-only; the combined file also holds the key.
    assert!(!text(&cert).contains("PRIVATE KEY"));
    assert!(text(&combined).contains("PRIVATE KEY"));
    assert!(text(&combined).contains("BEGIN CERTIFICATE"));
    // The combined (secret) file must not be world-readable.
    assert_eq!(std::fs::metadata(&combined).unwrap().mode() & 0o077, 0);
    assert!(result.fingerprint_sha256.len() == 64 && result.fingerprint_sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
}

#[test]
fn test_certificate_is_a_real_ca() {
    let Some((_dir, confdir)) = confdir() else { return };
    let result = egress::generate_native_ca(&confdir).unwrap();
    let shown = network::effects::run(
            &common::sv(&[
                "openssl",
                "x509",
                "-in",
                result.cert.to_str().unwrap(),
                "-noout",
                "-text",
            ]),
            &RunOpts::new(),
        )
        .unwrap();
    assert!(shown.contains("CA:TRUE"));
    assert!(shown.contains("Certificate Sign"));
}

#[test]
fn test_generation_is_idempotent() {
    let Some((_dir, confdir)) = confdir() else { return };
    let first = egress::generate_native_ca(&confdir).unwrap();
    let combined_before = text(&first.combined);
    let second = egress::generate_native_ca(&confdir).unwrap();
    // A second call must not mint a new CA: guests already trust the first.
    assert_eq!(first.fingerprint_sha256, second.fingerprint_sha256);
    assert_eq!(combined_before, text(&second.combined));
}

#[test]
fn test_confdir_layout_is_populated() {
    let Some((_dir, confdir)) = confdir() else { return };
    egress::generate_native_ca(&confdir).unwrap();
    for name in [egress::CA_COMBINED, egress::CA_CERT] {
        assert!(confdir.join(name).exists(), "{name}");
    }
}

#[test]
fn test_stale_temp_files_from_crash_do_not_lock_out_ca_generation() {
    let Some((_dir, confdir)) = confdir() else { return };
    std::fs::create_dir_all(&confdir).unwrap();
    // Simulate a prior crash that left fixed temp filenames behind.
    std::fs::write(confdir.join("ca-key.tmp.pem"), b"stale key").unwrap();
    std::fs::write(confdir.join("ca-cert.tmp.pem"), b"stale cert").unwrap();
    let result = egress::generate_native_ca(&confdir).unwrap();
    assert!(result.combined.exists() && result.cert.exists());
    assert!(text(&result.combined).contains("PRIVATE KEY"));
    assert!(text(&result.cert).contains("BEGIN CERTIFICATE"));
}

// --------------------------------------------------------------------------- Proxy port

#[test]
fn test_port_is_stable_and_per_slot() {
    assert_eq!(egress::proxy_port(0).unwrap(), egress::PROXY_PORT_BASE);
    assert_eq!(egress::proxy_port(130).unwrap(), egress::PROXY_PORT_BASE + 130);
    assert_ne!(egress::proxy_port(1).unwrap(), egress::proxy_port(2).unwrap());
}

#[test]
fn test_out_of_range_slot_is_rejected() {
    for bad in [-1, 1000] {
        assert!(matches!(egress::proxy_port(bad).unwrap_err().underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)), "{bad}");
    }
}

// --------------------------------------------------------------------------- Proxy argv

#[test]
fn test_argv_points_the_proxy_at_the_ca_and_listener() {
    let argv = egress::proxy_argv(Path::new("/bin/multiplet-egress"), Path::new("/conf"), "0.0.0.0", 28130);
    let separator = argv.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(&argv[separator + 1..], ["/bin/multiplet-egress", "/conf", "0.0.0.0", "28130"]);
}

#[test]
fn test_a_streamed_body_is_not_stored_as_an_empty_one() {
    let directory = tempfile::tempdir().unwrap();
    let mut log = EgressLog::new(directory.path(), "fleetuid", true).unwrap();
    let row = log
        .write_request(
            &RequestFields {
                vm: Some("10.130.1.2".into()), connection: "c1".into(), method: "GET".into(), url: "https://example.com/big".into(),
                host: "example.com".into(), status: Some(200), start: Some(1.0), end: Some(1.2),
                request_bytes: 0, response_bytes: 5u64 << 30, ..RequestFields::default()
            },
            Some(b""),
            None,
            None,
        )
        .unwrap();
    let row = json!(row);
    assert_eq!(row["content"].as_object().unwrap().keys().collect::<Vec<_>>(), ["request"]);
    assert_eq!(row["response_bytes"], json!(5u64 << 30));
}

fn value<'a>(env: &'a [(String, String)], key: &str) -> &'a str {
    &env.iter().find(|(k, _)| k == key).unwrap().1
}

#[test]
fn test_env_carries_log_location_and_content_toggle() {
    let env = egress::proxy_env("/rec", "fleetuid", false, None, None);
    assert_eq!(value(&env, "MULTIPLET_EGRESS_RECORD_DIR"), "/rec");
    assert_eq!(value(&env, "MULTIPLET_EGRESS_FLEET"), "fleetuid");
    assert_eq!(value(&env, "MULTIPLET_EGRESS_CAPTURE_CONTENT"), "0");
    assert_eq!(value(&egress::proxy_env("/r", "f", true, None, None), "MULTIPLET_EGRESS_CAPTURE_CONTENT"), "1");
}

// --------------------------------------------------------------------------- Upstream source bind
// The proxy binds upstream egress to the configured secondary source IP.

#[test]
fn test_binding_is_off_unless_configured() {
    if std::env::var_os("NETWORK_STALE_ENV_FIXTURE").is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "test_binding_is_off_unless_configured"])
            .env("NETWORK_STALE_ENV_FIXTURE","1").env(egress::EGRESS_SOURCE_IP_ENV,"192.0.2.9").status().unwrap().success());
        return;
    }
    assert_eq!(std::env::var(egress::EGRESS_SOURCE_IP_ENV).unwrap(), "192.0.2.9");
    assert_eq!(egress::egress_source_ip(), None);
    // egressSourceIp is imported into network.egress_source_ip
    let under = |p: Value| multiplet_config::with(multiplet_config::from_platform(&p).0, egress::egress_source_ip);
    for value in ["", "   "] {
        assert_eq!(under(json!({"egressSourceIp": value})), None);
    }
    assert_eq!(under(json!({"egressSourceIp": "192.0.2.40"})).as_deref(), Some("192.0.2.40"));
}

#[test]
fn test_proxy_env_carries_source_ip_only_when_set() {
    let env = egress::proxy_env("/rec", "f", false, Some("192.0.2.40"), None);
    assert_eq!(value(&env, egress::EGRESS_SOURCE_IP_ENV), "192.0.2.40");
    // Empty when disabled, so a value in the node's environment never reaches the addon.
    for disabled in [None, Some("")] {
        let env = egress::proxy_env("/rec", "f", false, disabled, None);
        assert_eq!(value(&env, egress::EGRESS_SOURCE_IP_ENV), "");
    }
}

// Proxy launch (privilege drop, environment, and launch check) runs as root
// in kernel integration tests.

// --------------------------------------------------------------------------- Egress log

fn lines(record: &Path, name: &str) -> Vec<Value> {
    match std::fs::read_to_string(record.join(name)) {
        Ok(text) => text.lines().map(|line| serde_json::from_str(line).unwrap()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn test_connection_records_are_valid_jsonl_with_the_schema() {
    let dir = tempfile::tempdir().unwrap();
    let log = EgressLog::new(dir.path(), "fleetuid", false).unwrap();
    log.write_connection(&ConnectionFields {
        vm: Some("10.130.1.2".into()), src_ip: Some("10.130.1.2".into()), dst_host: Some("example.com".into()), dst_ip: Some("93.184.216.34".into()),
        dst_port: 443, start: Some(1.0), end: Some(2.0), bytes_sent: 10, bytes_received: 20,
        success: true, ..ConnectionFields::default()
    })
    .unwrap();
    log.write_connection(&ConnectionFields {
        vm: Some("10.130.1.3".into()), src_ip: Some("10.130.1.3".into()), dst_host: Some("down.example".into()), dst_ip: None,
        dst_port: 443, start: Some(3.0), end: Some(3.5), success: false, error: Some("connection refused".into()),
        ..ConnectionFields::default()
    })
    .unwrap();
    let rows = lines(dir.path(), egress::CONNECTION_LOG);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["schema"], egress::CONNECTION_SCHEMA);
    assert_eq!(rows[0]["fleet"], "fleetuid");
    assert_eq!(rows[0]["dst_port"], 443);
    assert_eq!(rows[0]["success"], true);
    assert!(rows[0]["start"].as_number().unwrap().is_f64());
    assert_eq!(rows[0]["bytes_sent"].as_u64(), Some(10));
    assert!(rows[1]["dst_ip"].is_null());
    assert_eq!(rows[1]["success"], false);
    assert_eq!(rows[1]["error"], "connection refused");
}

fn request(method: &str, status: i64, request_bytes: u64, response_bytes: u64) -> RequestFields {
    RequestFields {
        vm: Some("10.130.1.2".into()), connection: "c1".into(), method: method.into(), url: "https://example.com/a".into(),
        host: "example.com".into(), status: Some(status), start: Some(1.0), end: Some(1.2),
        request_bytes: request_bytes, response_bytes: response_bytes, ..RequestFields::default()
    }
}

#[test]
fn test_request_records_omit_content_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = EgressLog::new(dir.path(), "fleetuid", false).unwrap();
    log.write_request(&request("GET", 200, 100, 500), Some(b"secret"), Some(b"body"), None).unwrap();
    let row = &lines(dir.path(), egress::REQUEST_LOG)[0];
    assert_eq!(row["schema"], egress::REQUEST_SCHEMA);
    assert_eq!(row["method"], "GET");
    assert_eq!(row["status"], 200);
    assert_eq!(row.get("content"), Some(&Value::Null));
    // With capture off, no bodies are persisted anywhere.
    assert!(!dir.path().join(egress::CONTENT_DIR).exists());
}

#[test]
fn test_request_content_is_stored_only_when_toggled() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = EgressLog::new(dir.path(), "fleetuid", true).unwrap();
    log.write_request(&request("POST", 201, 6, 4), Some(b"secret"), Some(b"body"), None).unwrap();
    let row = &lines(dir.path(), egress::REQUEST_LOG)[0];
    assert!(!row["content"].is_null());
    let req = dir.path().join(row["content"]["request"]["path"].as_str().unwrap());
    let resp = dir.path().join(row["content"]["response"]["path"].as_str().unwrap());
    assert_eq!(std::fs::read(req).unwrap(), b"secret");
    assert_eq!(std::fs::read(resp).unwrap(), b"body");
    assert_eq!(row["content"]["request"]["bytes"], 6);
}

#[test]
fn test_writer_appends_across_instances() {
    let dir = tempfile::tempdir().unwrap();
    for vm in ["a", "b"] {
        EgressLog::new(dir.path(), "f", false)
            .unwrap()
            .write_connection(&ConnectionFields {
                vm: Some(vm.into()), src_ip: Some(vm.into()), dst_host: Some("h".into()), dst_ip: Some("1.1.1.1".into()), dst_port: 80,
                start: Some(0.0), end: Some(1.0), ..ConnectionFields::default()
            })
            .unwrap();
    }
    assert_eq!(lines(dir.path(), egress::CONNECTION_LOG).len(), 2);
}

// --------------------------------------------------------------------------- Failed request records

#[test]
fn test_a_request_that_failed_before_a_response_records_its_error() {
    let tmp = tempfile::tempdir().unwrap();
    let mut log = EgressLog::new(tmp.path(), "f", false).unwrap();
    let base = RequestFields {
        vm: Some("10.0.0.2".into()), connection: "c".into(), method: "GET".into(), start: Some(1.0), end: Some(2.0),
        ..RequestFields::default()
    };
    let record = log
        .write_request(
            &RequestFields { url: "http://10.0.0.9/".into(), host: "10.0.0.9".into(), status: None,
                             error: Some(egress::refusal_shown("10.0.0.9").into()), ..base.clone() },
            None, None, None)
        .unwrap();
    let record = json!(record);
    assert_eq!(record.get("status"), Some(&Value::Null));
    assert_eq!(record["error"], "Multiplet egress: 10.0.0.9 is not a reachable public host");
    let plain = log
        .write_request(&RequestFields { url: "http://example.com/".into(), host: "example.com".into(), status: Some(200), ..base }, None, None, None)
        .unwrap();
    assert!(json!(plain).get("error").is_none());
}

// --------------------------------------------------------------------------- Addon records
// The mitmproxy hooks of mp_addon, driven in the order mitmproxy sends them. The
// events the audit addon has no hook for
// (client_connected, server_connect, server_connected, request, tcp_start, tcp_end,
// client_disconnected) do nothing there and are left out here.

fn connection(cid: &str, host: Option<&str>, port: i64, ip: Option<&str>) -> (mp_addon::Client, mp_addon::Server) {
    let client = mp_addon::Client { id: Some(cid.into()), peername: Some(("10.130.1.2".to_string(), 40000)), timestamp_start: Some(1.0) };
    let server = mp_addon::Server {
        address: Some((ip.map(str::to_string), port)),
        sni: host.map(str::to_string),
        peername: ip.map(|ip| (ip.to_string(), port)),
        timestamp_start: Some(1.1),
        ..mp_addon::Server::default()
    };
    (client, server)
}

#[test]
fn test_every_connection_has_a_record_https_and_plain_tcp_alike() {
    let temp = tempfile::tempdir().unwrap();
    let mut audit = mp_addon::Audit { log: EgressLog::new(temp.path(), "f", false).unwrap() };
    let mut policy = mp_addon::Policy::new(""); // MULTIPLET_EGRESS_POLICY unset
    let now = 9.9; // wall clock: not reached for a connection that has its own end
    // An HTTPS request: CONNECT, the upstream connection, one request, the close.
    let (client, mut server) = connection("c-https", Some("example.com"), 443, Some("93.184.216.34"));
    let headers = vec![("content-length".to_string(), "0".to_string())];
    let flow = mp_addon::Flow {
        client_conn: client.clone(),
        request: Some(mp_addon::Request {
            method: "GET".into(), host: "example.com".into(), pretty_url: "https://example.com/".into(), pretty_host: "example.com".into(),
            timestamp_start: Some(1.2), message: mp_addon::Message { raw_content: Some(Vec::new()), headers: headers.clone() },
        }),
        response: Some(mp_addon::Response {
            status_code: 200, timestamp_end: Some(1.3), message: mp_addon::Message { raw_content: Some(b"ok".to_vec()), headers },
        }),
        error: None,
    };
    audit.response(&mut policy, &flow).unwrap();
    server.timestamp_end = Some(1.4);
    audit.server_disconnected(&client, &server, now).unwrap();
    // A plain TCP stream (not HTTP).
    let (tcp_client, tcp_server) = connection("c-tcp", None, 5432, Some("93.184.216.35"));
    audit.server_disconnected(&tcp_client, &tcp_server, now).unwrap();
    // An upstream the guard refused: no connection was made.
    let (bad_client, mut bad_server) = connection("c-bad", Some("printer.lan"), 80, None);
    bad_server.peername = None;
    bad_server.error = Some(kernel::Error::control(egress::refusal_shown("printer.lan")));
    audit.server_connect_error(&bad_client, &bad_server, now).unwrap();

    let rows = lines(temp.path(), egress::CONNECTION_LOG);
    assert_eq!(rows.len(), 3); // one each, never two
    let row = |id: &str| rows.iter().find(|r| r["connection"] == id).unwrap().clone();
    let https = row("c-https");
    assert_eq!((&https["dst_host"], &https["dst_ip"], &https["dst_port"], &https["success"]),
               (&json!("example.com"), &json!("93.184.216.34"), &json!(443), &json!(true)));
    assert_eq!((&https["start"], &https["end"]), (&json!(1.1), &json!(1.4)));
    assert_eq!(row("c-tcp")["dst_port"], 5432);
    let bad = row("c-bad");
    assert_eq!((&bad["success"], &bad["dst_port"], &bad["error"]),
               (&json!(false), &json!(80), &json!("Multiplet egress: printer.lan is not a reachable public host")));
    // The request names the connection that carried it.
    assert_eq!(lines(temp.path(), egress::REQUEST_LOG).iter().map(|r| r["connection"].clone()).collect::<Vec<_>>(), ["c-https"]);
}

#[test]
fn test_an_internal_name_and_an_unknown_name_are_refused_in_the_same_words() {
    // No oracle for which internal names resolve: the upstream guard tells the
    // fleet the same for a name resolving inside the node's networks and one not
    // resolving at all; the reason goes to the proxy's own log only.
    let mut shown = Vec::new();
    // `localhost` resolves inside the node (loopback); a `.invalid` name never resolves.
    for host in ["localhost", "nowhere.invalid"] {
        let mut server = mp_addon::Server { address: Some((Some(host.to_string()), 443)), ..mp_addon::Server::default() };
        let mut guard = mp_addon::UpstreamGuard::default();
        guard.read_at = f64::INFINITY; // no `ip addr`: the host's own addresses do not matter here
        guard.server_connect(&mut server).unwrap();
        shown.push(server.error.unwrap().message.replace(host, "HOST"));
    }
    assert_eq!(shown[0], shown[1]);
}

// --------------------------------------------------------------------------- Earlier records

#[test]
fn allowlist_addon_denies_unlisted_hosts_with_403() {
    use network::mp_addon::{Allowlist, Client, Flow, Policy, Request};
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("egress-policy.json");
    egress::write_policy(
        &policy_path,
        &json!({"schema": egress::POLICY_SCHEMA, "vms": {"10.140.1.2": {"vm": "worker", "allow": ["allowed.example"], "content": false}}}),
    )
    .unwrap();
    let mut policy = Policy::new(&policy_path);
    let make_flow = |ip: &str, host: &str| Flow {
        client_conn: Client { peername: Some((ip.into(), 44444)), ..Default::default() },
        request: Some(Request { host: host.into(), ..Default::default() }),
        ..Default::default()
    };

    // Allowed host passes through without synthetic response.
    let mut ok_flow = make_flow("10.140.1.2", "allowed.example");
    Allowlist::http_connect(&mut policy, &mut ok_flow).unwrap();
    assert!(ok_flow.response.is_none());

    // Disallowed host gets HTTP 403.
    let mut denied_flow = make_flow("10.140.1.2", "blocked.example");
    Allowlist::http_connect(&mut policy, &mut denied_flow).unwrap();
    let resp = denied_flow.response.expect("expected 403 denial");
    assert_eq!(resp.status_code, 403);
    assert!(String::from_utf8_lossy(resp.message.raw_content.as_deref().unwrap_or(&[])).contains("allowlist"));

    // Unlisted VM IP gets HTTP 403.
    let mut unlisted_flow = make_flow("10.140.1.99", "allowed.example");
    Allowlist::http_connect(&mut policy, &mut unlisted_flow).unwrap();
    assert_eq!(unlisted_flow.response.unwrap().status_code, 403);

    // An atomic reload with a missing allowlist must not grant unrestricted access.
    egress::write_policy(
        &policy_path,
        &json!({"schema": egress::POLICY_SCHEMA, "vms": {"10.140.1.2": {"content": false}}}),
    ).unwrap();
    let mut malformed = make_flow("10.140.1.2", "allowed.example");
    Allowlist::http_connect(&mut policy, &mut malformed).unwrap();
    assert_eq!(malformed.response.unwrap().status_code, 403);
}
