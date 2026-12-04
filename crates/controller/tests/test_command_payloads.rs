//! The payloads of the commands that read one field (a fleet's name, a build's tag, a model
//! profile) pinned byte for byte, with the field missing, null, of the wrong type, naming
//! nothing and naming something: the answer or the error a client sees.
#[path = "support/store.rs"]
mod store;
#[path = "support/node.rs"]
mod node;
#[path = "support/quiet.rs"]
mod quiet;
use node::node;
use serde_json::json;

#[test]
fn command_payloads_answer_as_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    c.connect(|db| {
        // The document as the node's submit stores it (normalized: `images` and the defaults).
        let manifest = json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "f"}, "spec": {
            "command": "test", "images": {"worker": {"image": format!("img-sha256-{}", "0".repeat(64))}},
            "vms": [{"id": "w0", "image": "worker", "memoryMiB": 512, "vcpu": 1}], "agents": [{"id": "a0", "vm": "w0"}]}});
        let doc = controller::manifest::normalize(&manifest, true).unwrap();
        quiet::fleet(db.connection(), dir.path(), "f", "running", "live", &doc);
        // Running, its images were prepared before its start.
        db.connection().execute("UPDATE fleets SET prepared=1", []).unwrap();
        // A real fleet uid (a UUID): its run storage is keyed by it.
        let uid = "8d2c6f1e-3b4a-4c5d-9e6f-7a8b9c0d1e2f";
        db.connection().execute("UPDATE fleets SET uid=?1", [uid]).unwrap();
        Ok(())
    })
    .unwrap();
    let mut out = vec![];
    let payloads = [json!({}), json!({"name": null}), json!({"name": 3}), json!({"name": "absent"}), json!({"name": "f"})];
    for verb in ["get", "losses", "authority-reconcile", "placement", "resume", "prepare", "run-next"] {
        for payload in &payloads {
            out.push(answer(&c, verb, payload));
        }
    }
    for payload in [json!({}), json!({"tag": null}), json!({"tag": 3}), json!({"tag": "absent"})] {
        out.push(answer(&c, "build-get", &payload));
    }
    for (verb, payload) in [
        ("inference-sample", json!({})),
        ("inference-sample", json!({"profile": null, "queue_p95_s": 1})),
        ("inference-sample", json!({"profile": 3, "queue_p95_s": 1})),
        ("inference-sample", json!({"profile": "m"})),
        ("inference-sample", json!({"profile": "m", "queue_p95_s": "x"})),
        ("inference-policy", json!({})),
        ("inference-policy", json!({"profile": "m"})),
        ("inference-policy", json!({"profile": "m", "max_queue_p95_s": 1})),
        ("inference-policy", json!({"profile": "m", "max_age_s": 1})),
    ] {
        out.push(answer(&c, verb, &payload));
    }
    let got = out.join("\n").replace(&dir.path().display().to_string(), "DIR");
    let got = regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&got, "NOW").into_owned();
    assert!(got == PINNED, "{got}");
}

fn answer(c: &controller::Controller<node::Node>, verb: &str, payload: &serde_json::Value) -> String {
    let said = match c.command(verb, Some(payload), None) {
        Ok(answer) => format!("ok {answer}"),
        Err(e) => format!("{} {} {:?}", e.error.class, e.error.text, e.failures),
    };
    format!("{verb} {payload}: {said}")
}

const PINNED: &str = r#"get {}: ControlError a fleet name is text None
get {"name":null}: ControlError a fleet name is text None
get {"name":3}: ControlError a fleet name is text None
get {"name":"absent"}: ControlError unknown fleet absent None
get {"name":"f"}: ok {"seq":1,"name":"f","uid":"8d2c6f1e-3b4a-4c5d-9e6f-7a8b9c0d1e2f","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0,"lifetime":{"seconds":3600,"finish":"cold","warnings":[]}}},"active_seconds":0.0,"error":null,"created":0.0,"workspace":"projects/f","phase":"running","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":1,"updated":0.0,"lifetime_mode":"finite","remaining_seconds":3600.0}
losses {}: ok {"items":[],"by_cause":{}}
losses {"name":null}: ok {"items":[],"by_cause":{}}
losses {"name":3}: ControlError a fleet name is text None
losses {"name":"absent"}: ok {"items":[],"by_cause":{}}
losses {"name":"f"}: ok {"items":[],"by_cause":{}}
authority-reconcile {}: ControlError a fleet name is text None
authority-reconcile {"name":null}: ControlError a fleet name is text None
authority-reconcile {"name":3}: ControlError a fleet name is text None
authority-reconcile {"name":"absent"}: ControlError unknown fleet absent None
authority-reconcile {"name":"f"}: Conflict authority reconciliation requires a managed fleet None
placement {}: ControlError a fleet name is text None
placement {"name":null}: ControlError a fleet name is text None
placement {"name":3}: ControlError a fleet name is text None
placement {"name":"absent"}: ControlError unknown fleet absent None
placement {"name":"f"}: ControlError placement must be a positive integer epoch None
resume {}: ControlError a fleet name is text None
resume {"name":null}: ControlError a fleet name is text None
resume {"name":3}: ControlError a fleet name is text None
resume {"name":"absent"}: ControlError unknown fleet absent None
resume {"name":"f"}: ok {"seq":1,"name":"f","uid":"8d2c6f1e-3b4a-4c5d-9e6f-7a8b9c0d1e2f","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0,"lifetime":{"seconds":3600,"finish":"cold","warnings":[]}}},"active_seconds":0.0,"error":null,"created":0.0,"workspace":"projects/f","phase":"running","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":1,"updated":0.0,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":0,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":3600.0}
prepare {}: ControlError a fleet name is text None
prepare {"name":null}: ControlError a fleet name is text None
prepare {"name":3}: ControlError a fleet name is text None
prepare {"name":"absent"}: ControlError unknown fleet absent None
prepare {"name":"f"}: ok {"seq":1,"name":"f","uid":"8d2c6f1e-3b4a-4c5d-9e6f-7a8b9c0d1e2f","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0,"lifetime":{"seconds":3600,"finish":"cold","warnings":[]}}},"active_seconds":0.0,"error":null,"created":0.0,"workspace":"projects/f","phase":"running","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":1,"updated":0.0,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":1,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":3600.0}
run-next {}: ok {"run_next":null}
run-next {"name":null}: ok {"run_next":null}
run-next {"name":3}: ControlError a fleet name is text None
run-next {"name":"absent"}: ControlError unknown fleet absent None
run-next {"name":"f"}: Conflict run-next requires a fleet that is to run; it does not resume a stopped fleet None
build-get {}: ControlError missing field `tag` None
build-get {"tag":null}: ControlError not on this node None
build-get {"tag":3}: ControlError not on this node None
build-get {"tag":"absent"}: ControlError not on this node None
inference-sample {}: ControlError missing field `profile` None
inference-sample {"profile":null,"queue_p95_s":1}: ControlError model name must match ^[a-z][a-z0-9-]{0,62}$ None
inference-sample {"profile":3,"queue_p95_s":1}: ControlError model name must match ^[a-z][a-z0-9-]{0,62}$ None
inference-sample {"profile":"m"}: ControlError missing field `queue_p95_s` None
inference-sample {"profile":"m","queue_p95_s":"x"}: ControlError queue_p95_s must be a finite number None
inference-policy {}: ControlError missing field `profile` None
inference-policy {"profile":"m"}: ControlError missing field `max_queue_p95_s` None
inference-policy {"profile":"m","max_queue_p95_s":1}: ControlError missing field `max_age_s` None
inference-policy {"profile":"m","max_age_s":1}: ControlError missing field `max_queue_p95_s` None"#;
