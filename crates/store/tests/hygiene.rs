//! Regression tests for store lock-monitor hygiene, read_only busy_timeout,
//! and consistent path normalization across Store / WRITERS / ACTIVE / GroupCommit.

use std::sync::Arc;
use std::time::{Duration, Instant};
use store::groupcommit;
use store::settings;
use store::storage::{Database, LockMonitor, Store};

#[test]
fn writer_lock_open_failure_does_not_leak_waiting_count() {
    let dir = tempfile::tempdir().unwrap();
    let missing_root = dir.path().join("does-not-exist/nested");
    let broken = Store::unopened(missing_root);
    let monitor = LockMonitor::new(1.0, 1.0, false);

    // Opening writer.lock under a nonexistent directory fails; waiting must NOT leak >= 1.
    let err = broken.writer_with(&monitor).err().expect("missing dir should fail");
    assert!(err.is_os(), "expected OS error, got: {err:?}");

    // Verify a reconciler thread acquires a real store's writer lock immediately without
    // yielding for LOCK_YIELD_S (5s) due to a leaked waiting counter.
    let ok_root = dir.path().join("ok");
    let ok_store = Store::create(&ok_root).unwrap();
    let monitor_bg = Arc::clone(&monitor);
    let elapsed = std::thread::Builder::new()
        .name("test(reconcile)".into())
        .spawn(move || {
            let started = Instant::now();
            let guard = ok_store.writer_with(&monitor_bg).unwrap();
            guard.release().unwrap();
            started.elapsed()
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(
        elapsed < Duration::from_secs(1),
        "reconciler stalled {elapsed:?}, indicating leaked waiting count"
    );
}

#[test]
fn read_only_database_waits_for_brief_exclusive_lock_via_busy_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("control.sqlite");

    // Create a rollback-journal DB and hold an EXCLUSIVE lock briefly on a background
    // connection; without busy_timeout `Database::read_only` + `answers()` would
    // immediately fail with SQLITE_BUSY.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch("CREATE TABLE t(x INTEGER); BEGIN EXCLUSIVE;").unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        conn.execute_batch("COMMIT;").unwrap();
    });

    let ro = Database::read_only(&db_path).unwrap();
    ro.answers().unwrap();
    releaser.join().unwrap();
}

#[test]
fn equivalent_path_spellings_share_writers_active_and_groupcommit() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = Store::create(dir.path()).unwrap();
    let dotted = Store::open(dir.path().join(".").join("sub").join("..")).unwrap();
    assert_eq!(canonical.root, dotted.root);

    // Holding writer lock on `canonical` is recognized by `dotted` and nested `connect` joins.
    canonical
        .locked(|| {
            assert!(dotted.holds_writer(), "dotted spelling must share WRITERS key");
            canonical.connect(|db| {
                settings::set(db, "k", &"v")?;
                // Nested connect through equivalent spelling joins the outer transaction.
                let val: Option<String> = dotted.connect(|inner| Ok(settings::get(inner, "k")?))?;
                assert_eq!(val.as_deref(), Some("v"));
                Ok(())
            })
        })
        .unwrap();

    // GroupCommit registry also normalizes equivalent database path spellings.
    let gc_a = groupcommit::for_database(&dir.path().join("control.sqlite"));
    let gc_b = groupcommit::for_database(&dir.path().join(".").join("control.sqlite"));
    assert!(Arc::ptr_eq(&gc_a, &gc_b), "equivalent DB paths must share one GroupCommit");
}
