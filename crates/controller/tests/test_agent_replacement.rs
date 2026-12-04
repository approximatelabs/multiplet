//! A crashed agent's replacement, pinned byte for byte: the revision it writes (the agent
//! renamed, bound to the same VM), the lineage it records and its events, with the
//! replacement's random suffix masked.
#[path = "support/store.rs"]
mod store;
#[path = "support/node.rs"]
mod node;
#[path = "support/quiet.rs"]
mod quiet;
use serde_json::{json, Value};

/// Fleet `f` (two agents on one VM, running), its harness reporting `agents` (id, state),
/// the replacement setting `record` stored before, then the replacement step for the
/// observation's `failed` agents: the answer, then what it stored.
fn replaced(agents: &[(&str, &str)], failed: &[&str], record: Option<Value>) -> String {
    let dir = tempfile::tempdir().unwrap();
    let c = node::node(dir.path());
    let manifest = json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "f"}, "spec": {
        "command": "test", "lifetime": {"seconds": 3600},
        "images": {"worker": {"image": format!("img-sha256-{}", "0".repeat(64))}},
        "vms": [{"id": "w0", "image": "worker", "memoryMiB": 512, "vcpu": 1}],
        "agents": [{"id": "a0", "vm": "w0"}, {"id": "a1", "vm": "w0"}]}});
    let doc = controller::manifest::normalize(&manifest, true).unwrap();
    c.connect(|db| {
        quiet::fleet(db.connection(), dir.path(), "f", "running", "live", &doc);
        db.connection().execute("INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',1,?1,0)", [doc.to_string()]).unwrap();
        if let Some(record) = &record {
            db.connection().execute("INSERT INTO settings(key,value) VALUES('agent_replacements:u-f',?1)", [record.to_string()]).unwrap();
        }
        Ok(())
    })
    .unwrap();
    let observed = json!({"at": 1, "agents": agents.iter().map(|(id, state)| json!({"id": id, "state": state})).collect::<Vec<_>>()});
    let path = dir.path().join("projects/f/agents/observed.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, observed.to_string()).unwrap();
    let fleet = c.fleet("f").unwrap();
    let mut out = vec![match c.replace_failed_agents(&fleet, failed) {
        Ok(()) => "ok".to_owned(),
        Err(e) => format!("{} {}", e.class, e.text),
    }];
    let rows = |sql: &str| -> Vec<String> {
        c.connect(|db| {
            let mut rows = db.connection().prepare(sql).unwrap();
            Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
        })
        .unwrap()
    };
    for sql in [
        "SELECT 'revision '||generation||' '||spec FROM revisions ORDER BY generation",
        "SELECT 'fleet generation '||generation FROM fleets",
        "SELECT 'setting '||key||' '||value FROM settings WHERE key LIKE 'agent_replacements:%'",
        "SELECT 'event '||kind||' '||body FROM events WHERE kind NOT IN ('spec.changed','control.changed') ORDER BY seq",
    ] {
        out.extend(rows(sql));
    }
    let text = out.join("\n");
    regex::Regex::new("-r-[0-9a-f]{8}").unwrap().replace_all(&text, "-r-FRESH").into_owned()
}

fn scenarios() -> Vec<(&'static str, String)> {
    vec![
        ("a crashed agent", replaced(&[("a0", "failed"), ("a1", "running")], &["a0"], None)),
        ("a stopped agent is left", replaced(&[("a0", "stopped"), ("a1", "running")], &["a0"], None)),
        ("a failed agent not in the observation's failures", replaced(&[("a0", "failed")], &[], None)),
        ("an agent the fleet no longer has", replaced(&[("gone", "failed")], &["gone"], None)),
        ("two crashed agents", replaced(&[("a0", "failed"), ("a1", "failed")], &["a1", "a0"], None)),
        ("a replacement crashed again", replaced(&[("a0", "failed")], &["a0"],
            Some(json!({"lineage": {"a0": "orig"}, "count": {"orig": 1}, "exhausted": []})))),
        ("an agent out of replacements", replaced(&[("a0", "failed")], &["a0"],
            Some(json!({"lineage": {}, "count": {"a0": 3}, "exhausted": []})))),
        ("an agent already reported out of replacements", replaced(&[("a0", "failed")], &["a0"],
            Some(json!({"lineage": {}, "count": {"a0": 3}, "exhausted": ["a0"]})))),
    ]
}

#[test]
fn agent_replacements_answer_and_store_as_pinned() {
    let got = scenarios();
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

/// Recorded on the code before the replacement's document edit was typed.
const PINS: &[(&str, &str)] = &[
    ("a crashed agent", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
revision 2 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0-r-FRESH","vm":"w0"},{"id":"a1","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}}
fleet generation 2
setting agent_replacements:u-f {"lineage":{"a0-r-FRESH":"a0"},"count":{"a0":1},"exhausted":[]}
event agent.replaced {"attempts":{"a0":1},"evidence":"the failed agents' journals are kept in their retired agent directories","replacements":{"a0":"a0-r-FRESH"}}"#),
    ("a stopped agent is left", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
fleet generation 1"#),
    ("a failed agent not in the observation's failures", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
fleet generation 1"#),
    ("an agent the fleet no longer has", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
fleet generation 1"#),
    ("two crashed agents", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
revision 2 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0-r-FRESH","vm":"w0"},{"id":"a1-r-FRESH","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}}
fleet generation 2
setting agent_replacements:u-f {"lineage":{"a0-r-FRESH":"a0","a1-r-FRESH":"a1"},"count":{"a0":1,"a1":1},"exhausted":[]}
event agent.replaced {"attempts":{"a0":1,"a1":1},"evidence":"the failed agents' journals are kept in their retired agent directories","replacements":{"a0":"a0-r-FRESH","a1":"a1-r-FRESH"}}"#),
    ("a replacement crashed again", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
revision 2 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"orig-r-FRESH","vm":"w0"},{"id":"a1","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}}
fleet generation 2
setting agent_replacements:u-f {"lineage":{"a0":"orig","orig-r-FRESH":"orig"},"count":{"orig":2},"exhausted":[]}
event agent.replaced {"attempts":{"a0":2},"evidence":"the failed agents' journals are kept in their retired agent directories","replacements":{"a0":"orig-r-FRESH"}}"#),
    ("an agent out of replacements", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
fleet generation 1
setting agent_replacements:u-f {"lineage":{},"count":{"a0":3},"exhausted":["a0"]}
event agent.replacement_exhausted {"agent":"a0","original":"a0","replacements":3}"#),
    ("an agent already reported out of replacements", r#"ok
revision 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f","labels":{}},"spec":{"command":"test","lifetime":{"seconds":3600,"finish":"cold","warnings":[]},"images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"vms":[{"id":"w0","image":"worker","memoryMiB":512,"vcpu":1,"network":{"internet":false,"capture":"connections","captureContent":false}}],"agents":[{"id":"a0","vm":"w0"},{"id":"a1","vm":"w0"}],"state":"running","model":{"profile":"default"},"priority":0}}
fleet generation 1
setting agent_replacements:u-f {"lineage":{},"count":{"a0":3},"exhausted":["a0"]}"#),

];
