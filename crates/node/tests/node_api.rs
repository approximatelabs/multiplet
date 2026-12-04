//! The node API (`/node/v1`) on a real node state, through `node::api::handle`.
#[path = "support/state.rs"]
mod state;
use serde_json::json;
use state::{serial, TestNode};

#[test]
fn forget_distinguishes_a_prior_deletion_without_inventory() {
    let _turn = serial();
    let node = TestNode::new();
    let id = "00000000-0000-4000-8000-000000000001";
    let work = node.root.join("projects").join(id);
    let fence = nodecore::deletion_fence::fence_path(&work);
    std::fs::create_dir_all(fence.parent().unwrap()).unwrap();
    std::fs::write(fence, b"1").unwrap();
    let (status, reply, _) = node.send("DELETE", &format!("/fleets/{id}"), "", None);
    assert_eq!(status, 409, "{reply}");
    let error = &reply["error"];
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["details"], json!({"reason":"prior_deletion_unverifiable"}));
    assert_eq!(error["message"], "node cannot verify prior deletion: former UID and path inventory unavailable");
}

#[test]
fn health_is_the_nodes_report_and_takes_no_parameters() {
    let _turn = serial();
    let node = TestNode::new();
    let (status, report) = node.get("/health");
    assert_eq!(status, 200, "{report}");
    assert_eq!(report["scope"], "node", "{report}");
    assert!(report["signals"].is_array() && report["checked"].is_array(), "{report}");
    let (status, v, _) = node.send("GET", "/health", "fleet=x", None);
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{v}");
}

#[test]
fn losses_are_empty_on_a_new_node_and_name_unknown_fleets() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    assert_eq!(node.get("/losses"), (200, json!({"items": [], "by_cause": {}})));
    let id = node.create_fleet(1, 1);
    let (status, v, _) = node.send("GET", "/losses", &format!("fleet={id}&limit=5"), None);
    assert_eq!((status, v), (200, json!({"items": [], "by_cause": {}})));
    let (status, v, _) = node.send("GET", "/losses", "fleet=0190aaaa-0000-7000-8000-0000000000ff", None);
    assert_eq!((status, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
    let (status, v, _) = node.send("GET", "/losses", "limit=0", None);
    assert_eq!(status, 400, "{v}");
}

/// PUT one secret sealed to the node's key for (fleet, name): (status, error code).
fn put_secret(node: &TestNode, fleet: &str, name: &str, value: &str) -> (u16, serde_json::Value) {
    let key = nodecore::fleet_secrets::public_key(&node.root).unwrap();
    let sealed = multiplet_spec::sealed::seal_box(&key, value, &format!("{fleet}/{name}")).unwrap();
    let (status, _, body) = node::api::handle(&node.root, "PUT", &format!("/node/v1/fleets/{fleet}/secrets/{name}"), "", &sealed, "")
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[test]
fn a_sealed_secret_is_stored_and_bad_names_values_and_ids_are_refused() {
    let _turn = serial();
    let node = TestNode::new();
    let id = "018f1234-1234-7000-8000-123456789abc";
    assert_eq!(put_secret(&node, id, "api-key", "sk-example"), (200, json!({"name": "api-key"})));
    let stored = nodecore::fleet_secrets::path(&node.root, id, "api-key");
    assert_eq!(std::fs::read_to_string(stored).unwrap(), "MODEL_ENDPOINT_KEY=sk-example\n");
    for (fleet, name, value) in [(id, "Bad_Name", "v"), (id, "ok", "two\nlines"), (id, "ok", ""), (id, "ok", "sp ace"),
                                 (id, "ok", "caf\u{00e9}"), ("not-a-uuid", "ok", "v")] {
        let (status, v) = put_secret(&node, fleet, name, value);
        assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{fleet} {name} {value:?}: {v}");
    }
    // A value sealed for another name is not opened.
    let key = nodecore::fleet_secrets::public_key(&node.root).unwrap();
    let sealed = multiplet_spec::sealed::seal_box(&key, "v", &format!("{id}/other")).unwrap();
    let (status, _, _) = node::api::handle(&node.root, "PUT", &format!("/node/v1/fleets/{id}/secrets/ok"), "", &sealed, "").unwrap();
    assert_eq!(status, 400);
}

#[test]
fn a_log_tail_is_its_last_bytes_a_missing_log_is_none_and_other_failures_are_errors() {
    use node::handlers::tail;
    let dir = tempfile::tempdir().unwrap();
    let lines = |s: &str| Ok(s.lines().map(str::to_owned).collect::<Vec<_>>());
    assert_eq!(tail(&dir.path().join("missing.log"), 4, |_| panic!("nothing to render")).unwrap(), (None, 0, false));
    let log = dir.path().join("setup.log");
    std::fs::write(&log, "first\nsecond\nthird\n").unwrap();
    assert_eq!(tail(&log, 1024, lines).unwrap(), (Some("first\nsecond\nthird\n".into()), 19, false));
    assert_eq!(tail(&log, 6, lines).unwrap(), (Some("third\n".into()), 19, true));
    // A directory where the log should be is a failure the caller sees, never an empty log.
    let err = tail(dir.path(), 4, |_| panic!("nothing to render")).unwrap_err();
    assert!(err.message().contains("directory"), "{}", err.message());
}

fn grant(url: &str, admission: u64, issued_at: f64) -> serde_json::Value {
    json!({"server": "gpu-node", "url": url, "admission": admission, "cacheShare": 0.35,
           "floor": {"admission": 128, "cacheShare": 0.05}, "total": {"admission": 2560, "cacheShare": 1.0},
           "seq": 1, "issued_at": issued_at, "hold_s": 120.0, "half_life_s": 60.0})
}

#[test]
fn admission_grants_are_stored_reported_and_refused_for_unmanaged_endpoints() {
    let _turn = serial();
    let url = "http://127.0.0.1:1";
    let node = TestNode::with_platform(json!({"models": {"default": {
        "kind": "sglang", "url": url, "ranks": 8, "admission": 512,
        "cache": {"tokensPerRank": 70481408, "prefixTailsPerRank": 4096}}}}));
    let current = |now: f64| resources::runtime::grants_current(&json!(&node.root), &json!(url), Some(now)).unwrap();
    let (status, report) = node.get("/admission");
    assert_eq!(status, 200, "{report}");
    assert_eq!(report["endpoints"][0]["in_effect"]["admission"], 512, "{report}");
    assert!(report["endpoints"][0]["grant"].is_null(), "{report}");
    let now = kernel::clock::wall_time();
    assert!(current(now).is_none());

    let (status, report) = node.post("/admission", &json!({"grants": [grant(url, 900, now)]}));
    assert_eq!(status, 200, "{report}");
    assert_eq!(report["endpoints"][0]["in_effect"]["admission"], 900, "{report}");
    assert_eq!(report["endpoints"][0]["grant"]["state"], "granted", "{report}");
    let stored = current(now).unwrap();
    assert_eq!((stored["admission"].as_u64(), stored["seq"].as_u64()), (Some(900), Some(1)));

    // A grant for an endpoint this node does not manage is refused and changes nothing.
    let (status, err) = node.post("/admission", &json!({"grants": [grant("http://10.0.0.1:2", 700, now)]}));
    assert_eq!((status, err["error"]["code"].as_str()), (400, Some("bad_request")), "{err}");
    assert_eq!(current(now).unwrap()["admission"], 900);
    let (status, err) = node.post("/admission", &json!({"grants": "all"}));
    assert_eq!((status, err["error"]["message"].as_str()), (400, Some("grants must be a list")), "{err}");
}

#[test]
fn a_node_without_managed_endpoints_reports_none_and_refuses_grants() {
    let _turn = serial();
    let node = TestNode::new();
    let (status, report) = node.get("/admission");
    assert_eq!((status, &report["endpoints"]), (200, &json!([])), "{report}");
    let (status, err) = node.post("/admission", &json!({"grants": [grant("http://127.0.0.1:1", 900, kernel::clock::wall_time())]}));
    assert_eq!(status, 400, "{err}");
}

#[test]
fn info_publishes_limits_fencing_exports_model_health_and_a_stable_secrets_key() {
    use std::os::unix::fs::PermissionsExt;
    let _turn = serial();
    let listening = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let up = format!("http://127.0.0.1:{}/v1", listening.local_addr().unwrap().port());
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let down = format!("http://127.0.0.1:{closed}/v1");
    let node = TestNode::with_platform(json!({"models": {"up": {"url": up}, "down": {"url": down}}}))
        .with_host_advertising(json!({"models": [{"name": "up", "model": "m-1"}, {"name": "down"}, {"name": "builtin"}]}));
    let (status, info) = node.get("/info");
    assert_eq!(status, 200, "{info}");
    assert_eq!((info["api_version"].as_str(), info["placement_fencing"].as_i64(), info["run_views"].as_i64()), (Some("1"), Some(1), Some(1)));
    assert_eq!(info["exports"], json!({"volumes": 1, "snapshot": 1}));
    assert_eq!((info["volumes"].as_i64(), info["secrets"].as_i64()), (Some(1), Some(1)), "{info}");
    assert_eq!((info["limits"]["max_agents_per_fleet"].as_i64(), info["limits"]["max_vm_cpu"].as_i64()), (Some(4096), Some(16)));
    assert!(info["capabilities"].as_array().unwrap().contains(&json!("cold_stop")), "{info}");
    let model = |name: &str| info["models"].as_array().unwrap().iter().find(|m| m["name"] == name).cloned().unwrap();
    assert_eq!((model("up")["healthy"].as_bool(), model("up")["model"].as_str()), (Some(true), Some("m-1")));
    assert_eq!(model("builtin")["healthy"], true);
    assert_eq!(model("down")["healthy"], false);
    assert!(model("down")["detail"].as_str().unwrap().contains("unreachable"), "{info}");
    assert_eq!(info["apps"][0]["name"], "session");
    // The node id and the secrets key are the node's: the same on every call, the key file 0600.
    let (_, again) = node.get("/info");
    assert_eq!((&again["node_id"], &again["secrets_key"]), (&info["node_id"], &info["secrets_key"]));
    let key = nodecore::fleet_secrets::node_key(&node.root);
    assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    drop(listening);
}

#[test]
fn worker_cpus_cap_the_published_vm_cpu() {
    let _turn = serial();
    let node = TestNode::with_platform(json!({"resourceContract": {"version": 1, "workerCpus": [8, 9, 10, 11]}}))
        .with_host_service();
    let (status, info) = node.get("/info");
    assert_eq!((status, info["limits"]["max_vm_cpu"].as_i64()), (200, Some(4)), "{info}");
}

/// GET /info: (status, Retry-After header, error code).
fn info_failure(node: &TestNode) -> (u16, Option<String>, Option<String>) {
    let (status, headers, body) = node::api::handle(&node.root, "GET", "/node/v1/info", "", b"", "").unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    (status, headers.get("Retry-After").cloned(), body["error"]["code"].as_str().map(str::to_owned))
}

#[test]
fn a_host_service_outage_is_503_with_a_retry_hint_and_a_provider_failure_500() {
    let _turn = serial();
    // No host service at all: the node is unavailable, retry shortly.
    let node = TestNode::new();
    assert_eq!(info_failure(&node), (503, Some("5".into()), Some("unavailable".into())));
    // A host service that says it is unavailable, then that setup failed.
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let node = TestNode::new().with_host(move |_| {
        Ok(match seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => json!({"error": "database is locked", "code": "unavailable"}),
            _ => json!({"error": "setup failed", "code": "provider_failure"}),
        })
    });
    assert_eq!(info_failure(&node), (503, Some("5".into()), Some("unavailable".into())));
    assert_eq!(info_failure(&node), (500, None, Some("provider_failure".into())));
}

#[test]
fn host_capabilities_are_asked_once_across_requests() {
    let _turn = serial();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let node = TestNode::new().with_host(move |_| {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(state::receipt(&json!({})))
    });
    for _ in 0..3 {
        assert_eq!(node.get("/info").0, 200);
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn a_fleets_messages_are_read_from_its_journals_and_bad_filters_are_refused() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let id = node.create_fleet(1, 1);
    let (status, v) = node.get(&format!("/fleets/{id}/messages"));
    assert_eq!(status, 200, "{v}");
    assert!(v.is_object(), "{v}");
    for query in ["cursor=not-a-cursor", "limit=0", "summary=2", "bogus=1", &format!("q={}", "x".repeat(257))] {
        let (status, v, _) = node.send("GET", &format!("/fleets/{id}/messages"), query, None);
        assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{query}: {v}");
    }
    let (status, v, _) = node.send("GET", "/fleets/0190aaaa-0000-7000-8000-0000000000ff/messages", "", None);
    assert_eq!(status, 404, "{v}");
}

/// A fleet whose agents run without a VM (`vm: none` in the fleet file) is accepted like any
/// other: the request the hosted service sends for it was refused with a decode error
/// ("invalid type: null, expected a string") because a record read every agent's VM as text.
#[test]
fn a_fleet_whose_agents_have_no_vm_is_created() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let mut file = state::fleet_file(1);
    file["spec"]["agents"] = json!([{"name": "lead", "count": 2, "vm": "none"}, {"name": "worker", "count": 1, "vm": {"memoryMiB": 512}}]);
    let id = "0190aaaa-0000-7000-8000-0000000000a1";
    let body = json!({"request_id": "0190bbbb-0000-7000-8000-0000000000a1", "fleet_id": id, "lifetime_s": 600, "spec": file});
    let (status, v) = node.post("/fleets", &body);
    assert_eq!(status, 202, "{v}");
    let (status, v, _) = node.send("GET", &format!("/fleets/{id}"), "", None);
    assert_eq!((status, v["agents"].as_u64()), (200, Some(3)), "{v}");
    // Only agents alone, with no VM at all, as well.
    let mut file = state::fleet_file(1);
    file["spec"]["agents"] = json!([{"name": "lead", "count": 1, "vm": "none"}]);
    let id = "0190aaaa-0000-7000-8000-0000000000a2";
    let body = json!({"request_id": "0190bbbb-0000-7000-8000-0000000000a2", "fleet_id": id, "lifetime_s": 600, "spec": file});
    let (status, v) = node.post("/fleets", &body);
    assert_eq!(status, 202, "{v}");
}
