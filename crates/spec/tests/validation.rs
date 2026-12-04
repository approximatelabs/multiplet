mod common;

use multiplet_spec::{
    datasets, endpoints, fleet, inline_apps, limit_registry, limits, publish, session,
    units, upgrade, v1, volumes,
};
use serde_json::{json, Value as J};

fn v1_fleet(spec: J) -> J {
    json!({
        "apiVersion": "fleet/v1",
        "kind": "Fleet",
        "metadata": {"name": "fleet"},
        "spec": spec
    })
}

fn normalize_strict(doc: J) -> multiplet_spec::Result<J> {
    fleet::normalize(&doc, true)
}

fn err_msg(res: multiplet_spec::Result<J>) -> String {
    let e = res.expect_err("expected SpecError");
    assert_eq!(e.kind, "SpecError", "unexpected error kind: {e}");
    e.message
}

// =========================================================================
// 1. Node limits & resource quotas (US-02 / US-18)
// =========================================================================

#[test]
fn test_node_limits_validation_and_unknown_limit_refusal() {
    // A node's limits are config store keys: the import refuses what the store would.
    let refused = |platform: J| multiplet_config::from_platform(&platform).1;
    assert!(refused(json!({})).is_empty());
    assert!(refused(json!({
        "limits": {"max_agents_per_fleet": 64, "max_vm_memory_mib": 65536, "max_vm_cpu": 16, "max_lifetime_s": 86400}
    }))
    .is_empty());

    // Non-object limits section refused.
    let errs = refused(json!({"limits": [1]}));
    assert!(errs.iter().any(|e| e.contains("must be an object")), "{errs:?}");

    // Unknown limit name refused by name.
    let errs = refused(json!({"limits": {"max_agent": 5}}));
    assert!(errs.iter().any(|e| e.contains("max_agent")), "{errs:?}");

    // Wrong types and out-of-range values refused.
    for bad in [
        json!({"max_vm_cpu": "8"}),
        json!({"max_vm_cpu": true}),
        json!({"max_vm_cpu": 0}),
        json!({"max_vm_cpu": 33}),
        json!({"max_agents_per_fleet": 10_001}),
        json!({"max_lifetime_s": 2_592_001}),
    ] {
        assert!(!refused(json!({"limits": bad})).is_empty(), "expected error for {bad}");
    }

    // An organization's limit is not a node's to set.
    let org_err = refused(json!({"limits": {"fleet_cpu": 4}}));
    assert!(org_err.iter().any(|e| e.contains("fleet_cpu")), "{org_err:?}");
}

#[test]
fn test_limits_check_node_caps_org_growth_and_memory_shapes() {
    // Fleet over node max_agents_per_fleet is refused, never silently lowered.
    let doc = v1_fleet(json!({"command": "work", "agents": [{"count": 5}]}));
    let (errs, _) = limits::check(&doc, &json!({"max_agents_per_fleet": 4}), &J::Null).unwrap();
    assert!(errs.iter().any(|m| m.contains("4")), "{errs:?}");

    // VM memory floor (512 MiB) and burst ceiling ratio (8x, 32 MiB/GiB) enforced.
    let low_mem = v1_fleet(json!({"command": "work", "agents": [{"count": 1, "vm": {"memoryMiB": 256}}]}));
    assert!(err_msg(normalize_strict(low_mem)).contains("512"));

    assert!(fleet::memory_shape_error(&json!(512), &json!(8192)).is_some(), "512 -> 8192 MiB exceeds 8x burst ratio");
    assert!(fleet::memory_shape_error(&json!(639), &json!(4096)).is_some()); // below 512 + 4*32 floor
    assert!(fleet::memory_shape_error(&json!(640), &json!(4096)).is_none()); // exact floor
    let no_ceiling = v1_fleet(json!({"command": "work", "agents": [{"count": 1, "vm": {"memoryMiB": 512}}]}));
    assert!(normalize_strict(no_ceiling).is_ok());

    // Org totals: growth is refused when already over, non-growth is allowed.
    let org_limits = limit_registry::org_limits(&json!({"total_agents": 10}));
    let others = json!({"fleets": 0, "agents": 0, "vms": 0, "cpu": 0, "memory_mib": 0});
    let before = json!({"fleets": 1, "agents": 12, "vms": 12, "cpu": 12, "memory_mib": 24576});
    let same = json!({"fleets": 1, "agents": 12, "vms": 12, "cpu": 12, "memory_mib": 24576});
    let larger = json!({"fleets": 1, "agents": 13, "vms": 13, "cpu": 13, "memory_mib": 26624});
    assert!(limits::total_errors(&same, &others, &org_limits, Some(&before)).is_empty());
    let growth_errs = limits::total_errors(&larger, &others, &org_limits, Some(&before));
    assert!(!growth_errs.is_empty());

    // Seed copy larger than quota names both sizes.
    let quota_spec = normalize_strict(v1_fleet(json!({
        "command": "work",
        "agents": [{"count": 1}],
        "storage": {"quota": {"diskMiB": 1024}}
    })))
    .unwrap()["spec"].clone();
    let copies = [("shared".to_string(), 2048 * 1024 * 1024, 10)];
    let seed_errs = limits::seed_quota_errors(&quota_spec, &J::Null, &copies);
    assert!(!seed_errs.is_empty());
    assert!(seed_errs[0].contains("2") && seed_errs[0].contains("1"), "{seed_errs:?}");

    // Standard units follow vCPU quota.
    let spec = normalize_strict(v1_fleet(json!({
        "command": "work",
        "agents": [{"count": 2, "vm": {"vcpu": 2, "memoryMiB": 2048}}]
    })))
    .unwrap()["spec"].clone();
    assert_eq!(units::standard_units(&spec), 4.0);
}

#[test]
fn seed_quota_reads_only_named_limits() {
    let body = json!({"vms": [{}]});
    let copies = [("shared".to_owned(), 2_097_152, 20)];
    assert!(limits::seed_quota_errors(&body, &json!([1, 1, 1, 10, 10, 10]), &copies).is_empty());
    let published = json!({
        "default_fleet_disk_mib": 1, "default_vm_disk_mib": 1, "max_fleet_disk_mib": 1,
        "default_fleet_inodes": 10, "default_vm_inodes": 10, "max_fleet_inodes": 10
    });
    assert_eq!(limits::seed_quota_errors(&body, &published, &copies).len(), 2);
}

#[test]
fn published_port_counts_are_optional_for_large_groups() {
    let doc = json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "spec": {
        "agents": [{}], "vmGroups": [{"count": u64::MAX, "template": {"network": {"ports": [{}, {}]}}}]
    }});
    let (errors, _) = limits::check(&doc, &json!({}), &J::Null).unwrap();
    assert_eq!(errors, ["each VM needs a numeric memoryMiB"]);
    let (errors, _) = limits::check(&doc, &json!({"max_published_ports": 1}), &J::Null).unwrap();
    assert_eq!(errors.last().unwrap(), "18446744073709551615 published ports exceeds the limit 1");
    // A count that would wrap the total to nothing is still over the limit.
    let wraps = json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "spec": {
        "agents": [{}], "vmGroups": [{"count": 1u64 << 63, "template": {"network": {"ports": [{}, {}]}}}]
    }});
    let (errors, _) = limits::check(&wraps, &json!({"max_published_ports": 0}), &J::Null).unwrap();
    assert_eq!(errors.last().unwrap(), "this node does not publish ports (no publish addresses are configured)");
}

// =========================================================================
// 2. Command/prompt/config byte limits & nesting depth (US-02 / DoS bounds)
// =========================================================================

#[test]
fn test_command_byte_size_limit_ascii_and_utf8() {
    let at_ascii = v1_fleet(json!({"command": "x".repeat(32_768), "agents": [{"count": 2}]}));
    assert!(normalize_strict(at_ascii).is_ok());

    let at_utf8 = v1_fleet(json!({"command": "é".repeat(16_384), "agents": [{"count": 2}]}));
    assert!(normalize_strict(at_utf8).is_ok());

    let over_ascii = v1_fleet(json!({"command": "x".repeat(32_769), "agents": [{"count": 2}]}));
    let msg = err_msg(normalize_strict(over_ascii));
    assert!(msg.contains("max_command_bytes") && msg.contains("32,769"), "{msg}");

    let over_utf8 = v1_fleet(json!({"command": "é".repeat(16_385), "agents": [{"count": 2}]}));
    let msg = err_msg(normalize_strict(over_utf8));
    assert!(msg.contains("max_command_bytes") && msg.contains("32,770"), "{msg}");
}

#[test]
fn test_prompt_and_app_config_byte_limits_and_fast_4096_rejection() {
    let ok_prompt = v1_fleet(json!({"command": "go", "agents": [{"count": 1, "prompt": "p".repeat(32_768)}]}));
    assert!(normalize_strict(ok_prompt).is_ok());
    let bad_prompt = v1_fleet(json!({"command": "go", "agents": [{"count": 1, "prompt": "p".repeat(32_769)}]}));
    assert!(err_msg(normalize_strict(bad_prompt)).contains("max_prompt_bytes"));

    let bad_cfg = v1_fleet(json!({
        "command": "go",
        "agents": [{"count": 1, "app": "custom"}],
        "apps": {"custom": {"code": "export function Main() {}", "props": {"blob": "a".repeat(17_000)}}}
    }));
    assert!(err_msg(normalize_strict(bad_cfg)).contains("max_app_config_bytes"));

    // Huge command across 4,096 agents is rejected quickly without quadratic expansion.
    let start = std::time::Instant::now();
    let huge = v1_fleet(json!({"command": "x".repeat(32_769), "agents": [{"count": 4096}]}));
    assert!(normalize_strict(huge).is_err());
    assert!(start.elapsed().as_secs() < 5, "rejection took {:?}", start.elapsed());
}

#[test]
fn test_nesting_depth_limit_and_surrogates() {
    fn nested(depth: usize) -> J {
        let mut node = json!(1);
        for _ in 0..depth {
            node = json!({"a": node});
        }
        node
    }
    // Past 64 levels is refused.
    let too_deep = v1_fleet(json!({
        "command": "go",
        "agents": [{"count": 1}],
        "apps": {"a": {"source": {"app.tsx": "export function Main() {}"}, "config": nested(65)}}
    }));
    let msg = err_msg(normalize_strict(too_deep));
    assert!(msg.contains("64") || msg.contains("deep") || msg.contains("depth"), "{msg}");

    // Valid emoji (surrogate pair in UTF-16) accepted.
    let emoji = v1_fleet(json!({"command": "go 😀", "agents": [{"count": 1}]}));
    assert!(normalize_strict(emoji).is_ok());
}

// =========================================================================
// 3. Strict grammar & unknown fields refused by name (US-02)
// =========================================================================

#[test]
fn test_unknown_fields_and_invalid_kinds_refused_by_name() {
    let bad_meta = json!({
        "apiVersion": "fleet/v1",
        "kind": "Fleet",
        "metadata": {"name": "f", "bogusMeta": 1},
        "spec": {"command": "work", "agents": [{"count": 1}]}
    });
    assert!(err_msg(normalize_strict(bad_meta)).contains("bogusMeta"));

    let bad_spec = v1_fleet(json!({"command": "work", "agents": [{"count": 1}], "typoField": true}));
    assert!(err_msg(normalize_strict(bad_spec)).contains("typoField"));

    // Pre-rename kind Swarm and unknown kind refused.
    for kind in ["Swarm", "Widget"] {
        let doc = json!({
            "apiVersion": "fleet/v1",
            "kind": kind,
            "metadata": {"name": "f"},
            "spec": {"command": "work", "agents": [{"count": 1}]}
        });
        assert!(normalize_strict(doc).is_err(), "kind {kind} should be refused");
    }

    // Missing / blank command and disagreeing task alias refused.
    assert!(normalize_strict(v1_fleet(json!({"agents": [{"count": 1}]}))).is_err());
    assert!(normalize_strict(v1_fleet(json!({"command": "   ", "agents": [{"count": 1}]}))).is_err());
    assert!(normalize_strict(v1_fleet(json!({"command": "a", "task": "b", "agents": [{"count": 1}]}))).is_err());

    let bad_state = v1_fleet(json!({"command": "a", "state": {"running": null}, "agents": [{"count": 1}]}));
    assert_eq!(err_msg(normalize_strict(bad_state)), "spec.state must be running or stopped");
    let stored = json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "demo"},
        "spec": {"command": "work", "state": {"stopped": null}, "agents": [{"id": "a", "vm": null}]}});
    assert_eq!(err_msg(normalize_strict(stored)), "spec.state must be running or stopped");

    // Legacy `profile` key points users to `name`.
    let bad_profile = v1_fleet(json!({"command": "work", "model": {"profile": "default"}, "agents": [{"count": 1}]}));
    let msg = err_msg(normalize_strict(bad_profile));
    assert!(msg.contains("model") && msg.contains("name"), "{msg}");
}

// =========================================================================
// 4. Heterogeneous VM/agent bindings, naming, hybrid models & fold (US-02/US-08)
// =========================================================================

#[test]
fn test_heterogeneous_bindings_naming_and_hybrid_models() {
    let doc = v1_fleet(json!({
        "command": "work",
        "model": "default",
        "vms": [{"name": "db", "memoryMiB": 1024, "vcpu": 2}],
        "agents": [
            {"name": "lead", "vm": {"id": "db"}, "model": "claude"},
            {"name": "worker", "count": 2, "model": {"url": "https://api.example.com/v1", "model": "m1", "key": {"secret": "api-key"}}},
            {"name": "planner", "vm": "none"}
        ]
    }));
    let norm = normalize_strict(doc).unwrap();
    let spec = norm["spec"].clone();
    let agents = spec["agents"].as_array().unwrap().clone();
    let ids: Vec<&str> = agents.iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["lead", "worker-0000", "worker-0001", "planner"]);

    // Each agent retains its own VM and model binding.
    assert_eq!(agents[0]["vm"], "db");
    assert_eq!(agents[0]["model"], "claude");
    assert_eq!(agents[3]["vm"], J::Null);
    let ep_name = &agents[1]["model"];
    assert!(endpoints::is_name(ep_name));
    assert_eq!(&agents[2]["model"], ep_name);
    // Inline endpoint is lowered once under spec.endpoints.
    assert_eq!(spec["endpoints"].as_object().unwrap().len(), 1);

    // Ambiguous / unknown VM binding refused.
    let bad_vm = v1_fleet(json!({"command": "work", "agents": [{"name": "a", "vm": "nonexistent"}]}));
    assert!(normalize_strict(bad_vm).is_err());

    // Session fold retains only explicitly configured keys.
    let fold_doc = v1_fleet(json!({
        "command": "work",
        "agents": [{"count": 1}],
        "apps": {"session": {"config": {"fold": {"c_hi": 50000}}}}
    }));
    let norm_fold = normalize_strict(fold_doc).unwrap()["spec"].clone();
    let fold = session::fold_of(&norm_fold);
    assert_eq!(fold["c_hi"], 50_000);
    assert!(!fold.contains_key("c_lo"));
}

// =========================================================================
// 5. Storage, volume mounts, disk quotas & seeds (US-15)
// =========================================================================

#[test]
fn test_storage_volumes_mounts_quotas_and_seeds() {
    // Named volumes, read-only access, scope: vm, and disk quota lower cleanly.
    let doc = v1_fleet(json!({
        "command": "work",
        "agents": [{"count": 2}],
        "storage": {
            "shared": {"scope": "vm"},
            "data": {"mount": "/data", "access": {"read": "all"}, "seed": {"dataset": "archive@v1"}},
            "repo": {"mount": "/repo", "seed": {"fleet": "earlier-run"}},
            "quota": {"diskMiB": 4096}
        }
    }));
    let spec = normalize_strict(doc).unwrap()["spec"].clone();
    let vols = &spec["volumes"];
    assert_eq!(vols["shared"]["scope"], "vm");
    assert_eq!(vols["data"]["readOnly"], true);
    assert_eq!(spec["diskQuota"]["diskMiB"], 4096);

    // Duplicate / overlapping mounts and reserved system mount paths refused.
    let dup_mount = v1_fleet(json!({
        "command": "work",
        "agents": [{"count": 1}],
        "storage": {"a": {"mount": "/data"}, "b": {"mount": "/data"}}
    }));
    assert!(normalize_strict(dup_mount).is_err());
    assert!(volumes::mount_path(Some("/etc"), "mount").is_err());
    assert!(volumes::overlaps(&[("a".into(), "/data".into()), ("b".into(), "/data/sub".into())]).is_err());

    // Git and url seeds are refused with one stable message: push a dataset instead.
    for source in [
        json!({"git": "https://example.com/org/repo.git", "ref": "v1"}),
        json!({"git": {"url": "https://example.com/org/repo.git"}}),
        json!({"url": "https://example.com/archive.tar.gz"}),
        json!({"url": "http://insecure.example.com/a.tar.gz", "sha256": "0"}),
    ] {
        let doc = v1_fleet(json!({
            "command": "work",
            "agents": [{"count": 1}],
            "storage": {"shared": {"seed": source}}
        }));
        let refused = normalize_strict(doc).unwrap_err().to_string();
        assert!(refused.contains("storage.shared.seed: git and url seeds are not supported: push the directory as a dataset (multiplet dataset push DIR --name NAME) and seed from {dataset: NAME@ref}"), "{refused}");
    }
    let mut stored = json!({"git": "https://example.com/r.git"});
    let refused = multiplet_spec::seeds::volume_seed(&mut stored, "volumes.shared.seed").unwrap_err().to_string();
    assert!(refused.contains(multiplet_spec::seeds::GIT_URL_SEED_REFUSED), "{refused}");

    // Bad fleet seeds refused.
    for bad_seed in [
        json!({"fleet": ""}),
        json!({"fleet": "ok", "volume": "../bad"}),
    ] {
        let doc = v1_fleet(json!({
            "command": "work",
            "agents": [{"count": 1}],
            "storage": {"shared": {"seed": bad_seed}}
        }));
        assert!(normalize_strict(doc).is_err(), "seed {bad_seed} should be refused");
    }

    // Dataset manifests: canonical digest is key-order independent and v1/v2 agree; malformed rejected.
    let sha_a = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
    let m1 = json!({
        "format": "multiplet-dataset/v1",
        "blobs": [{"sha256": sha_a, "size": 1}],
        "files": [{"path": "a", "size": 1, "mode": 420, "sha256": sha_a, "data": [[0, 0, 1]]}]
    });
    let m2 = json!({
        "files": [{"data": [[0, 0, 1]], "sha256": sha_a, "mode": 420, "size": 1, "path": "a"}],
        "blobs": [{"size": 1, "sha256": sha_a}],
        "format": "multiplet-dataset/v1"
    });
    assert_eq!(datasets::digest(&m1), datasets::digest(&m2));
    assert!(datasets::check(&json!({"format": "multiplet-dataset/v1"}), false, None, None).is_err());

    // Legacy stored document upgrade turns top-level `shared` into `volumes.shared`.
    let upgraded = upgrade::shared_to_volume(&json!({"command": "work", "shared": {"seed": "ds:v1"}}));
    assert!(upgraded["volumes"].get("shared").is_some());
}

// =========================================================================
// 6. Network policy & published ports (US-08)
// =========================================================================

#[test]
fn test_network_policy_and_publish_address_validation() {
    // Valid v1 network policy (egress allowlist/internet/none, peers, expose, capture, bandwidthMbps).
    let ok = v1_fleet(json!({
        "command": "work",
        "agents": [{"count": 2}],
        "network": {
            "default": {
                "egress": {"allow": ["api.example.com"]},
                "peers": "all",
                "expose": [{"port": 8080, "protocol": "tcp", "to": "all"}],
                "capture": "requests",
                "bandwidthMbps": {"up": 50}
            }
        }
    }));
    normalize_strict(ok).unwrap();

    // Invalid capture, egress, peers, and non-positive bandwidthMbps rejected.
    for bad_net in [
        json!({"capture": "bogus"}),
        json!({"egress": {"allow": ["api.example.com"]}, "capture": "connections"}),
        json!({"egress": 123}),
        json!({"egress": {"allow": []}}),
        json!({"peers": "invalid"}),
        json!({"bandwidthMbps": {"up": 0}}),
        json!({"bandwidthMbps": {"down": -5}}),
    ] {
        let doc = v1_fleet(json!({"command": "work", "agents": [{"count": 1}], "network": {"default": bad_net}}));
        assert!(normalize_strict(doc).is_err(), "network {bad_net} should be refused");
    }

    // Published port grammar: loopback, link-local, fleet-network, unspecified, multicast rejected;
    // routable and private LAN addresses accepted.
    for refused in ["0.0.0.0", "127.0.0.1", "169.254.1.1", "10.128.0.1", "224.0.0.1", "255.255.255.255"] {
        assert!(
            publish::host_ip(&json!(refused)).is_err(),
            "{refused} must be rejected"
        );
    }
    for allowed in ["192.0.2.10", "198.51.100.4", "10.0.0.5", "192.168.1.20"] {
        assert!(
            publish::host_ip(&json!(allowed)).is_ok(),
            "{allowed} should be allowed"
        );
    }

    // Node publish policy refuses unlisted hostIP, reserved service ports, and over-cap counts.
    let vms = json!([
        {"id": "vm-0", "network": {"ports": [{"hostIP": "192.0.2.10", "hostPort": 8118, "guestPort": 80}]}}
    ]);
    let errs = publish::errors(&vms, &["192.0.2.10".into()], &[8118], 4);
    assert!(errs.iter().any(|m| m.contains("reserved")), "{errs:?}");
}

// =========================================================================
// 7. Model endpoints, secret references & inline apps (US-20)
// =========================================================================

#[test]
fn test_model_endpoints_secret_references_and_inline_app_imports() {
    assert!(endpoints::is_secret_name("openrouter-key"));
    assert!(!endpoints::is_secret_name("BAD_SECRET"));
    assert!(!endpoints::is_secret_name(""));

    let parsed = endpoints::parse(json!({
            "url": "https://api.example.com/v1",
            "model": "gpt-test",
            "context": 131072,
            "key": {"secret": "provider-key"}
        }), "spec.model").unwrap();
    assert_eq!(parsed["key"]["secret"], "provider-key");

    // Inline raw secret / unknown key / non-http URL rejected.
    for bad_ep in [
        json!({"url": "ftp://example.com/v1", "model": "m"}),
        json!({"url": "https://api.example.com/v1", "model": "m", "apiKey": "sk-raw-secret"}),
        json!({"url": "https://api.example.com/v1", "model": "m", "key": {"secret": "INVALID KEY"}}),
        json!({"mode": "bogus", "url": "https://api.example.com/v1", "model": "m"}),
        json!({"mode": "openai-chat", "model": "m"}),
        json!({"mode": "responses", "model": "gpt-5", "url": "https://api.openai.com/v1/responses"}),
        json!({"mode": "responses", "model": "gpt-5", "cacheTtl": "1h"}),
        json!({"mode": "anthropic", "model": "claude-opus-4-6", "strictTools": true}),
        json!({"mode": "anthropic", "model": "claude-opus-4-6", "cacheTtl": "2h"}),
        json!({"mode": "anthropic", "model": "claude-opus-4-6", "headers": {"X-Api-Key": "nope"}}),
        json!({"mode": "anthropic", "model": "claude-opus-4-6", "headers": {"Anthropic-Version": "2023-06-01"}}),
    ] {
        assert!(endpoints::parse(bad_ep.clone(), "spec.model").is_err(), "should reject {bad_ep}");
    }

    // Native OpenAI Responses and Anthropic Messages BYOK modes work with default URLs and provider options.
    let resp = endpoints::parse(json!({
        "mode": "responses",
        "model": "gpt-4.1",
        "context": 200000,
        "providerOptions": {"reasoning": {"effort": "high"}},
        "strictTools": true,
        "key": {"secret": "openai-key"}
    }), "spec.model").unwrap();
    assert_eq!(resp["mode"], "responses");
    assert_eq!(resp["url"], "https://api.openai.com/v1");
    assert_eq!(resp["strictTools"], true);
    assert_eq!(resp["providerOptions"]["reasoning"]["effort"], "high");

    let anth = endpoints::parse(json!({
        "mode": "anthropic",
        "model": "claude-opus-4-6",
        "context": 200000,
        "cacheTtl": "1h",
        "headers": {"anthropic-beta": "prompt-caching-2024-07-31"},
        "providerOptions": {"thinking": {"type": "enabled", "budget_tokens": 4096}},
        "key": {"secret": "anthropic-key"}
    }), "spec.model").unwrap();
    assert_eq!(anth["mode"], "anthropic");
    assert_eq!(anth["url"], "https://api.anthropic.com");
    assert_eq!(anth["cacheTtl"], "1h");

    // Inline {mode: responses, ...} without explicit url lowers cleanly in fleet/v1.
    let resp_doc = v1_fleet(json!({
        "command": "work",
        "model": {"mode": "responses", "model": "gpt-4.1", "context": 200000, "key": {"secret": "openai-key"}},
        "agents": [{"count": 1}]
    }));
    let resp_spec = normalize_strict(resp_doc).unwrap()["spec"].clone();
    assert_eq!(endpoints::secrets_of(&resp_spec), vec!["openai-key"]);
    let ep_obj = resp_spec["endpoints"].as_object().unwrap().values().next().unwrap();
    assert_eq!(ep_obj["mode"], "responses");
    assert_eq!(ep_obj["url"], "https://api.openai.com/v1");

    // secrets_of extracts only secret names from a normalized fleet spec.
    let doc = v1_fleet(json!({
        "command": "work",
        "model": {"url": "https://api.example.com/v1", "model": "m1", "key": {"secret": "alpha-key"}},
        "agents": [{"count": 1}]
    }));
    let spec = normalize_strict(doc).unwrap()["spec"].clone();
    assert_eq!(endpoints::secrets_of(&spec), vec!["alpha-key"]);

    // Inline apps reject path escapes, missing files, and dynamic imports.
    for bad_src in [
        r#"import {x} from "../escape.tsx"; export function Main() { return x; }"#,
        r#"import {x} from "./missing.tsx"; export function Main() { return x; }"#,
        r#"export function Main() { return import("./dyn.tsx"); }"#,
    ] {
        let app = json!({"code": bad_src});
        assert!(inline_apps::validate(&app).is_err(), "source should be rejected: {bad_src}");
    }

}

#[test]
fn inline_endpoints_keep_their_name_order_and_normalized_url() {
    let endpoint = json!({"sampling": {"temperature": 0.00001}, "model": "café", "url": "https://m.example/v1///"});
    let doc = v1_fleet(json!({"command": "go", "model": endpoint, "agents": [{"name": "a", "vm": "none"}]}));
    let (mut lowered, _) = v1::lower(&doc).unwrap();
    let stored = &mut lowered["spec"]["endpoints"]["ep-0462eee41c74"];
    assert_eq!(stored.as_object().unwrap().keys().collect::<Vec<_>>(), ["url", "model", "sampling"]);
    assert_eq!(stored["url"], "https://m.example/v1");
    stored["url"] = "https://m.example/v1/".into();
    let normalized = normalize_strict(lowered).unwrap();
    assert_eq!(normalized["spec"]["endpoints"]["ep-0462eee41c74"]["url"], "https://m.example/v1/");
}

#[test]
fn typed_fleet_records_keep_wire_names_and_number_kinds() {
    let doc = v1_fleet(json!({
        "command": "work",
        "lifetime": {"seconds": 60.0, "warnings": [5, 10.0]},
        "agents": [{"name": "worker", "vm": {
            "vcpu": 2, "cpuQuota": 1, "cpuLimit": 2.0, "memoryMiB": 1024
        }}],
        "network": {"default": {"bandwidthMbps": {"down": 15, "up": 15.0}}}
    }));
    let normalized = normalize_strict(doc).unwrap();
    let mut json = normalized.clone();
    let vm = &json["spec"]["vms"][0];
    assert_eq!(vm["vcpu"].as_u64(), Some(2));
    assert_eq!(vm["cpuQuota"].as_u64(), Some(1));
    assert!(vm["cpuLimit"].is_f64());
    assert_eq!(vm["memoryMiB"].as_u64(), Some(1024));
    assert_eq!(vm["network"]["bandwidthMbps"].as_u64(), Some(15));
    assert!(vm["network"]["uploadMbps"].is_f64());
    let life = &json["spec"]["lifetime"];
    assert!(life["seconds"].is_f64());
    assert!(life["warnings"][0].is_f64());
    assert_eq!(life["warnings"][1].as_u64(), Some(5));

    // The stored fleet goes through the same normalization with bounds disabled.
    let loaded = json.clone();
    assert_eq!(fleet::normalize(&loaded, false).unwrap(), normalized);

    json["spec"]["vms"][0]["cpuLimit"] = json!("fast");
    let error = fleet::normalize(&json, false).unwrap_err();
    let id = json["spec"]["vms"][0]["id"].as_str().unwrap();
    assert!(error.message.contains(&format!("VM {id}.cpuLimit:")), "{error}");
}

#[test]
fn typed_fleet_validation_keeps_actionable_paths() {
    let bad = v1_fleet(json!({
        "command": "work",
        "agents": [{"name": "worker"}],
        "storage": {"shared": {"scope": "group"}}
    }));
    let error = v1::lower(&bad).unwrap_err();
    assert_eq!(
        error.message,
        "spec.storage.shared.scope: scope: group is not supported by this node yet"
    );
    let bad = v1_fleet(json!({
        "command": "work",
        "agents": [{"name": "worker", "vm": {"cpuLimit": "fast"}}]
    }));
    let error = v1::lower(&bad).unwrap_err();
    assert!(error.message.contains(".vm.cpuLimit:"), "{error}");

    let doc = v1_fleet(json!({
        "command": "work",
        "agents": [{"name": "worker", "vm": {"vcpu": 8}}]
    }));
    let (errors, _) = limits::check(&doc, &json!({"max_vm_cpu": 4}), &J::Null).unwrap();
    assert!(errors.iter().any(|error| error.contains("vcpu 8 exceeds the limit 4")), "{errors:?}");
}

#[test]
fn limit_summaries_keep_empty_totals_and_optional_lifetime_fields() {
    let totals = r#"{"agents":0,"vms":0,"cpu":0,"memory_mib":0,"standard_units":0.0"#;
    for doc in [J::Null, json!({"apiVersion":"fleet/v1"}), json!({"spec":null})] {
        let (errors, summary) = limits::check(&doc, &J::Null, &json!(5)).unwrap();
        assert!(!errors.is_empty());
        assert_eq!(summary.to_string(), format!("{totals}}}"));
    }
    for (life, seconds, suffix) in [
        (json!({}), J::Null, "}"),
        (json!({}), json!(5.0), r#","lifetime_s":5.0}"#),
        (json!({"mode":"manual"}), J::Null, r#","lifetime_mode":"manual","lifetime_s":null}"#),
        (json!({"mode":"manual"}), json!(5), r#","lifetime_mode":"manual","lifetime_s":5}"#),
    ] {
        let doc = json!({"apiVersion":fleet::VERSION,"kind":"Fleet","spec":{"lifetime":life}});
        let (_, summary) = limits::check(&doc, &J::Null, &seconds).unwrap();
        assert_eq!(summary.to_string(), format!("{totals}{suffix}"));
    }
}

#[test]
fn normalized_lifetimes_keep_mode_and_first_warning_spelling() {
    let (mut doc, _) = v1::lower(&v1_fleet(json!({"command":"work","agents":[{"name":"a","vm":"none"}]}))).unwrap();
    doc["metadata"] = json!({"labels":{"z":"last","a":"first"},"name":"fleet"});
    for (life, expected) in [
        (None, r#"{"seconds":3600,"finish":"cold","warnings":[]}"#),
        (Some(json!({"finish":"hot","mode":"manual"})), r#"{"mode":"manual","finish":"hot","warnings":[]}"#),
        (Some(json!({"seconds":10.0})), r#"{"seconds":10.0,"finish":"cold","warnings":[]}"#),
        (Some(json!({"warnings":[-0.0,3.0,0,5,3],"seconds":12,"mode":"finite"})),
         r#"{"mode":"finite","seconds":12,"finish":"cold","warnings":[5,3.0,-0.0]}"#),
    ] {
        if let Some(life) = life {
            doc["spec"]["lifetime"] = life;
        } else {
            doc["spec"].as_object_mut().unwrap().shift_remove("lifetime");
        }
        let out = fleet::normalize(&doc, false).unwrap();
        assert_eq!(out["spec"]["lifetime"].to_string(), expected);
        assert_eq!(out["metadata"].to_string(), r#"{"name":"fleet","labels":{"a":"first","z":"last"}}"#);
    }
}

#[test]
fn lowering_keeps_seed_wire_forms_and_the_publish_switch() {
    for (seed, expected) in [
        (json!("./tree"), r#""./tree""#),
        (json!({"dataset":"archive"}), r#"{"dataset":"archive@latest"}"#),
        (json!({"fleet":" fleet "}), r#"{"fleet":"fleet"}"#),
        (json!({"volume":"logs","fleet":" fleet "}), r#"{"fleet":"fleet","volume":"logs"}"#),
    ] {
        let doc = v1_fleet(json!({"command":"work","agents":[{"name":"a","vm":"none"}],
            "tools":{"publish":false},"storage":{"shared":{"seed":seed}}}));
        let (lowered, _) = v1::lower(&doc).unwrap();
        let seed = &lowered["spec"]["volumes"]["shared"]["seed"];
        assert_eq!(seed.to_string(), expected);
        assert_eq!(lowered["spec"]["tools"].to_string(), r#"{"publish":false}"#);
        if seed.is_object() {
            let out = fleet::normalize(&lowered, false).unwrap();
            assert_eq!(out["spec"]["volumes"]["shared"]["seed"].to_string(), expected);
            assert_eq!(out["spec"]["tools"], lowered["spec"]["tools"]);
        }
    }
    for tools in [json!({}), json!({"publish":true})] {
        let doc = v1_fleet(json!({"command":"work","agents":[{"name":"a","vm":"none"}],"tools":tools}));
        let (mut lowered, _) = v1::lower(&doc).unwrap();
        assert!(lowered["spec"].get("tools").is_none());
        lowered["spec"]["tools"] = tools;
        assert!(fleet::normalize(&lowered, false).unwrap()["spec"].get("tools").is_none());
    }
}

#[test]
fn channel_assignment_keeps_priority_width_and_disabled_rules() {
    let agents = vec!["a".to_owned(), "b".to_owned()];
    let groups: J = serde_json::from_str(r#"[{"name":"ring","modulo":1000000000000000000000000},
        {"name":"team","size":2,"modulo":false}]"#).unwrap();
    let mut block = json!({"enabled":true,"groups":groups});
    let joined = multiplet_spec::channels::memberships(&agents, block.as_object().unwrap()).unwrap();
    assert_eq!(joined[0].1, ["ring-000000000000000000000000", "team-1"]);
    assert_eq!(joined[1].1, ["ring-000000000000000000000001", "team-1"]);
    block["groups"] = json!([{"name":"team","agentGroups":["workers"]}]);
    let error = multiplet_spec::channels::memberships(&agents, block.as_object().unwrap()).unwrap_err();
    assert_eq!(error.kind, "InvalidValue");
    assert_eq!(error.message, "resolve agentGroups before computing memberships");
    block["enabled"] = false.into();
    let joined = multiplet_spec::channels::memberships(&agents, block.as_object().unwrap()).unwrap();
    assert!(joined.iter().all(|(_, names)| names.is_empty()));
}

#[test]
fn start_idle_fleet_and_per_group_lowering() {
    // Fleet-level start: idle allows omitting spec.command and marks every agent idle.
    let idle_fleet = v1_fleet(json!({
        "start": "idle",
        "agents": [
            {"name": "lead", "vm": "none"},
            {"name": "worker", "count": 2, "vm": "none"}
        ]
    }));
    let norm = normalize_strict(idle_fleet).unwrap();
    let spec = &norm["spec"];
    assert!(!spec["command"].as_str().unwrap().trim().is_empty());
    let agents = spec["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 3);
    for a in agents {
        assert_eq!(a["start"], "idle");
    }

    // Per-group start overrides fleet default; active agents omit start for canonical byte-identity.
    let mixed = v1_fleet(json!({
        "command": "coordinate",
        "start": "idle",
        "agents": [
            {"name": "router", "start": "active", "vm": "none"},
            {"name": "pool", "count": 2, "vm": "none"}
        ]
    }));
    let norm_mixed = normalize_strict(mixed).unwrap();
    let agents_mixed = norm_mixed["spec"]["agents"].as_array().unwrap();
    assert!(agents_mixed[0].get("start").is_none());
    assert_eq!(agents_mixed[1]["start"], "idle");
    assert_eq!(agents_mixed[2]["start"], "idle");

    // Active agent without spec.command is still rejected.
    let missing_cmd = v1_fleet(json!({
        "start": "idle",
        "agents": [{"name": "router", "start": "active", "vm": "none"}]
    }));
    assert!(normalize_strict(missing_cmd).is_err());

    // Invalid start value rejected at both fleet and group levels.
    let bad_fleet = v1_fleet(json!({"command": "x", "start": "paused", "agents": [{"name": "a", "vm": "none"}]}));
    assert!(err_msg(normalize_strict(bad_fleet)).contains("active or idle"));
    let bad_group = v1_fleet(json!({"command": "x", "agents": [{"name": "a", "start": "sleeping", "vm": "none"}]}));
    assert!(err_msg(normalize_strict(bad_group)).contains("active or idle"));

    // Explicit start: active is byte-identical to omitting start.
    let plain = normalize_strict(v1_fleet(json!({"command": "x", "agents": [{"name": "a", "vm": "none"}]}))).unwrap();
    let explicit = normalize_strict(v1_fleet(json!({"command": "x", "start": "active", "agents": [{"name": "a", "start": "active", "vm": "none"}]}))).unwrap();
    assert_eq!(plain, explicit);
}

#[test]
fn fleet_api_vm_scopes_normalize_and_validate() {
    let doc = v1_fleet(json!({
        "command": "serve",
        "vms": [
            {"name": "app", "memoryMiB": 1024, "fleetApi": true},
            {"name": "watcher", "memoryMiB": 1024, "fleetApi": ["status", "events", "status"]},
            {"name": "worker", "memoryMiB": 1024, "fleetApi": false}
        ],
        "agents": [{"name": "a", "vm": {"id": "worker"}}]
    }));
    let norm = normalize_strict(doc).unwrap();
    let vms = norm["spec"]["vms"].as_array().unwrap();
    assert_eq!(vms[0]["fleetApi"], json!(["events", "messages", "status"]));
    assert_eq!(vms[1]["fleetApi"], json!(["events", "status"]));
    assert!(vms[2].get("fleetApi").is_none());

    // Inline VM shape also supports fleetApi.
    let inline = v1_fleet(json!({
        "command": "serve",
        "agents": [{"name": "bridge", "vm": {"memoryMiB": 1024, "fleetApi": ["messages"]}}]
    }));
    let norm_inline = normalize_strict(inline).unwrap();
    assert_eq!(norm_inline["spec"]["vms"][0]["fleetApi"], json!(["messages"]));

    // Empty or unknown scope refused.
    let empty = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "app", "memoryMiB": 1024, "fleetApi": []}],
        "agents": [{"name": "a", "vm": {"id": "app"}}]
    }));
    assert!(normalize_strict(empty).is_err());

    let bad_scope = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "app", "memoryMiB": 1024, "fleetApi": ["admin"]}],
        "agents": [{"name": "a", "vm": {"id": "app"}}]
    }));
    assert!(err_msg(normalize_strict(bad_scope)).contains("unknown scope"));
}

#[test]
fn managed_ingress_validation_and_lowering() {
    let doc = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "web", "memoryMiB": 1024, "fleetApi": true}],
        "agents": [
            {"name": "builder", "vm": {"memoryMiB": 1024}},
            {"name": "worker", "vm": {"id": "web"}}
        ],
        "ingress": [
            {"name": "app", "vm": "web", "port": 3000},
            {"name": "preview", "vm": "builder", "port": 8080, "auth": "link"},
            {"name": "public-api", "vm": "web", "port": 4000, "auth": "public"}
        ]
    }));
    let norm = normalize_strict(doc).unwrap();
    let ing = norm["spec"]["ingress"].as_array().unwrap();
    assert_eq!(ing.len(), 3);
    assert_eq!(ing[0], json!({"name": "app", "vm": "web", "port": 3000, "auth": "org"}));
    assert_eq!(ing[1], json!({"name": "preview", "vm": "builder", "port": 8080, "auth": "link"}));
    assert_eq!(ing[2], json!({"name": "public-api", "vm": "web", "port": 4000, "auth": "public"}));

    // Unknown VM refused.
    let bad_vm = v1_fleet(json!({
        "command": "serve",
        "agents": [{"name": "a", "vm": "none"}],
        "ingress": [{"name": "app", "vm": "ghost", "port": 3000}]
    }));
    assert!(err_msg(normalize_strict(bad_vm)).contains("no VM"));

    // Duplicate name, invalid auth, port 0, uppercase name all refused.
    let dup = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "web", "memoryMiB": 1024}],
        "agents": [{"name": "a", "vm": {"id": "web"}}],
        "ingress": [{"name": "app", "vm": "web", "port": 3000}, {"name": "app", "vm": "web", "port": 3001}]
    }));
    assert!(err_msg(normalize_strict(dup)).contains("duplicate"));

    let bad_auth = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "web", "memoryMiB": 1024}],
        "agents": [{"name": "a", "vm": {"id": "web"}}],
        "ingress": [{"name": "app", "vm": "web", "port": 3000, "auth": "oauth"}]
    }));
    assert!(err_msg(normalize_strict(bad_auth)).contains("org, link, or public"));

    let bad_port = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "web", "memoryMiB": 1024}],
        "agents": [{"name": "a", "vm": {"id": "web"}}],
        "ingress": [{"name": "app", "vm": "web", "port": 0}]
    }));
    assert!(normalize_strict(bad_port).is_err());

    let bad_name = v1_fleet(json!({
        "command": "serve",
        "vms": [{"name": "web", "memoryMiB": 1024}],
        "agents": [{"name": "a", "vm": {"id": "web"}}],
        "ingress": [{"name": "Bad_Name", "vm": "web", "port": 3000}]
    }));
    assert!(normalize_strict(bad_name).is_err());
}

#[test]
fn v1_ergonomics_readonly_archive_false_flat_channels_and_max_tokens_field() {
    // 1. storage.<name>.readOnly: true + writable archive: false + flattened apps.channels
    let fleet = v1_fleet(json!({
        "command": "work",
        "permissions": {"default": {"message": "all"}},
        "model": {
            "mode": "openai-chat",
            "url": "https://api.openai.com/v1",
            "model": "gpt-5",
            "maxTokensField": "max_completion_tokens"
        },
        "storage": {
            "corpus": {"mount": "/data/corpus", "readOnly": true, "seed": {"dataset": "atlas@v1"}},
            "scratch": {"mount": "/scratch", "archive": false},
            "shared": {}
        },
        "apps": {
            "channels": {
                "enabled": true,
                "fullFleetChannel": true,
                "allow": ["create", "join", "list"],
                "channels": [{"name": "team", "groups": ["workers"]}]
            }
        },
        "agents": [{"name": "workers", "count": 2, "vm": "none"}]
    }));
    let out = normalize_strict(fleet).unwrap();
    let vols = &out["spec"]["volumes"];
    assert_eq!(vols["corpus"]["readOnly"], true);
    assert_eq!(vols["corpus"]["archive"], false);
    assert_eq!(vols["scratch"]["readOnly"], false);
    assert_eq!(vols["scratch"]["archive"], false);
    assert_eq!(vols["shared"]["readOnly"], false);
    assert_eq!(vols["shared"]["archive"], true);

    let ch = &out["spec"]["apps"]["session"]["config"]["channels"];
    assert_eq!(ch["enabled"], true);
    assert_eq!(ch["fullFleetChannel"], true);
    assert_eq!(ch["allow"], json!(["create", "join", "list"]));
    assert_eq!(ch["groups"][0]["name"], "team");

    let eps = out["spec"]["endpoints"].as_object().unwrap();
    let ep = eps.values().next().unwrap();
    assert_eq!(ep["maxTokensField"], "max_completion_tokens");

    // Conflicting readOnly + access refused.
    let conflict = v1_fleet(json!({
        "command": "work",
        "storage": {
            "corpus": {"readOnly": true, "access": {"read": "all"}, "seed": {"dataset": "atlas@v1"}}
        },
        "agents": [{"name": "a", "vm": "none"}]
    }));
    assert!(err_msg(normalize_strict(conflict)).contains("either readOnly or access"));

    // Duplicate channels keys in both top-level and config refused.
    let dup_ch = v1_fleet(json!({
        "command": "work",
        "permissions": {"default": {"message": "all"}},
        "apps": {
            "channels": {
                "fullFleetChannel": true,
                "config": {"fullFleetChannel": false}
            }
        },
        "agents": [{"name": "a", "vm": "none"}]
    }));
    assert!(err_msg(normalize_strict(dup_ch)).contains("cannot be set in both"));

    // maxTokensField refused on non-openai-chat modes.
    let bad_mtf = v1_fleet(json!({
        "command": "work",
        "model": {"mode": "responses", "model": "gpt-5", "maxTokensField": "max_completion_tokens"},
        "agents": [{"name": "a", "vm": "none"}]
    }));
    assert!(err_msg(normalize_strict(bad_mtf)).contains("only supported for mode openai-chat"));
}

#[test]
fn sleep_policy_and_fleet_api_lifecycle_scope() {
    let fleet = v1_fleet(json!({
        "start": "idle",
        "lifetime": {"mode": "manual"},
        "sleep": {"mode": "idle", "after": "5m", "cpuThresholdPct": 3.5},
        "vms": [
            {"name": "sentinel", "memoryMiB": 512, "fleetApi": ["events", "messages", "status", "lifecycle"], "sleep": {"mode": "off"}},
            {"name": "workers", "count": 2, "memoryMiB": 2048}
        ],
        "agents": [
            {"name": "lead", "vm": {"id": "sentinel"}},
            {"name": "w", "count": 2, "vm": {"group": "workers"}}
        ]
    }));
    let out = normalize_strict(fleet).unwrap();
    assert_eq!(out["spec"]["sleep"]["mode"], "idle");
    assert_eq!(out["spec"]["sleep"]["afterSeconds"], 300);
    assert_eq!(out["spec"]["sleep"]["cpuThresholdPct"], 3.5);

    let vms = out["spec"]["vms"].as_array().unwrap();
    // Sentinel explicitly opted out with mode: off (must NOT inherit fleet default!).
    assert!(vms[0].get("sleep").is_none());
    assert_eq!(vms[0]["fleetApi"], json!(["events", "lifecycle", "messages", "status"]));
    // Workers inherited spec.sleep.
    assert_eq!(vms[1]["sleep"]["mode"], "idle");
    assert_eq!(vms[1]["sleep"]["afterSeconds"], 300);
    assert_eq!(vms[2]["sleep"]["mode"], "idle");

    // Bounds & bad modes refused.
    let too_short = v1_fleet(json!({
        "command": "work",
        "sleep": {"mode": "idle", "after": "5s"},
        "agents": [{"name": "a"}]
    }));
    assert!(err_msg(normalize_strict(too_short)).contains("between 15s and 86400s"));

    let bad_mode = v1_fleet(json!({
        "command": "work",
        "sleep": {"mode": "hibernate"},
        "agents": [{"name": "a"}]
    }));
    assert!(err_msg(normalize_strict(bad_mode)).contains("off, idle, or manual"));
}

#[test]
fn first_fleet_example_validates_and_fits_minimum_host() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = manifest_dir.join("../../examples/first-fleet.yaml");
    let text = std::fs::read_to_string(&path).expect("examples/first-fleet.yaml must exist");
    let raw = multiplet_spec::yaml::load(&text).expect("valid YAML");
    let out = normalize_strict(raw).expect("examples/first-fleet.yaml must validate");
    let vms = out["spec"]["vms"].as_array().expect("normalized vms");
    assert_eq!(vms.len(), 2);
    let total_mib: u64 = vms.iter().map(|v| v["memoryMiB"].as_u64().unwrap()).sum();
    // Minimum supported machine is 8 GiB RAM (~7168 MiB usable) with 4096 MiB host reserve,
    // leaving ~3072 MiB for fleets; first-fleet must fit with room for VM & harness overhead.
    assert!(total_mib <= 2048, "examples/first-fleet.yaml asks for {total_mib} MiB, too large for an 8 GiB host");
}
