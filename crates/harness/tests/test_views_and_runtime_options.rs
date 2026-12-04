//! Native Rust guards for installed views, runtime build identity, LoRA adapters,
//! messaging/publish tool toggles, product hub, fold precedence, capture env, and preflight.
mod common;

use harness::host::Host;
use harness::doc::{Affordance, AppRef, Fleet, NodeConfig, Obj, ResolvedModel, SpecAgent};
use harness::{harness as hs, modelbackend as mb, runtime_inputs, system};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn setup_host(root: &Path) -> Host {
    common::host(root).0
}

fn base_spec(extra: Value) -> Fleet {
    let mut doc = json!({
        "command": "Make the slowest query faster.",
        "images": {"worker": {"base": "golden"}},
        "volumes": {"shared": {"mount": "/shared", "readOnly": false, "archive": true, "scope": "fleet"}},
        "state": "running",
        "model": {"profile": "default"},
        "priority": 0,
        "vms": [
            {"image": "worker", "memoryMiB": 512, "id": "vm-0000", "vcpu": 1, "network": {"internet": false, "capture": "connections", "captureContent": false}},
            {"image": "worker", "memoryMiB": 512, "id": "vm-0001", "vcpu": 1, "network": {"internet": false, "capture": "connections", "captureContent": false}}
        ],
        "agents": [{"id": "agent-0000", "vm": "vm-0000"}, {"id": "agent-0001", "vm": "vm-0001"}],
        "lifetime": {"seconds": 3600, "finish": "cold", "warnings": []}
    });
    if let (Some(dst), Some(src)) = (doc.as_object_mut(), extra.as_object()) {
        for (key, value) in src {
            dst.insert(key.clone(), value.clone());
        }
    }
    parse(doc)
}

fn base_addrs() -> Value {
    json!({"vm-0000": {"ip": "10.1.1.2"}, "vm-0001": {"ip": "10.1.1.3"}})
}

fn base_config() -> NodeConfig {
    parse(json!({
        "appView": "session.tsx",
        "tokenizer": "glm.json",
        "maxNewTokens": 2048,
        "models": {"default": {"url": "http://127.0.0.1:1/v1", "name": "glm"}},
        "harnessBinary": common::provider_options_runtime(),
    }))
}

fn agent(value: Value) -> SpecAgent {
    parse(value)
}

fn blank_applied() -> Affordance {
    Affordance {
        library: None,
        app: AppRef { view: String::new(), entry: String::new(), tokenizer: String::new() },
        model: ResolvedModel {
            kind: String::new(),
            url: None, name: None, model: None, sampling: None, provider_options: None, key_file: None, key_name: None,
            request_timeout_s: None, retry: None, ranks: None, stream: None, stall_s: None, sessions: None, headers: None,
            cache_ttl: None, strict_tools: None, max_tokens_field: None, template: None, template_options: None, context: None, tokenizer: None,
        },
        models: Obj::new(),
        machines: Default::default(),
        agents: Vec::new(),
        dir: String::new(),
        workers: 0,
        model_threads: 0,
        exec_threads: 0,
        model_inflight: 0,
        max_wall_s: 0,
        call_timeout_s: 0,
        replay: String::new(),
        restore_concurrency: 0,
    }
}

#[test]
fn test_installed_views_keep_stable_path_and_identity_across_deploys() {
    let root = tempfile::tempdir().unwrap();
    let host_root = root.path().join("host");
    let app_link = root.path().join("app");
    let config: NodeConfig = parse(json!({
        "appView": app_link.join("runtime/views/multiplet/session.tsx"),
        "hostRoot": host_root
    }));
    let mut installed = Vec::new();
    for release_name in ["one", "two"] {
        let release = root.path().join("releases").join(release_name);
        for (rel, body) in [
            ("runtime/views/multiplet/session.tsx", "export function Main() { return 'session'; }"),
            ("runtime/views/multiplet/channels.tsx", "export function Hub() { return 'hub'; }"),
            ("runtime/views/lib/tool.tsx", "export const tool = 1;"),
        ] {
            let path = release.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        if app_link.is_symlink() {
            std::fs::remove_file(&app_link).unwrap();
        }
        std::os::unix::fs::symlink(&release, &app_link).unwrap();
        let moved = runtime_inputs::installed_views(&config, Some(&host_root)).unwrap();
        let view = PathBuf::from(moved.app_view.as_deref().unwrap());
        assert!(view.starts_with(host_root.join("app-views")));
        assert!(!view.canonicalize().unwrap().components().any(|component| component.as_os_str() == "releases"));
        assert!(view.with_file_name("channels.tsx").is_file());
        installed.push(moved);
    }
    assert_eq!(installed[0], installed[1]);
    let applied = blank_applied();
    assert_eq!(hs::runtime_identity(&config, &applied).unwrap(), hs::runtime_identity(&installed[0], &applied).unwrap());
}

#[test]
fn test_matching_binary_build_identity_is_required() {
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("agents");
    let digest = system::sha256_hex(b"stock runtime");
    std::fs::write(&binary, b"stock runtime").unwrap();
    std::fs::write(root.path().join("agents.build.json"), json!({"binary_sha256": digest, "vendor": {"runtime_features": ["model_provider_options"]}}).to_string()).unwrap();
    let config: NodeConfig = parse(json!({"harnessBinary": binary}));
    assert!(runtime_inputs::supports_provider_options(&config).unwrap());
    std::fs::write(&binary, b"different runtime").unwrap();
    assert!(!runtime_inputs::supports_provider_options(&config).unwrap());
}

#[test]
fn test_lora_adapters_share_endpoint_and_reject_invalid_or_old_runtime() {
    let profile = mb::parse_profile(&json!({
        "kind": "sglang",
        "url": "http://127.0.0.1:30001",
        "ranks": 4,
        "adapters": {"control": "zero-r0", "explore": "mutant-r0"}
    }))
    .unwrap();
    let declared = mb::adapter_bindings(&profile, &[&agent(json!({"id": "base"}))]).unwrap();
    assert_eq!(declared["control"], json!("zero-r0"));
    assert_eq!(declared["explore"], json!("mutant-r0"));

    let no_adapters = mb::parse_profile(&json!({"kind": "sglang", "url": "http://127.0.0.1:30001"})).unwrap();
    let err = mb::adapter_bindings(&no_adapters, &[&agent(json!({"id": "a", "adapter": "explore"}))]).unwrap_err();
    assert!(err.message.contains("not offered"), "{err}");
    assert!(mb::parse_profile(&json!({"kind": "sglang", "url": "http://127.0.0.1:30001", "adapters": ["explore"]})).is_err());
    let vllm = mb::parse_profile(&json!({"mode": "vllm", "url": "http://127.0.0.1:30001", "adapters": {"explore": "a"}})).unwrap();
    let err = mb::adapter_bindings(&vllm, &[&agent(json!({"id": "a", "adapter": "explore"}))]).unwrap_err();
    assert!(err.message.contains("SGLang"), "{err}");

    for model in [
        parse(json!({"kind": "sglang", "provider_options": {"lora_path": "registered"}})),
        parse(json!({"kind": "sglang", "key_file": "/operator/credentials"})),
    ] {
        let err = hs::check_model_configuration(&NodeConfig::default(), &model, false).unwrap_err();
        assert!(err.message.contains("missing provider options"), "{err}");
    }
}

#[test]
fn test_messaging_off_and_tools_publish_false_restrict_capabilities_and_machines() {
    let root = tempfile::tempdir().unwrap();
    let host = setup_host(root.path());
    let configure = |name: &str, extra: Value| {
        let work = root.path().join(name);
        std::fs::create_dir_all(&work).unwrap();
        hs::configure(&host, &work, &base_spec(extra), &serde_json::from_value(base_addrs()).unwrap(), &base_config(), None).unwrap()
    };

    let normal = &configure("default", json!({})).agents[0];
    assert!(normal.capabilities.iter().any(|item| item == "send"));
    assert!(normal.machines.iter().any(|item| item == "outbox"));

    let no_msg = &configure("no-msg", json!({"network": {"peerNetwork": true, "messaging": false}})).agents[0];
    assert!(!no_msg.capabilities.iter().any(|item| item == "send"));
    assert_eq!(no_msg.props["messaging"], json!(false));
    assert!(no_msg.machines.iter().any(|item| item == "outbox"));

    let no_pub = &configure("no-pub", json!({"tools": {"publish": false}})).agents[0];
    assert!(no_pub.capabilities.iter().any(|item| item == "send"));
    assert!(!no_pub.machines.iter().any(|item| item == "outbox"));
    assert!(!no_pub.props.contains_key("outbox"));
}

#[test]
fn test_product_hub_is_model_free_and_avoids_customer_agent_ids() {
    let ids = ["channels".to_string(), "worker".to_string()];
    let hub = hs::channel_hub(&ids);
    assert_ne!(hub, "channels");
    assert_ne!(hub, "worker");

    let root = tempfile::tempdir().unwrap();
    let views = root.path().join("views/multiplet");
    std::fs::create_dir_all(&views).unwrap();
    std::fs::write(views.join("session.tsx"), "export function Main() {}").unwrap();
    std::fs::write(views.join("channels.tsx"), "export function Hub() {}").unwrap();
    let work = root.path().join("fleet");
    std::fs::create_dir_all(&work).unwrap();
    let host = setup_host(root.path());
    let config: NodeConfig = parse(json!({
        "appView": views.join("session.tsx"),
        "tokenizer": "glm.json",
        "maxNewTokens": 2048,
        "models": {"default": {"url": "http://127.0.0.1:1/v1", "name": "glm"}},
        "harnessBinary": common::provider_options_runtime(),
    }));
    let applied = hs::configure(&host, &work, &base_spec(json!({})), &serde_json::from_value(base_addrs()).unwrap(), &config, None).unwrap();
    let hub_agent = applied.agents.iter().find(|agent| agent.entry.as_deref() == Some("Hub")).unwrap();
    assert_eq!(hub_agent.model, Some(serde_json::Value::Null));
}

#[test]
fn test_missing_dependency_blocks_harness_start_before_configuration() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/fleet");
    std::fs::create_dir_all(&work).unwrap();
    let mut host = setup_host(root.path());
    let permission = common::authorize(&work, "new");
    // The image validator cannot run: the start stops before its configuration.
    host.programs.image_worker = root.path().join("image_validation_worker");
    std::fs::write(&host.programs.image_worker, "").unwrap();

    let err = hs::start(&host, "new", &work, &base_spec(json!({})), &base_addrs(), &base_config(), true, None, Some(&permission), None, None).unwrap_err();
    assert!(err.is_control(), "{err}");
    assert!(err.message.contains("is not executable"), "{err}");
    assert!(!work.join("runtime/affordance.json").exists());
}

#[test]
fn test_capture_env_matches_pinned_runtime_if_present() {
    let node = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../node");
    let prepared = node.join("runtime/affordance/src/runtime/model.rs");
    let source = if prepared.is_file() {
        std::fs::read_to_string(prepared).unwrap()
    } else {
        let lock: Value = serde_json::from_str(&std::fs::read_to_string(node.join("runtime/affordance.lock.json")).unwrap()).unwrap();
        let commit = lock["commit"].as_str().unwrap();
        let repo = std::env::var_os("AFFORDANCE_REPOSITORY").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join("affordance"));
        let Ok(output) = std::process::Command::new("git").arg("-C").arg(&repo).args(["grep", "-h", "CAPTURE_DIR", commit, "--", "src"]).output() else { return };
        if !output.status.success() {
            return;
        }
        String::from_utf8(output.stdout).unwrap()
    };
    let pattern = regex::Regex::new(r#"env::var(?:_os)?\("([A-Z_]*CAPTURE_DIR)"\)"#).unwrap();
    let mut vars = pattern.captures_iter(&source).peekable();
    assert!(vars.peek().is_some());
    for var in vars {
        assert!(hs::CAPTURE_ENV.contains(&&var[1]), "missing {}", &var[1]);
    }
}
