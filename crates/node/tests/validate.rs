//! Validation on a real node state: `/validate` runs the create checks against the node's own
//! limits and records nothing; a platform's limits section is checked when it is loaded; model
//! health is probed once per cache window.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{fleet_file, serial, TestNode};

fn validate(node: &TestNode, body: Value) -> Value {
    let (status, reply) = node.post("/validate", &body);
    assert_eq!(status, 200, "{reply}");
    reply
}

fn count(node: &TestNode, table: &str) -> i64 {
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap()
}

fn with_vm(memory_mib: u64, extra: Value) -> Value {
    let mut spec = fleet_file(2);
    spec["spec"]["agents"][0]["vm"]["memoryMiB"] = json!(memory_mib);
    for (k, v) in extra.as_object().unwrap() {
        spec["spec"]["agents"][0]["vm"][k] = v.clone();
    }
    spec
}

#[test]
fn validate_runs_the_create_checks_and_records_nothing() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let reply = validate(&node, json!({"spec": fleet_file(2)}));
    assert_eq!((reply["valid"].as_bool(), reply["errors"].as_array().map(Vec::len)), (Some(true), Some(0)), "{reply}");
    assert_eq!(reply["demand"]["vms"], 2, "{reply}");

    let reply = validate(&node, json!({"spec": with_vm(65536, json!({}))}));
    assert_eq!(reply["valid"], false, "{reply}");
    assert!(reply["errors"][0].as_str().unwrap().contains("memoryMiB"), "{reply}");

    let reply = validate(&node, json!({"spec": fleet_file(1), "assets": {"b".repeat(64): "IyEvYmluL3NoCg=="}}));
    assert_eq!(reply["valid"], false, "{reply}");
    assert!(reply["errors"][0].as_str().unwrap().contains("sha256"), "{reply}");

    assert_eq!((count(&node, "fleets"), count(&node, "node_requests")), (0, 0));
}

#[test]
fn the_nodes_limits_and_ports_policy_apply_and_a_manual_lifetime_forbids_lifetime_s() {
    let _turn = serial();
    let node = TestNode::with_platform(json!({"limits": {"max_vm_memory_mib": 1024}})).with_host_service();
    let reply = validate(&node, json!({"spec": with_vm(2048, json!({}))}));
    assert_eq!(reply["valid"], false, "{reply}");
    assert!(reply["errors"][0].as_str().unwrap().contains("1024"), "{reply}");

    // No published ports on a node whose policy allows none.
    let reply = validate(&node, json!({"spec": with_vm(512, json!({"ports": [{"name": "web", "port": 8080, "publish": true}]})), "lifetime_s": 600}));
    assert_eq!(reply["valid"], false, "{reply}");
    assert!(!reply["errors"].as_array().unwrap().is_empty(), "{reply}");

    let mut manual = fleet_file(1);
    manual["spec"]["lifetime"] = json!({"mode": "manual"});
    let (status, reply) = node.post("/validate", &json!({"spec": manual, "lifetime_s": 600}));
    assert_eq!((status, reply["error"]["message"].as_str()), (400, Some("manual lifetime forbids lifetime_s")), "{reply}");
}

#[test]
fn a_bad_limits_section_is_refused_at_load_naming_the_key() {
    for (limits, key) in [
        (json!({"max_agents_per_fleet": 10001}), "max_agents_per_fleet"),
        (json!({"max_agent": 1}), "max_agent"),
        (json!({"max_vm_cpu": "4"}), "max_vm_cpu"),
        (json!({"fleet_vms": 4}), "fleet_vms"),
    ] {
        let errors = multiplet_config::from_platform(&json!({"limits": limits})).1;
        assert!(errors.iter().any(|e| e.contains(key)), "{key}: {errors:?}");
    }
}

#[test]
fn model_health_is_probed_once_per_cache_window() {
    let _turn = serial();
    let listening = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/v1", listening.local_addr().unwrap().port());
    let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = probes.clone();
    std::thread::spawn(move || {
        for client in listening.incoming() {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(client);
        }
    });
    let node = TestNode::with_platform(json!({"models": {"m": {"url": url}}}))
        .with_host_advertising(json!({"models": [{"name": "m"}]}));
    for _ in 0..3 {
        let (status, info) = node.get("/info");
        assert_eq!(status, 200, "{info}");
        assert_eq!(info["models"][0]["healthy"], true, "{info}");
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
}
