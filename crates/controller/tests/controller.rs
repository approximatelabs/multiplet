use driver::doc::DocExt as _;
use ::controller::{
    incident_summary, retry_message, Value,
};

#[test]
fn test_keeps_issues_and_scalars_and_counts_the_rest() {
    let issues = (0..3)
        .map(|i| serde_json::json!({"kind": "agent-stopped", "agent": format!("agent-{i:04}")}))
        .collect::<Vec<_>>();
    let vms = (0..1024)
        .map(|i| serde_json::json!({"id": format!("vm-{i}"), "ready": true}))
        .collect::<Vec<_>>();
    let observation = serde_json::json!({"healthy": false, "at": 12.5, "issues": issues.clone(), "failed_agents": ["agent-0000"], "vms": vms, "memory_ledger": {"a": 1, "b": 2}});
    let out = Value::Object(incident_summary(observation.as_object().unwrap()));
    assert_eq!(out.item("issues").unwrap(), &Value::Array(issues));
    assert_eq!(
        out.item("failed_agents").unwrap(),
        &Value::from(vec!["agent-0000"])
    );
    assert_eq!(
        (out.item("healthy").unwrap(), out.item("at").unwrap()),
        (&false.into(), &12.5.into())
    );
    assert_eq!(
        (
            out.item("vms_count").unwrap(),
            out.item("memory_ledger_count").unwrap()
        ),
        (&1024.into(), &2.into())
    );
    assert!(out.find("vms").unwrap().is_none());
}
#[test]
fn test_bounds_a_huge_issue_list() {
    let issues = (0..5000)
        .map(|i| serde_json::json!({"kind": "agent-stopped", "agent": i.to_string()}))
        .collect::<Vec<_>>();
    let out = Value::Object(incident_summary(serde_json::json!({"healthy": false, "issues": issues}).as_object().unwrap()));
    assert_eq!(
        (
            out.item("issues").unwrap().as_list().unwrap().len(),
            out.item("issues_total").unwrap()
        ),
        (200, &5000.into())
    );
}
#[test]
fn test_only_a_lasting_stop_is_packed() {
    for (requested, keys, want) in [
        ("stopped", vec![], true),
        ("running", vec!["maintenance"], false),
        ("running", vec!["cleanup-pending"], false),
    ] {
        let constraints: Vec<_> = keys.into_iter().map(|k| serde_json::json!({"key": k, "latched": false})).collect();
        let fleet: controller::fleet::Fleet = serde_json::from_value(serde_json::json!({
            "name": "f", "uid": "u", "generation": 1, "phase": "stopping",
            "spec": {"spec": {"state": "running"}},
            "control": {"requested": requested, "effective": "stopped", "constraints": constraints},
        })).unwrap();
        assert_eq!(fleet.lasting_stop(), want);
    }
}
#[test]
fn test_the_wait_names_the_attempt_the_time_left_and_the_cause() {
    assert_eq!(retry_message("build", 3, Some("boom in the build"), 100.0, 102.0).unwrap(),
        "build attempt 3 failed; trying again in 6 s: boom in the build");
    assert_eq!(retry_message("start", 9, None, 100.0, 130.0).unwrap(),
        "start attempt 9 failed; trying again in 30 s: no error was recorded");
}
