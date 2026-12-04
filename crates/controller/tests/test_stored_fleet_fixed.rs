//! What a stored fleet's document holds is fixed by its launch, apart from its priority and
//! its lifetime's seconds: no command changes anything else. Every action the controller
//! answers is sent, with every field it takes, a document that differs from the stored one
//! in one field at a time (each of them a document a new fleet is created from), and every
//! revision the fleet has afterwards is its launch document but for those two fields.
#[path = "support/store.rs"]
mod store;
#[path = "support/node.rs"]
mod node;
use ::controller::{verbs, Controller};
use node::{node, Node};
use serde_json::{json, Value};

/// Every action the controller answers.
const ACTIONS: &[&str] = &[
    "apply", "submit", "fund", "placement", "list", "get", "capabilities", "capacity", "capacity-set", "tick",
    "incidents", "losses", "hold", "run-next", "maintenance", "maintenance-clear", "authority-reconcile", "queue",
    "retry", "inference-sample", "inference-policy", "project", "stop", "resume", "restart-harness", "priority",
    "extend", "prepare", "message", "events", "operations", "summary", "build-submit", "build-resolve", "build-get",
    "builds", "tags", "overview", "health", "inspect",
];

/// A one-agent fleet `f` on one VM, stopped or running.
fn manifest(state: &str) -> Value {
    json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "f"}, "spec": {
        "command": "test", "state": state, "lifetime": {"seconds": 3600},
        "images": {"worker": {"image": format!("img-sha256-{}", "0".repeat(64))}},
        "vms": [{"id": "w0", "image": "worker", "memoryMiB": 512, "vcpu": 1}],
        "agents": [{"id": "a0", "vm": "w0"}]}})
}

/// The launch document with one field changed, by the field's name.
fn variants(state: &str) -> Vec<(&'static str, Value)> {
    let with = |f: &dyn Fn(&mut Value)| {
        let mut m = manifest(state);
        f(&mut m["spec"]);
        m
    };
    vec![
        ("command", with(&|s| s["command"] = json!("other"))),
        ("an image", with(&|s| s["images"]["worker"]["image"] = json!(format!("img-sha256-{}", "1".repeat(64))))),
        ("another image", with(&|s| s["images"]["extra"] = json!({"image": format!("img-sha256-{}", "1".repeat(64))}))),
        ("a VM's memory", with(&|s| s["vms"][0]["memoryMiB"] = json!(1024))),
        ("a VM's processors", with(&|s| s["vms"][0]["vcpu"] = json!(2))),
        ("a VM's processor quota", with(&|s| s["vms"][0]["cpuQuota"] = json!(1))),
        ("a VM's published port", with(&|s| s["vms"][0]["network"] = json!({"ports": [{"guestPort": 80, "hostPort": 8080, "hostIP": "192.0.2.5"}]}))),
        ("a VM's network capture", with(&|s| s["vms"][0]["network"] = json!({"capture": "connections"}))),
        ("another VM (a live resize)", with(&|s| s["vms"].as_array_mut().unwrap().push(json!({"id": "w1", "image": "worker", "memoryMiB": 512, "vcpu": 1})))),
        ("an agent's identity", with(&|s| s["agents"][0]["id"] = json!("a1"))),
        ("another agent", with(&|s| s["agents"].as_array_mut().unwrap().push(json!({"id": "a1", "vm": "w0"})))),
        ("an agent's prompt", with(&|s| s["agents"][0]["prompt"] = json!("p"))),
        ("an agent's model", with(&|s| s["agents"][0]["model"] = json!("other"))),
        ("an app's configuration", with(&|s| s["apps"] = json!({"session": {"config": {"fold": {"c_hi": 50000}}}}))),
        ("an agent's app", with(&|s| s["agents"][0]["app"] = json!("session"))),
        ("a volume", with(&|s| s["volumes"] = json!({"v": {"mount": "/v"}}))),
        ("the lifetime's mode", with(&|s| s["lifetime"] = json!({"mode": "manual"}))),
        ("the lifetime's seconds", with(&|s| s["lifetime"]["seconds"] = json!(7200))),
        ("the priority", with(&|s| s["priority"] = json!(5))),
        ("the state", with(&|s| s["state"] = json!(if state == "running" { "stopped" } else { "running" }))),
    ]
}

/// A value for each field an action takes; the document is `doc`.
fn payload(action: &str, doc: &Value) -> Value {
    let field = |name: &str| match name {
        "manifest" => doc.clone(),
        "name" => json!("f"),
        "assets" | "capacity" | "seeds" => json!({}),
        "funded_seconds" | "ceiling_seconds" => json!(10),
        "authority_version" => json!(1),
        "placement" => json!(3),
        "action" => json!("confirm"),
        "enabled" => json!(true),
        "priority" => json!(5),
        "seconds" => json!(60),
        "reason" | "text" | "requestKey" | "replyId" | "operation" | "profile" | "tag" | "base" | "setup" => json!("x"),
        "targets" => json!(["a0"]),
        "after" => json!(0),
        _ => json!(1),
    };
    Value::Object(verbs(action).unwrap().iter().map(|f| (f.to_string(), field(f))).collect())
}

/// A stored revision as the commands may change it: without its priority and its
/// lifetime's seconds.
fn fixed(doc: &Value) -> Value {
    let mut doc = doc.clone();
    let spec = doc["spec"].as_object_mut().unwrap();
    spec.remove("priority");
    spec["lifetime"].as_object_mut().unwrap().remove("seconds");
    doc
}

fn revisions(c: &Controller<Node>) -> Vec<Value> {
    c.connect(|db| {
        let mut rows = db.connection().prepare("SELECT spec FROM revisions WHERE fleet='f' ORDER BY generation").unwrap();
        Ok(rows.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|t| serde_json::from_str(&t.unwrap()).unwrap()).collect())
    })
    .unwrap()
}

fn submit(c: &Controller<Node>, doc: &Value) -> Result<Value, String> {
    c.command("submit", Some(&json!({"manifest": doc})), None).map_err(|e| format!("{} {}", e.error.class, e.error.text))
}

#[test]
fn no_command_changes_a_stored_fleet_beyond_its_priority_and_seconds() {
    for action in ACTIONS {
        assert!(verbs(action).is_some(), "{action}");
    }
    let mut revised = std::collections::BTreeSet::new();
    for state in ["stopped", "running"] {
        for (field, doc) in variants(state) {
            // The changed document is one a fleet is created from.
            let fresh = tempfile::tempdir().unwrap();
            let c = node(fresh.path());
            submit(&c, &doc).unwrap_or_else(|e| panic!("{state} fleet, {field}: {e}"));
            for action in ACTIONS {
                let dir = tempfile::tempdir().unwrap();
                let c = node(dir.path());
                submit(&c, &manifest(state)).unwrap();
                let launch = revisions(&c)[0].clone();
                let _ = c.command(action, Some(&payload(action, &doc)), Some("local"));
                let after = revisions(&c);
                if after.len() > 1 {
                    revised.insert(*action);
                }
                for revision in &after {
                    assert_eq!(fixed(revision), fixed(&launch), "{action} on a {state} fleet with {field} changed");
                }
            }
        }
    }
    // The commands that revise a stored fleet did so here: the comparison above is not empty.
    assert_eq!(revised.into_iter().collect::<Vec<_>>(), ["extend", "priority"]);
}
