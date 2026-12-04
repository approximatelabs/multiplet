//! Native Rust guards for multi-profile configuration, adapters, fold precedence,
//! 2048-agent rank stability, secret redaction, and checkpoint stop semantics.
mod common;

use harness::host::Host;
use harness::doc::{Affordance, Fleet, NodeConfig, ProcessId};
use harness::{harness as hs, system};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// A host whose executors are this crate's own binaries.
fn setup_host(root: &Path) -> Host {
    common::native(root).0
}

fn write_key(dir: &Path) -> String {
    let key = dir.join("provider.env");
    std::fs::write(&key, "OPENROUTER_API_KEY=sk-fixture-secret-never-logged\n").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    key.to_str().unwrap().to_string()
}

fn multi_profile_config(key: &str, host_root: &Path) -> NodeConfig {
    parse(json!({
        "appView": "session.tsx",
        "harnessBinary": common::full_runtime(),
        "tokenizer": "glm.json",
        "hostRoot": host_root.to_str().unwrap(),
        "maxNewTokens": 2048,
        "harnessSummary": {"maxNewTokens": 1024},
        "models": {
            "default": {
                "kind": "sglang",
                "name": "glm",
                "url": "http://127.0.0.1:30000",
                "ranks": 4,
                "tokenizer": "glm.json",
                "template": "glm53",
                "maxNewTokens": 4096,
                "contextTokens": 131072,
                "adapters": {"fast": "lora-fast"},
                "fold": {"c_hi": 80000, "c_lo": 20000}
            },
            "hosted": {
                "mode": "openai-chat",
                "url": "https://openrouter.ai/api/v1",
                "model": "z-ai/glm-4.6",
                "key_file": key,
                "key_name": "OPENROUTER_API_KEY",
                "maxNewTokens": 8192,
                "contextTokens": 65536,
                "fold": {"c_hi": 40000, "min_freed": 5000}
            }
        }
    }))
}

#[test]
fn test_each_agent_gets_its_profiles_binding_tokenizer_limits_and_no_secret_leaks() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("fleet");
    let host_root = root.path().join("host");
    std::fs::create_dir_all(&work).unwrap();
    let key = write_key(root.path());
    let host = setup_host(root.path());
    let spec: Fleet = parse(json!({
        "command": "solve",
        "model": {"profile": "default"},
        "vms": [
            {"id": "vm-0", "vcpu": 1, "memoryMiB": 512},
            {"id": "vm-1", "vcpu": 1, "memoryMiB": 512}
        ],
        "agents": [
            {"id": "a-0", "vm": "vm-0", "adapter": "fast"},
            {"id": "a-1", "vm": "vm-1", "model": "hosted"}
        ]
    }));
    let addresses = json!({"vm-0": {"ip": "10.0.0.2"}, "vm-1": {"ip": "10.0.0.3"}});
    let applied = hs::configure(&host, &work, &spec, &serde_json::from_value(addresses.clone()).unwrap(), &multi_profile_config(&key, &host_root), None).unwrap();
    assert_eq!(applied.agents.len(), 2);

    assert_eq!(applied.agents[0].model, Some(json!("adapter-fast")));
    assert_eq!(applied.agents[0].max_new, Some(4096));
    assert_eq!(applied.agents[0].max_prompt, Some(131072 - 4096));
    assert_eq!(applied.agents[1].model, Some(json!("profile:hosted")));
    assert_eq!(applied.agents[1].max_new, Some(8192));
    assert_eq!(applied.agents[1].max_prompt, Some(65536 - 8192));

    assert_eq!(applied.models["profile:hosted"]["context"], json!(65536));
    assert_eq!(applied.model.context, Some(131072));
    for file in ["runtime/affordance.json", "runtime/models.json", "runtime/bindings.json"] {
        let raw = std::fs::read_to_string(work.join(file)).unwrap();
        assert!(!raw.contains("sk-fixture-secret-never-logged"), "secret leaked into {file}");
    }
    let stored: Affordance = system::read_json(&work.join("runtime/affordance.json")).unwrap().unwrap();
    let mut written = applied.clone(); // an instance's index is ours, not written to the deployment (contract 9)
    for agent in &mut written.agents { agent.index = None; }
    assert_eq!(stored, written);
}

#[test]
fn test_fleet_fold_must_fit_every_profile_and_precedence_applies_per_key() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("fleet");
    let host_root = root.path().join("host");
    std::fs::create_dir_all(&work).unwrap();
    let key = write_key(root.path());
    let host = setup_host(root.path());
    let config = multi_profile_config(&key, &host_root);
    let addresses = json!({"vm-0": {"ip": "10.0.0.2"}, "vm-1": {"ip": "10.0.0.3"}});
    let vms = json!([{"id": "vm-0", "vcpu": 1, "memoryMiB": 512}, {"id": "vm-1", "vcpu": 1, "memoryMiB": 512}]);

    let too_high: Fleet = parse(json!({
        "command": "solve",
        "model": {"profile": "default"},
        "apps": {"session": {"config": {"fold": {"c_hi": 100000}}}},
        "vms": vms,
        "agents": [{"id": "a-0", "vm": "vm-0"}, {"id": "a-1", "vm": "vm-1", "model": "hosted"}]
    }));
    let err = hs::configure(&host, &work, &too_high, &serde_json::from_value(addresses.clone()).unwrap(), &config, None).unwrap_err();
    assert!(err.is_control() && err.message.contains("c_hi"), "{err}");

    let ok: Fleet = parse(json!({
        "command": "solve",
        "model": {"profile": "default"},
        "apps": {"session": {"config": {"fold": {"c_hi": 50000}}}},
        "vms": vms,
        "agents": [{"id": "a-0", "vm": "vm-0"}, {"id": "a-1", "vm": "vm-1", "model": "hosted"}]
    }));
    let applied = hs::configure(&host, &work, &ok, &serde_json::from_value(addresses.clone()).unwrap(), &config, None).unwrap();
    assert_eq!(applied.agents[0].props["c_hi"], json!(50000));
    assert_eq!(applied.agents[0].props["c_lo"], json!(20000));
    assert_eq!(applied.agents[1].props["c_hi"], json!(50000));
    assert_eq!(applied.agents[1].props["min_freed"], json!(5000));
}

#[test]
fn test_every_profile_must_be_served_and_adapters_match_agents_profile() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("fleet");
    let host_root = root.path().join("host");
    std::fs::create_dir_all(&work).unwrap();
    let key = write_key(root.path());
    let host = setup_host(root.path());
    let config = multi_profile_config(&key, &host_root);
    let addresses = json!({"vm-0": {"ip": "10.0.0.2"}});

    let unserved: Fleet = parse(json!({
        "command": "solve",
        "model": {"profile": "default"},
        "vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 512}],
        "agents": [{"id": "a-0", "vm": "vm-0", "model": "nonexistent"}]
    }));
    let err = hs::configuration_preflight(&unserved, &config, None).unwrap_err();
    assert!(err.is_control() && err.message.contains("nonexistent"), "{err}");

    let wrong_adapter: Fleet = parse(json!({
        "command": "solve",
        "model": {"profile": "default"},
        "vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 512}],
        "agents": [{"id": "a-0", "vm": "vm-0", "model": "hosted", "adapter": "fast"}]
    }));
    let err = hs::configure(&host, &work, &wrong_adapter, &serde_json::from_value(addresses.clone()).unwrap(), &config, None).unwrap_err();
    assert!(err.is_control(), "{err}");
}

#[test]
fn test_2048_agent_rank_stability_across_resize() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("fleet");
    std::fs::create_dir_all(&work).unwrap();
    let host = setup_host(root.path());
    let config: NodeConfig = parse(json!({
        "appView": "session.tsx",
        "harnessBinary": common::full_runtime(),
        "tokenizer": "glm.json",
        "maxNewTokens": 2048,
        "models": {"default": {"kind": "sglang", "name": "glm", "url": "http://localhost:1", "ranks": 3}}
    }));
    let addresses = json!({"home": {"ip": "10.1.1.2"}});
    let spec_n = |count: usize| -> Fleet {
        let agents: Vec<_> = (0..count).map(|i| json!({"id": format!("a-{i}"), "vm": "home"})).collect();
        parse(json!({
            "model": {"profile": "default"},
            "command": "test",
            "vms": [{"id": "home", "vcpu": 1, "memoryMiB": 512}],
            "agents": agents
        }))
    };
    let ranks = |applied: &Affordance| applied.agents.iter().map(|agent| agent.rank).collect::<Vec<_>>();

    let full = hs::configure(&host, &work, &spec_n(2048), &serde_json::from_value(addresses.clone()).unwrap(), &config, None).unwrap();
    let full_ranks = ranks(&full);
    assert_eq!(full_ranks.len(), 2048);
    let resized = hs::configure(&host, &work, &spec_n(64), &serde_json::from_value(addresses.clone()).unwrap(), &config, None).unwrap();
    assert_eq!(ranks(&resized), full_ranks[..64]);
}

#[test]
fn test_affordance_native_executor() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("fleet");
    let host_root = root.path().join("host");
    std::fs::create_dir_all(&work).unwrap();
    let host = setup_host(root.path());
    let config: NodeConfig = parse(json!({
        "appView": "session.tsx",
        "harnessBinary": common::full_runtime(),
        "tokenizer": "glm.json",
        "hostRoot": host_root.to_str().unwrap(),
        "harnessSummary": {"maxNewTokens": 12288},
        "models": {"default": {"kind": "sglang", "name": "glm", "url": "http://localhost:1", "ranks": 8}}
    }));
    let spec: Fleet = parse(json!({
        "model": {"profile": "default"},
        "command": "test",
        "vms": [{"id": "home", "vcpu": 1, "memoryMiB": 512}],
        "agents": [{"id": "a-0", "vm": null}, {"id": "a-1", "vm": "home"}]
    }));
    let applied = hs::configure(&host, &work, &spec, &serde_json::from_value(json!({"home": {"ip": "10.1.1.2"}})).unwrap(), &config, None).unwrap();
    let argv = &applied.machines["exec"]["argv"];
    assert_eq!(argv[0], env!("CARGO_BIN_EXE_harness_vm_exec"));
}

#[test]
fn stop_drains_and_uses_the_original_deadline_on_retry() {
    for retry in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("projects/fleet");
        let work = work.as_path();
        common::authorize(work, "fleet");
        let checkpoint = work.join("agents/checkpoint.json");
        // The harness: a real process the stop waits for (or kills).
        let mut harness = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let process = ProcessId::of(harness.id().into()).unwrap();
        resources::harness_record::update(work, |held| held.process = Some(process.clone())).unwrap();
        system::atomic_json(&checkpoint, &json!({"turn": 1})).unwrap();
        if retry {
            // A stop asked before, longer ago than the checkpoint deadline.
            use std::os::unix::fs::MetadataExt;
            let stat = checkpoint.metadata().unwrap();
            let before = json!([stat.dev(), stat.ino(), stat.mtime() * 1_000_000_000 + stat.mtime_nsec(), stat.size()]);
            let checkpoint = resources::harness_record::Checkpoint {
                process: Some(process.clone()),
                checkpoint_before: Some(before),
                requested: true,
                started_monotonic: Some(system::monotonic() - 190.0),
                ..Default::default()
            };
            resources::harness_record::update(work, |held| held.checkpoint = Some(checkpoint)).unwrap();
        }
        let host = setup_host(root.path());
        let pid = harness.id();
        let checkpointing = (!retry).then(|| {
            let (checkpoint, marker) = (checkpoint.clone(), work.join("agents/control/pause.json"));
            std::thread::spawn(move || {
                // The harness sees the pause, writes its checkpoint and exits.
                while !marker.exists() { std::thread::sleep(std::time::Duration::from_millis(10)); }
                assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "{}");
                system::atomic_json(&checkpoint, &json!({"turn": 2})).unwrap();
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            })
        });
        let reaper = std::thread::spawn(move || harness.wait());
        let result = hs::pause(&host, work, None).unwrap();
        if let Some(thread) = checkpointing { thread.join().unwrap(); }
        reaper.join().unwrap().unwrap();
        if retry {
            assert!(result["seconds"].as_f64().unwrap() >= 180.0, "{result}");
            assert_eq!(result["forced"], json!(true));
        } else {
            assert_eq!(result, json!({"turn": 2}));
        }
    }
}

/// The bytes of the files handed to other programs: `bindings.json` (the command executor,
/// also an older release's, for a fleet that kept running across a release swap) and
/// `affordance.run.json` / `affordance.json` (the runtime). Paths read as `<root>`.
#[test]
fn test_handoff_files_keep_their_bytes() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    std::fs::create_dir_all(&work).unwrap();
    let key = write_key(root.path());
    let host = setup_host(root.path());
    let config = multi_profile_config(&key, &root.path().join("host"));
    let spec: Fleet = parse(json!({
        "command": "solve",
        "model": {"profile": "default"},
        "vms": [{"id": "vm-0", "vcpu": 1, "memoryMiB": 512}],
        "agents": [{"id": "a-0", "vm": "vm-0"}, {"id": "a-1"}]
    }));
    let addresses = json!({"vm-0": {"ip": "10.0.0.2"}});
    let bin = std::path::Path::new(&host.vm_exec_command()[0]).parent().unwrap().to_str().unwrap().to_owned();
    let shown = |name: &str| {
        let text = std::fs::read_to_string(work.join("runtime").join(name)).unwrap();
        text.replace(root.path().to_str().unwrap(), "<root>").replace(&bin, "<bin>")
    };
    let applied = hs::configure(&host, &work, &spec, &serde_json::from_value(addresses.clone()).unwrap(), &config, Some(&[0, 1])).unwrap();
    assert_eq!(shown("bindings.json"), BINDINGS);
    // Under a permission each binding also names its VM and the permission.
    let bound = harness::doc::ShellBinding { vm_id: Some("vm-0".into()), permission: Some(json!({"epoch": 3})), ..hs::binding(&work, None).unwrap() };
    assert_eq!(serde_json::to_string(&bound).unwrap().replace(root.path().to_str().unwrap(), "<root>"), PERMITTED);
    hs::launch_command(&config, &work.join("runtime"), &applied).unwrap();
    assert_eq!(shown("affordance.run.json"), RUN);
    assert_eq!(shown("affordance.json"), APPLIED);
}

const BINDINGS: &str = r#"{"a-0":{"target":"agent@10.0.0.2","key":"<root>/projects/f/keys/id_ed25519","known_hosts":"<root>/projects/f/keys/known_hosts.10.0.0.2"},"a-1":{"target":null,"key":"<root>/projects/f/keys/id_ed25519","known_hosts":null}}
"#;
const PERMITTED: &str = r#"{"target":null,"key":"<root>/projects/f/keys/id_ed25519","known_hosts":null,"vm_id":"vm-0","permission":{"epoch":3}}"#;
const RUN: &str = r#"{"app":{"view":"session.tsx","entry":"Main","tokenizer":"glm.json"},"model":{"kind":"sglang","url":"http://127.0.0.1:30000","retry":{"for_s":"forever"},"ranks":4,"template":"glm53","template_options":{"keep_replies":true},"context":131072},"models":{"adapter-fast":{"kind":"sglang","url":"http://127.0.0.1:30000","retry":{"for_s":"forever"},"ranks":4,"template":"glm53","template_options":{"keep_replies":true},"context":131072,"tokenizer":"glm.json","provider_options":{"lora_path":"lora-fast"}}},"machines":{"exec":{"kind":"command","argv":["<bin>/harness_vm_exec","<root>/projects/f/runtime/bindings.json"]},"outbox":{"kind":"command","argv":["<bin>/outbox_post","<root>/projects/f/outbox"]}},"instances":[{"id":"a-0","rank":2,"seed":1,"max_new":4096,"max_prompt":126976,"props":{"id":"a-0","n_agents":2,"home_vm":"vm-0","limit":126976,"task":"solve\n\nYour environment:\n{\"agent\": \"a-0\", \"agents_on_home\": [\"a-0\"], \"cpu_quota\": null, \"fleet_agents\": 2, \"fleet_vms\": 1, \"guest_vcpus\": 1, \"home_vm\": \"vm-0\", \"memoryMiB\": 512}","summary":{"max_new":1024,"sampling":{}},"capped_wait_s":1800,"event_wait_s":null,"fleet_intro":"You are one of 2 agents. Agent identities and VM assignments are separate.\n","vm_intro":"Read ~/WHAT-THIS-HOST-HAS.md first. Other agents may share this VM.\n","c_hi":80000,"c_lo":20000,"outbox":true},"machines":["exec","outbox"],"capabilities":["send","store.*"]},{"id":"a-1","rank":3,"seed":2,"max_new":4096,"max_prompt":126976,"props":{"id":"a-1","n_agents":2,"home_vm":null,"limit":126976,"task":"solve\n\nYour environment:\n{\"agent\": \"a-1\", \"agents_on_home\": [], \"cpu_quota\": null, \"fleet_agents\": 2, \"fleet_vms\": 1, \"guest_vcpus\": null, \"home_vm\": null, \"memoryMiB\": null}","summary":{"max_new":1024,"sampling":{}},"capped_wait_s":1800,"event_wait_s":null,"fleet_intro":"You are one of 2 agents. Agent identities and VM assignments are separate.\n","vm_intro":"Read ~/WHAT-THIS-HOST-HAS.md first. Other agents may share this VM.\n","c_hi":80000,"c_lo":20000,"outbox":true},"machines":["outbox"],"capabilities":["send","store.*"]}],"dir":"<root>/projects/f/agents","workers":2,"model_threads":2,"exec_threads":2,"model_inflight":2,"max_wall_s":2592000,"call_timeout_s":5400,"replay":"strict","restore_concurrency":2}
"#;
const APPLIED: &str = r#"{"app":{"view":"session.tsx","entry":"Main","tokenizer":"glm.json"},"model":{"kind":"sglang","url":"http://127.0.0.1:30000","retry":{"for_s":"forever"},"ranks":4,"template":"glm53","template_options":{"keep_replies":true},"context":131072},"models":{"adapter-fast":{"kind":"sglang","url":"http://127.0.0.1:30000","retry":{"for_s":"forever"},"ranks":4,"template":"glm53","template_options":{"keep_replies":true},"context":131072,"tokenizer":"glm.json","provider_options":{"lora_path":"lora-fast"}}},"machines":{"exec":{"kind":"command","argv":["<bin>/harness_vm_exec","<root>/projects/f/runtime/bindings.json"]},"outbox":{"kind":"command","argv":["<bin>/outbox_post","<root>/projects/f/outbox"]}},"instances":[{"id":"a-0","rank":2,"seed":1,"max_new":4096,"max_prompt":126976,"props":{"id":"a-0","n_agents":2,"home_vm":"vm-0","limit":126976,"task":"solve\n\nYour environment:\n{\"agent\": \"a-0\", \"agents_on_home\": [\"a-0\"], \"cpu_quota\": null, \"fleet_agents\": 2, \"fleet_vms\": 1, \"guest_vcpus\": 1, \"home_vm\": \"vm-0\", \"memoryMiB\": 512}","summary":{"max_new":1024,"sampling":{}},"capped_wait_s":1800,"event_wait_s":null,"fleet_intro":"You are one of 2 agents. Agent identities and VM assignments are separate.\n","vm_intro":"Read ~/WHAT-THIS-HOST-HAS.md first. Other agents may share this VM.\n","c_hi":80000,"c_lo":20000,"outbox":true},"machines":["exec","outbox"],"capabilities":["send","store.*"]},{"id":"a-1","rank":3,"seed":2,"max_new":4096,"max_prompt":126976,"props":{"id":"a-1","n_agents":2,"home_vm":null,"limit":126976,"task":"solve\n\nYour environment:\n{\"agent\": \"a-1\", \"agents_on_home\": [], \"cpu_quota\": null, \"fleet_agents\": 2, \"fleet_vms\": 1, \"guest_vcpus\": null, \"home_vm\": null, \"memoryMiB\": null}","summary":{"max_new":1024,"sampling":{}},"capped_wait_s":1800,"event_wait_s":null,"fleet_intro":"You are one of 2 agents. Agent identities and VM assignments are separate.\n","vm_intro":"Read ~/WHAT-THIS-HOST-HAS.md first. Other agents may share this VM.\n","c_hi":80000,"c_lo":20000,"outbox":true},"machines":["outbox"],"capabilities":["send","store.*"]}],"dir":"<root>/projects/f/agents","workers":2,"model_threads":2,"exec_threads":2,"model_inflight":2,"max_wall_s":2592000,"call_timeout_s":5400,"replay":"strict","restore_concurrency":2}
"#;

/// A fleet whose record names a launched harness has run: no guard. One that never ran is
/// guarded once, at its first start, and stays guarded.
#[test]
fn test_the_address_guard_marks_only_a_fleet_that_never_ran() {
    let root = tempfile::tempdir().unwrap();
    let (ran, fresh) = (root.path().join("projects/ran"), root.path().join("projects/fresh"));
    for work in [&ran, &fresh] { std::fs::create_dir_all(work.join("runtime")).unwrap(); }
    resources::harness_record::update(&ran, |held| held.pins = Some(harness::doc::Pins { identity: "i".into(), release: None, at: 1.0 })).unwrap();
    hs::mark_address_guard(&ran).unwrap();
    assert!(!ran.join(hs::ADDRESS_GUARD).exists());
    hs::mark_address_guard(&fresh).unwrap();
    let marked = std::fs::read(fresh.join(hs::ADDRESS_GUARD)).unwrap();
    resources::harness_record::update(&fresh, |held| held.pins = Some(harness::doc::Pins { identity: "i".into(), release: None, at: 2.0 })).unwrap();
    hs::mark_address_guard(&fresh).unwrap();
    assert_eq!(std::fs::read(fresh.join(hs::ADDRESS_GUARD)).unwrap(), marked);
}
