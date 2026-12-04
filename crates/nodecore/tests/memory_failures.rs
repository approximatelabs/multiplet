use nodecore::memory_failures::{self as mem, FleetAgent, Incarnation, Kill, Ledger, MemoryEvents, Vm};
use serde_json::{json, Value};
use std::{path::Path, path::PathBuf};

struct Kept;
impl Ledger for Kept {
    fn ledger_append(&self, _: &Path, _: Value) -> kernel::Result<()> {
        Ok(())
    }
}
fn read<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

#[test]
fn test_oom_detection_distinguishes_vm_pool_host_and_none() {
    let start: Incarnation = read(json!({"at":100.0,"cgroup":"cg","memory_events_at_start":{"oom":0,"oom_kill":0}}));
    let events = |v| read::<MemoryEvents>(v);
    let kill = |limit: &str, group: Option<&str>| Some(Kill { oom_kills: 1, limit: limit.into(), group: group.map(String::from) });
    assert_eq!(mem::detect(&start, &events(json!({"oom":1,"oom_kill":1})), false, &[]), kill("vm", Some("cg")));
    let pool = |moved| [("pool", PathBuf::from("p"), Some(moved))];
    assert_eq!(mem::detect(&start, &events(json!({"oom_kill":1})), false, &pool(true)), kill("pool", Some("p")));
    assert_eq!(mem::detect(&start, &events(json!({"oom_kill":1})), false, &pool(false)), kill("host", None));
    assert_eq!(mem::detect(&start, &events(json!({"oom_kill":1})), false, &[]), kill("above", None));
    assert_eq!(mem::detect(&start, &events(json!({"oom_kill":1})), true, &[]), None);
    assert_eq!(mem::detect(&start, &events(json!({"oom_kill":0})), false, &[]), None);
}

#[test]
fn test_oom_record_is_idempotent_and_caps_history() {
    let dir = tempfile::tempdir().unwrap();
    let vm: Vm = read(json!({"id":"v","memoryMiB":256}));
    let boot = |at: f64| read::<Incarnation>(json!({"at":at,"cgroup":"cg","memory_events_at_start":{"oom":0,"oom_kill":0}}));
    let hit = Kill { oom_kills: 1, limit: "above".into(), group: None };
    let agents = ["a".to_string()];

    let first = mem::record(&Kept, dir.path(), "u1", &vm, &boot(100.), &hit, &agents, 150.).unwrap().unwrap();
    assert_eq!((first.kind, first.limit_mib), ("vm.out_of_memory", Some(256)));
    // Recording the same incarnation a second time is a no-op.
    assert!(mem::record(&Kept, dir.path(), "u1", &vm, &boot(100.), &hit, &agents, 151.).unwrap().is_none());
    for at in 0..30 {
        mem::record(&Kept, dir.path(), "u1", &vm, &boot(200. + at as f64), &hit, &agents, 300.).unwrap().unwrap();
    }
    let state = &mem::records(dir.path())["v"];
    assert_eq!((state.count, state.history.len()), (31, mem::HISTORY));

    // Overlay keeps an already-stopped agent's state while attaching OOM evidence.
    let fleet: Vec<FleetAgent> = read(json!([{"id":"a","vm":"v"}]));
    let mut observed = json!({"agents":[{"id":"a","state":"stopped","last_activity_ms":40000}]});
    mem::overlay(&mut observed, &fleet, dir.path());
    assert_eq!(observed["agents"][0]["state"], "stopped");
    assert_eq!(observed["agents"][0]["vm_out_of_memory"]["count"], 31);
    // One that stopped after the VM's last boot failed with it.
    let mut observed = json!({"agents":[{"id":"a","state":"stopped","last_activity_ms":250000}]});
    mem::overlay(&mut observed, &fleet, dir.path());
    assert_eq!(observed["agents"][0]["state"], "failed");
    assert_eq!(observed["agents"][0]["failure"]["reason"], mem::REASON);
    assert_eq!(mem::summary(dir.path(), &fleet).unwrap().agents, ["a"]);
}
