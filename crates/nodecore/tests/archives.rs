use nodecore::{archives, storage::Store};
use rusqlite::types::Value;
use std::fs;

/// A fleet's model calls are records of the effects log and nothing else: the archive
/// summary totals them and `model_calls` pages them out, with no request table.
#[test]
fn request_listing_and_summary_come_from_the_effects_log() {
    use meter::effects::{ingest, schema::{Effect, ModelCall}};
    let fleet: archives::FleetView = serde_json::from_str(r#"{"name":"f","uid":"u","generation":8,"active_seconds":30,"spec":{"spec":{"vms":[],"agents":[{"id":"x"}]}},"workspace":"f"}"#).unwrap();
    let d = tempfile::tempdir().unwrap();
    let (root, work) = (d.path(), d.path().join("f"));
    fs::create_dir_all(&work).unwrap();
    let call = |rid: &str, mark_ns, input, output: Option<u64>| Effect::ModelCall(ModelCall {
        fleet: ".".into(), agent: "x".into(), request_id: rid.into(), mark_ns, model: "default".into(),
        usage: true, input_tokens: input, output_tokens: output.unwrap_or(0), latency_ns: 2_000_000_000, status: Some(200), ..Default::default()
    });
    ingest::append(&work, &[call("0", 10, 100, None), call("1", 20, 200, Some(7))]).unwrap();
    // Another fleet's calls in the same log are not this fleet's.
    ingest::append(&work, &[Effect::ModelCall(ModelCall { fleet: "other".into(), agent: "y".into(), request_id: "9".into(), mark_ns: 5, ..Default::default() })]).unwrap();

    let store = Store::new(root, nodecore::intents::SCHEMA).unwrap();
    store.connect(|db| {
        db.execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES(?,?,?,?)",
                   &["f".to_owned().into(), 1.into(), r#"{"spec":{"agents":[{"id":"x"},{"id":"y"}]}}"#.to_owned().into(), Value::Real(1.0)])?;
        db.execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES(?,?,?,?)",
                   &["f".to_owned().into(), 2.into(), r#"{"spec":{"agents":[{"id":"x"}]}}"#.to_owned().into(), Value::Real(2.0)])?;
        for name in ["x", "y", "z"] {
            db.execute("INSERT INTO identities(fleet,kind,name) VALUES(?,?,?)", &["f".to_owned().into(), "agents".to_owned().into(), name.to_owned().into()])?;
        }
        // Another fleet's are not this fleet's.
        db.execute("INSERT INTO identities(fleet,kind,name) VALUES(?,?,?)", &["g".to_owned().into(), "agents".to_owned().into(), "w".to_owned().into()])?;
        Ok(())
    }).unwrap();
    let summary = archives::summary(&store, &fleet).unwrap();
    assert_eq!((summary.requests, summary.input_tokens, summary.output_tokens), (2, 300, 7));
    assert_eq!((summary.agents_peak_declared, summary.agent_identities_total), (2, 3));

    let (first, next) = ingest::model_calls(&work, &work, None, 1).unwrap();
    assert_eq!(first.iter().map(|c| c.request_id.as_str()).collect::<Vec<_>>(), ["0"]);
    let (rest, end) = ingest::model_calls(&work, &work, next, 10).unwrap();
    assert_eq!(rest.iter().map(|c| (c.request_id.as_str(), c.input_tokens)).collect::<Vec<_>>(), [("1", 200)]);
    assert_eq!(end, None);
    assert_eq!(archives::request_summary(&work).unwrap().requests, 2);
}
