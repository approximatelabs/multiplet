//! The node's reports as verbs (`health`, `overview`, `inspect`): what each answers a
//! caller, refusals included, through the one entry every caller uses.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};

/// `action` with `payload` as `caller` runs it: the answer or the error's class and text.
fn answer(node: &state::TestNode, caller: &str, action: &str, payload: Value) -> Result<Value, String> {
    let c = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    node::env::command(&c, action, Some(&payload), Some(caller)).map_err(|e| format!("{} {}", e.error.class, e.error.text))
}

/// [`answer`] for the local operator, as text (its time as NOW).
fn run(node: &state::TestNode, action: &str, payload: Value) -> String {
    run_as(node, "local", action, payload)
}

/// [`run`] for `caller`.
fn run_as(node: &state::TestNode, caller: &str, action: &str, payload: Value) -> String {
    match answer(node, caller, action, payload) {
        Ok(answer) => regex::Regex::new(r#""at":[0-9.]+"#).unwrap().replace(&serde_json::to_string(&answer).unwrap(), r#""at":NOW"#).into_owned(),
        Err(e) => e,
    }
}

#[test]
fn the_reports_answer_as_pinned() {
    let _turn = state::serial();
    let node = state::TestNode::new();
    let health = answer(&node, "local", "health", json!({})).unwrap();
    let report = node::healthz::report(&node.root).unwrap();
    assert_eq!(health.as_object().map(|h| h.keys().collect::<Vec<_>>()), report.as_object().map(|h| h.keys().collect::<Vec<_>>()));
    let got = [
        ("health with a key it does not take", run(&node, "health", json!({"name": "f"}))),
        ("overview", run(&node, "overview", json!({}))),
        ("overview with a key it does not take", run(&node, "overview", json!({"x": 1}))),
        ("inspect without a name", run(&node, "inspect", json!({}))),
        ("inspect of no fleet", run(&node, "inspect", json!({"name": "absent"}))),
        ("inspect of a name that is not text", run(&node, "inspect", json!({"name": 7}))),
        ("a control plane's resume on a local node", run_as(&node, "control-plane", "resume", json!({"name": "absent"}))),
        ("a control plane's stop on a local node", run_as(&node, "control-plane", "stop", json!({"name": "absent", "reason": "requested"}))),
        ("a control plane's overview on a local node", run_as(&node, "control-plane", "overview", json!({}))),
    ];
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    assert_eq!(got.len(), PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(PINS) {
        assert_eq!(name, pinned);
        assert_eq!(out, want, "{name}");
    }
}

/// Recorded on the code where the controller answered them through its effects.
const PINS: &[(&str, &str)] = &[
    ("health with a key it does not take", r#"ControlError health payload: unknown fields ['name'], missing fields []"#),
    ("overview", r#"{"fleets":[],"capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":"command","held":false,"run_next":null,"lifecycle_authority":{"mode":"local"},"at":NOW}"#),
    ("overview with a key it does not take", r#"ControlError overview payload: unknown fields ['x'], missing fields []"#),
    ("inspect without a name", r#"MissingKey 'name'"#),
    ("inspect of no fleet", r#"ControlError unknown fleet absent"#),
    ("inspect of a name that is not text", r#"ControlError unknown fleet 7"#),
    ("a control plane's resume on a local node", r#"NotResumable resume refused: this node's fleet lifecycle authority is local (no link.json); a control-plane caller may only read it"#),
    ("a control plane's stop on a local node", r#"NotAuthority stop refused: this node's fleet lifecycle authority is local (no link.json); a control-plane caller may only read it"#),
    ("a control plane's overview on a local node", r#"{"fleets":[],"capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":"command","held":false,"run_next":null,"lifecycle_authority":{"mode":"local"},"at":NOW}"#),
];

/// The overview as text, its times, uids and state directory named (the wall clock's, random
/// and a temporary directory's), or the error's class and text.
fn overview(node: &state::TestNode) -> Result<Value, String> {
    let answer = answer(node, "local", "overview", json!({}))?;
    let text = serde_json::to_string(&answer).unwrap().replace(&node.root.to_string_lossy().into_owned(), "ROOT");
    let text = regex::Regex::new(r#""(at|created|updated)":[0-9.]+"#).unwrap().replace_all(&text, r#""$1":"NOW""#);
    let text = regex::Regex::new(r#""uid":"[0-9a-f]{32}""#).unwrap().replace_all(&text, r#""uid":"UID""#);
    Ok(serde_json::from_str(&text).unwrap())
}

/// How a stored fleet record can be unreadable, each made by editing the row the node
/// wrote for the fleet (`?1` its name): (what, the statement, the overview's error for it).
const UNREADABLE: &[(&str, &str, &str)] = &[
    ("a document that is not JSON", "UPDATE revisions SET spec='{' WHERE fleet=?1",
     r#""phase":"building","error":"fleet spec: EOF while parsing an object at line 1 column 1""#),
    ("a document without metadata", "UPDATE revisions SET spec=json_remove(spec,'$.metadata') WHERE fleet=?1",
     r#""phase":"building","error":"missing field `metadata`""#),
    ("a document without agents", "UPDATE revisions SET spec=json_remove(spec,'$.spec.agents') WHERE fleet=?1",
     r#""phase":"building","error":"missing field `agents`""#),
    ("a document without vms", "UPDATE revisions SET spec=json_remove(spec,'$.spec.vms') WHERE fleet=?1",
     r#""phase":"building","error":"missing field `vms`""#),
    ("a document without priority", "UPDATE revisions SET spec=json_remove(spec,'$.spec.priority') WHERE fleet=?1",
     r#""phase":"building","error":"missing field `priority`""#),
    ("a document without lifetime", "UPDATE revisions SET spec=json_remove(spec,'$.spec.lifetime') WHERE fleet=?1",
     r#""phase":"building","error":"missing field `lifetime`""#),
    ("a vm without memory (its demand)", "UPDATE revisions SET spec=json_remove(spec,'$.spec.vms[0].memoryMiB') WHERE fleet=?1",
     r#""phase":"building","error":"Error { kind: Invalid, message: \"missing memoryMiB\", mib: None, errno: None, cause: None, source: None }""#),
    ("an agent that is not an object (the observation's members)",
     "UPDATE revisions SET spec=json_set(spec,'$.spec.agents[0]',7) WHERE fleet=?1",
     r#""phase":"building","error":"invalid type: number, expected struct FleetAgent""#),
    ("a control snapshot that is not an object", "UPDATE control_outbox SET body='7' WHERE scope=?1",
     r#""phase":"building","error":"control snapshot: invalid type: integer `7`, expected struct ControlView at line 1 column 1""#),
    // The row's phase is the intent's: none to name.
    ("an intent that is not an object",
     "UPDATE fleets SET intent='[]' WHERE name=?1",
     r#""phase":null,"error":"fleet 0190aaaa-0000-7000-8000-000000000002: its lifecycle record has no phase (no L1 head or an unknown value)""#),
];

/// The overview of three healthy fleets (`create_fleet` 1 to 3, one agent each, not run).
const HEALTHY: &str = r#"{"fleets":[{"seq":1,"name":"0190aaaa-0000-7000-8000-000000000001","uid":"UID","generation":1,"active_seconds":0.0,"error":null,"created":"NOW","workspace":"projects/0190aaaa-0000-7000-8000-000000000001","phase":"building","backend":"command","project_path":"ROOT/projects/0190aaaa-0000-7000-8000-000000000001","observed_generation":0,"accounted_at":null,"prepared":0,"updated":"NOW","control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":1,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":600.0,"agents":1,"vms":1,"resources":{"memoryMiB":2144,"cpu":1,"vms":1},"command":"Wait.","labels":{},"priority":0,"desired":"running","duration_seconds":600,"observed":{}},{"seq":2,"name":"0190aaaa-0000-7000-8000-000000000002","uid":"UID","generation":1,"active_seconds":0.0,"error":null,"created":"NOW","workspace":"projects/0190aaaa-0000-7000-8000-000000000002","phase":"building","backend":"command","project_path":"ROOT/projects/0190aaaa-0000-7000-8000-000000000002","observed_generation":0,"accounted_at":null,"prepared":0,"updated":"NOW","control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":1,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":600.0,"agents":1,"vms":1,"resources":{"memoryMiB":2144,"cpu":1,"vms":1},"command":"Wait.","labels":{},"priority":0,"desired":"running","duration_seconds":600,"observed":{}},{"seq":3,"name":"0190aaaa-0000-7000-8000-000000000003","uid":"UID","generation":1,"active_seconds":0.0,"error":null,"created":"NOW","workspace":"projects/0190aaaa-0000-7000-8000-000000000003","phase":"building","backend":"command","project_path":"ROOT/projects/0190aaaa-0000-7000-8000-000000000003","observed_generation":0,"accounted_at":null,"prepared":0,"updated":"NOW","control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":1,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":600.0,"agents":1,"vms":1,"resources":{"memoryMiB":2144,"cpu":1,"vms":1},"command":"Wait.","labels":{},"priority":0,"desired":"running","duration_seconds":600,"observed":{}}],"capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":"command","held":false,"run_next":null,"lifecycle_authority":{"mode":"local"},"at":"NOW"}"#;

/// One fleet whose stored record cannot be read is an entry that says so (its row's name
/// and phase, and the error), and the fleets beside it are answered as they are without it.
/// A release reads each entry's name and phase (as text) to find the fleets still running:
/// a row without a phase (its intent unreadable) is named with none, and a release refuses it.
#[test]
fn one_unreadable_fleet_does_not_fail_the_overview() {
    let _turn = state::serial();
    let three = || {
        let node = state::TestNode::new().with_fleet_host();
        let ids: Vec<String> = (1..=3).map(|n| node.create_fleet(n, 1)).collect();
        (node, ids)
    };
    let print = std::env::var_os("PIN_PRINT").is_some();
    let (node, _) = three();
    let healthy = overview(&node).unwrap();
    if print {
        println!("HEALTHY {}", serde_json::to_string(&healthy).unwrap());
    } else {
        assert_eq!(serde_json::to_string(&healthy).unwrap(), HEALTHY);
    }
    for (what, edit, error) in UNREADABLE {
        let (node, ids) = three();
        let store = nodecore::storage::Store::new(&node.root, controller::orchestration::intents::SCHEMA).unwrap();
        let changed = store.connect(|db| db.execute(edit, &[rusqlite::types::Value::Text(ids[1].clone())])).unwrap();
        assert_eq!(changed, 1, "{what}");
        let got = overview(&node);
        if print {
            println!("{what}: {}", got.as_ref().map(|o| o["fleets"][1].to_string()).unwrap_or_else(Clone::clone));
            continue;
        }
        let got = got.unwrap_or_else(|e| panic!("{what}: {e}"));
        let mut want = healthy.clone();
        want["fleets"][1] = serde_json::from_str(&format!(r#"{{"name":"{}",{error}}}"#, ids[1])).unwrap();
        assert_eq!(got, want, "{what}");
    }
}

/// The overview's node fields (held, backend) and a fleet's inspection, as the node
/// answers them: (what, the answer as [`overview`] names it).
#[test]
fn the_node_fields_and_an_inspection_answer_as_pinned() {
    let _turn = state::serial();
    let node = state::TestNode::new().with_fleet_host();
    let id = node.create_fleet(1, 1);
    let named = |v: Value| {
        let text = serde_json::to_string(&v).unwrap().replace(&node.root.to_string_lossy().into_owned(), "ROOT");
        let text = regex::Regex::new(r#""(at|created|updated)":[0-9.]+"#).unwrap().replace_all(&text, r#""$1":"NOW""#);
        regex::Regex::new(r#""uid":"[0-9a-f]{32}""#).unwrap().replace_all(&text, r#""uid":"UID""#).into_owned()
    };
    let node_fields = |node: &state::TestNode| {
        let mut o = overview(node).unwrap();
        o.as_object_mut().unwrap().remove("fleets");
        o.to_string()
    };
    let mut got = vec![("inspect", named(answer(&node, "local", "inspect", json!({"name": id})).unwrap()))];
    answer(&node, "local", "hold", json!({"enabled": true})).unwrap();
    got.push(("held", node_fields(&node)));
    answer(&node, "local", "hold", json!({"enabled": false})).unwrap();
    got.push(("released", node_fields(&node)));
    let store = nodecore::storage::Store::new(&node.root, controller::orchestration::intents::SCHEMA).unwrap();
    let backend = store.setting("backend", Value::Null).unwrap();
    for (what, setting) in [("a backend without a kind", json!({"platform": backend["platform"]})),
                            ("a backend kind that is not text", json!({"kind": 7, "platform": backend["platform"]}))] {
        store.set("backend", &setting).unwrap();
        got.push((what, node_fields(&node)));
    }
    if std::env::var_os("PIN_PRINT").is_some() {
        for (name, out) in &got {
            println!("    ({name:?}, r#\"{out}\"#),");
        }
    }
    assert_eq!(got.len(), NODE_PINS.len());
    for ((name, out), (pinned, want)) in got.iter().zip(NODE_PINS) {
        assert_eq!((name, out.as_str()), (pinned, *want));
    }
}

/// Recorded before the inspection's node fields were typed; a kind that is not text was then shown as stored.
const NODE_PINS: &[(&str, &str)] = &[
    ("inspect", r#"{"fleet":{"seq":1,"name":"0190aaaa-0000-7000-8000-000000000001","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"0190aaaa-0000-7000-8000-000000000001"},"spec":{"agents":[{"id":"a-0000","vm":"a-0000"}],"command":"Wait.","endpoints":{"ep-dd2979b7e5aa":{"context":32768,"model":"m-1","url":"https://models.example/v1"}},"images":{"golden":{"base":"golden"}},"lifetime":{"finish":"cold","seconds":600,"warnings":[]},"model":{"profile":"ep-dd2979b7e5aa"},"priority":0,"state":"running","vms":[{"id":"a-0000","image":"golden","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}],"volumes":{"shared":{"archive":true,"mount":"/shared","readOnly":false,"scope":"fleet"}}}},"active_seconds":0.0,"error":null,"created":"NOW","workspace":"projects/0190aaaa-0000-7000-8000-000000000001","phase":"building","backend":"command","project_path":"ROOT/projects/0190aaaa-0000-7000-8000-000000000001","observed_generation":0,"accounted_at":null,"prepared":0,"updated":"NOW","control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":1,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":600.0},"observed":{},"request_summary":null,"health":null,"events":[{"seq":2,"fleet":"0190aaaa-0000-7000-8000-000000000001","kind":"control.changed","body":"{\"constraints\":[],\"effective\":\"running\",\"epoch\":1,\"requested\":\"running\",\"sequence\":1}","at":"NOW"},{"seq":1,"fleet":"0190aaaa-0000-7000-8000-000000000001","kind":"spec.changed","body":"{\"generation\":1}","at":"NOW"}],"operations":[],"lifecycle_progress":null,"lifecycle_timings":[]}"#),
    ("held", r#"{"at":"NOW","capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":"command","held":true,"run_next":null,"lifecycle_authority":{"mode":"local"}}"#),
    ("released", r#"{"at":"NOW","capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":"command","held":false,"run_next":null,"lifecycle_authority":{"mode":"local"}}"#),
    ("a backend without a kind", r#"{"at":"NOW","capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":null,"held":false,"run_next":null,"lifecycle_authority":{"mode":"local"}}"#),
    // The kind is the node's backend kind, text or none (every writer of the setting writes text).
    ("a backend kind that is not text", r#"{"at":"NOW","capacity":{"cpu":8,"memoryMiB":16384,"vms":8},"backend":null,"held":false,"run_next":null,"lifecycle_authority":{"mode":"local"}}"#),
];
