use nodecore::{
    agent_overview,
    agent_stops::{self as stops, Cause, Loss, Observed, Stop},
    failures::Failures,
    memory_failures::Ledger,

};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// The fleet's ledger: what was appended.
#[derive(Default)]
struct Appended(Mutex<Vec<Value>>);
impl Ledger for Appended {
    fn ledger_append(&self, _: &Path, entry: Value) -> kernel::Result<()> {
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
}

fn names() -> Failures {
    Failures::named("test-node7", "test-node7.example")
}

struct Node {
    dir: tempfile::TempDir,
    ledger: Appended,
    f: Failures,
}

impl Node {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("projects/f/runtime")).unwrap();
        fs::write(
            dir.path().join("projects/f/runtime/affordance.json"),
            r#"{"agents":[{"id":"a","max_prompt":245760},{"id":"b","max_prompt":245760}]}"#,
        )
        .unwrap();
        Self { dir, ledger: Appended::default(), f: names() }
    }
    fn path(&self) -> PathBuf {
        self.dir.path().join("projects/f")
    }
    fn trace(&self, id: &str, records: &[&str]) {
        let p = self.path().join("agents").join(id);
        fs::create_dir_all(&p).unwrap();
        let mut f = fs::OpenOptions::new().create(true).append(true).open(p.join("trace.jsonl")).unwrap();
        for s in records {
            writeln!(f, "{s}").unwrap();
        }
    }
    fn run(&self, obs: &Value, now: f64) -> Vec<Loss> {
        let observed: Observed = serde_json::from_value(obs.clone()).unwrap();
        stops::record(&self.f, &self.ledger, &self.path(), "uid", &observed, &[], now).unwrap()
    }
    fn seen(&self, obs: &Value) -> Value {
        let mut v = obs.clone();
        stops::overlay(&mut v, &self.path());
        v
    }
    fn launch(&self, at: u64) {
        let pins = resources::harness_record::Pins { identity: "runtime".into(), release: None, at: at as f64 };
        resources::harness_record::update(&self.path(), |held| held.pins = Some(pins)).unwrap();
    }
}

fn stop(v: Value) -> Stop {
    serde_json::from_value(v).unwrap()
}

#[test]
fn test_both_stop_shapes_are_read() {
    let n = Node::new();
    n.trace(
        "a",
        &[
            r#"{"t":"render","prompt_tokens":1000}"#,
            r#"{"t":"stop","reason":"prompt_over_limit","tokens":250001}"#,
            r#"{"t":"checkpoint_restore","from_input":3,"replayed_inputs":0}"#,
        ],
    );
    n.trace("b", &[r#"{"t":"stop","value":{"reason":"loop_error","error":"sglang HTTP 400"}}"#]);
    assert_eq!(stops::last_stop(&n.path(), "a"), Some(stop(json!({"reason":"prompt_over_limit","tokens":250001}))));
    assert_eq!(stops::last_stop(&n.path(), "b"), Some(stop(json!({"reason":"loop_error","error":"sglang HTTP 400"}))));
    assert_eq!(stops::last_stop(&n.path(), "missing"), None);
}

#[test]
fn test_gpu_node_stop_errors_classify_by_cause() {
    let n = Node::new();
    for (record, want) in [
        (json!({"reason":"loop_error","error":"chat HTTP 400: maximum context length"}), Cause::ContextOverLimit),
        (json!({"reason":"loop_error","error":"chat HTTP 413: prompt is too long"}), Cause::ContextOverLimit),
        (json!({"reason":"loop_error","error":"chat HTTP 422: context_length_exceeded"}), Cause::ContextOverLimit),
        (json!({"reason":"loop_error","error":"sglang HTTP 400: Requested token count exceeds the model's maximum context length"}), Cause::ContextOverLimit),
        (json!({"reason":"agent_error","error":"chat HTTP 402: payment required"}), Cause::AppError),
        (json!({"reason":"loop_error","error":"sglang HTTP 503: overloaded"}), Cause::ModelError),
        (json!({"reason":"done"}), Cause::Finished),
    ] {
        assert_eq!(stops::classify(&n.f, Some(&stop(record.clone())), None).0, want, "{record}");
    }
    assert_eq!(stops::classify(&n.f, None, Some("agent VM out of memory")).0, Cause::OutOfMemory);
    n.trace("a", &[r#"{"t":"stop","value":{"n":1}}"#]);
    assert_eq!(stops::last_stop(&n.path(), "a"), Some(stop(json!({"reason":"finished"}))));
}

#[test]
fn test_evidence_is_bounded_and_names_no_url_or_host() {
    let n = Node::new();
    let t = stops::evidence(
        &n.f,
        &format!(
            "POST http://10.0.0.7:30001/v1/chat failed: connect 10.0.0.7:30001 via sglang.internal:443 and api.example.com refused; {}",
            "x".repeat(400)
        ),
        stops::EVIDENCE_MAX,
    );
    for leak in ["http", "10.0.0.7", "sglang.internal", "example.com", "30001"] {
        assert!(!t.contains(leak));
    }
    assert!(t.chars().count() <= stops::EVIDENCE_MAX);
    assert!(t.contains("refused"));
}

#[test]
fn test_prompt_over_limit_is_recorded_once_and_shown_in_the_agent_list() {
    let n = Node::new();
    n.trace("a", &[r#"{"t":"stop","reason":"prompt_over_limit","tokens":250001}"#]);
    n.trace("b", &[r#"{"t":"stop","value":{"reason":"done"}}"#]);
    let obs = json!({"at":1000,"agents":[
        {"id":"a","state":"stopped","healthy":false,"last_activity_ms":900000},
        {"id":"b","state":"stopped","healthy":false,"last_activity_ms":900000},
        {"id":"c","state":"waiting","healthy":true,"last_activity_ms":999000}]});
    let new = n.run(&obs, 1000.);
    let summary: Vec<_> =
        new.iter().map(|v| (v.kind, v.agent.as_str(), v.stop.reason.as_str(), v.cause, v.lost)).collect();
    assert_eq!(
        summary,
        [
            ("agent.stopped", "a", "prompt_over_limit", Cause::ContextOverLimit, true),
            ("agent.stopped", "b", "done", Cause::Finished, false)
        ]
    );
    let why = "Stopped: prompt over limit (250001 tokens > 245760)";
    assert_eq!(new[0].stop.limit, Some(245760));
    assert_eq!(new[0].detail, why);
    assert!(n.run(&obs, 1001.).is_empty());
    assert_eq!(n.ledger.0.lock().unwrap().len(), 2);
    let agents = serde_json::from_value::<Vec<_>>(json!([{"id":"a","vm":"v1"},{"id":"b","vm":"v2"},{"id":"c","vm":"v3"}])).unwrap();
    let seen = serde_json::from_value(n.seen(&obs)).unwrap();
    let (rows, summary) = agent_overview::overview(&n.f, 1000.0, &agents, &seen, true, None).unwrap();
    let rows = serde_json::to_value(&rows).unwrap();
    assert_eq!(rows[0]["stop"]["reason"], "prompt_over_limit");
    assert_eq!(rows[0]["attention"], json!([why]));
    assert_eq!(rows[1]["stop"]["reason"], "done");
    assert!(rows[2].get("stop").is_none());
    assert_eq!(summary.attention, 2);
}

#[test]
fn test_a_stop_from_before_this_harness_is_an_event_but_not_an_incident() {
    let n = Node::new();
    n.trace("a", &[r#"{"t":"stop","value":{"reason":"loop_error","error":"x"}}"#]);
    n.trace("b", &[r#"{"t":"stop","reason":"prompt_over_limit","tokens":9}"#]);
    n.launch(5000);
    let r = n.run(
        &json!({"agents":[{"id":"a","state":"stopped","last_activity_ms":4000000},{"id":"b","state":"stopped","last_activity_ms":6000000}]}),
        6001.,
    );
    let seen: Vec<_> = r.iter().map(|e| (e.agent.as_str(), e.lost, e.earlier_incarnation)).collect();
    assert_eq!(seen, [("a", false, true), ("b", true, false)]);
}

#[test]
fn test_a_later_stop_of_the_same_agent_is_recorded_again() {
    let n = Node::new();
    n.trace("a", &[r#"{"t":"stop","value":{"reason":"loop_error","error":"x"}}"#]);
    let first = json!({"agents":[{"id":"a","state":"stopped","last_activity_ms":1}]});
    assert_eq!(n.run(&first, 1.).len(), 1);
    n.trace("a", &[r#"{"t":"stop","reason":"prompt_over_limit","tokens":9}"#]);
    let again = json!({"agents":[{"id":"a","state":"stopped","last_activity_ms":2}]});
    let reasons: Vec<_> = n.run(&again, 2.).into_iter().map(|r| r.stop.reason).collect();
    assert_eq!(reasons, ["prompt_over_limit"]);
    assert!(n.seen(&first)["agents"][0].get("stop").is_none());
}

#[test]
fn test_a_panic_fails_its_agent_once_across_resumes() {
    let n = Node::new();
    let first = json!({"agents":[{"id":"a","state":"failed","last_activity_ms":1000}]});
    n.trace("a", &[r#"{"t":"agent_error","error":"panicked: render failed at http://10.1.2.3:9/x"}"#]);
    let r = n.run(&first, 2.);
    assert_eq!(r.len(), 1);
    let v = &r[0];
    assert_eq!(
        (v.cause, v.lost, v.stop.error.as_deref()),
        (Cause::Panicked, true, Some("panicked: render failed at <url>"))
    );
    assert_eq!(
        serde_json::to_value(&v.evidence).unwrap(),
        json!({"journal":"agents/a/journal.jsonl","trace":"agents/a/trace.jsonl","captures":"requests/a/"})
    );
    assert_eq!(v.stopped_at, Some(1.0));
    n.trace("a", &[r#"{"t":"agent_error","error":"resume failed: panicked: render failed at http://10.1.2.3:9/x"}"#]);
    let again = json!({"agents":[{"id":"a","state":"failed","last_activity_ms":5000}]});
    assert!(n.run(&again, 6.).is_empty());
    assert_eq!(n.seen(&again)["agents"][0]["stop"]["cause"], "panicked");
}

#[test]
fn test_an_agent_with_no_trace_record_takes_its_error_from_the_harness_log() {
    let n = Node::new();
    fs::write(
        n.path().join("runtime/harness.log"),
        "affordance: started 2 agents\nb: render worker 0 panicked: a broken binding\n",
    )
    .unwrap();
    let r = n.run(&json!({"agents":[{"id":"b","state":"failed","last_activity_ms":7}]}), 1.);
    assert_eq!(r.len(), 1);
    assert_eq!(
        (r[0].cause, r[0].stop.error.as_deref(), r[0].evidence.log),
        (Cause::Panicked, Some("render worker 0 panicked: a broken binding"), Some("runtime/harness.log"))
    );
}

#[test]
fn test_an_agent_that_errored_and_went_idle_is_lost_once_per_error_count() {
    let n = Node::new();
    n.trace("a", &[r#"{"t":"handler_error","origin":"effect","error":"handler failed"}"#]);
    let seen = |state: &str, count: i64, at: f64| {
        json!({"at":at,"agents":[{"id":"a","state":state,"handler_errors":count,"last_activity_ms":9000},
                                 {"id":"b","state":"retrying","handler_errors":0,"last_activity_ms":1}]})
    };
    assert!(n.run(&seen("model", 1, 10.), 10.).is_empty());
    let lost = n.run(&seen("idle", 1, 10.), 10.);
    assert_eq!(lost.len(), 1);
    let a = &lost[0];
    assert_eq!(
        (a.kind, a.cause, a.lost, a.stop.error.as_deref(), a.origin.as_deref()),
        ("agent.errored", Cause::HandlerError, true, Some("handler failed"), Some("effect"))
    );
    assert!(n.run(&seen("idle", 1, 10.), 11.).is_empty());
    assert_eq!(n.seen(&seen("idle", 1, 10.))["agents"][0]["errored"]["cause"], "handler_error");
    assert_eq!(n.run(&seen("idle", 2, 10.), 12.).len(), 1);
    let late = 1. + multiplet_config::get().harness.agent_stuck_s * 2.;
    let agents: Vec<_> = n.run(&seen("model", 2, late), late).into_iter().map(|a| a.agent).collect();
    assert_eq!(agents, ["a"]);
}

#[test]
fn test_an_agent_without_progress_is_stuck_once_per_episode() {
    let n = Node::new();
    n.launch(1000);
    let now = 1000. + multiplet_config::get().harness.agent_stuck_s + 60.;
    let seen = |activity: f64, state: &str, at: f64| {
        json!({"at":at,"agents":[{"id":"a","state":state,"last_activity_ms":activity * 1000.,"outstanding":1},
                                 {"id":"b","state":"starting","last_activity_ms":0}]})
    };
    assert!(n.run(&seen(500., "model", now), 1000. + multiplet_config::get().harness.agent_stuck_s - 1.).is_empty());
    let rows = n.run(&seen(500., "model", now), now);
    assert_eq!(rows.len(), 1);
    let stuck = &rows[0];
    assert_eq!((stuck.kind, stuck.cause, stuck.lost, stuck.phase.as_deref()), ("agent.stuck", Cause::Stuck, true, Some("model")));
    assert!(stuck.stop.error.as_deref().unwrap().contains("No progress for"));
    assert!(n.run(&seen(500., "model", now), now + 600.).is_empty());
    assert_eq!(n.seen(&seen(500., "model", now))["agents"][0]["stuck"]["cause"], "stuck");
    assert!(n.seen(&seen(now, "model", now))["agents"][0].get("stuck").is_none());
    let later = now + multiplet_config::get().harness.agent_stuck_s + 60.;
    assert_eq!(n.run(&seen(now, "model", later), later).len(), 1);
    assert!(n.run(&seen(now + 1., "model", later - 600.), later).is_empty());
    for state in ["idle", "waiting"] {
        let quiet = later + 10. * multiplet_config::get().harness.agent_stuck_s;
        assert!(n.run(&seen(later + 1., state, quiet), quiet).is_empty());
    }
}

/// Synthetic context-overflow trace fixture: verifies loop_error classification and token counts.
#[test]
fn test_context_overflow_trace_fixture_classifies_as_context_over_limit() {
    let trace =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../node/tests/fixtures/health/context-overflow-trace.jsonl");
    let stop = stops::read_stop(&trace).unwrap();
    assert_eq!(stop.reason, "loop_error");
    let (class, detail) = stops::classify(&names(), Some(&stop), None);
    assert_eq!(class, Cause::ContextOverLimit);
    assert_eq!(detail.as_deref(), Some("input 328,589 tokens > context 262,144"));
}

#[test]
fn test_other_classes() {
    let f = names();
    for (stop_record, oom, want) in [
        (Some(json!({"reason":"done"})), None, Cause::Finished),
        (Some(json!({"reason":"pause"})), None, Cause::Finished),
        (Some(json!({"reason":"loop_error","error":"sglang HTTP 503: overloaded"})), None, Cause::ModelError),
        (Some(json!({"reason":"loop_error","error":"missing key"})), None, Cause::AppError),
        (None, Some("agent VM out of memory"), Cause::OutOfMemory),
        (None, None, Cause::Unknown),
    ] {
        let s = stop_record.map(stop);
        assert_eq!(stops::classify(&f, s.as_ref(), oom).0, want);
    }
}

/// Contract 9 keeps an instance's trace in `agents/instances/<runtime id>/`, named by its
/// `instance.json`. An agent the model server refused at its first call must read as that
/// model error, not as "Stopped: unknown".
/// A whole-float `handler_errors` (`0.0`) still reads.
#[test]
fn test_contract9_stop_is_read_from_the_instance_directory() {
    let n = Node::new();
    let inst = n.path().join("agents/instances/01a20f66-1d83-706a-a138-81f5ddc82f7c");
    fs::create_dir_all(&inst).unwrap();
    fs::write(inst.join("instance.json"), r#"{"id":"a","props":{"id":"a"}}"#).unwrap();
    fs::write(
        inst.join("trace.jsonl"),
        concat!(
            r#"{"t":"model_error","error":"sglang HTTP 400: {\"error\":{\"message\":\"routed_dp_rank=7 out of range [0, 4)\"}} (35ms)","kind":"refused","failures":1,"at_ms":1795554680210}"#,
            "\n",
            r#"{"t":"stop","value":{"reason":"loop_error","error":"sglang HTTP 400: {\"error\":{\"message\":\"routed_dp_rank=7 out of range [0, 4)\"}} (35ms)"},"at_ms":1795554680210}"#,
            "\n",
        ),
    )
    .unwrap();
    let obs = json!({"at": 1795554681.0, "agents": [
        {"id": "a", "state": "stopped", "healthy": false, "retrying": null, "turns": 1,
         "handler_errors": 0.0, "last_activity_ms": 1795554680247u64, "outstanding": 0},
        {"id": "multiplet-channels", "state": "idle", "healthy": true, "retrying": null, "turns": 0,
         "handler_errors": 0, "last_activity_ms": 1795554680184u64, "outstanding": 0}]});
    let observed: Observed = serde_json::from_value(obs.clone()).unwrap();
    assert_eq!(observed.agents[0].handler_errors, Some(0));
    let losses = n.run(&obs, 1795554681.5);
    assert_eq!(losses.len(), 1, "only the stopped agent: {losses:?}");
    let loss = &losses[0];
    assert_eq!((loss.agent.as_str(), loss.cause), ("a", Cause::ModelError));
    assert_eq!(loss.stop.reason, "loop_error");
    assert!(loss.detail.contains("routed_dp_rank=7"), "{}", loss.detail);
    assert!(!loss.detail.contains("unknown"), "{}", loss.detail);
    assert_eq!(loss.evidence.trace, "agents/instances/01a20f66-1d83-706a-a138-81f5ddc82f7c/trace.jsonl");
}

#[test]
fn overlay_reads_only_the_fields_of_a_current_episode() {
    let n = Node::new();
    n.run(&json!({"agents":[{"id":"a","state":"stopped","last_activity_ms":12}]}), 1000.0);
    let unrelated = json!({"$serde_json::private::Number":false});
    let other = json!({"id":"b","state":"idle","handler_errors":unrelated});
    let mut observed = json!({"agents":[other, {"id":"a","state":"STOPPED","last_activity_ms":12,
        "outstanding":unrelated}]});
    stops::overlay(&mut observed, &n.path());
    assert_eq!(observed["agents"][0], other);
    let matched = &observed["agents"][1];
    assert_eq!(matched["stop"]["reason"], "unknown");
    assert_eq!(matched["outstanding"], unrelated);
}
