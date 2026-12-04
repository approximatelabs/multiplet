use nodecore::storage::Store;
use controller::orchestration::{operations, reservations};
use resources::placement::Placement;
use serde_json::json;

#[test]
fn operation_retries_keep_their_id_across_json_encoding_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path(), controller::orchestration::intents::SCHEMA).unwrap();
    store.connect(|db| {
        db.connection().execute(
            "INSERT INTO operations(id,request_key,fingerprint,fleet,kind,payload,status,created,updated)
             VALUES('issued','retry','old-encoding','demo','message',?,'done',1,1)",
            [r#"{"body":"caf\u00e9"}"#],
        ).unwrap();
        let enqueue = |name: &str, payload: &serde_json::Value| {
            operations::enqueue(&store, db, 2.0, name, "message", payload, Some("retry"), Some("{}".into()), None)
        };
        assert_eq!(enqueue("demo", &json!({"body": "café"})).unwrap(), ("issued".into(), false));
        for (name, body) in [("demo", "different"), ("another", "café")] {
            assert_eq!(enqueue(name, &json!({"body": body})).unwrap_err().kind, kernel::Kind::Conflict);
        }
        Ok(())
    }).unwrap();
}

#[test]
fn placed_fleets_hold_at_least_their_observed_and_in_flight_reservations() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path(), controller::orchestration::intents::SCHEMA).unwrap();
    let spec = |memory| json!({"spec":{"vms":[{"id":"vm-0","vcpu":1,"memoryMiB":memory}],"agents":[]}});
    store.connect(|db| {
        db.connection().execute(
            "INSERT INTO revisions(fleet,generation,spec,at) VALUES('demo',1,?,1)",
            [spec(512).to_string()],
        ).unwrap();
        db.connection().execute(
            "INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated,context)
             VALUES('resize','resize','demo','reconcile','{}','pending',1,1,?)",
            [json!({"spec":spec(1024)}).to_string()],
        ).unwrap();
        Ok(())
    }).unwrap();
    let document = spec(256);
    let fleet = reservations::Fleet {
        name: "demo",
        phase: nodecore::phases::Phase::Running,
        workspace: std::path::Path::new("projects/demo"),
        observed_generation: 1,
        spec: &document["spec"],
    };
    let reservations = reservations::Reservations { store: &store, config: &json!({}) };
    let capacity = reservations::validate(&json!({
        "cpu":8,"memoryMiB":4096,"vms":8,
        "nodes":[{"id":0,"cpu":4,"memoryMiB":2048,"vms":4},{"id":1,"cpu":4,"memoryMiB":2048,"vms":4}],
    })).unwrap();
    let fleets = [fleet];
    let held = reservations.occupied(&fleets).unwrap().memory_mib;
    let overhead = multiplet_config::get().resources.vm_overhead_mib as f64;
    assert_eq!(held, 1024.0 + overhead);
    let work = dir.path().join("projects/demo");
    let plan = serde_json::from_value(json!({"memoryByNode":{"1":512},"cpuByNode":{"1":1},"vms":[{"id":"vm-0","cpuNode":1}],"harnessMemoryMiB":0})).unwrap();
    kernel::fleet_record::update::<Placement, _>(&work, |held| Ok(held.plan = Some(plan))).unwrap();
    let headroom = reservations.headroom(&fleets, &capacity).unwrap();
    assert_eq!(headroom[0].memory_mib, 2048.0 - (held - 512.0) / 2.0);
    assert_eq!(headroom[1].memory_mib, headroom[0].memory_mib - 512.0);

    // Stopping, it holds its placement until released; released, it holds nothing anywhere.
    let stopping = [reservations::Fleet { phase: nodecore::phases::Phase::Stopping, ..fleets[0] }];
    assert_eq!(reservations.occupied(&stopping).unwrap().memory_mib, held);
    kernel::fleet_record::update::<Placement, _>(&work, |held| Ok(held.plan = None)).unwrap();
    assert_eq!(reservations.occupied(&stopping).unwrap().memory_mib, 0.0);
    let headroom = reservations.headroom(&stopping, &capacity).unwrap();
    assert_eq!((headroom[0].memory_mib, headroom[1].memory_mib), (2048.0, 2048.0));
}
