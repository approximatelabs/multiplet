use nodecore::groupcommit::for_database;
use std::{ffi::CString, fs, os::unix::ffi::OsStrExt, sync::Barrier, thread};

#[test]
fn test_concurrent_waiters_share_fsyncs() {
    let tmp = tempfile::tempdir().unwrap();
    let database = tmp.path().join("db");
    fs::write(tmp.path().join("db-wal"), b"pages").unwrap();
    let group = for_database(&database);
    assert_eq!(group.wal, tmp.path().join("db-wal"));
    let waiters = 40u8;
    let gate = Barrier::new(waiters.into());
    thread::scope(|scope| {
        for _ in 0..waiters {
            scope.spawn(|| {
                gate.wait();
                group.wait(30.).unwrap()
            });
        }
    });
    let tickets = group.tickets();
    assert_eq!((tickets.requested, tickets.synced), (waiters.into(), waiters.into()));
    assert!(tickets.flushes >= 1u8.into() && tickets.flushes < waiters.into(), "{}", tickets.flushes);
}

#[test]
fn test_a_failed_fsync_fails_its_waiters_and_the_next_one_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let wal = tmp.path().join("db-wal");
    // A pipe cannot be synced; holding both ends keeps the flusher's open from blocking.
    let raw = CString::new(wal.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
    let held = fs::OpenOptions::new().read(true).write(true).open(&wal).unwrap();
    let group = for_database(&tmp.path().join("db"));
    let error = group.wait(30.).unwrap_err();
    assert_eq!(error.class, "IoError");
    assert!(error.to_string().starts_with("group commit failed: "), "{error}");
    let tickets = group.tickets();
    assert_eq!((tickets.settled, tickets.synced, tickets.flushes), (1u8.into(), 0u8.into(), 0u8.into()));
    drop(held);
    fs::remove_file(&wal).unwrap();
    fs::write(&wal, b"pages").unwrap();
    group.wait(30.).unwrap();
    let tickets = group.tickets();
    assert_eq!((tickets.settled, tickets.synced, tickets.flushes), (2u8.into(), 2u8.into(), 1u8.into()));
}
