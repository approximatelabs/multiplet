//! What one observation of a running fleet writes, pinned byte for byte: its events,
//! the recover operation it queues (a fleet running across a release swap reads it), the
//! health file and the meter's sample records.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use ::controller::effects::*;
use ::controller::Controller;
use hostbase::hostops::{Operation, OperationResult};
use nodecore::storage::Database;
use serde_json::{json, Value};
use std::path::Path;

/// A host that answers every observation with `observation`.
struct Observed(Value);
impl ColdStore for Observed {
    fn storage(&self, a: StorageAction, w: &Path, k: &str) -> kernel::Result<StorageAnswer> {
        quiet::Quiet.storage(a, w, k)
    }
}
impl Backend for Observed {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(vec!["observe".into()])
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        unreachable!("no fleet is admitted here")
    }
    fn observe(&self, request: &hostbase::hostops::Observe) -> controller::Result<Value> {
        assert_eq!((request.fleet_uid.as_str(), request.memory_after_seq), ("u-f", 0));
        Ok(self.0.clone())
    }
}
impl OperationDriver for Observed {
    fn call(&self, _: &Operation) -> Result<OperationResult, DriverError> {
        unreachable!("no operation runs here")
    }
}
impl FleetBuilds<Database> for Observed {
    fn digests(&self) -> controller::Result<Value> {
        unreachable!()
    }
    fn seeds_of(&self, _: &Value) -> controller::Result<Seeds> {
        unreachable!()
    }
    fn enqueue_fleet(&self, _: &Database, _: &str, _: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        unreachable!()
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

/// Observe the running fleet `f` (agents `ag` and `bo` on VM `a`) once, answered with
/// `observation`.
fn observing(dir: &Path, observation: Value) -> Controller<Observed> {
    let store = store::node(dir);
    store
        .connect(|db| {
            let spec = json!({"spec": {"vms": [{"id": "a"}], "agents": [{"id": "ag", "vm": "a"}, {"id": "bo", "vm": "a"}]}});
            quiet::fleet(db.connection(), dir, "f", "running", "live", &spec);
            db.connection().execute("UPDATE fleets SET prepared=1, observed_generation=1", []).unwrap();
            db.connection().execute("INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',1,?1,0)", [spec.to_string()]).unwrap();
            Ok(())
        })
        .unwrap();
    Controller::new(store, Observed(observation))
}

fn observe(dir: &Path, observation: Value) -> Controller<Observed> {
    let c = observing(dir, observation);
    c.observe(&c.fleet("f").unwrap(), 1000.0).unwrap();
    c
}

fn events(c: &Controller<Observed>) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare("SELECT kind||' '||body FROM events ORDER BY seq").unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

fn operations(c: &Controller<Observed>) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db.connection().prepare("SELECT kind||' '||payload FROM operations ORDER BY created,rowid").unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

#[test]
fn a_healthy_observation_records_its_tunnel_report_memory_events_and_health() {
    let dir = tempfile::tempdir().unwrap();
    let c = observe(
        dir.path(),
        json!({
            "at": 1000.0, "healthy": true,
            "vms": [{"id": "a", "process_alive": true, "ready": true, "cpu_seconds": 12.5, "memory_bytes": 1048576}],
            "wireguard": {"replaced": ["a"], "reason": "tunnel died"},
            "memory_ledger": [{"seq": 1, "kind": "vm.out_of_memory", "vm": "a"}, {"seq": 2, "kind": "vm.balloon_inflated", "vm": "a"}, "damaged"],
        }),
    );
    assert_eq!(events(&c), [
        r#"network.wireguard {"reason":"tunnel died","replaced":["a"]}"#,
        r#"vm.out_of_memory {"seq":1,"vm":"a"}"#,
        r#"incident.memory_reclaim {"event":"vm.out_of_memory","seq":1,"severity":"error","vm":"a"}"#,
        r#"vm.balloon_inflated {"seq":2,"vm":"a"}"#,
    ]);
    assert!(operations(&c).is_empty());
    assert_eq!(std::fs::read_to_string(dir.path().join("projects/f/health.json")).unwrap(), r#"{"at":1000.0,"healthy":true,"vms":[{"id":"a","process_alive":true,"ready":true,"cpu_seconds":12.5,"memory_bytes":1048576,"cpu_quota_utilization_pct":null}],"wireguard":{"replaced":["a"],"reason":"tunnel died"},"memory_ledger":[{"seq":1,"kind":"vm.out_of_memory","vm":"a"},{"seq":2,"kind":"vm.balloon_inflated","vm":"a"},"damaged"]}
"#);
}

#[test]
fn a_runtime_failure_is_an_incident_and_a_recover_operation_with_the_whole_observation() {
    let dir = tempfile::tempdir().unwrap();
    let c = observe(
        dir.path(),
        json!({
            "at": 1000.0, "healthy": false,
            "vms": [{"id": "a", "process_alive": true, "ready": true}],
            "issues": [{"kind": "harness-exited", "detail": "exit 1"}, {"kind": "agent-stopped", "agent": "bo"}, {"kind": "agent-crashed", "agent": "ag"}],
            "failed_agents": ["ag", "bo", "zz"],
            "extra": {"kept": [1, 2]},
        }),
    );
    assert_eq!(events(&c), [r#"incident.runtime_failure {"at":1000.0,"extra_count":1,"failed_agents":["ag","bo"],"healthy":false,"issues":[{"detail":"exit 1","kind":"harness-exited"},{"agent":"ag","kind":"agent-crashed"}],"severity":"critical","vms_count":1}"#]);
    assert_eq!(
        operations(&c),
        [r#"recover {"observation":{"at":1000.0,"extra":{"kept":[1,2]},"failed_agents":["ag","bo"],"healthy":false,"issues":[{"detail":"exit 1","kind":"harness-exited"},{"agent":"bo","kind":"agent-stopped"},{"agent":"ag","kind":"agent-crashed"}],"vms":[{"id":"a","process_alive":true,"ready":true}]}}"#]
    );
}

#[test]
fn a_revoked_or_agent_stopped_only_observation_queues_nothing() {
    for observation in [
        json!({"healthy": false, "revoked": true, "issues": [{"kind": "harness-exited"}]}),
        json!({"healthy": false, "issues": [{"kind": "agent-stopped", "agent": "bo"}], "failed_agents": ["bo"]}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let c = observe(dir.path(), observation);
        assert!(operations(&c).is_empty());
        assert_eq!(events(&c), Vec::<String>::new());
    }
}

#[test]
fn a_bad_memory_ledger_is_reported_after_the_tunnel_event() {
    for (ledger, diagnostic) in [
        (json!(17), "invalid type: integer `17`, expected a sequence at line 1 column 2"),
        (json!("bad"), "invalid type: string \"bad\", expected a sequence at line 1 column 5"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let c = observing(dir.path(), json!({"healthy":true, "wireguard":{"replaced":["a"]}, "memory_ledger":ledger}));
        let error = c.observe(&c.fleet("f").unwrap(), 1000.0).unwrap_err();
        assert_eq!(error.class, "InvalidValue");
        assert_eq!(error.text, diagnostic);
        assert!(events(&c).contains(&r#"network.wireguard {"replaced":["a"]}"#.to_owned()));
    }
    let error = controller::observe::LedgerEntry::decode_batch(&Value::Null).err().unwrap();
    assert_eq!(error.message, "invalid type: null, expected a sequence at line 1 column 4");
}
