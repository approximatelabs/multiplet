use driver::{dispatch, seam::{Deps, Recorder}, system};

#[test]
fn malformed_entrypoint_requests_are_refused_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.json");
    system::atomic_json(&config, &serde_json::json!({
        "hostRoot" : root.path().join("host"),
        "controlRoot" : root.path(),
    })).unwrap();
    let recorder = Recorder::new();
    let deps = Deps::recorded(&recorder);
    let body = r#"{"operation": "start", "protocol": "unrecognized"}"#;

    let request: serde_json::Value = serde_json::from_str(body).unwrap();

    let error = dispatch::dispatch(&request, &config, std::path::Path::new("entry"), &deps).unwrap_err();
    assert_eq!(error.kind(), kernel::Kind::Control);
    assert!(recorder.names().is_empty());
}
