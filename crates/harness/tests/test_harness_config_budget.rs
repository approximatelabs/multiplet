//! Bound the configuration emitted for large fleets before writing it to disk.
mod common;

use harness::host::Host;
use harness::doc::{Affordance, Fleet, NodeConfig};
use harness::errors::{Kind, Result};
use serde_json::json;
use std::path::PathBuf;

struct Budget {
    tmp: tempfile::TempDir,
    work: PathBuf,
    host_root: PathBuf,
    views: PathBuf,
    host: Host,
}

impl Budget {
    fn new() -> Budget {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("fleet");
        let host_root = tmp.path().join("host-root");
        let views = tmp.path().join("work-root");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&host_root).unwrap();
        std::fs::create_dir(&views).unwrap();
        let (host, _) = common::host(tmp.path());
        Budget { tmp, work, host_root, views, host }
    }

    fn platform(&self) -> NodeConfig {
        serde_json::from_value(json!({
            "service": {"user": "multiplet", "port": 8118},
            "hostRoot": self.host_root.to_str().unwrap(),
            "appView": format!("{}/views/multiplet/session.tsx", self.views.to_str().unwrap()),
            "tokenizer": "/data/multiplet/app/runtime/tokenizers/example-model.json",
            "maxNewTokens": 12288,
            "harnessAdmission": 1280,
            "models": {"default": {"kind": "sglang", "name": "example-model", "url": "http://192.0.2.10:30000", "ranks": 8}},
            "harnessSummary": {"maxNewTokens": 12288}
        })).unwrap()
    }

    fn spec_of(count: usize, command: &str) -> Fleet {
        let vms: Vec<_> = (0..count).map(|i| json!({
            "image": "worker", "memoryMiB": 512, "id": format!("vm-{i:04}"), "vcpu": 1,
            "network": {"internet": false, "capture": "connections", "captureContent": false}
        })).collect();
        let agents: Vec<_> = (0..count).map(|i| json!({"id": format!("agent-{i:04}"), "vm": format!("vm-{i:04}")})).collect();
        serde_json::from_value(json!({
            "command": command,
            "images": {"worker": {"base": "golden"}},
            "state": "running",
            "model": {"profile": "default"},
            "priority": 0,
            "vms": vms,
            "agents": agents,
            "lifetime": {"seconds": 3600, "finish": "cold", "warnings": []}
        })).unwrap()
    }

    fn configure(&self, spec: &Fleet) -> Result<Affordance> {
        let mut addresses = network::network::AddressMap::new();
        for (i, vm) in spec.vms.iter().enumerate() {
            let ip = std::net::Ipv4Addr::from(0x0a010102 + i as u32);
            addresses.insert(vm.id.clone(), network::network::Address { ip: Some(ip), ..Default::default() });
        }
        harness::harness::configure(&self.host, &self.work, spec, &addresses, &self.platform(), None)
    }
}

/// This thread's limit of the runtime configuration.
fn limit_to(bytes: u64) {
    let mut config = (*multiplet_config::get()).clone();
    config.limits.max_runtime_config_bytes = bytes;
    multiplet_config::set_thread(std::sync::Arc::new(config));
}

#[test]
fn test_the_budget_is_the_registry_row() {
    assert_eq!(harness::harness::runtime_config_bytes(), 256 * 1024 * 1024);
}

#[test]
fn test_a_configuration_over_the_budget_is_refused_before_anything_is_written() {
    let t = Budget::new();
    let spec = Budget::spec_of(64, &"x".repeat(32_768));
    limit_to(1024 * 1024);
    let refused = t.configure(&spec).unwrap_err();
    assert!(refused.is_control(), "{refused}");
    assert_eq!(refused.kind, Kind::Control);
    assert!(
        refused.message.contains("more than 1,048,576 bytes (limit max_runtime_config_bytes)"),
        "{}",
        refused.message
    );
    assert!(!t.work.join("runtime/affordance.json").exists());
    assert!(!t.work.join("runtime/bindings.json").exists());
    drop(t.tmp);
}

#[test]
fn test_a_configuration_within_the_budget_is_written() {
    let t = Budget::new();
    limit_to(1024 * 1024);
    let applied = t.configure(&Budget::spec_of(64, "Make the slowest query faster.")).unwrap();
    assert_eq!(applied.agents.iter().filter(|agent| agent.id.starts_with("agent-")).count(), 64);
    assert!(t.work.join("runtime/affordance.json").exists());
}

#[test]
fn test_start_idle_propagates_to_agent_props() {
    let t = Budget::new();
    let mut spec = Budget::spec_of(2, "Wait for incoming work.");
    spec.agents[0].start = Some(harness::doc::AgentStart::Idle);
    let applied = t.configure(&spec).unwrap();
    let a0 = applied.agents.iter().find(|a| a.id == "agent-0000").unwrap();
    let a1 = applied.agents.iter().find(|a| a.id == "agent-0001").unwrap();
    assert_eq!(a0.props.get("start_idle"), Some(&json!(true)));
    assert!(!a1.props.contains_key("start_idle"));
}
