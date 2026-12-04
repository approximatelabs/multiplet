use nodecore::{fleetfile as f, doc, Value, Result};
use hostbase::doc::DocExt as _;

fn normalize(src: &str) -> Result<Value> {
    f::normalize(&doc::loads(src).unwrap(), true)
}

#[test]
fn test_command_is_first_class_and_kind_is_canonical() {
    let doc = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"demo"},"spec":{"command":"first class intent","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":1,"binding":{"vmGroup":"vm","mode":"oneToOne"}}]}}"#,
    )
    .unwrap();
    assert_eq!(doc.item("apiVersion").unwrap(), &serde_json::Value::from("fleet/v1alpha1"));
    assert_eq!(doc.item("kind").unwrap(), &serde_json::Value::from("Fleet"));
    let spec = doc.item("spec").unwrap();
    assert!(!spec.contains("task").unwrap());
    assert_eq!(spec.item("command").unwrap(), &serde_json::Value::from("first class intent"));
    assert_eq!(
        multiplet_spec::fleet::command_of(spec)
            .as_str()
            .unwrap(),
        "first class intent"
    );
}

#[test]
fn test_invalid_kind_command_and_unknown_agent_fields_are_rejected() {
    for bad in [
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Other","metadata":{"name":"a"},"spec":{"command":"x"}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Swarm","metadata":{"name":"a"},"spec":{"command":"x"}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"a"},"spec":{"command":"   "}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"a"},"spec":{}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"a"},"spec":{"command":"one","task":"two"}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[],"agents":[{"id":"a","vm":null,"role":"x"}]}}"#,
    ] {
        assert!(normalize(bad).is_err(), "{bad}");
    }
}

#[test]
fn test_binding_modes_and_rejection_of_bad_bindings() {
    // oneToOne
    let one = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":2,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":2,"binding":{"vmGroup":"vm","mode":"oneToOne"}}]}}"#,
    )
    .unwrap();
    let agents = one.item("spec").unwrap().item("agents").unwrap().as_list().unwrap();
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[0].item("vm").unwrap(), &serde_json::Value::from("vm-0000"));
    assert_eq!(agents[1].item("vm").unwrap(), &serde_json::Value::from("vm-0001"));

    // packed fills each VM in order
    let packed = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":2,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":3,"binding":{"vmGroup":"vm","mode":"packed","perVm":2}}]}}"#,
    )
    .unwrap();
    let vms: Vec<_> = packed
        .item("spec")
        .unwrap()
        .item("agents")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|a| a.item("vm").unwrap().str())
        .collect();
    assert_eq!(vms, ["vm-0000", "vm-0000", "vm-0001"]);

    // roundRobin cycles over VMs
    let rr = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"Find the bug.","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":2,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":3,"binding":{"vmGroup":"vm","mode":"roundRobin"}}]}}"#,
    )
    .unwrap();
    let vms: Vec<_> = rr
        .item("spec")
        .unwrap()
        .item("agents")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|a| a.item("vm").unwrap().str())
        .collect();
    assert_eq!(vms, ["vm-0000", "vm-0001", "vm-0000"]);

    // Invalid bindings (mismatched oneToOne count, non-positive packed perVm, unknown vmGroup) are rejected.
    for bad in [
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"x","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":2,"binding":{"vmGroup":"vm","mode":"oneToOne"}}]}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"x","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":2,"binding":{"vmGroup":"vm","mode":"packed","perVm":0}}]}}"#,
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"assign"},"spec":{"command":"x","images":{"worker":{"base":"golden"}},"vmGroups":[{"name":"vm","count":1,"template":{"image":"worker","memoryMiB":512}}],"agentGroups":[{"name":"agent","count":1,"binding":{"vmGroup":"missing","mode":"oneToOne"}}]}}"#,
    ] {
        assert!(normalize(bad).is_err(), "{bad}");
    }
}

#[test]
fn test_none_and_null_mean_no_vm_and_canonical_form_is_stable() {
    let none_mode = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"vmless"},"spec":{"command":"x","agentGroups":[{"name":"agent","count":2,"binding":{"mode":"none"}}]}}"#,
    )
    .unwrap();
    let null_vm = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"vmless"},"spec":{"command":"x","agents":[{"id":"agent-0000","vm":null},{"id":"agent-0001","vm":null}]}}"#,
    )
    .unwrap();
    assert_eq!(none_mode, null_vm);
    assert_eq!(none_mode.item("spec").unwrap().item("vms").unwrap(), &Value::list());
    // Normalization is idempotent.
    assert_eq!(
        f::normalize(&none_mode, true).unwrap(),
        none_mode
    );
}

#[test]
fn test_group_and_explicit_agent_options() {
    let doc = normalize(
        r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"opts"},"spec":{"command":"x","agentGroups":[{"name":"agent","count":1,"app":"reviewer","binding":{"mode":"none"}}],"agents":[{"id":"plain","vm":null}]}}"#,
    )
    .unwrap();
    let agents = doc
        .item("spec")
        .unwrap()
        .item("agents")
        .unwrap()
        .as_list()
        .unwrap();
    for (id, app) in [("plain", "session"), ("agent-0000", "reviewer")] {
        let agent = agents
            .iter()
            .find(|a| a.item("id").unwrap().as_str() == Some(id))
            .unwrap();
        assert_eq!(
            multiplet_spec::fleet::app_of(agent)
                .as_str()
                .unwrap(),
            app
        );
    }
}
