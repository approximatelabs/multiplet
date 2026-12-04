//! A fleet document's update pinned byte for byte, on every path a command reaches it:
//! submit (a new fleet), priority and extend (the stored fleet's next revision). Each
//! refusal, and what an accepted document stores: its revision, the fleets row naming it
//! (`spec` empty: the document is the revision), events, intents, identities, settings, the
//! image builds it queues and the answer.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use ::controller::effects::*;
use ::controller::{request, Controller};
use hostbase::hostops::{Operation, OperationResult};
use nodecore::storage::Database;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::Path;

/// A node advertising `capabilities` (and `authority`) whose image builds are recorded,
/// not run.
struct Node {
    capabilities: Vec<&'static str>,
    authority: Value,
    enqueued: RefCell<Vec<String>>,
    volumes: RefCell<Value>,
}
impl ColdStore for Node {
    fn storage(&self, a: StorageAction, w: &Path, k: &str) -> kernel::Result<StorageAnswer> {
        quiet::Quiet.storage(a, w, k)
    }
}
impl Backend for Node {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(self.capabilities.iter().map(|c| c.to_string()).collect())
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        let advertised = json!({"capabilities": self.capabilities, "models": [{"name": "default"}], "execution_authority": self.authority});
        Ok(serde_json::from_value(advertised).unwrap())
    }
    fn observe(&self, _: &hostbase::hostops::Observe) -> controller::Result<Value> {
        unreachable!("no fleet is observed here")
    }
}
impl OperationDriver for Node {
    fn call(&self, _: &Operation) -> Result<OperationResult, DriverError> {
        unreachable!("no operation runs here")
    }
}
impl FleetBuilds<Database> for Node {
    fn digests(&self) -> controller::Result<Value> {
        Ok(Value::Null)
    }
    fn seeds_of(&self, spec: &Value) -> controller::Result<Seeds> {
        self.volumes.replace(spec["volumes"].clone());
        Ok(controller::orchestration::builds::seeds_of(spec)?)
    }
    fn enqueue_fleet(&self, _: &Database, name: &str, images: &serde_json::Map<String, Value>, seeds: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        let volumes = self.volumes.take();
        let expected = controller::orchestration::builds::seeds_of(&json!({"volumes": volumes}))?;
        assert_eq!(seeds, &expected);
        self.enqueued.borrow_mut().push(format!("{} {} {}", json!(name), json!(images), json!({"seeds of": volumes})));
        Ok(BTreeMap::new())
    }
    fn resolve_tags(&self, _: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        unreachable!()
    }
    fn requeue(&self, _: &Database, _: &str, _: Option<&str>, _: f64) -> controller::Result<bool> {
        unreachable!()
    }
    fn build_tick(&self, _: f64) -> controller::Result<()> {
        unreachable!()
    }
}

const CAPS: &[&str] = &["cold_stop", "vm_ports", "vm_startup", "setup_internet", "volumes"];

fn node(dir: &Path, capabilities: &[&'static str], authority: Value) -> Controller<Node> {
    let capabilities = [&["connection_logging", "network_isolation"], capabilities].concat();
    Controller::new(store::node(dir), Node { capabilities, authority, enqueued: RefCell::default(), volumes: RefCell::default() })
}

/// A stopped one-agent fleet `f` on one VM.
fn manifest() -> Value {
    json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": "f"}, "spec": {
        "command": "test", "state": "stopped", "lifetime": {"seconds": 3600},
        "images": {"worker": {"image": format!("img-sha256-{}", "0".repeat(64))}},
        "vms": [{"id": "w0", "image": "worker", "memoryMiB": 512, "vcpu": 1}],
        "agents": [{"id": "a0", "vm": "w0"}]}})
}

fn with(f: impl FnOnce(&mut Value)) -> Value {
    let mut m = manifest();
    f(&mut m);
    m
}

fn answer(answer: controller::Result<impl serde::Serialize>) -> String {
    match answer {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

fn rows(c: &Controller<Node>, sql: &str) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare(sql).unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

/// What the store holds and the builds queued, uids, times and the node directory named.
fn stored(c: &Controller<Node>) -> Vec<String> {
    let mut out = vec![];
    for sql in [
        "SELECT 'revision '||fleet||' '||generation||' '||spec||' '||at FROM revisions ORDER BY generation",
        "SELECT 'fleet '||name||' '||uid||' '||generation||' [] '||created||' '||updated||' '||workspace||' '||prepared FROM fleets",
        "SELECT 'event '||coalesce(fleet,'-')||' '||kind||' '||body||' '||at FROM events ORDER BY seq",
        "SELECT 'intent '||scope||' '||body FROM intents ORDER BY seq",
        "SELECT 'head fleet:'||uid||' '||intent FROM fleets WHERE intent IS NOT NULL UNION ALL SELECT 'head '||scope||' '||state FROM intent_heads ORDER BY 1",
        "SELECT 'identity '||fleet||' '||kind||' '||name||' '||retired FROM identities ORDER BY kind, name",
        "SELECT 'setting '||key||' '||value FROM (SELECT key,value FROM settings UNION ALL SELECT 'recovery:'||uid,recovery FROM fleets WHERE recovery IS NOT NULL UNION ALL SELECT 'start_cancels:'||uid,start_cancels FROM fleets WHERE start_cancels IS NOT NULL UNION ALL SELECT 'stages:'||name,stages FROM fleets WHERE stages IS NOT NULL UNION ALL SELECT 'placement:'||name,placement FROM fleets WHERE placement IS NOT NULL) ORDER BY key",
    ] {
        out.extend(rows(c, sql));
    }
    out.extend(c.effects.enqueued.borrow().iter().map(|e| format!("enqueued {e}")));
    out
}

fn scrub(c: &Controller<Node>, text: &str) -> String {
    let mut text = text.replace(&c.root().display().to_string(), "DIR");
    for uid in rows(c, "SELECT uid FROM fleets") {
        text = text.replace(&uid, "UID");
    }
    regex::Regex::new(r"1[0-9]{9}(\.[0-9]+)?").unwrap().replace_all(&text, "NOW").into_owned()
}

/// The answer to `last` after `setup` was submitted and `sql` ran, then what the store
/// holds when `last` changed it (`unchanged` when it did not).
fn outcome(caps: &[&'static str], authority: Value, setup: &[Value], sql: &str, last: impl FnOnce(&Controller<Node>) -> String) -> String {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), caps, authority);
    for p in setup {
        let a = answer(request(p).and_then(|r| c.cmd_submit(r)));
        assert!(a.starts_with('{'), "{a}");
    }
    if !sql.is_empty() {
        c.connect(|db| Ok(db.connection().execute_batch(sql).unwrap())).unwrap();
    }
    let before = stored(&c);
    let a = last(&c);
    let after = stored(&c);
    let mut out = vec![a];
    if after == before {
        out.push("unchanged".into());
    } else {
        out.extend(after);
    }
    scrub(&c, &out.join("\n"))
}

fn submit(payload: Value) -> impl FnOnce(&Controller<Node>) -> String {
    move |c| answer(request(&payload).and_then(|r| c.cmd_submit(r)))
}
fn priority(payload: Value) -> impl FnOnce(&Controller<Node>) -> String {
    move |c| answer(request(&payload).and_then(|r| c.cmd_priority(r)))
}
fn extend(payload: Value) -> impl FnOnce(&Controller<Node>) -> String {
    move |c| answer(request(&payload).and_then(|r| c.cmd_extend(r)))
}

fn scenarios() -> Vec<(&'static str, String)> {
    let m = || json!({"manifest": manifest()});
    let manual = || with(|m| m["spec"]["lifetime"] = json!({"mode": "manual"}));
    let running = || json!({"manifest": with(|m| m["spec"]["state"] = json!("running"))});
    let new = |p: Value| outcome(CAPS, Value::Null, &[], "", submit(p));
    let stored = |setup: Value, sql: &str, last: Box<dyn FnOnce(&Controller<Node>) -> String>| outcome(CAPS, Value::Null, &[setup], sql, last);
    let digest = "2".repeat(64);
    vec![
        ("a stopped fleet", new(m())),
        ("a running fleet queues its images", new(json!({"manifest": running()["manifest"], "assets": {}}))),
        ("a funded manual fleet", new(json!({"manifest": manual(), "funded_seconds": 10}))),
        ("a placed fleet", new(json!({"manifest": manifest(), "placement": 3}))),
        ("a null funding and placement are none", new(json!({"manifest": manual(), "funded_seconds": null, "placement": null}))),
        ("authority version 1", new(json!({"manifest": manifest(), "authority_version": 1}))),
        ("the same launch document again", stored(m(), "", Box::new(submit(m())))),
        ("another launch document", stored(m(), "", Box::new(submit(json!({"manifest": with(|m| m["spec"]["command"] = json!("x"))}))))),
        ("priority", stored(m(), "", Box::new(priority(json!({"name": "f", "priority": 5}))))),
        ("the same priority", stored(m(), "", Box::new(priority(json!({"name": "f", "priority": 0}))))),
        ("priority as text", stored(m(), "", Box::new(priority(json!({"name": "f", "priority": "5"}))))),
        ("priority of an exhausted running fleet", stored(running(), "UPDATE fleets SET active_seconds=3600", Box::new(priority(json!({"name": "f", "priority": 5}))))),
        ("priority of an unknown fleet", stored(m(), "", Box::new(priority(json!({"name": "g", "priority": 5}))))),
        ("extend", stored(m(), "", Box::new(extend(json!({"name": "f", "seconds": 60}))))),
        ("extend short of what a running fleet used", stored(running(), "UPDATE fleets SET active_seconds=4000", Box::new(extend(json!({"name": "f", "seconds": 60}))))),
        ("extend a manual fleet", stored(json!({"manifest": manual()}), "", Box::new(extend(json!({"name": "f", "seconds": 60}))))),
        ("extend by zero", stored(m(), "", Box::new(extend(json!({"name": "f", "seconds": 0}))))),
        ("an image that is not a content tag", new(json!({"manifest": with(|m| m["spec"]["images"]["worker"]["image"] = json!("x"))}))),
        ("a node without cold stop", outcome(&[], Value::Null, &[], "", submit(m()))),
        ("managed execution without runtime control", outcome(CAPS, json!({"version": 1}), &[], "", submit(m()))),
        ("managed execution, runtime control false", outcome(CAPS, json!({"version": 1, "qualified": false, "runtime_control": false}), &[], "", submit(m()))),
        ("managed execution, runtime control as the host advertises it", outcome(CAPS, json!({"version": 1, "qualified": false, "runtime_control": true}), &[], "", submit(m()))),
        ("authority version 2", new(json!({"manifest": manifest(), "authority_version": 2}))),
        ("a loopback published port", new(json!({"manifest": with(|m| m["spec"]["vms"][0]["network"]["ports"] = json!([{"guestPort": 80, "hostPort": 8080, "hostIP": "127.0.0.1"}]))}))),
        ("a published port", new(json!({"manifest": with(|m| m["spec"]["vms"][0]["network"]["ports"] = json!([{"guestPort": 80, "hostPort": 8080, "hostIP": "192.168.1.5"}]))}))),
        ("a setup asset not stored", new(json!({"manifest": with(|m| m["spec"]["images"]["worker"] = json!({"setup": {"asset": digest}}))}))),
        ("a startup asset not stored", new(json!({"manifest": with(|m| m["spec"]["vms"][0]["startup"] = json!({"asset": digest}))}))),
        ("a fleet seed", new(json!({"manifest": with(|m| m["spec"]["volumes"] = json!({"v": {"mount": "/v", "seed": {"fleet": "g"}}}))}))),
        ("a dataset seed without its digest", new(json!({"manifest": with(|m| m["spec"]["volumes"] = json!({"v": {"mount": "/v", "seed": {"dataset": "d"}}}))}))),
        ("a dataset seed with its digest", new(json!({"manifest": with(|m| m["spec"]["volumes"] = json!({"v": {"mount": "/v", "seed": {"dataset": "d", "digest": "3".repeat(64)}}}))}))),
        ("funding a finite fleet", new(json!({"manifest": manifest(), "funded_seconds": 10}))),
        ("funding zero seconds", new(json!({"manifest": manual(), "funded_seconds": 0}))),
        ("funding a float", new(json!({"manifest": manual(), "funded_seconds": 1.0}))),
        ("funding true", new(json!({"manifest": manual(), "funded_seconds": true}))),
        ("funding text", new(json!({"manifest": manual(), "funded_seconds": "10"}))),
        ("placement zero", new(json!({"manifest": manifest(), "placement": 0}))),
        ("placement a float", new(json!({"manifest": manifest(), "placement": 2.0}))),
        ("placement text", new(json!({"manifest": manifest(), "placement": "2"}))),
        ("placement true", new(json!({"manifest": manifest(), "placement": true}))),
        ("a document without a name", new(json!({"manifest": with(|m| m["metadata"] = json!({}))}))),
        ("no document", new(json!({}))),
    ]
}

/// Recorded on the code before the update was typed.
const PINS: &[(&str, &str)] = &[
    ("a stopped fleet", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("a running fleet queues its images", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"building","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"running","effective":"running","constraints":[],"enforced_sequence":1,"stop_reason":null,"stopped_at":null},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"running","flips":1,"epoch_seq":1,"seq":1,"epoch":1}
identity f agents a0 0
identity f vms w0 0
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("a funded manual fleet", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","mode":"manual","warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":2,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":2,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"manual","remaining_seconds":null,"funding":{"ceiling_seconds":10.0,"remaining_seconds":10.0}}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","mode":"manual","warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":null}]
intent fleet:UID [{"t":"fund","ceiling_s":10.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":null,"ceiling_s":10.0,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":2,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("a placed fleet", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":2,"requested":"stopped","effective":"stopped","constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"enforced_sequence":2,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"placement":{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":NOW,"request_id":null}},"effective":"stopped","flips":0,"epoch_seq":0,"seq":2,"epoch":1}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3"#),
    ("a null funding and placement are none", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","mode":"manual","warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"manual","remaining_seconds":null}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","mode":"manual","warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":null}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":null,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("authority version 1", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("the same launch document again", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
unchanged"#),
    ("another launch document", r#"Conflict fleet already exists with a different launch config; use explicit lifecycle or resize commands
unchanged"#),
    ("priority", r#"{"seq":1,"name":"f","uid":"UID","generation":2,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":5,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":2,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":2,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
revision f 2 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":5,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 2 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
event f spec.changed {"generation":2} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
intent fleet:UID [{"t":"update","generation":2,"lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":2,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":2,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("the same priority", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
unchanged"#),
    ("priority as text", r#"ControlError priority must be a finite number
unchanged"#),
    ("priority of an exhausted running fleet", r#"Conflict extend the duration before resuming an exhausted fleet
unchanged"#),
    ("priority of an unknown fleet", r#"ControlError unknown fleet g
unchanged"#),
    ("extend", r#"{"seq":1,"name":"f","uid":"UID","generation":2,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3660,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":2,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":2,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3660.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
revision f 2 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3660,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 2 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
event f spec.changed {"generation":2} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
intent fleet:UID [{"t":"update","generation":2,"lifetime_s":3660.0}]
head fleet:UID {"name":"f","generation":2,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3660.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":2,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("extend short of what a running fleet used", r#"Conflict extend the duration before resuming an exhausted fleet
unchanged"#),
    ("extend a manual fleet", r#"Conflict manual lifetime has no deadline to extend
unchanged"#),
    ("extend by zero", r#"ControlError extension seconds must be a number >= 1
unchanged"#),
    ("an image that is not a content tag", r#"ControlError image worker.image must be a content tag img-sha256-<64 hex>
unchanged"#),
    ("a node without cold stop", r#"Unsupported backend must support durable cold_stop before it can accept a fleet
unchanged"#),
    ("managed execution without runtime control", r#"Unsupported managed execution requires host permission enforcement and stock runtime control; the selected node integration does not support this boundary
unchanged"#),
    ("managed execution, runtime control false", r#"Unsupported managed execution requires host permission enforcement and stock runtime control; the selected node integration does not support this boundary
unchanged"#),
    ("managed execution, runtime control as the host advertises it", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("authority version 2", r#"Unsupported unsupported execution authority version
unchanged"#),
    ("a loopback published port", r#"ControlError published port hostIP cannot be a loopback address: it would capture the node's own local services
unchanged"#),
    ("a published port", r#"ControlError this node does not publish ports (no publish addresses are configured)
unchanged"#),
    ("a setup asset not stored", r#"ControlError missing or corrupted asset 2222222222222222222222222222222222222222222222222222222222222222
unchanged"#),
    ("a startup asset not stored", r#"ControlError missing or corrupted asset 2222222222222222222222222222222222222222222222222222222222222222
unchanged"#),
    ("a fleet seed", r#"ControlError volumes.v.seed: a fleet seed is registered as a dataset version by the control plane when the fleet is created; a node runs only the resolved {dataset, digest}
unchanged"#),
    ("a dataset seed without its digest", r#"ControlError volumes.v.seed: a dataset seed must name its version's digest (the control plane resolves name@ref when the fleet is created)
unchanged"#),
    ("a dataset seed with its digest", r#"{"seq":1,"name":"f","uid":"UID","generation":1,"spec":{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}],"volumes":{"v":{"archive":true,"mount":"/v","readOnly":false,"scope":"fleet","seed":{"dataset":"d@latest","digest":"3333333333333333333333333333333333333333333333333333333333333333"}}}}},"active_seconds":0.0,"error":null,"created":NOW,"workspace":"projects/f","phase":"stopped","backend":null,"project_path":"DIR/projects/f","observed_generation":0,"accounted_at":null,"prepared":0,"updated":NOW,"control":{"version":1,"mode":"managed","epoch":1,"sequence":1,"requested":"stopped","effective":"stopped","constraints":[],"enforced_sequence":1,"stop_reason":"requested","stopped_at":NOW},"lifetime_mode":"finite","remaining_seconds":3600.0}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}],"volumes":{"v":{"archive":true,"mount":"/v","readOnly":false,"scope":"fleet","seed":{"dataset":"d@latest","digest":"3333333333333333333333333333333333333333333333333333333333333333"}}}}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":1,"epoch":1}
identity f agents a0 0
identity f vms w0 0"#),
    ("funding a finite fleet", r#"ControlError initial funding requires a new manual fleet and positive seconds
unchanged"#),
    ("funding zero seconds", r#"ControlError initial funding requires a new manual fleet and positive seconds
unchanged"#),
    ("funding a float", r#"ControlError initial funding requires a new manual fleet and positive seconds
unchanged"#),
    ("funding true", r#"ControlError initial funding requires a new manual fleet and positive seconds
unchanged"#),
    ("funding text", r#"ControlError initial funding requires a new manual fleet and positive seconds
unchanged"#),
    ("placement zero", r#"ControlError placement requires a new fleet and a positive integer epoch
unchanged"#),
    ("placement a float", r#"ControlError placement requires a new fleet and a positive integer epoch
unchanged"#),
    ("placement text", r#"ControlError placement requires a new fleet and a positive integer epoch
unchanged"#),
    ("placement true", r#"ControlError placement requires a new fleet and a positive integer epoch
unchanged"#),
    ("a document without a name", r#"ControlError metadata: missing field `name`
unchanged"#),
    ("no document", r#"MissingKey 'manifest'
unchanged"#),
];
#[test]
fn every_path_answers_and_stores_as_pinned() {
    let got = scenarios();
    assert_eq!(got.len(), PINS.len());
    for ((label, got), (pinned_label, pinned)) in got.iter().zip(PINS) {
        assert_eq!(label, pinned_label);
        assert_eq!(got, pinned, "{label}");
    }
}

/// The `placement` verbs a control plane sends, in turn, to the running fleet `f` placed here at epoch 3
/// (or never placed), and the malformed ones.
fn placement_scenarios() -> Vec<(&'static str, String)> {
    let placed = json!({"manifest": with(|m| m["spec"]["state"] = json!("running")), "placement": 3});
    let after = |setup: Value, verbs: Vec<Value>| {
        outcome(CAPS, Value::Null, &[setup], "", move |c| verbs.iter().map(|v| answer(controller::request(v).and_then(|r| c.cmd_placement(r)))).collect::<Vec<_>>().join("\n"))
    };
    let one = |payload: Value| after(placed.clone(), vec![payload]);
    let verb = |epoch: Value, action: &str| json!({"name": "f", "placement": epoch, "action": action});
    vec![
        ("confirm", one(verb(json!(3), "confirm"))),
        ("confirm an older epoch", one(verb(json!(2), "confirm"))),
        ("confirm a newer epoch", one(verb(json!(4), "confirm"))),
        ("adopt a newer epoch", one(verb(json!(4), "adopt"))),
        ("adopt the same epoch", one(verb(json!(3), "adopt"))),
        ("adopt an older epoch", one(verb(json!(2), "adopt"))),
        ("adopt an epoch past 64 bits", one(verb(json!(99999999999999999999999u128), "adopt"))),
        ("release", one(verb(json!(3), "release"))),
        ("release, then confirm", after(placed.clone(), vec![verb(json!(3), "release"), verb(json!(3), "confirm")])),
        ("confirm, then adopt", after(placed.clone(), vec![verb(json!(3), "confirm"), verb(json!(4), "adopt")])),
        ("confirm, then release", after(placed.clone(), vec![verb(json!(3), "confirm"), verb(json!(3), "release")])),
        ("adopt, then confirm the older", after(placed.clone(), vec![verb(json!(4), "adopt"), verb(json!(3), "confirm")])),
        ("a fleet never placed", after(json!({"manifest": with(|m| m["spec"]["state"] = json!("running"))}), vec![verb(json!(1), "confirm")])),
        ("epoch zero", one(verb(json!(0), "confirm"))),
        ("epoch negative", one(verb(json!(-3), "confirm"))),
        ("epoch a float", one(verb(json!(3.0), "confirm"))),
        ("epoch text", one(verb(json!("3"), "confirm"))),
        ("epoch true", one(verb(json!(true), "confirm"))),
        ("epoch null", one(verb(Value::Null, "confirm"))),
        ("epoch missing", one(json!({"name": "f", "action": "confirm"}))),
        ("action missing", one(json!({"name": "f", "placement": 3}))),
        ("action capitalised", one(verb(json!(3), "Confirm"))),
        ("action a number", one(json!({"name": "f", "placement": 3, "action": 1}))),
        ("action and epoch both wrong, action first", one(json!({"name": "f", "action": "x", "placement": 0}))),
        ("name missing, epoch wrong", one(json!({"placement": 0, "action": "confirm"}))),
        ("name a number, epoch wrong", one(json!({"placement": 0, "name": 3}))),
        ("an unknown fleet, epoch wrong", one(json!({"name": "g", "placement": 0}))),
        // A fleet submitted stopped is already stopped when its placement is released.
        ("a fleet placed stopped: release, then confirm", after(json!({"manifest": manifest(), "placement": 3}), vec![verb(json!(3), "release"), verb(json!(3), "confirm")])),
    ]
}

#[test]
fn placement_answers_and_stores_as_pinned() {
    let got = placement_scenarios();
    assert_eq!(got.len(), PLACEMENT_PINS.len());
    for ((label, got), (pinned_label, pinned)) in got.iter().zip(PLACEMENT_PINS) {
        assert_eq!(label, pinned_label);
        assert_eq!(got, pinned, "{label}");
    }
}

/// Recorded on the code before the placement verb was typed.
const PLACEMENT_PINS: &[(&str, &str)] = &[
    ("confirm", r#"{"epoch":3,"confirmed":true}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":3,"requested":"running","sequence":3} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
intent fleet:UID [{"t":"constraint_cleared","key":"placement"}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"running","flips":3,"epoch_seq":3,"seq":3,"epoch":3}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("confirm an older epoch", r#"Conflict stale placement: this node holds epoch 3, not 2
unchanged"#),
    ("confirm a newer epoch", r#"Conflict stale placement: this node holds epoch 3, not 4
unchanged"#),
    ("adopt a newer epoch", r#"{"epoch":4,"confirmed":false}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"placement":{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":NOW,"request_id":null}},"effective":"stopped","flips":2,"epoch_seq":2,"seq":2,"epoch":2}
identity f agents a0 0
identity f vms w0 0
setting placement:f 4
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("adopt the same epoch", r#"{"epoch":3,"confirmed":false}
unchanged"#),
    ("adopt an older epoch", r#"Conflict stale placement: this node holds epoch 3, not 2
unchanged"#),
    ("adopt an epoch past 64 bits", r#"{"epoch":99999999999999999999999,"confirmed":false}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"placement":{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":NOW,"request_id":null}},"effective":"stopped","flips":2,"epoch_seq":2,"seq":2,"epoch":2}
identity f agents a0 0
identity f vms w0 0
setting placement:f 99999999999999999999999
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("release", r#"{"epoch":3,"confirmed":false}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"stopped","sequence":3} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
intent fleet:UID [{"t":"stop","reason":"placement_failed"}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"placement_failed","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"placement":{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":NOW,"request_id":null}},"effective":"stopped","flips":2,"epoch_seq":2,"seq":3,"epoch":2}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("release, then confirm", r#"{"epoch":3,"confirmed":false}
Conflict this placement was released
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"stopped","sequence":3} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
intent fleet:UID [{"t":"stop","reason":"placement_failed"}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"placement_failed","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"placement":{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":NOW,"request_id":null}},"effective":"stopped","flips":2,"epoch_seq":2,"seq":3,"epoch":2}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("confirm, then adopt", r#"{"epoch":3,"confirmed":true}
Conflict stale placement: this node holds epoch 3, not 4
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":3,"requested":"running","sequence":3} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
intent fleet:UID [{"t":"constraint_cleared","key":"placement"}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"running","flips":3,"epoch_seq":3,"seq":3,"epoch":3}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("confirm, then release", r#"{"epoch":3,"confirmed":true}
Conflict a confirmed placement is not released; stop the fleet
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":3,"requested":"running","sequence":3} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
intent fleet:UID [{"t":"constraint_cleared","key":"placement"}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"running","flips":3,"epoch_seq":3,"seq":3,"epoch":3}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("adopt, then confirm the older", r#"{"epoch":4,"confirmed":false}
Conflict stale placement: this node holds epoch 4, not 3
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"running","epoch":1,"requested":"running","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":2,"requested":"running","sequence":2} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"running","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
head fleet:UID {"name":"f","generation":1,"requested":"running","stop_reason":null,"stopped_at":null,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{"placement":{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":NOW,"request_id":null}},"effective":"stopped","flips":2,"epoch_seq":2,"seq":2,"epoch":2}
identity f agents a0 0
identity f vms w0 0
setting placement:f 4
enqueued "f" {"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}} {"seeds of":null}"#),
    ("a fleet never placed", r#"Conflict this fleet was not placed by a control plane
unchanged"#),
    ("epoch zero", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("epoch negative", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("epoch a float", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("epoch text", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("epoch true", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("epoch null", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("epoch missing", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("action missing", r#"ControlError placement action must be confirm, adopt or release
unchanged"#),
    ("action capitalised", r#"ControlError placement action must be confirm, adopt or release
unchanged"#),
    ("action a number", r#"ControlError placement action must be confirm, adopt or release
unchanged"#),
    ("action and epoch both wrong, action first", r#"ControlError placement must be a positive integer epoch
unchanged"#),
    ("name missing, epoch wrong", r#"ControlError a fleet name is text
unchanged"#),
    ("name a number, epoch wrong", r#"ControlError a fleet name is text
unchanged"#),
    ("an unknown fleet, epoch wrong", r#"ControlError unknown fleet g
unchanged"#),
    // Found, not decided: a fleet submitted stopped is already stopped, so its release records
    // no placement_failed stop and the release is not remembered: the confirm that follows
    // lifts the placement hold (the fleet stays stopped).
    ("a fleet placed stopped: release, then confirm", r#"{"epoch":3,"confirmed":false}
{"epoch":3,"confirmed":true}
revision f 1 {"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"labels":{},"name":"f"},"spec":{"agents":[{"id":"a0","vm":"w0"}],"command":"test","images":{"worker":{"image":"img-sha256-0000000000000000000000000000000000000000000000000000000000000000"}},"lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"stopped","vms":[{"id":"w0","image":"worker","memoryMiB":512,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}]}} NOW
fleet f UID 1 [] NOW NOW projects/f 0
event f spec.changed {"generation":1} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":1} NOW
event f control.changed {"constraints":[{"cause":"placement_unconfirmed","clear_authority":"control-plane","created_at":NOW,"key":"placement","latched":false,"owner":"control-plane","request_id":null,"scope":"fleet","version":1}],"effective":"stopped","epoch":1,"requested":"stopped","sequence":2} NOW
event f control.changed {"constraints":[],"effective":"stopped","epoch":1,"requested":"stopped","sequence":3} NOW
intent fleet:UID [{"t":"create","name":"f","generation":1,"requested":"stopped","lifetime_s":3600.0}]
intent fleet:UID [{"t":"constraint_set","key":"placement","owner":"control-plane","cause":"placement_unconfirmed","scope":"fleet","latched":false,"reason":null,"created_at":null,"request_id":null}]
intent fleet:UID [{"t":"constraint_cleared","key":"placement"}]
head fleet:UID {"name":"f","generation":1,"requested":"stopped","stop_reason":"requested","stopped_at":NOW,"lifetime_s":3600.0,"ceiling_s":null,"constraints":{},"effective":"stopped","flips":0,"epoch_seq":0,"seq":3,"epoch":1}
identity f agents a0 0
identity f vms w0 0
setting placement:f 3"#),
];
