use super::{check, Mode};
use rusqlite::Connection;
use serde_json::json;
use std::fs;

#[test]
fn only_held_supported_databases_can_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let control = tmp.path().join("state with spaces");
    let app = tmp.path().join("app");
    let run = |live| {
        check(
            &app,
            &control,
            if live { Mode::Live } else { Mode::Drained },
        )
    };
    assert_eq!(run(false).unwrap().running, 0);
    assert!(!control.exists());
    fs::create_dir(&control).unwrap();
    let db = Connection::open(control.join("control.sqlite")).unwrap();
    assert!(run(false).unwrap_err().to_string().contains("node schema"));
    db.execute_batch(
        "PRAGMA user_version=13; CREATE TABLE settings (key, value); INSERT INTO settings VALUES ('queue_hold','true')",
    )
    .unwrap();
    // One schema behind is refused: no supported switch migrates it.
    assert!(run(false).unwrap_err().to_string().contains("node schema"));
    db.execute_batch("PRAGMA user_version=14").unwrap();
    let refusal = format!(
        "{} --state {} hold on",
        app.join("bin/multiplet-node").display(),
        control.display()
    );
    assert!(run(false).unwrap_err().to_string().contains(&refusal));
    db.execute_batch(
        "CREATE TABLE intent_heads (scope, state); INSERT INTO intent_heads VALUES ('node','{}')",
    )
    .unwrap();
    for (state, held) in [
        (json!({"hold":false,"maintenance":false}), false),
        (json!({"hold":true}), true),
        (json!({"maintenance":true}), true),
    ] {
        db.execute("UPDATE intent_heads SET state=?1", [state.to_string()])
            .unwrap();
        assert_eq!(run(false).is_ok(), held);
        assert_eq!(run(true).is_ok(), held);
    }
}

#[test]
fn running_harnesses_are_counted_by_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |live| {
        check(
            &root.join("app"),
            root,
            if live { Mode::Live } else { Mode::Drained },
        )
    };
    let vm = root.join("projects/stuck/vms/vm-1");
    fs::create_dir_all(&vm).unwrap();
    let pid = kernel::process::Identity::of(i64::from(std::process::id())).unwrap();
    fs::write(vm.join("process.json"), pid.to_string()).unwrap();
    assert_eq!(run(false).unwrap().running, 0);
    let busy = root.join("projects/busy");
    fs::create_dir_all(busy.join("runtime")).unwrap();
    let launched = |process: &kernel::process::Identity| resources::harness_record::update(&busy, |held| held.process = Some(process.clone())).unwrap();
    launched(&pid);
    assert!(run(false)
        .unwrap_err()
        .to_string()
        .contains("(running: busy)"));
    assert_eq!(run(true).unwrap().running, 1);
    let mut stale = pid;
    stale.boot_id = Some("previous boot".into());
    launched(&stale);
    assert_eq!(run(false).unwrap().running, 0);
    fs::write(root.join("fleet-control/busy/fleet.json"), "{").unwrap();
    assert!(run(true).is_err());
}

#[test]
fn only_an_empty_interrupted_install_can_resume_without_a_hold() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Connection::open(tmp.path().join("control.sqlite")).unwrap();
    let check_first = || check(tmp.path(), tmp.path(), Mode::FirstInstall);
    assert!(check_first().is_ok());
    db.execute_batch("CREATE TABLE fleet_state (value)")
        .unwrap();
    assert!(check_first().is_err());
    db.pragma_update(None, "user_version", nodecore::storage::VERSION)
        .unwrap();
    assert!(check_first().is_ok());
    db.execute("INSERT INTO fleet_state VALUES (42)", [])
        .unwrap();
    assert!(check_first().is_err());
}
