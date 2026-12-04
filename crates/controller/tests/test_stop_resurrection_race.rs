//! Regression tests proving that a concurrent `cmd_stop` cannot be undone by
//! `mutate` (`cmd_priority` / `cmd_extend`) or `replace_failed_agents`.

#[path = "support/store.rs"]
mod store;
#[path = "support/node.rs"]
mod node;
#[path = "support/quiet.rs"]
mod quiet;

use controller::fleet::RunState;
use controller::{Extend, Priority, StopRequest};
use serde_json::json;

fn setup_running_fleet(dir: &std::path::Path) -> controller::Controller<node::Node> {
    let c = node::node(dir);
    let manifest = json!({
        "apiVersion": "fleet/v1alpha1",
        "kind": "Fleet",
        "metadata": {"name": "f"},
        "spec": {
            "command": "test",
            "lifetime": {"seconds": 3600},
            "images": {"worker": {"image": format!("img-sha256-{}", "0".repeat(64))}},
            "vms": [{"id": "w0", "image": "worker", "memoryMiB": 512, "vcpu": 1}],
            "agents": [{"id": "a0", "vm": "w0"}, {"id": "a1", "vm": "w0"}]
        }
    });
    let doc = controller::manifest::normalize(&manifest, true).unwrap();
    c.connect(|db| {
        quiet::fleet(db.connection(), dir, "f", "running", "live", &doc);
        db.connection()
            .execute(
                "INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',1,?1,0)",
                [doc.to_string()],
            )
            .unwrap();
        Ok(())
    })
    .unwrap();
    c
}

fn intent_bodies(c: &controller::Controller<node::Node>, fleet: &str) -> Vec<String> {
    c.connect(|db| {
        let mut stmt = db
            .connection()
            .prepare("SELECT body FROM intents WHERE scope = 'fleet:' || (SELECT uid FROM fleets WHERE name = ?1) ORDER BY seq")
            .unwrap();
        let rows = stmt
            .query_map([fleet], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        Ok(rows)
    })
    .unwrap()
}

#[test]
fn replace_failed_agents_does_not_resurrect_concurrently_stopped_fleet() {
    let dir = tempfile::tempdir().unwrap();
    let c = setup_running_fleet(dir.path());

    let observed = json!({
        "at": 1,
        "agents": [
            {"id": "a0", "state": "failed"},
            {"id": "a1", "state": "running"}
        ]
    });
    let path = dir.path().join("projects/f/agents/observed.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, observed.to_string()).unwrap();

    // Snapshot Fleet while running (same as `observe()` before calling `replace_failed_agents`).
    let stale_fleet = c.fleet("f").unwrap();
    assert_eq!(stale_fleet.requested(), RunState::Running);
    assert_eq!(stale_fleet.generation, 1);

    // Concurrent stop commits Intent::Stopped without incrementing fleets.generation.
    c.cmd_stop(StopRequest { name: Some("f".into()), reason: Some("requested".into()) })
        .unwrap();
    assert_eq!(c.fleet("f").unwrap().requested(), RunState::Stopped);
    assert_eq!(c.fleet("f").unwrap().generation, 1);

    // Stale agent replacement must be a no-op and NEVER emit Intent::Resumed.
    c.replace_failed_agents(&stale_fleet, &["a0"]).unwrap();

    let after = c.fleet("f").unwrap();
    assert_eq!(after.requested(), RunState::Stopped, "stopped fleet was resurrected");
    assert_eq!(after.generation, 1, "stopped fleet generation must not advance");
    let bodies = intent_bodies(&c, "f");
    assert!(
        !bodies.iter().any(|b| b.contains("resumed")),
        "unexpected resumed intent: {bodies:?}"
    );
}

#[test]
fn mutate_racing_with_stop_conflicts_and_never_resurrects() {
    let dir = tempfile::tempdir().unwrap();
    let c = setup_running_fleet(dir.path());

    // Simulate a concurrent cmd_stop committing after `mutate` read the fleet's running spec
    // but before `mutate` commits under write_lock.
    let err = c
        .mutate("f", |body| {
            c.cmd_stop(StopRequest { name: Some("f".into()), reason: Some("requested".into()) })?;
            body["priority"] = json!(5);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(err.class, "Conflict", "expected Conflict, got: {err:?}");

    let after = c.fleet("f").unwrap();
    assert_eq!(after.requested(), RunState::Stopped, "stopped fleet was resurrected");
    assert_eq!(after.generation, 1, "conflicted mutate must not write a revision");
    let bodies = intent_bodies(&c, "f");
    assert!(
        !bodies.iter().any(|b| b.contains("resumed")),
        "unexpected resumed intent: {bodies:?}"
    );
}

#[test]
fn priority_and_extend_on_stopped_fleet_preserve_stopped_state() {
    let dir = tempfile::tempdir().unwrap();
    let c = setup_running_fleet(dir.path());

    c.cmd_stop(StopRequest { name: Some("f".into()), reason: Some("requested".into()) })
        .unwrap();
    assert_eq!(c.fleet("f").unwrap().requested(), RunState::Stopped);

    let p: Priority = serde_json::from_value(json!({"name": "f", "priority": 7})).unwrap();
    c.cmd_priority(p).unwrap();
    let e: Extend = serde_json::from_value(json!({"name": "f", "seconds": 600})).unwrap();
    c.cmd_extend(e).unwrap();

    let after = c.fleet("f").unwrap();
    assert_eq!(after.requested(), RunState::Stopped);
    assert_eq!(after.generation, 3);
    let bodies = intent_bodies(&c, "f");
    assert!(
        !bodies.iter().any(|b| b.contains("resumed")),
        "unexpected resumed intent: {bodies:?}"
    );
}
