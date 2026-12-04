use hostbase::doc::DocExt as _;
use nodecore::{
    inspection as i, doc,
    storage::{self, Store},
    Value, Result,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

const INTENTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS intents(seq INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT UNIQUE,
  scope TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL, follows TEXT);
CREATE INDEX IF NOT EXISTS intents_by_scope ON intents(scope, seq);
CREATE TRIGGER IF NOT EXISTS intents_insert_only_update BEFORE UPDATE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TRIGGER IF NOT EXISTS intents_insert_only_delete BEFORE DELETE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TABLE IF NOT EXISTS intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);
";

fn json(s: &str) -> Value {
    doc::loads(s).unwrap()
}

fn write_timing(root: &Path, name: &str, content: &str) {
    let folder = root.join("runtime/lifecycle");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(name), content).unwrap();
}

fn operation(record: &str) -> store::operations::Operation {
    let row = json(record);
    store::operations::Operation {
        id: row["id"].as_str().unwrap().into(), status: store::operations::OperationStatus::parse(row["status"].as_str().unwrap().into()),
        error: row["error"].as_str().map(str::to_owned), fleet: None, kind: String::new(),
        request_key: None, fingerprint: String::new(), payload: "{}".into(), attempts: 0,
        context: None, result: None, created: 0.0, updated: 0.0,
    }
}

fn observed(c: &Controller, fleet: &Value) -> Result<Value> {
    let workspace = fleet.get("workspace").and_then(Value::as_str).unwrap_or("projects/tiny");
    let phase = fleet["phase"].as_str().and_then(nodecore::phases::Phase::parse);
    let members = fleet["spec"]["spec"].get("agents").map(serde::Deserialize::deserialize)
        .transpose().map_err(|e| nodecore::Error::value(e.to_string()))?.unwrap_or_else(Vec::new);
    i::observed(c, workspace, phase, &members)
}

fn timings(work: &Path, operations: &[&str]) -> serde_json::Value {
    let operations = operations
        .iter()
        .map(|s| operation(s))
        .collect::<Vec<_>>();
    serde_json::to_value(i::lifecycle_timings(work, &operations).unwrap()).unwrap()
}

#[test]
fn start_phases_follow_execution_order() {
    let d = tempfile::tempdir().unwrap();
    write_timing(
        d.path(),
        "start-1-start.json",
        r#"{"finished_at":113,"last_completed_stage":"complete","operation_id":"start-1","seconds_cumulative":{"complete":13,"harness":12,"network_policy":3,"reservation":1,"taps":3,"vm_processes":8,"vms_ssh_ready":10},"stage_order":["reservation","network_policy","taps","vm_processes","vms_ssh_ready","harness","complete"],"started_at":100,"total_seconds":13}"#,
    );
    let results = timings(d.path(), &[r#"{"id":"start-1","status":"done"}"#]);
    let row = &results[0];
    assert_eq!(row["status"], "complete");
    assert_eq!(row["total_seconds"].as_f64(), Some(13.0));
    let phases = row["phases"].as_array().unwrap();
    let seconds = phases
        .iter()
        .map(|phase| phase["seconds"].as_f64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(seconds, [1.0, 2.0, 0.0, 5.0, 2.0, 2.0, 1.0]);
    assert_eq!(phases.last().unwrap()["name"], "complete");
}

#[test]
fn a_build_reports_its_phases() {
    let d = tempfile::tempdir().unwrap();
    write_timing(
        d.path(),
        "build-1-build.json",
        r#"{"finished_at":103,"operation_id":"build-1","seconds_by_stage":{"publish":0.01,"reuse":2,"setup":1},"seconds_cumulative":{"publish":3.01,"reuse":2,"setup":3},"started_at":100,"status":"complete","total_seconds":3}"#,
    );
    let rows = timings(d.path(), &[r#"{"id":"build-1","status":"done"}"#]);
    let row = &rows[0];
    assert_eq!(row["kind"], "build");
    assert_eq!(row["status"], "complete");
    assert_eq!(row["total_seconds"].as_f64(), Some(3.0));
    let names = row["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["reuse", "setup", "publish"]);
}

#[test]
fn failed_or_incomplete_attempt_does_not_claim_completed_total() {
    let d = tempfile::tempdir().unwrap();
    write_timing(
        d.path(),
        "stop-1-stop.json",
        r#"{"error":"cleanup failed","finished_at":109,"kind":"cold_stop","last_completed_stage":"vm_stop_and_sync","operation_id":"stop-1","seconds_by_stage":{"harness_checkpoint":2,"vm_stop_and_sync":3},"seconds_cumulative":{"harness_checkpoint":2,"vm_stop_and_sync":5},"stage":"network_cleanup","stage_order":["harness_checkpoint","vm_stop_and_sync","network_cleanup","complete"],"started_at":100,"status":"failed","total_seconds":9}"#,
    );
    write_timing(
        d.path(),
        "start-1-start.json",
        r#"{"last_completed_stage":"taps","operation_id":"start-1","seconds_cumulative":{"reservation":1,"taps":4},"stage_order":["reservation","network_policy","taps","vm_processes","vms_ssh_ready","harness","complete"],"started_at":110}"#,
    );
    let rows = timings(
        d.path(),
        &[
            r#"{"id":"stop-1","status":"failed"}"#,
            r#"{"id":"start-1","status":"running"}"#,
        ],
    );
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["status"], "incomplete");
    assert!(rows[0]["total_seconds"].is_null());
    assert_eq!(rows[1]["status"], "failed");
    assert!(rows[1]["total_seconds"].is_null());
}

struct Controller {
    store: Store,
    work: PathBuf,
    record: String,
}

impl kernel::clock::Clock for Controller {
    fn wall(&self) -> f64 {
        150.
    }
}

impl Controller {
    fn inspect(&self, name: &str) -> Result<Value> {
        let mut fields = json(&self.record);
        let spec = fields["spec"].take();
        let workspace = fields["workspace"].as_str().unwrap().to_owned();
        let phase = nodecore::phases::Phase::parse(fields["phase"].as_str().unwrap()).unwrap();
        i::inspect(self, name, &workspace, phase, fields, spec)
    }
}

impl i::Controller for Controller {
    fn list(&self) -> Result<Vec<(Value, Result<Value>)>> {
        let mut fields = json(&self.record);
        let spec = fields["spec"].take();
        let workspace = fields["workspace"].as_str().unwrap().to_owned();
        let phase = nodecore::phases::Phase::parse(fields["phase"].as_str().unwrap()).unwrap();
        Ok(vec![(json(r#"{"name":"tiny","phase":"running"}"#), i::shown(self, fields, &spec, &workspace, phase))])
    }
    fn resources(&self, _: &Value) -> Result<Value> {
        Ok(Value::dict())
    }
    fn configured(&self) -> Result<Value> {
        Ok(Value::dict())
    }
    fn backend(&self) -> Option<String> {
        Some("simulation".into())
    }
    fn queue_hold(&self) -> Result<bool> {
        Ok(false)
    }
    fn store(&self) -> &Store {
        &self.store
    }
}

fn controller(p: &Path) -> Controller {
    Controller {
        // The node service's control root and a fleet's work directory in it.
        store: Store::new(&p.join("control"), INTENTS_SCHEMA).unwrap(),
        work: p.join("control/projects/tiny"),
        record: r#"{"name":"tiny","workspace":"projects/tiny","phase":"running","spec":{"metadata":{"labels":{"purpose":"benchmark","owner":"operator"}},"spec":{"command":"task","state":"running","priority":0,"agents":[],"vms":[],"lifetime":{}}}}"#.into(),
    }
}

#[test]
fn test_inspect_returns_recent_tagged_records_with_cap_and_no_fabrication() {
    let d = tempfile::tempdir().unwrap();
    let c = controller(d.path());
    assert_eq!(
        c.inspect("tiny")
            .unwrap()
            .item("lifecycle_timings")
            .unwrap(),
        &Value::list()
    );
    for idx in 0..25 {
        write_timing(
            &c.work,
            &format!("start-{idx:02}-start.json"),
            &format!(
                r#"{{"operation_id":"start-{idx:02}","started_at":{},"last_completed_stage":"reservation","stage_order":["reservation"],"seconds_cumulative":{{"reservation":0}}}}"#,
                100 + idx
            ),
        );
    }
    let r = c.inspect("tiny").unwrap();
    let ts = r.item("lifecycle_timings").unwrap();
    assert_eq!(ts.len().unwrap(), 20);
    hostbase::assert_same!(
        ts.index(0).unwrap().item("elapsed_seconds").unwrap(),
        &serde_json::Value::from(0)
    );
    assert_eq!(
        ts.index(0).unwrap().item("operation_id").unwrap(),
        &serde_json::Value::from("start-24")
    );
    assert_eq!(
        ts.index(19).unwrap().item("operation_id").unwrap(),
        &serde_json::Value::from("start-05")
    );
}

#[test]
fn observation_counts_only_fleet_agents_and_keeps_the_latest_state() {
    let d = tempfile::tempdir().unwrap();
    let c = controller(d.path());
    fs::create_dir_all(c.work.join("agents")).unwrap();
    fs::write(
        c.work.join("agents/observed.json"),
        r#"{"at":150,"agents":[
            {"id":"a","state":"tool"},
            {"id":"multiplet-channels","state":"waiting"},
            {"id":"b","state":"waiting"},
            {"id":"a","state":"model"}
        ]}"#,
    )
    .unwrap();
    let fleet = json(r#"{"workspace":"projects/tiny","phase":"running","spec":{"spec":{"agents":[{"id":"a"},{"id":"b"}]}}}"#);
    let observed = self::observed(&c, &fleet).unwrap();
    assert_eq!(
        observed.item("agents").unwrap(),
        &json(r#"[{"id":"b","state":"waiting"},{"id":"a","state":"model"}]"#)
    );
}

#[test]
fn test_overview_preserves_explicit_labels_without_exposing_full_spec() {
    let d = tempfile::tempdir().unwrap();
    let c = controller(d.path());
    let o = i::overview(&c).unwrap();
    let fleet = o.item("fleets").unwrap().index(0).unwrap();
    assert_eq!(
        fleet.item("labels").unwrap(),
        &json(r#"{"purpose":"benchmark","owner":"operator"}"#)
    );
    assert!(!fleet.contains("spec").unwrap());
}

#[test]
fn test_progress_is_fenced_to_an_unfinished_operation() {
    let temp = tempfile::tempdir().unwrap();
    storage::atomic_json(
        &temp.path().join("runtime/stop-progress.json"),
        &json(r#"{"operation_id":"old","stage":"tap_cleanup","seconds":20}"#),
    )
    .unwrap();
    let progress = |op: &str| {
        i::lifecycle_progress(temp.path(), &[operation(op)]).unwrap()
    };
    assert!(progress(r#"{"id":"old","status":"done"}"#).is_none());
    assert!(progress(r#"{"id":"new","status":"pending"}"#).is_none());
    let active =
        serde_json::to_value(progress(r#"{"id":"old","status":"pending"}"#).unwrap()).unwrap();
    assert_eq!(active["stage"], "tap_cleanup");
    assert_eq!(active["kind"], "stop");
    // A start's progress is its own operation's record: no copy of the last one to go stale.
    storage::atomic_json(&temp.path().join("runtime/lifecycle/s1-start.json"), &json(r#"{"operation_id":"s1","started_at":1,"last_completed_stage":"launch"}"#)).unwrap();
    assert!(progress(r#"{"id":"s2","status":"pending"}"#).is_none());
    let start = serde_json::to_value(progress(r#"{"id":"s1","status":"pending"}"#).unwrap()).unwrap();
    assert_eq!((start["operation_id"].as_str(), start["last_completed_stage"].as_str()), (Some("s1"), Some("launch")));
}

#[test]
fn a_contract9_transcript_reads_its_instance_by_name() {
    let run = Path::new(env!("CARGO_MANIFEST_DIR")).join("../kernel/tests/data/contract9-run");
    let transcript = serde_json::to_value(i::transcript(&run, "alice/kid", 1024).unwrap()).unwrap();
    let items = transcript["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["tokens"], 14);
    assert!(items[0]["prompt_tokens"].as_i64().unwrap() > 0);
}

#[test]
fn transcript_keeps_reply_metadata_without_exposing_raw_trace_or_reply_text() {
    use serde_json::{json, Value};

    let dir = tempfile::tempdir().unwrap();
    // An earlier contract's run, in a fleet's work directory as the node lays it out.
    let work = dir.path().join("control/projects/fleet");
    let agent = work.join("agents/agent-0000");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("trace.jsonl"),
        r#"{"t":"generate","task":2,"prompt_tokens":60,"prompt":"private"}"#,
    )
    .unwrap();
    fs::write(agent.join("journal.jsonl"), concat!(
        "partial record\n",
        r#"{"input":"event","clock_ms":1,"name":"message","payload":{"text":"start"}}"#, "\n",
        r#"{"input":"reply","clock_ms":2,"task":2,"ids":[1,2],"cut_off":true,"text":"private"}"#,
    )).unwrap();

    let transcript =
        serde_json::to_value(i::transcript(&work, "agent-0000", 1024).unwrap())
            .unwrap();
    let items = transcript["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let payload: Value = serde_json::from_str(items[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload, json!({"text":"start"}));
    assert_eq!(items[1]["tokens"], 2);
    assert_eq!(items[1]["prompt_tokens"], 60);
    assert_eq!(items[1]["cut_off"], true);
    assert!(items[1]["text"].is_null());
    assert_eq!(transcript["reply_text_available"], false);
    assert!(!transcript.to_string().contains("private"));
}

/// What `observed` makes of each observation the run may leave, wall clock 150; `Err` holds
/// part of the message. The mirror writes `at: null` when the run's status has no wall clock.
#[test]
fn observed_answers_odd_and_earlier_observations() {
    let cases: &[(&str, Option<&str>, std::result::Result<&str, &str>)] = &[
        ("running", None, Ok("{}")),
        ("running", Some("not json"), Ok("{}")),
        ("running", Some(r#"{"agents":[{"id":"a"}]}"#), Ok(r#"{"agents":[{"id":"a","healthy":false,"state":"unknown"}]}"#)),
        ("running", Some(r#"{"at":null,"agents":[{"id":"a"}]}"#), Ok(r#"{"at":null,"agents":[{"id":"a","healthy":false,"state":"unknown"}]}"#)),
        ("running", Some(r#"{"at":"x","agents":[{"id":"a"}]}"#), Ok(r#"{"at":"x","agents":[{"id":"a","healthy":false,"state":"unknown"}]}"#)),
        ("stopped", Some(r#"{"at":"x","agents":[{"id":"a"}]}"#), Ok(r#"{"at":"x","agents":[{"id":"a","healthy":false,"state":"stopped"}]}"#)),
        // An earlier release's observation: fresh, stale, and of a fleet that failed.
        ("running", Some(r#"{"at":149.5,"agents":[{"id":"a","state":"waiting","healthy":true,"turns":3}],"quiescing":false}"#),
         Ok(r#"{"at":149.5,"agents":[{"id":"a","state":"waiting","healthy":true,"turns":3}],"quiescing":false}"#)),
        ("running", Some(r#"{"at":100,"agents":[{"id":"a","state":"waiting","healthy":true}]}"#),
         Ok(r#"{"at":100,"agents":[{"id":"a","state":"unknown","healthy":false}]}"#)),
        ("failed", Some(r#"{"at":150,"agents":[{"id":"a","state":"waiting","healthy":true}]}"#),
         Ok(r#"{"at":150,"agents":[{"id":"a","state":"unknown","healthy":false}]}"#)),
        // Wrong-typed agents.
        ("running", Some(r#"{"at":150,"agents":{"a":{"id":"a"}}}"#), Ok(r#"{"at":150,"agents":{"a":{"id":"a"}}}"#)),
        ("running", Some(r#"{"at":150,"agents":[3,{"id":"a"},{"id":"zz"}]}"#), Ok(r#"{"at":150,"agents":[{"id":"a"}]}"#)),
        ("stopped", Some(r#"{"at":150,"agents":{}}"#), Ok(r#"{"at":150,"agents":{}}"#)),
        ("stopped", Some(r#"{"at":150,"agents":""}"#), Ok(r#"{"at":150,"agents":""}"#)),
        ("stopped", Some(r#"{"at":150,"agents":{"a":{"id":"a"}}}"#), Ok(r#"{"at":150,"agents":{"a":{"id":"a"}}}"#)),
        ("stopped", Some(r#"{"at":150,"agents":"ab"}"#), Ok(r#"{"at":150,"agents":"ab"}"#)),
        ("stopped", Some(r#"{"at":150,"agents":[3,{"id":"a"}]}"#), Ok(r#"{"at":150,"agents":[{"id":"a","healthy":false,"state":"stopped"}]}"#)),
        ("stopped", Some(r#"{"at":150,"agents":7}"#), Ok(r#"{"at":150,"agents":7}"#)),
        ("stopped", Some(r#"{"at":150,"agents":null}"#), Ok(r#"{"at":150,"agents":null}"#)),
        ("running", Some("[1]"), Ok("{}")),
        ("running", Some("5"), Ok("{}")),
    ];
    for (phase, observation, expected) in cases {
        let d = tempfile::tempdir().unwrap();
        let c = controller(d.path());
        fs::create_dir_all(c.work.join("agents")).unwrap();
        if let Some(text) = observation {
            fs::write(c.work.join("agents/observed.json"), text).unwrap();
        }
        let fleet = json(&format!(r#"{{"workspace":"projects/tiny","phase":"{phase}","spec":{{"spec":{{"agents":[{{"id":"a"}}]}}}}}}"#));
        let got = observed(&c, &fleet).map(|v| v.to_string()).map_err(|e| e.to_string());
        match (expected, &got) {
            (Ok(want), Ok(got)) => assert_eq!(got, want, "{phase} {observation:?}"),
            (Err(part), Err(got)) => assert!(got.contains(part), "{phase} {observation:?}: {got}"),
            _ => panic!("{phase} {observation:?}: {got:?}"),
        }
    }
    // The fleet's record: which agents are its members, and its phase.
    let records: &[(&str, std::result::Result<&str, &str>)] = &[
        (r#"{"workspace":"projects/tiny","phase":"running","spec":{"spec":{}}}"#, Ok(r#"{"at":150,"agents":[]}"#)),
        (r#"{"workspace":"projects/tiny","phase":"running","spec":{"spec":{"agents":{"a":1}}}}"#, Err("invalid type: map")),
    ];
    for (record, expected) in records {
        let d = tempfile::tempdir().unwrap();
        let c = controller(d.path());
        fs::create_dir_all(c.work.join("agents")).unwrap();
        fs::write(c.work.join("agents/observed.json"), r#"{"at":150,"agents":[{"id":"a"},{"id":"b"}]}"#).unwrap();
        let c = Controller { record: (*record).into(), ..c };
        let got = c.inspect("tiny").map(|v| v["observed"].to_string()).map_err(|e| e.to_string());
        match (expected, &got) {
            (Ok(want), Ok(got)) => assert_eq!(got, want, "{record}"),
            (Err(part), Err(got)) => assert!(got.contains(part), "{record}: {got}"),
            _ => panic!("{record}: {got:?}"),
        }
    }
}

/// A run whose status has no wall clock: the harness launcher mirrors it to
/// `agents/observed.json` with `at: null`. Its agents read as unknown, and the node's
/// overview still answers.
#[test]
fn an_observation_without_a_clock_is_stale_and_the_overview_still_answers() {
    let d = tempfile::tempdir().unwrap();
    let c = controller(d.path());
    let mirrored = serde_json::json!({
        "agents": [{"id": "a", "state": "idle"}], "at": null,
        "model_active": 0, "model_queued": 0, "quiescing": false,
    });
    fs::create_dir_all(c.work.join("agents")).unwrap();
    fs::write(c.work.join("agents/observed.json"), serde_json::to_vec(&mirrored).unwrap()).unwrap();
    let fleet = json(r#"{"workspace":"projects/tiny","phase":"running","spec":{"spec":{"agents":[{"id":"a"}]}}}"#);
    let observed = self::observed(&c, &fleet).unwrap();
    assert_eq!(observed["at"], serde_json::Value::Null);
    assert_eq!(observed["agents"], serde_json::json!([{"id": "a", "state": "unknown", "healthy": false}]));
    assert!(i::overview(&c).is_ok());
    // Nor do bytes that are not text, or a file that cannot be read.
    fs::write(c.work.join("agents/observed.json"), b"\xff\xfe").unwrap();
    assert_eq!(self::observed(&c, &fleet).unwrap().to_string(), "{}");
    fs::remove_file(c.work.join("agents/observed.json")).unwrap();
    fs::create_dir(c.work.join("agents/observed.json")).unwrap();
    assert_eq!(self::observed(&c, &fleet).unwrap().to_string(), "{}");
}

/// What `overview` shows of each fleet record; `Err` holds part of the message of the error
/// the fleet's entry carries in place of what it shows (its row's name and phase, and the error).
#[test]
fn overview_answers_odd_records() {
    let tail = r#"],"capacity":{},"backend":"simulation","held":false,"run_next":null,"lifecycle_authority":{"mode":"local"},"at":150.0}"#;
    let spec = |metadata: &str, spec: &str| format!(r#"{{"name":"tiny","workspace":"projects/tiny","phase":"running","spec":{{"metadata":{metadata},"spec":{{"command":"task","priority":0,{spec}}}}}}}"#);
    let cases: Vec<(String, std::result::Result<&str, &str>)> = vec![
        (spec(r#"{"labels":{"k":"v"}}"#, r#""state":"running","agents":[{"id":"a"}],"vms":[],"lifetime":{"seconds":60}"#),
         Ok(r#"{"name":"tiny","workspace":"projects/tiny","phase":"running","agents":1,"vms":0,"resources":{},"command":"task","labels":{"k":"v"},"priority":0,"desired":"running","duration_seconds":60,"observed":{}}"#)),
        // The record's own fields keep their places; the shown ones replace them.
        (r#"{"name":"tiny","observed":1,"agents":"x","workspace":"projects/tiny","phase":"running","spec":{"metadata":{},"spec":{"command":"task","priority":0,"state":"running","agents":[],"vms":[],"lifetime":{}}}}"#.into(),
         Ok(r#"{"name":"tiny","observed":{},"agents":0,"workspace":"projects/tiny","phase":"running","vms":0,"resources":{},"command":"task","labels":{},"priority":0,"desired":"running","duration_seconds":null}"#)),
        (spec("{}", r#""state":"running","agents":{"a":1,"b":2},"vms":"abc","lifetime":{}"#), Err("invalid type: map, expected a sequence")),
        (spec(r#"{"labels":null}"#, r#""state":"running","agents":[],"vms":[],"lifetime":{"seconds":null}"#),
         Ok(r#"{"name":"tiny","workspace":"projects/tiny","phase":"running","agents":0,"vms":0,"resources":{},"command":"task","labels":{},"priority":0,"desired":"running","duration_seconds":null,"observed":{}}"#)),
        (r#"{"name":"tiny","workspace":"projects/tiny","phase":"running","spec":{"spec":{"command":"task","state":"running","priority":0,"agents":[],"vms":[],"lifetime":{}}}}"#.into(), Err("missing field `metadata`")),
        (spec("{}", r#""state":"running","agents":[],"vms":[]"#), Err("missing field `lifetime`")),
        (spec("{}", r#""agents":[],"vms":[],"lifetime":{}"#), Err("missing field `state`")),
        (spec("{}", r#""state":"running","agents":7,"vms":[],"lifetime":{}"#), Err("invalid type: number")),
        (spec("{}", r#""state":"running","agents":[],"vms":[],"lifetime":5"#), Err("invalid type: number")),
    ];
    for (record, expected) in cases {
        let d = tempfile::tempdir().unwrap();
        let mut c = controller(d.path());
        c.record = record.clone();
        let got = i::overview(&c).map(|v| v.to_string()).map_err(|e| e.to_string());
        match (expected, &got) {
            (Ok(want), Ok(got)) => assert_eq!(got, &format!(r#"{{"fleets":[{want}{tail}"#), "{record}"),
            (Err(part), Ok(got)) => {
                let entry = &json(got)["fleets"][0];
                assert_eq!(entry.as_object().map(|e| e.keys().map(String::as_str).collect::<Vec<_>>()), Some(vec!["name", "phase", "error"]), "{record}: {got}");
                assert!(entry["name"] == "tiny" && entry["phase"] == "running", "{record}: {got}");
                assert!(entry["error"].as_str().is_some_and(|e| e.contains(part)), "{record}: {got}");
            }
            _ => panic!("{record}: {got:?}"),
        }
    }
}

#[test]
fn inspect_of_a_fleet_that_has_left_nothing() {
    let d = tempfile::tempdir().unwrap();
    let c = controller(d.path());
    let record = c.record.clone();
    assert_eq!(
        c.inspect("tiny").unwrap().to_string(),
        format!(r#"{{"fleet":{record},"observed":{{}},"request_summary":null,"health":null,"events":[],"operations":[],"lifecycle_progress":null,"lifecycle_timings":[]}}"#)
    );
}

#[test]
fn an_image_receipt_status_is_text_and_an_empty_image_keeps_its_default() {
    use nodecore::transcript_media::{describe, Image};
    let receipt = |word| serde_json::json!({"image_validation":{"version":1,"status":word}});
    assert!(describe(&receipt(serde_json::json!({"error":null})), 1).is_none());
    let image = describe(&receipt(serde_json::json!("future")), 1).unwrap();
    assert_eq!(serde_json::to_value(image).unwrap()["status"], "unavailable");
    assert_eq!(serde_json::to_value(Image::default()).unwrap()["status"], "");
}
