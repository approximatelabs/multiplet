//! Cross-module network invariants: address allocation & rebasing, NFS address separation,
//! egress proxy privilege drop & CA permissions, content budget, and log rotation.
mod common;

use network::{
    egress::{self, EgressLog, RequestFields},
    network as net,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

fn fleet(n: usize) -> Vec<Value> {
    (0..n).map(|i| json!({"id": format!("vm-{i}")})).collect()
}

#[test]
fn test_addresses_survive_remove_add_and_fill_each_gateway_s_slash_24() {
    let machines = fleet(2048);
    let a = net::address_map("abcdef000000", 130, &common::decode::<Vec<_>>(&machines), None).unwrap();
    let original = common::object(&a);
    let mut counts = BTreeMap::new();
    for row in original.values() {
        *counts.entry(row["gateway"].as_str().unwrap()).or_insert(0usize) += 1;
    }
    assert_eq!(counts.values().max(), Some(&250));
    assert_eq!(counts.len(), 9);
    assert_eq!(counts["10.130.9.1"], 48);

    let b = common::object(&net::address_map("abcdef000000", 130, &common::decode::<Vec<_>>(&[json!({"id": "new"}), machines[2047].clone()]), Some(&a)).unwrap());
    assert_eq!(b["vm-2047"], original["vm-2047"]);
    assert_eq!(b["new"]["index"], 2048);
    assert_eq!(b["new"]["ip"], "10.130.9.50");
    assert!(original
        .values()
        .all(|r| r["index"].as_i64() < b["new"]["index"].as_i64()));
    let unique: BTreeSet<_> = b.values().map(|r| r["ip"].as_str().unwrap()).collect();
    assert_eq!(unique.len(), 2049);
}

#[test]
fn test_rebase_moves_ips_to_the_new_slot_and_keeps_identity() {
    let machines = [json!({"id": "a"}), json!({"id": "b"})];
    let old = common::object(&net::address_map("abcdef0123", 130, &common::decode::<Vec<_>>(&machines), None).unwrap());
    let new = common::object(&net::rebase(&common::decode(&old), 201).unwrap());
    for vm in ["a", "b"] {
        for key in ["index", "tap"] {
            assert_eq!(new[vm][key], old[vm][key]);
        }
        assert!(new[vm]["ip"].as_str().unwrap().starts_with("10.201."));
        assert!(new[vm]["gateway"].as_str().unwrap().starts_with("10.201."));
    }
    assert_eq!(
        new,
        common::object(&net::address_map("abcdef0123", 201, &common::decode::<Vec<_>>(&machines), None).unwrap())
    );
}

#[test]
fn test_address_is_never_a_group_gateway() {
    let rows = common::object(&net::address_map("abcdef0123456789abcdef0123456789", 140, &common::decode::<Vec<_>>(&fleet(600)), None).unwrap());
    let gateways: BTreeSet<_> = rows
        .values()
        .map(|r| r["gateway"].as_str().unwrap())
        .collect();
    assert_eq!(gateways, BTreeSet::from(["10.140.1.1", "10.140.2.1", "10.140.3.1"]));
    assert_eq!(net::nfs_address(140), "10.140.0.1");
    assert!(!gateways.contains(net::nfs_address(140).as_str()));
}

#[test]
fn test_the_proxy_drops_to_its_account_after_entering_its_cgroup() {
    let program = Path::new("/opt/multiplet/bin/multiplet-egress");
    let cmd = egress::proxy_argv(program, Path::new("/conf"), "0.0.0.0", 28130);
    let argv: Vec<String> = network::effects::in_group(Path::new("launcher"), Some("/sys/fs/cgroup/x".as_ref()), cmd)
        .into_iter().map(|s| s.into_string().unwrap()).collect();
    assert_eq!(&argv[..2], ["launcher", "/sys/fs/cgroup/x"]);
    let end = argv.iter().position(|s| s == "--").unwrap() + 2;
    assert_eq!(
        &argv[2..end],
        [
            "setpriv",
            "--reuid=multiplet-proxy",
            "--regid=multiplet-proxy",
            "--clear-groups",
            "--inh-caps=-all",
            "--bounding-set=-all",
            "--no-new-privs",
            "--",
            program.to_str().unwrap(),
        ]
    );

}

// Preparing the proxy's files (owners and modes for its account) and starting it run as root
// in test_fleet_kernel.

#[test]
fn test_without_the_installed_program_the_start_fails() {
    let d = tempfile::tempdir().unwrap();
    let err = egress::start_native_proxy(
        Path::new("launcher"),
        &d.path().join("multiplet-egress"),
        &d.path().join("ca"),
        "0.0.0.0",
        28130,
        &d.path().join("egress"),
        "f",
        &egress::ProxyStart {
            log_path: d.path().join("proxy.log"),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err.underlying(), ::network::Error::Os { .. } | ::network::Error::Gai(_)) && err.to_string().contains("multiplet-egress"));
}

fn request(log: &mut EgressLog, n: usize, body: Option<&[u8]>) -> Value {
    let fields = RequestFields {
        vm: Some("10.130.1.2".into()),
        connection: format!("c{n}").into(),
        method: "POST".into(),
        url: "https://example.com/".into(),
        host: "example.com".into(),
        status: Some(200),
        start: Some(n as f64),
        end: Some(n as f64 + 0.1),
        request_bytes: body.unwrap_or_default().len() as u64,
        ..Default::default()
    };
    json!(log.write_request(&fields, body, Some(b""), None).unwrap())
}

#[test]
fn test_stored_bodies_stop_at_the_fleet_budget_and_the_record_says_so() {
    let d = tempfile::tempdir().unwrap();
    let open = || {
        let mut log = EgressLog::new(d.path(), "f", true).unwrap();
        log.content_budget = 10;
        log
    };
    let mut log = open();
    // 6 fits (6/10), 5 exceeds remaining 4 (omitted), 4 fits (10/10), 1 after reopen exceeds budget (omitted).
    let r1 = request(&mut log, 1, Some(b"123456"));
    let r2 = request(&mut log, 2, Some(b"12345"));
    let r3 = request(&mut log, 3, Some(b"1234"));
    let mut log = open();
    let r4 = request(&mut log, 4, Some(b"1"));

    assert_eq!(r1["content"]["request"]["bytes"], 6);
    assert_eq!(r2["content"], Value::Null);
    assert_eq!(r2["content_omitted"], "budget");
    assert_eq!(r3["content"]["request"]["bytes"], 4);
    assert_eq!(r4["content"], Value::Null);
    assert_eq!(r4["content_omitted"], "budget");

    let stored_bytes: u64 = std::fs::read_dir(&log.content_dir)
        .unwrap()
        .map(|p| p.unwrap().metadata().unwrap().len())
        .sum();
    assert_eq!(stored_bytes, 10);
}

#[test]
fn test_the_request_log_keeps_its_newest_segments_and_marks_a_drop() {
    let d = tempfile::tempdir().unwrap();
    let mut log = EgressLog::new(d.path(), "f", false).unwrap();
    let first = request(&mut log, 0, None);
    let size = first.to_string().len() as u64 + 1;
    std::fs::remove_file(&log.requests).unwrap();
    for stream in log.logs.values_mut() {
        stream.segment_bytes = 3 * size;
        stream.kept = 2;
    }
    for n in 0..12 {
        request(&mut log, n, None);
    }
    let segments: BTreeMap<_, _> = d
        .path()
        .read_dir()
        .unwrap()
        .map(|p| {
            let p = p.unwrap();
            (
                p.file_name().into_string().unwrap(),
                std::fs::read_to_string(p.path()).unwrap(),
            )
        })
        .collect();
    let names = [format!("{}.1", egress::REQUEST_LOG), egress::REQUEST_LOG.into()];
    assert_eq!(segments.len(), names.len());
    let rows: Vec<Value> = names
        .iter()
        .flat_map(|name| segments[name].lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let marker = rows.iter().find(|r| r["type"] == "dropped").unwrap();
    assert_eq!(marker["schema"], egress::DROPPED_SCHEMA);
    assert!(marker["bytes"].as_u64().unwrap() > 0);
    let starts: Vec<_> = rows
        .iter()
        .filter(|r| r["type"] == "request")
        .map(|r| r["start"].as_f64().unwrap())
        .collect();
    assert!(starts.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(starts.last(), Some(&11.0));
    assert!(segments
        .values()
        .all(|text| text.len() as u64 <= log.logs[&log.requests].segment_bytes + 200));
}
