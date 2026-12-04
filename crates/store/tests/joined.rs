//! A `connect` made inside another on the same thread works on the outer one's connection.
//!
//! Before, it opened a second connection: it read the database as it was before the outer
//! one's writes, and a write of its own waited on the outer one's write lock until it
//! timed out.
use store::settings;
use store::storage::Store;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path()).unwrap();
    (dir, store)
}

fn stored(store: &Store, key: &str) -> Option<i64> {
    store.connect(|db| Ok(settings::get(db, key)?)).unwrap()
}

#[test]
fn an_inner_call_reads_what_the_outer_one_wrote_and_commits_with_it() {
    let (_dir, store) = store();
    store
        .connect(|db| {
            settings::set(db, "outer", &1)?;
            // The inner call sees the outer's uncommitted write, and writes without waiting.
            let seen: Option<i64> = store.connect(|inner| {
                settings::set(inner, "inner", &2)?;
                Ok(settings::get(inner, "outer")?)
            })?;
            assert_eq!(seen, Some(1));
            Ok(())
        })
        .unwrap();
    assert_eq!((stored(&store, "outer"), stored(&store, "inner")), (Some(1), Some(2)));
}

#[test]
fn what_an_inner_call_wrote_goes_with_an_outer_one_that_fails() {
    let (_dir, store) = store();
    let failed: store::Result<()> = store.connect(|db| {
        settings::set(db, "outer", &1)?;
        store.connect(|inner| Ok(settings::set(inner, "inner", &2)?))?;
        Err(store::Error::new("Runtime", "the outer call fails after the inner one returned"))
    });
    assert!(failed.is_err());
    assert_eq!((stored(&store, "outer"), stored(&store, "inner")), (None, None), "one transaction: neither is kept");
}

#[test]
fn an_inner_call_that_fails_undoes_only_its_own_writes() {
    let (_dir, store) = store();
    store
        .connect(|db| {
            settings::set(db, "outer", &1)?;
            let inner: store::Result<()> = store.connect(|inner| {
                settings::set(inner, "inner", &2)?;
                Err(store::Error::new("Runtime", "the inner call fails"))
            });
            assert!(inner.is_err());
            settings::set(db, "after", &3)?;
            Ok(())
        })
        .unwrap();
    assert_eq!((stored(&store, "outer"), stored(&store, "inner"), stored(&store, "after")), (Some(1), None, Some(3)));
}

#[test]
fn while_the_outer_call_has_written_nothing_an_inner_one_commits_on_its_own() {
    let (_dir, store) = store();
    let failed: store::Result<()> = store.connect(|_db| {
        store.connect(|inner| Ok(settings::set(inner, "inner", &2)?))?;
        Err(store::Error::new("Runtime", "the outer call fails without having written"))
    });
    assert!(failed.is_err());
    assert_eq!(stored(&store, "inner"), Some(2), "as it always was: the inner call was a transaction of its own");
}

#[test]
fn calls_nest_to_any_depth_and_the_connection_is_given_back() {
    let (_dir, store) = store();
    store
        .connect(|db| {
            settings::set(db, "a", &1)?;
            store.connect(|b| {
                settings::set(b, "b", &2)?;
                store.connect(|c| {
                    assert_eq!((settings::get::<i64>(c, "a")?, settings::get::<i64>(c, "b")?), (Some(1), Some(2)));
                    Ok(settings::set(c, "c", &3)?)
                })
            })
        })
        .unwrap();
    // A later call is an outer call again, with its own transaction.
    store.connect(|db| Ok(settings::set(db, "d", &4)?)).unwrap();
    assert_eq!((stored(&store, "a"), stored(&store, "b"), stored(&store, "c"), stored(&store, "d")), (Some(1), Some(2), Some(3), Some(4)));
}

#[test]
fn the_writer_lock_is_taken_once_however_deep_a_thread_asks_for_it() {
    let (dir, store) = store();
    let again = Store::open(dir.path()).unwrap();
    assert!(!store.holds_writer());
    store
        .locked(|| {
            assert!(store.holds_writer() && again.holds_writer());
            // A second handle on the same database, and a guard: neither waits on the first.
            again.locked(|| {
                let guard = store.writer()?;
                assert!(store.holds_writer());
                guard.release()
            })?;
            assert!(store.holds_writer(), "the inner calls gave nothing back");
            Ok(())
        })
        .unwrap();
    assert!(!store.holds_writer());
    // Another thread waits for it and gets it once it is free.
    let held = store.writer().unwrap();
    let other = std::thread::spawn({
        let store = store.clone();
        move || {
            let began = std::time::Instant::now();
            store.locked(|| Ok(began.elapsed())).unwrap()
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(150));
    held.release().unwrap();
    assert!(other.join().unwrap() >= std::time::Duration::from_millis(100), "the other thread did not wait for the lock");
}

#[test]
fn a_write_holds_the_writer_lock_from_its_first_statement_to_its_commit() {
    let (_dir, store) = store();
    // Another thread asks for the lock and says how long it waited.
    let waiter = |store: &Store| {
        let store = store.clone();
        std::thread::spawn(move || {
            let began = std::time::Instant::now();
            store.locked(|| Ok(began.elapsed())).unwrap()
        })
    };
    let pause = std::time::Duration::from_millis(150);
    // Reading takes no lock; the first write does, and the commit gives it back.
    let other = store
        .connect(|db| {
            assert_eq!(settings::get::<i64>(db, "k")?, None);
            assert!(!store.holds_writer(), "a read took the writer lock");
            settings::set(db, "k", &1)?;
            assert!(store.holds_writer(), "a write was made without the writer lock");
            let other = waiter(&store);
            std::thread::sleep(pause);
            Ok(other)
        })
        .unwrap();
    assert!(!store.holds_writer(), "the lock outlived the transaction");
    assert!(other.join().unwrap() >= pause - std::time::Duration::from_millis(50), "another writer did not wait for the transaction");
    // A caller's own lock, given back before the transaction ends, does not leave the
    // transaction without one.
    let other = store
        .connect(|db| {
            store.locked(|| Ok(settings::set(db, "k", &2)?))?;
            assert!(store.holds_writer(), "the transaction is still open: it holds the lock");
            let other = waiter(&store);
            std::thread::sleep(pause);
            Ok(other)
        })
        .unwrap();
    assert!(other.join().unwrap() >= pause - std::time::Duration::from_millis(50));
    // A failed transaction gives it back too.
    let failed: store::Result<()> = store.connect(|db| {
        settings::set(db, "k", &3)?;
        Err(store::Error::new("Runtime", "the transaction fails after its write"))
    });
    assert!(failed.is_err() && !store.holds_writer());
    assert_eq!(stored(&store, "k"), Some(2));
}

/// Opens the database copied to `$MULTIPLET_REHEARSAL` (a directory holding `control.sqlite`)
/// as a node's first open of it does, and says how long that and a second open took. For
/// rehearsing a one-way migration on a copy of a node's database before a ship:
/// `MULTIPLET_REHEARSAL=<dir> cargo test -p multiplet-store --test joined rehearse -- --ignored --nocapture`.
#[test]
#[ignore]
fn rehearse_the_first_open_of_a_copied_database() {
    let Some(dir) = std::env::var_os("MULTIPLET_REHEARSAL") else { return };
    let dir = std::path::Path::new(&dir);
    for open in ["first", "second"] {
        let at = std::time::Instant::now();
        let store = Store::create(dir).unwrap();
        eprintln!("{open} open: {:.3} s", at.elapsed().as_secs_f64());
        drop(store);
    }
}
