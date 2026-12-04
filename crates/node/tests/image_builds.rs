use driver::doc::DocExt as _;
use controller::{
    store,
    Value,
};
use node::env::NodeEnv;
use nodecore::host_socket::serve_connection;
use std::{cell::RefCell, os::unix::net::UnixListener, thread};

#[test]
fn placement_rejections_get_fresh_operations_without_spending_build_retries() {
    let root = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(root.path().join("control.sock")).unwrap();
    let platform = root.path().join("platform.json");
    driver::system::atomic_json(&platform, &serde_json::json!({"hostRoot" : root.path()})).unwrap();
    let state = root.path().join("state");
    let store = nodecore::storage::Store::new(&state, controller::orchestration::intents::SCHEMA).unwrap();
    store.set("backend", &serde_json::json!({"kind" : "command", "platform" : platform.as_path(), "timeout" : 5i64})).unwrap();
    let mut env = NodeEnv::open(&state).unwrap();
    let tag = format!("img-sha256-{}", "ab".repeat(32));
    let workspace = controller::orchestration::builds::workspace(&tag);
    store::connect(&env.store, |db| {
        Ok(::store::testing::write(db.connection(),
            "INSERT INTO builds(tag,image,base,config,phase,workspace,created,updated) \
                    VALUES (?,'image','golden','{}','queued',?,10,10)",
            [tag.as_str(), workspace.as_str()],
        )?)
    })
    .unwrap();

    let work = state.join(workspace);
    let host_work = work.clone();
    let host = thread::spawn(move || {
        let dispatched = RefCell::new(Value::Null);
        for (index, stream) in listener.incoming().take(5).enumerate() {
            serve_connection(stream.unwrap(), &state, |_| unreachable!(), |request| {
                if index == 0 {
                    assert_eq!(request.item("operation")?.as_str(), Some("capabilities"));
                    return Ok(serde_json::json!({"capabilities" : Value::list(), "execution_authority" : serde_json::json!({"version" : 1i64})}));
                }
                assert_eq!(request.item("operation")?.as_str(), Some("build"));
                let operation = request.item("operation_id")?;
                match index {
                    1 => {
                        *dispatched.borrow_mut() = operation.clone();
                        Ok(serde_json::json!({"status" : "pending", "operation_id" : operation}))
                    }
                    2 => {
                        assert_eq!(operation, &*dispatched.borrow());
                        let retired = operation.as_str().map(str::to_owned);
                        kernel::fleet_record::update::<nodecore::buildqueue::Build, _>(&host_work, |build| Ok(build.retired = retired))?;
                        Ok(serde_json::json!({"code" : "capacity", "error" : "placement does not fit", "operation_id" : operation}))
                    }
                    3 => {
                        assert_ne!(operation, &*dispatched.borrow());
                        *dispatched.borrow_mut() = operation.clone();
                        Ok(serde_json::json!({"code" : "capacity", "error" : "placement does not fit: memoryMiB requires 32832, available 25696", "operation_id" : operation}))
                    }
                    _ => {
                        assert_ne!(operation, &*dispatched.borrow());
                        Ok(serde_json::json!({"code" : "provider_failure", "operation_id" : operation,
                            "error" : "setup.sh for image image failed; last output:\nintentional failure"}))
                    }
                }
            }).unwrap();
        }
    });

    env.fixed_clock = Some(10.0);
    let row = |env: &NodeEnv| {
        store::connect(&env.store, |db| Ok(::store::testing::rows(db.connection(), "SELECT phase,error,attempts FROM builds", [], |r| {
            Ok(serde_json::json!({"phase": r.get::<_, String>(0)?, "error": r.get::<_, Option<String>>(1)?, "attempts": r.get::<_, i64>(2)?}))
        })?))
        .unwrap()
        .remove(0)
    };
    let phase = |row: &Value| row.item("phase").unwrap().str();
    env.builds_tick(10.0).unwrap();
    assert_eq!(phase(&row(&env)), "building");
    env.builds_tick(10.0).unwrap();
    let failed = row(&env);
    assert_eq!(phase(&failed), "failed");
    assert!(failed
        .item("error")
        .unwrap()
        .str()
        .contains("placement does not fit"));
    let due = 10 + multiplet_config::get().images.build_redrive_backoff_s as i64;
    env.builds_tick((due - 1) as f64).unwrap();
    assert_eq!(phase(&row(&env)), "failed");
    env.fixed_clock = Some(due as f64);
    env.builds_tick(due as f64).unwrap();
    let refused = row(&env);
    assert_eq!(phase(&refused), "failed");
    assert_eq!(refused.item("attempts").unwrap(), &serde_json::Value::from(0));
    let due = due + multiplet_config::get().images.build_redrive_backoff_s as i64;
    env.builds_tick((due - 1) as f64).unwrap();
    assert_eq!(row(&env), refused);
    env.fixed_clock = Some(due as f64);
    env.builds_tick(due as f64).unwrap();
    let failed = row(&env);
    assert_eq!(phase(&failed), "failed");
    assert_eq!(failed.item("attempts").unwrap(), &serde_json::Value::from(0));
    assert!(!env
        .buildqueue_redrive_at(failed.item("error").unwrap().as_str(), 0, due as f64)
        .is_some());
    assert!(std::fs::read_to_string(work.join("failures.log"))
        .unwrap()
        .contains("intentional failure"));
    host.join().unwrap();
}
