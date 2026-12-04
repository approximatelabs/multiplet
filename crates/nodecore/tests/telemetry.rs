use hostbase::doc::DocExt as _;
use nodecore::{
    agent_overview,
    failures::Failures,
    doc,
    telemetry, Value,
};
use std::fs;

fn json(s: &str) -> Value {
    doc::loads(s).unwrap()
}

#[test]
fn test_cpu_uses_elapsed_time_and_quota_and_does_not_bridge_pause() {
    let root = tempfile::tempdir().unwrap();
    let sample = |at, n| {
        let v = serde_json::json!({"at": at, "healthy": true, "vms": [{"id": "a", "cpu_usage_us": n, "cpu_quota": 0.5}]});
        let samples = telemetry::record(root.path(), &v).unwrap();
        meter::effects::ingest::append(root.path(), &[meter::effects::schema::Effect::ResourceSampleBatch { samples, ticks: Vec::new() }]).unwrap();
        let health: serde_json::Value = serde_json::from_str(&fs::read_to_string(root.path().join("health.json")).unwrap()).unwrap();
        health["vms"][0]["cpu_quota_utilization_pct"].as_f64()
    };
    sample(100, 1000000);
    assert_eq!(sample(110, 3500000), Some(50.0));
    assert_eq!(sample(500, 4000000), None);

    // Measured CPU-seconds come from the samples in L2 (no telemetry/rollup.json).
    assert!(!root.path().join("telemetry").exists());
    let proj = meter::execution_meter::projection(root.path()).unwrap().snapshot();
    let vm = proj.works.values().next().and_then(|w| w.vms.get("a")).expect("vm a sample");
    assert_eq!((vm.cpu_ns, vm.samples), (4_000_000_000, 3));
}

/// Token counts of every provider body shape, as the effects log's model calls take them
/// (`meter::effects::ingest::tokens`: input, cached, cache write, output; None: unknown).
#[test]
fn model_call_tokens_of_every_provider_shape() {
    let tokens = |s: &str| meter::effects::ingest::tokens(&serde_json::from_str(s).unwrap());
    assert_eq!(tokens(r#"{"meta_info":{"prompt_tokens":100,"completion_tokens":12,"cached_tokens":80}}"#), Some((100, 80, 0, 12)));
    assert_eq!(tokens(r#"{"meta_info":[{"prompt_tokens":100,"completion_tokens":12}],"usage":{"prompt_tokens":100,"completion_tokens":12,"prompt_tokens_details":{"cached_tokens":80}}}"#), Some((100, 80, 0, 12)));
    assert_eq!(tokens(r#"{"meta_info":null}"#), None);
    assert_eq!(tokens(r#"{"meta_info":[{"prompt_tokens":100},{"prompt_tokens":100}],"usage":{"prompt_tokens":100,"completion_tokens":24}}"#), Some((100, 0, 0, 24)));
    assert_eq!(tokens(r#"{"type":"message","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":5}}"#), Some((1110, 1000, 100, 5)));
    assert_eq!(tokens(r#"{"object":"response","usage":{"input_tokens":2000,"input_tokens_details":{"cached_tokens":1800},"output_tokens":50}}"#), Some((2000, 1800, 0, 50)));
}

fn overview(agents: &str, obs: &str, running: bool) -> (Value, Value) {
    let (agents, obs) = (serde_json::from_str::<Vec<_>>(agents).unwrap(), serde_json::from_str(obs).unwrap());
    let (rows, summary) = agent_overview::overview(&Failures::named("n", "n"), 1000.0, &agents, &obs, running, None).unwrap();
    (json(&serde_json::to_string(&rows).unwrap()), json(&serde_json::to_string(&summary).unwrap()))
}

#[test]
fn test_waiting_is_not_stuck_and_real_activity_age_is_explicit() {
    let (rows, s) = overview(
        r#"[{"id":"model","vm":"v1"},{"id":"tool","vm":"v2"},{"id":"hub","vm":null},{"id":"missing","vm":"v3"}]"#,
        r#"{"at":1000,"agents":[{"id":"model","state":"model","healthy":true,"last_activity_ms":999000},{"id":"tool","state":"tool","healthy":true,"last_activity_ms":800000},{"id":"hub","state":"idle","healthy":true,"last_activity_ms":1000}]}"#,
        true,
    );
    assert_eq!(
        s.item("counts").unwrap(),
        &json(r#"{"in_model":1,"tool":1,"wait":1,"other":1}"#)
    );
    assert_eq!(s.item("attention").unwrap(), &serde_json::Value::from(2));
    hostbase::assert_same!(
        rows.index(1).unwrap().item("activity_age_s").unwrap(),
        &serde_json::Value::from(200)
    );
    assert_eq!(
        rows.index(2).unwrap().item("attention").unwrap(),
        &Value::list()
    );
    assert!(rows
        .index(3)
        .unwrap()
        .item("attention")
        .unwrap()
        .contains("No agent observation")
        .unwrap());
}

#[test]
fn test_stale_or_paused_observation_does_not_claim_live_attention() {
    let a = r#"[{"id":"a","vm":"v"}]"#;
    let obs =
        r#"{"at":1,"agents":[{"id":"a","state":"tool","healthy":false,"last_activity_ms":1000}]}"#;
    let (_, s) = overview(a, obs, true);
    assert!(s.item("stale").unwrap().truthy());
    assert_eq!(s.item("attention").unwrap(), &serde_json::Value::from(0));
    let (_, s) = overview(a, &obs.replace("\"at\":1", "\"at\":1000"), false);
    assert_eq!(s.item("attention").unwrap(), &serde_json::Value::from(0));
}

#[test]
fn overview_keeps_nonstandard_observation_fields() {
    let (rows, summary) = overview(r#"[{"id":"a"}]"#, r#"{"at":"clock","agents":[{"id":"a","healthy":0,"turns":"many","last_activity_ms":{},"generated_tokens":false}]}"#, true);
    assert_eq!(summary["as_of"], "clock");
    assert_eq!(summary["observed"], 1);
    assert_eq!(summary["stale"], true);
    assert_eq!(rows[0]["healthy"], 0);
    assert_eq!(rows[0]["turns"], "many");
    assert_eq!(rows[0]["generated_tokens"], false);
    assert_eq!(rows[0]["last_activity_ms"], serde_json::json!({}));

    let (rows, summary) = overview(
        r#"[{"id":"a1"},{"id":"a2"}]"#,
        r#"{"at":1000,"agents":[{"id":"a1","state":"model","turns":"5"},{"id":"a2","state":"idle","turns":2}]}"#,
        true,
    );
    assert_eq!(summary["observed"], 2);
    assert_eq!(summary["stale"], false);
    assert_eq!(rows[0]["turns"], "5");
    assert_eq!(rows[1]["turns"], 2);
}

#[test]
fn previous_cpu_readings_ignore_positional_rows_and_use_the_last_duplicate_field() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("health.json");
    let now = json(r#"{"at":20,"vms":[{"id":"a","cpu_usage_us":2000000,"cpu_quota":1}]}"#);
    for (old, pct) in [
        (r#"{"at":10,"vms":[["a",1000000]]}"#, None),
        (r#"{"at":0,"at":10,"vms":[{"id":"a","cpu_usage_us":1000000}]}"#, Some(10.0)),
    ] {
        fs::write(&file, old).unwrap();
        telemetry::record(dir.path(), &now).unwrap();
        let health = json(&fs::read_to_string(&file).unwrap());
        assert_eq!(health["vms"][0]["cpu_quota_utilization_pct"].as_f64(), pct);
    }
}
