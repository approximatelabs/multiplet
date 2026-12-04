use nodecore::project;
use serde_json::{json, Value};
use std::{fs, io::Write};

const ASSET_SHA: &str = "e807d7e2d0e7637cbf3eacccc4e094d7f1bb7d83ad82b0d9b7ae442410953808";

struct Effects<'a> {
    fleet: &'a nodecore::fleet_view::FleetView,
    rows: Vec<(i64, &'static str, String)>,
}
impl project::Journal for Effects<'_> {
    fn retired(&self, _fleet: &str) -> kernel::Result<Option<(i64, String)>> {
        Ok(None)
    }
    fn changes(&self, _fleet: &str, cursor: i64, _limit: i64) -> kernel::Result<Vec<project::Change>> {
        Ok(self.rows.iter().filter(|r| r.0 > cursor).map(|(seq, stream, record)| project::Change { seq: *seq, stream: stream.to_string(), record: record.clone() }).collect())
    }
    fn launch(&self, _fleet: &str) -> kernel::Result<Option<String>> {
        Ok(Some(self.fleet.spec.to_string()))
    }
}

#[test]
fn test_project_keeps_raw_data_inputs_and_replays_partial_projection() {
    let fleet = nodecore::fleet_view::FleetView {
        uid: "id".into(), name: "tiny".into(), workspace: "projects/tiny".into(),
        spec: json!({"spec": {"images": {"worker": {"setup": {"asset": ASSET_SHA}}}, "vms": []}}),
        seq: 1, generation: 1, active_seconds: 0.0, error: None, created: 0.0,
        phase: nodecore::phases::Phase::Queued, backend: None, project_path: "projects/tiny".into(),
        stored: None, index: None, control: None, recovery: None, usage: None,
        lifetime_mode: "finite".into(), remaining_seconds: None, funding: None,
    };
    let rows = vec![
        (1, "requests", json!({"data": json!({"request_id": "raw-1", "agent": "agent-0000", "response": "raw response"}).to_string()}).to_string()),
        (2, "operations", json!({"kind": "message", "context": json!({"generation": 2, "fleet_uid": "id"}).to_string(),
                                 "payload": "{\"x\":7}", "summary": null}).to_string()),
    ];
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets").join(ASSET_SHA), b"setup.sh contents\n").unwrap();

    let fx = Effects { fleet: &fleet, rows };
    let info = project::sync(&fx, root, &fleet).unwrap();
    let work = root.join("projects/tiny");
    assert_eq!(info.path, work);
    assert_eq!(info.history_sequence, 2);

    let history = work.join("history/requests.jsonl");
    let original = fs::read(&history).unwrap();
    let row: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(row["data"]["request_id"], "raw-1");
    let operation: Value = serde_json::from_str(&fs::read_to_string(work.join("history/operations.jsonl")).unwrap()).unwrap();
    assert_eq!((operation["sequence"].as_i64(), operation["payload"]["x"].as_i64()), (Some(2), Some(7)));
    let context = &operation["context"];
    assert_eq!(context["fleet_uid"], "id");
    assert!(context["context_sha256"].is_string());

    // Appending an uncommitted tail is truncated back on next sync.
    fs::OpenOptions::new().append(true).open(&history).unwrap().write_all(b"{\"uncommitted\":\"tail\"}\n").unwrap();
    project::sync(&fx, root, &fleet).unwrap();
    assert_eq!(fs::read(&history).unwrap(), original);

    // Deleting a history file rebuilds it identically from the SQL rows.
    fs::remove_file(&history).unwrap();
    project::sync(&fx, root, &fleet).unwrap();
    assert_eq!(fs::read(&history).unwrap(), original);

    // Input asset is copied into the project workspace with matching SHA-256.
    assert_eq!(nodecore::assets::file_sha(&work.join("inputs/assets").join(ASSET_SHA)).unwrap(), ASSET_SHA);
    let policy: Value = serde_json::from_str(&fs::read_to_string(work.join("policy.json")).unwrap()).unwrap();
    assert_eq!(policy["redaction"], false);
    let current: Value = serde_json::from_str(&fs::read_to_string(work.join("current.json")).unwrap()).unwrap();
    assert_eq!(current, serde_json::to_value(fleet).unwrap());
}

#[test]
fn test_volumes_record_tracks_access_mode_and_dataset_sources() {
    // A dataset version is ready when its metadata and its directory are both in place.
    let d = tempfile::tempdir().unwrap();
    let datasets = d.path().join("datasets");
    fs::create_dir_all(datasets.join(ASSET_SHA)).unwrap();
    fs::write(datasets.join(format!("{ASSET_SHA}.json")), r#"{"files":5,"bytes":1024}"#).unwrap();
    let spec = json!({"volumes": json!({
        "data": {"mount": "/data", "readOnly": false, "archive": true, "scope": "fleet", "seed": {"dataset": "ds", "digest": ASSET_SHA}},
        "ro": {"mount": "/ro", "readOnly": true, "archive": false, "scope": "fleet"}})});
    let rec = serde_json::to_value(project::volumes_record(d.path(), &spec).unwrap()).unwrap();
    assert_eq!(rec["format"], "multiplet-volumes/v1");
    let vols = rec["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 2);
    assert_eq!((&vols[0]["access"], &vols[0]["path"], vols[0]["source"]["files"].as_i64()), (&json!("write"), &json!("volumes/data"), Some(5)));
    assert_eq!((&vols[1]["access"], &vols[1]["path"]), (&json!("read"), &Value::Null));
}

#[test]
fn historical_volume_metadata_is_projected_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let spec = json!({"volumes":{"a":{"mount":"/a","archive":{"policy":"later"},"scope":"custom","seed":{"dataset":17}}}});
    let record = serde_json::to_value(project::volumes_record(dir.path(), &spec).unwrap()).unwrap();
    let volume = &record["volumes"][0];
    assert_eq!(volume["archive"], json!({"policy":"later"}));
    assert_eq!(volume["scope"], "custom");
    assert_eq!(volume["source"]["dataset"], 17);
}
