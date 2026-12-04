use hostbase::doc::DocExt as _;
use nodecore::{backends, fleetfile, doc, Value, Result};

struct Backend {
    caps: Vec<&'static str>,
    advertised: Value,
}
impl Backend {
    /// The capabilities receipt the host answers.
    fn receipt(&self) -> hostbase::hostops::Capabilities {
        let mut receipt = self.advertised.clone();
        receipt["capabilities"] = serde_json::json!(self.caps);
        serde_json::from_value(receipt).unwrap()
    }
}

fn validate(spec_json: &str, backend: &Backend) -> Result<Value> {
    let doc = fleetfile::normalize(&doc::loads(spec_json).unwrap(), true)?;
    backends::validate_capabilities(&doc, &backend.receipt())?;
    Ok(doc)
}

fn command_backend() -> Backend {
    Backend {
        caps: vec!["agent_apps", "cold_stop", "connection_logging", "network_isolation"],
        advertised: doc::loads(r#"{"apps":[{"name":"builder","machine":"required","description":""},{"name":"reviewer","machine":"none","description":"Reads and comments."},{"name":"session","machine":"optional","description":"Session agent."}]}"#).unwrap(),
    }
}

fn host_backend(extra_caps: &[&'static str]) -> Backend {
    let mut caps = vec![
        "bandwidth_limit",
        "cold_stop",
        "connection_logging",
        "coordination",
        "internet",
        "network_isolation",
        "proxy_capture",
        "volumes",
    ];
    caps.extend_from_slice(extra_caps);
    Backend {
        caps,
        advertised: doc::loads(r#"{"models":[{"name":"default"},{"name":"glm","adapters":["sql"]}]}"#).unwrap(),
    }
}


#[test]
fn test_offered_apps_pass_and_unknown_or_mismatched_machine_apps_fail() {
    let ok = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":1,"binding":null,"app":"reviewer"},{"name":"b","count":1,"binding":{"vmGroup":"vm","mode":"oneToOne"},"app":"builder"}]}}"#;
    validate(ok, &command_backend()).unwrap();

    let unknown = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":1,"binding":null,"app":"painter"}]}}"#;
    let err = validate(unknown, &command_backend()).unwrap_err();
    assert_eq!(err.class, "Unsupported");
    assert!(err.to_string().contains("painter"));

    // machine: none cannot bind to a VM
    let none_with_vm = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"r","count":1,"binding":{"vmGroup":"vm","mode":"oneToOne"},"app":"reviewer"}]}}"#;
    let err = validate(none_with_vm, &command_backend()).unwrap_err();
    assert_eq!(err.class, "ControlError");
    assert!(err.to_string().contains("without a VM"));

    // machine: required must bind to a VM
    let req_without_vm = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":1,"binding":null,"app":"builder"}]}}"#;
    let err = validate(req_without_vm, &command_backend()).unwrap_err();
    assert_eq!(err.class, "ControlError");
    assert!(err.to_string().contains("needs a home VM"));
}

#[test]
fn test_old_driver_without_agent_apps_refuses_apps_and_prompts() {
    let old = Backend {
        caps: vec!["cold_stop", "connection_logging", "network_isolation"],
        advertised: Value::dict(),
    };
    let plain = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":1,"binding":null}]}}"#;
    validate(plain, &old).unwrap();

    for extra in [r#","prompt":"Plan.""#, r#","app":"reviewer""#] {
        let spec = format!(r#"{{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{{"name":"assign"}},"spec":{{"command":"Find the bug.","images":{{"worker":{{"base":"golden"}}}},"vmGroups":[{{"name":"vm","count":1,"template":{{"image":"worker","memoryMiB":512}}}}],"agentGroups":[{{"name":"agent","count":1,"binding":null{extra}}}]}}}}"#);
        let err = validate(&spec, &old).unwrap_err();
        assert_eq!(err.class, "Unsupported");
        assert!(err.to_string().contains("agent_apps"));
    }
}

#[test]
fn test_hybrid_fleet_lowers_endpoint_with_secret_ref_and_checks_agent_models_capability() {
    let hybrid = r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"hybrid"},"spec":{"command":"Build kv store.","model":"default","agents":[{"name":"planner","model":{"url":"https://models.example.com/v1","model":"your-model","key":{"secret":"planner-key"}},"vm":{"cpuQuota":0.25,"memoryMiB":1024},"prompt":"Plan."},{"name":"worker","count":4,"vm":{"vcpu":2,"cpuQuota":0.5,"memoryMiB":2048},"prompt":"Work."}],"lifetime":{"seconds":1200}}}"#;
    let doc = validate(hybrid, &host_backend(&["agent_adapters", "agent_apps", "agent_models"])).unwrap();
    let spec = doc.item("spec").unwrap();
    assert_eq!(spec.item("model").unwrap(), &doc::loads(r#"{"profile":"default"}"#).unwrap());
    let endpoints = spec.item("endpoints").unwrap().as_dict().unwrap();
    assert_eq!(endpoints.len(), 1);
    let (endpoint, settings) = endpoints.iter().next().unwrap();
    assert_eq!(settings.item("key").unwrap(), &doc::loads(r#"{"secret":"planner-key"}"#).unwrap());
    let agents = spec.item("agents").unwrap().as_list().unwrap();
    assert_eq!(agents.len(), 5);
    assert_eq!(agents[0].item("id").unwrap(), &serde_json::Value::from("planner"));
    assert_eq!(agents[0].item("model").unwrap(), &serde_json::json!(endpoint.as_str()));
    for (i, v) in agents[1..].iter().enumerate() {
        assert_eq!(v.item("id").unwrap().str(), format!("worker-{i:04}"));
        assert_eq!(v.get_or("model", &Value::Null).unwrap(), &Value::Null);
    }

    // Without agent_models capability, the hybrid fleet must be refused.
    let err = validate(hybrid, &host_backend(&["agent_apps"])).unwrap_err();
    assert_eq!(err.class, "Unsupported");
}

#[test]
fn test_each_network_policy_feature_requires_its_driver_capability() {
    let cases = [
        (
            r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"n"},"spec":{"command":"work","vms":[{"name":"bench"}],"agents":[{"name":"north","count":2}],"network":{"default":{"peers":"none"},"groups":{"north":{"peers":"group"},"bench":{"expose":[{"port":9000,"to":["north"]}]}}}}}"#,
            "peer_policy",
        ),
        (
            r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"n"},"spec":{"command":"work","agents":[{"name":"s"}],"network":{"default":{"egress":{"allow":["sec.gov"]}}}}}"#,
            "egress_allowlist",
        ),
        (
            r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"n"},"spec":{"command":"work","agents":[{"name":"s"}],"network":{"default":{"bandwidthMbps":{"up":5}}}}}"#,
            "upload_limit",
        ),
        (
            r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"n"},"spec":{"command":"work","agents":[{"name":"a"},{"name":"b"}],"network":{"default":{"egress":"internet","capture":"requests"},"groups":{"a":{"capture":"content"}}}}}"#,
            "capture_per_vm",
        ),
    ];
    let base_host = host_backend(&[]);
    for (spec, cap) in cases {
        let err = validate(spec, &base_host).unwrap_err();
        assert_eq!(err.class, "Unsupported");
        assert!(err.to_string().contains(cap), "{err}");
        validate(spec, &host_backend(&[cap])).unwrap();
    }
    // Uniform content capture across all VMs does not require capture_per_vm.
    let uniform = r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"n"},"spec":{"command":"work","agents":[{"count":2}],"network":{"default":{"egress":"internet","capture":"content"}}}}"#;
    validate(uniform, &base_host).unwrap();
}

#[test]
fn test_adapter_expansion_and_invalid_names_fail() {
    let valid = doc::loads(r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"n"},"spec":{"command":"Make the slowest query faster.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":2,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":2,"binding":{"vmGroup":"vm","mode":"oneToOne"},"adapter":"explore"}]}}"#).unwrap();
    let normalized = fleetfile::normalize(&valid, true).unwrap();
    let again = fleetfile::normalize(&normalized, true).unwrap();
    assert_eq!(normalized, again);
    let adapters: Vec<String> = normalized
        .item("spec")
        .unwrap()
        .item("agents")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|v| v.item("adapter").unwrap().str())
        .collect();
    assert_eq!(adapters, ["explore", "explore"]);

    for bad in [r#""""#, r#""/host/path""#, "null", "true"] {
        let raw = format!(r#"{{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{{"name":"n"}},"spec":{{"command":"work","images":{{"worker":{{"base":"golden"}}}},"vmGroups":[{{"name":"vm","count":1,"template":{{"image":"worker","memoryMiB":512}}}}],"agentGroups":[{{"name":"agent","count":1,"binding":{{"vmGroup":"vm","mode":"oneToOne"}},"adapter":{bad}}}]}}}}"#);
        let err = fleetfile::normalize(&doc::loads(&raw).unwrap(), true).unwrap_err();
        assert_eq!(err.class, "ControlError");
        assert!(err.to_string().contains("adapter"));
    }
}

/// Each capability a fleet needs, refused with its text when the host does not offer it;
/// every check passes with all of them. The fleets are a normalized document changed
/// where the check reads.
#[test]
fn each_needed_capability_is_refused_with_its_text() {
    const ALL: [&str; 22] = ["agent_adapters", "agent_apps", "agent_models", "app_config", "bandwidth_limit", "capture_per_vm",
        "cold_stop", "connection_logging", "coordination", "custom_apps", "egress_allowlist", "hot_stop", "internet",
        "memory_burst", "network_isolation", "peer_policy", "proxy_capture", "setup_internet", "upload_limit", "vm_ports",
        "vm_startup", "volumes"];
    let models = r#"{"models":[{"name":"glm","adapters":["sql"]},{"name":"default"}]}"#;
    let without = |missing: &[&str]| Backend {
        caps: ALL.iter().copied().filter(|c| !missing.contains(c)).collect(),
        advertised: doc::loads(models).unwrap(),
    };
    let base = fleetfile::normalize(&doc::loads(r#"{"apiVersion":"fleet/v1","kind":"Fleet","metadata":{"name":"p"},"spec":{"command":"work","agents":[{"name":"a"},{"name":"b"}]}}"#).unwrap(), true).unwrap();
    let check = |change: &dyn Fn(&mut serde_json::Value), missing: &[&str]| -> String {
        let mut doc = base.clone();
        change(&mut doc["spec"]);
        match backends::validate_capabilities(&doc, &without(missing).receipt()) {
            Ok(()) => "ok".into(),
            Err(e) => format!("{}: {e}", e.class),
        }
    };
    let same = |_: &mut serde_json::Value| {};
    assert_eq!(check(&same, &[]), "ok");
    assert_eq!(check(&same, &["cold_stop"]), "Unsupported: backend must support durable cold_stop before it can accept a fleet");
    assert_eq!(check(&same, &["network_isolation", "connection_logging"]),
        "Unsupported: driver is missing network capabilities: ['connection_logging', 'network_isolation']");
    let cases: Vec<(Box<dyn Fn(&mut serde_json::Value)>, &str, &str)> = vec![
        (Box::new(|s| s["vms"][1]["network"]["ports"] = serde_json::json!([{"guestPort": 80}])), "vm_ports",
            "Unsupported: published VM ports need capability vm_ports"),
        (Box::new(|s| s["vms"][0]["startup"] = "echo".into()), "vm_startup", "Unsupported: VM startup scripts need capability vm_startup"),
        (Box::new(|s| s["images"] = serde_json::json!({"w": {"setup": "make"}})), "setup_internet",
            "Unsupported: backend must provide internet during setup independently of worker network policy"),
        (Box::new(|s| s["lifetime"]["finish"] = "hot".into()), "hot_stop", "Unsupported: a hot stop is not implemented by this backend"),
        (Box::new(|s| { let m = s["vms"][0]["memoryMiB"].as_i64().unwrap(); s["vms"][0]["memoryLimitMiB"] = (m + 1).into() }), "memory_burst",
            "Unsupported: memoryLimitMiB above memoryMiB needs a node with memory reclaim (capability memory_burst)"),
        (Box::new(|s| s["agents"][1]["model"] = "glm".into()), "agent_models",
            "Unsupported: a fleet using several models (default, glm) needs a node with capability agent_models"),
        (Box::new(|s| { s["agents"][0]["model"] = "glm".into(); s["agents"][0]["adapter"] = "sql".into() }), "agent_adapters",
            "Unsupported: per-agent adapters need capability agent_adapters"),
        (Box::new(|s| s["network"] = serde_json::json!({})), "coordination",
            "Unsupported: spec.network and apps.session.config.channels need a node with capability coordination"),
        (Box::new(|s| s["apps"] = serde_json::json!({"session": {"config": {"channels": ["x"]}}})), "coordination",
            "Unsupported: spec.network and apps.session.config.channels need a node with capability coordination"),
        (Box::new(|s| s["apps"] = serde_json::json!({"session": {"config": {"fold": {}}}})), "app_config",
            "Unsupported: spec.apps.<name>.config needs a node with capability app_config"),
        (Box::new(|s| s["agents"][0]["prompt"] = "Plan.".into()), "agent_apps",
            "Unsupported: per-agent app and prompt need a node with capability agent_apps"),
        (Box::new(|s| s["volumes"] = serde_json::json!({"v": {}})), "volumes", "Unsupported: spec.volumes needs a node with capability volumes"),
        (Box::new(|s| s["apps"] = serde_json::json!({"x": {"code": "export default 1"}})), "custom_apps",
            "Unsupported: spec.apps needs a node with capability custom_apps"),
        (Box::new(|s| s["vms"][1]["network"]["internet"] = true.into()), "internet",
            "Unsupported: driver is missing network capabilities: ['internet']"),
        (Box::new(|s| { s["vms"][1]["network"]["internet"] = true.into(); s["vms"][1]["network"]["capture"] = "proxy".into() }), "proxy_capture",
            "Unsupported: driver is missing network capabilities: ['proxy_capture']"),
        (Box::new(|s| s["vms"][0]["network"]["bandwidthMbps"] = 5.into()), "bandwidth_limit",
            "Unsupported: driver is missing network capabilities: ['bandwidth_limit']"),
        (Box::new(|s| s["vms"][0]["network"]["peers"] = "none".into()), "peer_policy",
            "Unsupported: driver is missing network capabilities: ['peer_policy']"),
        (Box::new(|s| s["vms"][0]["network"]["allow"] = serde_json::json!(["a.example"])), "egress_allowlist",
            "Unsupported: driver is missing network capabilities: ['egress_allowlist']"),
        (Box::new(|s| s["vms"][0]["network"]["uploadMbps"] = 5.into()), "upload_limit",
            "Unsupported: driver is missing network capabilities: ['upload_limit']"),
        (Box::new(|s| for (i, content) in [(0, true), (1, false)] {
            s["vms"][i]["network"]["internet"] = true.into();
            s["vms"][i]["network"]["capture"] = "proxy".into();
            s["vms"][i]["network"]["captureContent"] = content.into();
        }), "capture_per_vm", "Unsupported: driver is missing network capabilities: ['capture_per_vm']"),
    ];
    for (change, cap, refused) in &cases {
        assert_eq!(check(change.as_ref(), &[cap]), *refused, "{cap}");
        assert_eq!(check(change.as_ref(), &[]), "ok", "{cap}");
    }
    // A model no host model serves and no endpoint names; an adapter its model does not offer.
    assert_eq!(check(&|s| s["agents"][1]["model"] = "missing".into(), &[]),
        "Unsupported: model 'missing' is not served by this node (serves: default, glm)");
    assert_eq!(check(&|s| { s["agents"][1]["model"] = "glm".into(); s["agents"][1]["adapter"] = "sql".into() }, &[]), "ok");
    assert_eq!(check(&|s| { s["agents"][1]["model"] = "glm".into(); s["agents"][1]["adapter"] = "other".into() }, &[]),
        "Unsupported: requested adapter aliases are not offered by the model glm");
    assert_eq!(check(&|s| s["agents"][0]["adapter"] = "sql".into(), &[]),
        "Unsupported: requested adapter aliases are not offered by the model default");
}
