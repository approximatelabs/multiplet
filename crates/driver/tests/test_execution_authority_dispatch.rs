//! A completed job's result answers only the input it was made for: the same operation
//! id with different input is refused, and the completed result stays.

mod common;

use common::group_d::*;
use driver::doc::DocExt as _;
use common::*;
use driver::dispatch::dispatch;
use driver::doc::Value;

#[test]
fn test_completed_host_receipt_rejects_changed_input() {
    let world = World::new();
    let root = world.root();
    let config = platform(&root, &root);
    let request = sample_request(vec![
        ("operation", serde_json::json!("start")),
        ("workspace", Value::String(s(&root.join("projects/tiny")))),
        ("fleet_uid", serde_json::json!("f")),
        ("payload", json("{}")),
        ("spec", json(r#"{"spec": {"agents": [{"id": "old"}]}}"#)),
    ]);
    let job = root.join("host/jobs").join("a".repeat(32));
    put_json(&job.join("request.json"), &request);
    put_json(&job.join("result.json"), &dict(vec![("operation_id", request.item("operation_id").unwrap().clone()), ("status", serde_json::json!("running"))]));
    let changed = with(&request, vec![("spec", json(r#"{"spec": {"agents": [{"id": "new"}]}}"#))]);
    let error = dispatch(&changed, &config, &root.join("unused"), &world.deps()).unwrap_err();
    assert!(error.is_control(), "{}", error.repr());
    assert_eq!(error.to_string(), "operation identity reused with different input");
    // Nothing was asked of the modules below, and the completed result stays.
    assert_eq!(world.rec.calls().len(), 0);
    assert!(job.join("result.json").exists());
    // The same input is answered the completed result.
    let same = dispatch(&request, &config, &root.join("unused"), &world.deps()).unwrap();
    assert_eq!(same.item("status").unwrap(), &serde_json::json!("running"));
    put_json(&job.join("result.json"), &json("[]"));
    assert_eq!(dispatch(&request, &config, &root.join("unused"), &world.deps()).unwrap(), json("[]"));
    put_json(&job.join("result.json"), &serde_json::json!("unexpected"));
    let error = dispatch(&request, &config, &root.join("unused"), &world.deps()).unwrap_err();
    assert!(error.is_value());
}

#[test]
fn test_receipt_requires_matching_permission_and_presence_when_authorized() {
    let world = World::new();
    let root = world.root();
    let config = platform(&root, &root);
    let digest_layout = "a".repeat(64);
    let perm_a = serde_json::json!({
        "version": 1,
        "uid": "f",
        "workspace": s(&root.join("projects/tiny")),
        "epoch": 1,
        "generation": 1,
        "layout_digest": digest_layout
    });
    let perm_b = serde_json::json!({
        "version": 1,
        "uid": "f",
        "workspace": s(&root.join("projects/tiny")),
        "epoch": 2,
        "generation": 1,
        "layout_digest": digest_layout
    });
    let request = sample_request(vec![
        ("operation_id", serde_json::json!("b".repeat(32))),
        ("operation", serde_json::json!("start")),
        ("workspace", Value::String(s(&root.join("projects/tiny")))),
        ("fleet_uid", serde_json::json!("f")),
        ("payload", json("{}")),
        ("spec", json(r#"{"spec": {"agents": [{"id": "a0"}]}}"#)),
        ("permission", perm_a.clone()),
    ]);
    let job = root.join("host/jobs").join("b".repeat(32));
    put_json(&job.join("request.json"), &request);

    // 1. Authorized operation with missing execution_receipt must be rejected.
    put_json(
        &job.join("result.json"),
        &serde_json::json!({"operation_id": "b".repeat(32), "status": "running"}),
    );
    let err = dispatch(&request, &config, &root.join("unused"), &world.deps()).unwrap_err();
    assert!(err.is_control(), "{}", err.repr());
    assert!(err.to_string().contains("effect receipt is missing"), "{}", err);

    // 2. Mismatched permission in receipt must be rejected.
    let digest = nodecore::control::plan_digest(&request).unwrap();
    put_json(
        &job.join("result.json"),
        &serde_json::json!({
            "operation_id": "b".repeat(32),
            "status": "running",
            "execution_receipt": {
                "version": 1,
                "operation_id": "b".repeat(32),
                "action": "start",
                "uid": "f",
                "input_digest": digest,
                "permission": perm_b,
                "effect": {"status": "running"},
                "at": 1.0
            }
        }),
    );
    let err = dispatch(&request, &config, &root.join("unused"), &world.deps()).unwrap_err();
    assert!(err.is_control(), "{}", err.repr());
    assert!(err.to_string().contains("effect receipt does not match"), "{}", err);

    // 3. Matching permission succeeds.
    put_json(
        &job.join("result.json"),
        &serde_json::json!({
            "operation_id": "b".repeat(32),
            "status": "running",
            "execution_receipt": {
                "version": 1,
                "operation_id": "b".repeat(32),
                "action": "start",
                "uid": "f",
                "input_digest": digest,
                "permission": perm_a,
                "effect": {"status": "running"},
                "at": 1.0
            }
        }),
    );
    let ok = dispatch(&request, &config, &root.join("unused"), &world.deps()).unwrap();
    assert_eq!(ok.item("status").unwrap(), &serde_json::json!("running"));
}

#[test]
fn test_ended_log_flock_prevents_lost_completion_during_truncation() {
    use std::io::Write;
    let world = World::new();
    let root = world.root();
    let config = platform(&root, &root);
    let jobs_dir = root.join("host/jobs");
    std::fs::create_dir_all(&jobs_dir).unwrap();
    let log = jobs_dir.join("ended.log");
    // Fill ended.log past 1 MiB so await_ended triggers truncation.
    let mut initial = String::new();
    let count = 35_000usize;
    for i in 0..count {
        initial.push_str(&format!("{i:032x}\n"));
    }
    assert!(initial.len() > (1 << 20));
    std::fs::write(&log, &initial).unwrap();

    // Hold ended.lock, spawn await_ended in background, append a fresh job under lock,
    // then release lock — await_ended MUST observe the newly appended job before truncating!
    let lock_path = jobs_dir.join("ended.lock");
    let lock_file = std::fs::OpenOptions::new().create(true).append(true).open(&lock_path).unwrap();
    kernel::fs::flock(&lock_file, libc::LOCK_EX).unwrap();

    let req = serde_json::json!({
        "protocol": driver::driver::PROTOCOL,
        "operation": "await",
        "after": 0,
        "wait_s": 0.0
    });
    let config_bg = config.clone();
    let unused_bg = root.join("unused");
    let deps_bg = world.deps();
    let handle = std::thread::spawn(move || dispatch(&req, &config_bg, &unused_bg, &deps_bg).unwrap());

    // Give await_ended a moment to block on ended.lock, then append one more completion.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let late_id = "f".repeat(32);
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
    writeln!(f, "{late_id}").unwrap();
    drop(f);
    drop(lock_file);

    let answer = handle.join().unwrap();
    let ended: Vec<&str> = answer["ended"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(ended.len(), count + 1);
    assert_eq!(ended.last().copied(), Some(late_id.as_str()));
    assert_eq!(answer["next"], serde_json::json!(0));
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
}
