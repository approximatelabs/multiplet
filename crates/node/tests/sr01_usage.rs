//! SR-01 / US-23 / SR-04: usage and accounting from ONE append-only L2 effects log.
//! Verifies node API `/node/v1/usage` & `/node/v1/fleets/{id}/usage`, raw-record derivation,
//! absence of credits/pricing on single-machine API, and byte-identical re-derivation after
//! wiping the usage projection cache.

use multiplet_meter::effects::capture;
use multiplet_meter::effects::ingest;
use multiplet_meter::effects::log::EffectsLog;
use multiplet_meter::effects::schema::{Effect, Reserved, VmResourceSample};
use multiplet_meter::execution_meter::{self, Meter, Update};
use serde_json::{json, Value};

#[test]
fn node_usage_api_derives_all_us23_fields_and_survives_cache_wipe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let uid = "019a0000-0000-7000-8000-000000000023";
    let work = root.join("projects/alpha");
    std::fs::create_dir_all(work.join("runtime/lifecycle")).unwrap();
    std::fs::create_dir_all(work.join("requests/a1")).unwrap();
    std::fs::create_dir_all(work.join("agents/a1")).unwrap();
    std::fs::create_dir_all(work.join("agents/a2")).unwrap();
    std::fs::write(root.join("control.sqlite"), b"").unwrap();

    // 1. Seed fleet lifecycle, reservations, VM/harness metering in L2.
    let meter = Meter::new();
    let perm = multiplet_meter::authority::Permission { uid: uid.into(), workspace: work.clone(), ..Default::default() };
    let spec = serde_json::from_value(serde_json::json!({
        "vms": [{"id": "vm-0", "vcpu": 2, "memoryMiB": 1024}],
        "agents": [{"id": "a1", "vm": "vm-0"}, {"id": "a2", "vm": "vm-0"}],
    })).unwrap();
    meter
        .update(
            &work,
            Update {
                spec: Some(spec),
                permission: Some(perm),
                running: Some(true),
                ready: true,
                ..Update::default()
            },
        )
        .unwrap();
    EffectsLog::for_path(&capture::log_path(root), true)
        .append(&[Effect::Reserved(Reserved {
            uid: uid.into(),
            work: Some("projects/alpha".into()),
            generation: 1.into(),
            slot: Some(3.into()),
            cpu: 2.0,
            memory_mib: 1024.into(),
            vms: 1.into(),
        })])
        .unwrap();
    ingest::record_lifecycle(root, &work, "start", "start", Some("op-start".into()), 300_000_000,
        vec![("reservation".into(), 50_000_000), ("launch_pipeline".into(), 250_000_000)]).unwrap();

    // 2. Batched VM resource samples (two ticks) into L2.
    let sample = |samples| ingest::append(root, &[Effect::ResourceSampleBatch { samples, ticks: Vec::new() }]).unwrap();
    sample(
        vec![VmResourceSample {
            fleet: "projects/alpha".into(),
            vm: "vm-0".into(),
            cpu_usage_ns: Some(1_500_000_000),
            memory_rss_bytes: Some(256 * 1024 * 1024),
            memory_limit_bytes: Some(1024 * 1024 * 1024),
            guaranteed_mib: Some(512),
            granted_mib: Some(1024),
            ..VmResourceSample::new("", "")
        }],
    );
    sample(
        vec![VmResourceSample {
            fleet: "projects/alpha".into(),
            vm: "vm-0".into(),
            cpu_usage_ns: Some(4_000_000_000),
            memory_rss_bytes: Some(512 * 1024 * 1024),
            memory_limit_bytes: Some(1024 * 1024 * 1024),
            guaranteed_mib: Some(512),
            granted_mib: Some(1024),
            ..VmResourceSample::new("", "")
        }],
    );

    // 3. Immutable model captures, agent tool traces, and lifecycle stage timings.
    std::fs::write(
        work.join("requests/a1/req-1.request.json"),
        json!({"model": "test-model"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        work.join("requests/a1/req-1.response.json"),
        json!({
            "agent": "a1",
            "data": {
                "seconds": 0.4,
                "queue_ms": 12.0,
                "first_token_ms": 80.0,
                "result": {"Ok": [200, json!({
                    "model": "test-model",
                    "usage": {
                        "prompt_tokens": 1000,
                        "prompt_tokens_details": {"cached_tokens": 250},
                        "completion_tokens": 120
                    }
                }).to_string()]}
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        work.join("agents/a1/trace.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"t": "shell", "vm": "vm-0", "ms": 45.0, "exit_code": 0}),
            json!({"t": "render", "ms": 15.0})
        ),
    )
    .unwrap();

    // 4. Overhead span + stop with explicit cause + release reservation.
    ingest::record_overhead(
        root,
        &work,
        "reclaim_kill",
        20_000_000,
        Some("vm-0".into()),
    )
    .unwrap();
    meter
        .update(
            &work,
            Update {
                running: Some(false),
                ..Update::default()
            },
        )
        .unwrap();
    EffectsLog::for_path(&capture::log_path(root), true)
        .append(&[Effect::Released { uid: uid.into() }])
        .unwrap();
    ingest::record_lifecycle(root, &work, "stop", "requested", Some("op-stop".into()), 0, Vec::new()).unwrap();
    // The harness has stopped: its captures and traces are read in full.
    ingest::ingest_workspace(root, &work, true).unwrap();

    // 5. Query Node API `/node/v1/usage?fleet_id=...`
    let (status, _, raw1) =
        node::api::handle(root, "GET", "/node/v1/usage", &format!("fleet_id={uid}"), &[], "")
            .unwrap();
    assert_eq!(status, 200);
    let body1 = String::from_utf8(raw1.clone()).unwrap();
    assert!(
        !body1.to_lowercase().contains("\"credits\"")
            && !body1.to_lowercase().contains("\"cost_credits\"")
            && !body1.to_lowercase().contains("\"price\""),
        "single-machine usage must not include pricing/credits: {body1}"
    );
    let doc: Value = serde_json::from_str(&body1).unwrap();
    let item = &doc["items"][0];
    assert_eq!(item["kind"], "stop");
    assert_eq!(item["stop_reason"], "requested");
    assert_eq!(item["model_calls"], 1);
    assert_eq!(item["input_tokens"], 1000);
    assert_eq!(item["cached_tokens"], 250);
    assert_eq!(item["output_tokens"], 120);
    assert!((item["latency_ms_mean"].as_f64().unwrap() - 400.0).abs() < 1e-6);
    assert_eq!(item["tool_calls"], 1);
    assert_eq!(item["tools"]["shell"]["calls"], 1);
    assert!((item["cpu_seconds"].as_f64().unwrap() - 4.0).abs() < 1e-6);
    assert_eq!(item["memory_mib_max"], 512.0);
    assert_eq!(item["resource_samples"], 2);
    assert_eq!(item["reservation"]["memory_mib"], 1024);
    assert_eq!(item["reservation"]["active"], false);
    assert!(!body1.contains("test-model"), "the provider's model name is not in usage");
    assert!(item["multiplet_seconds"].is_number());
    assert!(item["overhead_seconds"].as_f64().unwrap() >= 0.035);
    assert_eq!(item["overhead_by_kind"]["start.launch_pipeline"]["spans"], 1);
    assert!(item["untraced_seconds"].is_number());
    assert!(item["overhead_by_kind"]["reclaim_kill"]["spans"] == 1);
    assert!(item["agents"]["a1"]["input_tokens"] == 1000);

    // 6. Query `/node/v1/fleets/{id}/usage?agent_id=a1`
    let (s2, _, raw_single) = node::api::handle(
        root,
        "GET",
        &format!("/node/v1/fleets/{uid}/usage"),
        "agent_id=a1",
        &[],
        "",
    )
    .unwrap();
    assert_eq!(s2, 200);
    let single: Value = serde_json::from_slice(&raw_single).unwrap();
    assert_eq!(single["agents"].as_object().unwrap().len(), 1);
    assert_eq!(single["agents"]["a1"]["model_calls"], 1);

    // 7. Wipe the usage projection cache on disk + in memory, re-query, verify byte-identical output!
    let cache_path = root.join("projections/usage-fold.json");
    let _ = std::fs::remove_file(&cache_path);
    execution_meter::clear_cache(root);
    assert!(!cache_path.exists());

    let (status2, _, raw2) =
        node::api::handle(root, "GET", "/node/v1/usage", &format!("fleet_id={uid}"), &[], "")
            .unwrap();
    assert_eq!(status2, 200);
    assert_eq!(raw1, raw2, "re-derived usage after cache wipe must be byte-identical");
}
