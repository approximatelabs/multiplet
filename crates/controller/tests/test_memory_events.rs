//! Controller ledger transactions tested against the node's actual SQLite schema.
#[path = "support/store.rs"]
mod store;
use driver::doc::DocExt as _;
use ::controller::{observe::LedgerEntry, Controller, Value};

struct Ledger {
    dir: tempfile::TempDir,
}

impl Ledger {
    fn controller() -> Controller<Self> {
        let dir = tempfile::tempdir().unwrap();
        Controller::new(store::node(dir.path()), Ledger { dir })
    }
    /// A connection of its own to the node's control database (autocommit).
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("control.sqlite")).unwrap()
    }
    fn bodies(&self, sql: &str) -> Vec<Value> {
        self.events(sql).into_iter().map(|(_, body)| body).collect()
    }
    /// The `kind` (if selected) and decoded `body` of each event row `sql` selects.
    fn events(&self, sql: &str) -> Vec<(String, Value)> {
        let db = self.sql();
        let mut stmt = db.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>("kind").unwrap_or_default(), r.get::<_, String>("body")?))).unwrap();
        rows.map(|r| { let (kind, body) = r.unwrap(); (kind, driver::doc::loads(&body).unwrap()) }).collect()
    }
}

#[test]
fn inference_checks_default_before_an_agent_override() {
    let c = Ledger::controller();
    let fleet = serde_json::from_value(serde_json::json!({
        "name": "tiny", "uid": "tiny-uid", "phase": "stopped", "generation": 1,
        "spec": {"spec": {"model": {"profile": "default"},
            "agents": [{"id": "one", "model": "override"}]}}
    })).unwrap();
    let set = |key: &str, value: serde_json::Value| c.connect(|db| Ok(::store::settings::set(db, key, &value)?)).unwrap();
    set("inference_admission", serde_json::json!({
        "default": {"max_age_s": 10, "max_queue_p95_s": 1},
        "override": {"max_age_s": 10, "max_queue_p95_s": 1}
    }));
    assert_eq!(c.start_dependency_reason(&fleet, 1000.).unwrap().as_deref(),
        Some("waiting for fresh inference headroom for model default"));
    for profile in ["default", "override"] {
        set(&format!("inference_sample:{profile}"), serde_json::json!({"at": 990.0, "queue_p95_s": 1.0}));
    }
    assert_eq!(c.start_dependency_reason(&fleet, 1000.).unwrap(), None);
    assert!(c.start_dependency_reason(&fleet, 1000.1).unwrap().is_some());
}
#[test]
fn test_failed_preemption_is_an_operator_incident() {
    let c = Ledger::controller();
    c.record_memory_events(
        "tiny", "tiny-uid",
        &LedgerEntry::decode_batch(&serde_json::from_str(r#"[{"seq":1,"kind":"vm.preempt_failed","vm":"vm-0000"}]"#).unwrap()).unwrap(),
    )
    .unwrap();
    let incidents = c
        .effects
        .bodies("SELECT body FROM events WHERE kind='incident.memory_reclaim'");
    let values: Vec<_> = incidents
        .iter()
        .map(|i| {
            (
                i.item("event").unwrap().str(),
                i.item("severity").unwrap().str(),
                i.item("vm").unwrap().str(),
            )
        })
        .collect();
    assert_eq!(
        values,
        [(
            "vm.preempt_failed".to_string(),
            "error".to_string(),
            "vm-0000".to_string()
        )]
    );
}
#[test]
fn incident_diagnostics_keep_legacy_values_without_duplicate_keys() {
    let c = Ledger::controller();
    let ledger = LedgerEntry::decode_batch(&serde_json::from_str(r#"[{"seq":1,"kind":"agent.stopped","lost":true,"severity":"warning","event":"agent.stopped","fleet":"tiny","evidence":{"count":2,"trace":null}}]"#).unwrap()).unwrap();
    c.record_memory_events("tiny", "tiny-uid", &ledger).unwrap();
    let count = c.effects.sql().query_row(
        "SELECT count(*) FROM events, json_each(body) WHERE kind='incident.agent_lost' AND key IN ('severity','event','fleet')",
        [], |row| row.get::<_, i64>(0),
    ).unwrap();
    assert_eq!(count, 3);
    let losses = serde_json::to_value(c.connect(|db| ::controller::observe::losses(db, None, 10)).unwrap()).unwrap();
    assert_eq!(losses["items"][0]["evidence"], serde_json::json!({"count":2,"trace":null}));
}

#[test]
fn test_each_lost_agent_is_one_incident_and_listed_with_its_cause() {
    let c = Ledger::controller();
    let ledger=LedgerEntry::decode_batch(&serde_json::from_str(r#"[
    {"seq":1,"kind":"agent.stopped","agent":"agent-0000","reason":"prompt_over_limit","cause":"context_over_limit","tokens":250000,"limit":245760,"lost":true,"error":null,"stopped_at":5.0,"evidence":{"trace":"agents/agent-0000/trace.jsonl"}},
    {"seq":2,"kind":"agent.stopped","agent":"agent-0001","reason":"done","cause":"finished","lost":false},
    {"seq":3,"kind":"agent.stuck","agent":"agent-0001","reason":"stuck","cause":"stuck","lost":true,"error":"No progress for 31 min while model","last_activity_at":7.0}]"#).unwrap()).unwrap();
    c.record_memory_events("tiny", "tiny-uid", &ledger).unwrap();
    c.record_memory_events("tiny", "tiny-uid", &ledger).unwrap();
    let rows = c.effects.events("SELECT kind, body FROM events WHERE kind LIKE 'agent.%' OR kind='incident.agent_lost' ORDER BY seq");
    let mut events = vec![];
    for (kind, body) in &rows {
        events.push(vec![
            Value::from(kind.as_str()),
            body.item("agent").unwrap().clone(),
            body.item("cause").unwrap().clone(),
        ]);
    }
    assert_eq!(Value::from(events),driver::doc::loads(r#"[["agent.stopped","agent-0000","context_over_limit"],["incident.agent_lost","agent-0000","context_over_limit"],["agent.stopped","agent-0001","finished"],["agent.stuck","agent-0001","stuck"],["incident.agent_lost","agent-0001","stuck"]]"#).unwrap());
    let incident = rows[1].1.clone();
    assert_eq!(
        (
            incident.item("severity").unwrap(),
            incident.item("fleet").unwrap()
        ),
        (&"error".into(), &"tiny".into())
    );
    let listed = serde_json::to_value(c.cmd_losses(controller::request(&serde_json::json!({"name": "tiny"})).unwrap()).unwrap()).unwrap();
    assert_eq!(
        listed.item("by_cause").unwrap(),
        &driver::doc::loads(r#"{"context_over_limit":1,"stuck":1}"#).unwrap()
    );
    let items = listed
        .item("items")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|i| {
            ["agent", "cause", "kind", "stopped_at"]
                .map(|k| i.item(k).unwrap().clone())
                .to_vec()
        })
        .collect::<Vec<_>>();
    assert_eq!(driver::Value::Array(items.into_iter().map(driver::Value::Array).collect()),driver::doc::loads(r#"[["agent-0001","stuck","agent.stuck",7.0],["agent-0000","context_over_limit","agent.stopped",5.0]]"#).unwrap());
    assert_eq!(
        serde_json::to_value(c.cmd_losses(controller::request(&serde_json::json!({})).unwrap()).unwrap()).unwrap()
            .item("by_cause")
            .unwrap(),
        listed.item("by_cause").unwrap()
    );
    assert_eq!(
        serde_json::to_value(c.cmd_losses(controller::request(&serde_json::json!({"name": "other"})).unwrap()).unwrap()).unwrap()
            .item("items")
            .unwrap(),
        &driver::Value::Array(vec![])
    );
}

#[test]
fn test_a_slow_boot_is_flagged_and_logged() {
    let c = Ledger::controller();
    let fleet: controller::fleet::Fleet = serde_json::from_value(serde_json::json!({
        "name": "x", "uid": "u", "generation": 1, "phase": "starting", "spec": {}, "created": 1_000_000.0,
    })).unwrap();
    // The stage times are kept in the fleet's row: the fleet has one.
    c.effects.sql().execute("INSERT INTO fleets(name,uid,generation,created,updated) VALUES('x','u',1,1000000,1000000)", []).unwrap();
    c.stage(&fleet, "admitted", Some(1_000_000.0), None).unwrap();
    c.stage(&fleet, "booted", Some(1_000_300.0), None).unwrap();
    let body = &c
        .effects
        .bodies("SELECT body FROM events WHERE kind='fleet.stage' ORDER BY seq DESC LIMIT 1")[0];
    assert_eq!(
        (
            body.item("slow").unwrap(),
            body.item("budget_s").unwrap(),
            body.item("since_previous_s").unwrap()
        ),
        (&true.into(), &120.0.into(), &300.0.into())
    );
    c.stage(&fleet, "admitted", Some(1_000_400.0), None).unwrap();
    c.stage(&fleet, "booted", Some(1_000_410.0), Some(2.5)).unwrap();
    c.stage(&fleet, "booted", Some(1_000_500.0), None).unwrap();
    let boots = c.effects.bodies("SELECT body FROM events WHERE kind='fleet.stage' AND json_extract(body,'$.stage')='booted' ORDER BY seq");
    assert_eq!(boots.len(), 2);
    assert_eq!(boots[1].item("since_previous_s").unwrap(), &serde_json::Value::from(10.0));
    assert_eq!(boots[1].item("reclaim_wait_s").unwrap(), &serde_json::Value::from(2.5));
    // Each transition is also a metric: its time since the previous stage, and the event.
    let metrics = kernel::metrics::render();
    assert!(metrics.contains("multiplet_fleet_stage_seconds_bucket{stage=\"booted\",le=\"300\"}"), "{metrics}");
    assert!(metrics.contains("multiplet_events_total{kind=\"fleet.stage\"}"), "{metrics}");
}

#[test]
fn model_stall_records_are_fleet_events_and_raise_no_incident() {
    let c = Ledger::controller();
    let ledger = LedgerEntry::decode_batch(&serde_json::from_str(r#"[
    {"seq":1,"kind":"model.stalled","severity":"error","waiting":12,"active":9,"queued":3,"retrying":0,"seconds":61.0,"since":100.0,"fleet_uid":"tiny-uid"},
    {"seq":2,"kind":"model.recovered","severity":"info","stalled_s":130.0,"reason":"progress","waiting":12,"fleet_uid":"tiny-uid"}]"#).unwrap()).unwrap();
    c.record_memory_events("tiny", "tiny-uid", &ledger).unwrap();
    c.record_memory_events("tiny", "tiny-uid", &ledger).unwrap();
    let rows = c.effects.events("SELECT kind, body FROM events WHERE kind LIKE 'model.%' OR kind LIKE 'incident.%' ORDER BY seq");
    let kinds: Vec<_> = rows.iter().map(|(kind, _)| kind.clone()).collect();
    assert_eq!(kinds, ["model.stalled", "model.recovered"]);
    let stalled = rows[0].1.clone();
    assert_eq!(stalled.item("waiting").unwrap(), &driver::Value::int(12));
}
