//! A node started by its own program (`multiplet-node --state DIR serve`, the start the
//! service runs) on a current schema-14 database: missing lookup indexes are built after
//! it says it serves, one at a time; a second start changes nothing; and a database of
//! schema 13 is refused with a message and left as it was.

#[path = "support/program.rs"]
mod program;
use program::{indexes_built, serving_line, start};
use std::path::Path;
use std::process::Command;

/// A state directory initialized with this release's schema, with `edit` applied after.
fn state(edit: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    nodecore::storage::Store::new(dir.path(), nodecore::intents::SCHEMA).unwrap();
    if !edit.is_empty() {
        let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
        db.execute_batch(edit).unwrap();
    }
    dir
}

/// The schema objects of the database at `root`, sorted: (type, name, sql).
fn objects(root: &Path) -> Vec<(String, String, Option<String>)> {
    let db = rusqlite::Connection::open(root.join("control.sqlite")).unwrap();
    let mut q = db.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name").unwrap();
    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
}

/// The schema objects this release creates.
fn this_release() -> Vec<(String, String, Option<String>)> {
    let dir = tempfile::tempdir().unwrap();
    nodecore::storage::Store::new(dir.path(), nodecore::intents::SCHEMA).unwrap();
    objects(dir.path())
}

#[test]
fn a_node_started_on_a_database_without_lookup_indexes_builds_them_after_it_serves() {
    let lookups: Vec<&str> = nodecore::indexes::NAMES.to_vec();
    let drop: String = lookups
        .iter()
        .chain(&["retired_unfinished"])
        .map(|n| format!("DROP INDEX IF EXISTS {n};"))
        .collect();
    let dir = state(&drop);
    let root = dir.path();
    assert_ne!(objects(root), this_release());
    let log = start(root);
    let serving = serving_line(&log);
    assert_eq!(objects(root), this_release(), "{log:#?}");
    // Each built once, after the node answered.
    let mut built = indexes_built(&log);
    built.sort();
    let mut expected: Vec<String> = lookups.iter().chain(&["retired_unfinished"]).map(|n| n.to_string()).collect();
    expected.sort();
    assert_eq!(built, expected);
    assert!(log.iter().position(|l| l.contains("built index")).unwrap() > serving);

    // A second start (another process) changes nothing.
    let objects_then = objects(root);
    let log = start(root);
    serving_line(&log);
    assert_eq!(indexes_built(&log), Vec::<String>::new());
    assert_eq!(objects(root), objects_then);
}

#[test]
fn a_schema_13_database_older_than_the_oldest_supported_schema_is_refused_and_left_as_it_was() {
    let dir = state("PRAGMA user_version=13;");
    let root = dir.path();
    let objects_then = objects(root);
    let out = Command::new(env!("CARGO_BIN_EXE_multiplet-node"))
        .args(["--state", root.to_str().unwrap(), "serve", "127.0.0.1", "0"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("database is of schema version 13, not the current schema version 14"), "{stderr}");
    assert!(!stderr.contains("serving"), "{stderr}");
    assert_eq!(objects(root), objects_then);
}

/// A deploy builds the lookup indexes (`bin/indexes`) before the node starts.
#[test]
fn the_index_build_of_a_deploy_builds_missing_lookup_indexes() {
    let drop: String = nodecore::indexes::NAMES
        .iter()
        .map(|n| format!("DROP INDEX IF EXISTS {n};"))
        .collect();
    let dir = state(&drop);
    nodecore::indexes::build(dir.path()).unwrap();
    let log = start(dir.path());
    serving_line(&log);
    assert_eq!(indexes_built(&log), Vec::<String>::new());
    assert_eq!(objects(dir.path()), this_release(), "{log:#?}");
}
