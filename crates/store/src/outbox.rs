//! The authority outbox (`control_outbox`): for each fleet, and each image build, the
//! snapshot of what it may do that is to reach the host, and how far the host has it.
//!
//! A snapshot is staged here in the transaction of the change that makes it, with the
//! next sequence. Publishing writes it for the host and records how far that got
//! (`published_sequence`, `applied_sequence`); a snapshot not yet there is published again.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;

/// A staged snapshot: its JSON text and its sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct Staged {
    pub body: String,
    pub sequence: i64,
}

/// What is staged for `scope` (a fleet's name, or `build:<tag>`).
pub fn staged(db: &Database, scope: &str) -> Result<Option<Staged>> {
    row(db, "SELECT body,sequence FROM control_outbox WHERE scope=?", [scope], |r| Ok(Staged { body: r.get(0)?, sequence: r.get(1)? }))
}

/// Stage `scope`'s snapshot with its sequence (the first, or the next one).
pub fn stage(db: &Database, scope: &str, workspace: &str, sequence: i64, body: &str) -> Result<()> {
    write(
        db,
        "INSERT INTO control_outbox(scope,workspace,sequence,body,applied_sequence) VALUES(?,?,?,?,0) ON CONFLICT(scope) DO UPDATE \
         SET workspace=excluded.workspace,sequence=excluded.sequence,body=excluded.body",
        rusqlite::params![scope, workspace, sequence, body],
    )
    .map(drop)
}

/// Replace what is staged for a scope that has a snapshot (one that has none stays without).
pub fn replace(db: &Database, scope: &str, sequence: i64, body: &str) -> Result<()> {
    write(db, "UPDATE control_outbox SET body=?,sequence=? WHERE scope=?", rusqlite::params![body, sequence, scope]).map(drop)
}

/// The host has `scope`'s snapshot up to these sequences (they never go back).
pub fn reached(db: &Database, scope: &str, applied: i64, published: i64) -> Result<()> {
    write(
        db,
        "UPDATE control_outbox SET applied_sequence=MAX(applied_sequence,?),published_sequence=MAX(published_sequence,?) WHERE scope=?",
        rusqlite::params![applied, published, scope],
    )
    .map(drop)
}

/// The scopes whose snapshot is not published, or whose managed snapshot is not applied.
pub fn unpublished(db: &Database) -> Result<Vec<String>> {
    rows(
        db,
        // The first term is the `outbox_unapplied` index's: only those rows are read.
        "SELECT scope FROM control_outbox WHERE (published_sequence<sequence OR applied_sequence<sequence) \
         AND (published_sequence<sequence OR json_extract(body,'$.mode')='managed')",
        [],
        |r| r.get(0),
    )
}

/// `owner` is forgotten: the snapshots that name it as their owner name no one.
pub fn disown(db: &Database, owner: &str) -> Result<()> {
    write(db, "UPDATE control_outbox SET body=json_set(body,'$.owner',NULL) WHERE json_extract(body,'$.owner')=?", [owner]).map(drop)
}

/// A snapshot of a stopped fleet whose stop time is not published yet (`o`, `f`).
const UNPUBLISHED_STOP: &str = "o.scope=f.name AND json_extract(o.body,'$.requested')='stopped' \
     AND json_type(o.body,'$.stopped_at') IS NULL AND json_extract(f.intent,'$.stopped_at') IS NOT NULL";

/// Whether the derived intent caches are empty while the intent log is non-empty, or a
/// stopped fleet's outbox snapshot lacks its stop time. Single read-only check on open.
pub fn needs_reconcile(db: &Database) -> Result<bool> {
    let sql = format!(
        "SELECT 1 WHERE (NOT EXISTS (SELECT 1 FROM intent_heads) AND NOT EXISTS (SELECT 1 FROM fleets WHERE intent IS NOT NULL) AND EXISTS (SELECT 1 FROM intents)) \
         OR EXISTS (SELECT 1 FROM control_outbox AS o JOIN fleets AS f ON o.scope=f.name WHERE {UNPUBLISHED_STOP})"
    );
    Ok(row(db, &sql, [], |_| Ok(()))?.is_some())
}

/// Stage again, at a new sequence, each stopped fleet's snapshot that lacks its stop time.
pub fn republish_stops(db: &Database) -> Result<()> {
    let sql = format!(
        "UPDATE control_outbox AS o SET sequence=o.sequence+1, \
         body=json_set(o.body, '$.sequence', o.sequence+1, '$.stopped_at', f.intent -> '$.stopped_at') \
         FROM fleets AS f WHERE {UNPUBLISHED_STOP}"
    );
    write(db, &sql, []).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn a_snapshot_is_staged_published_and_not_published_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                assert_eq!(staged(db, "f").unwrap(), None);
                stage(db, "f", "projects/f", 1, r#"{"mode":"managed","owner":"x"}"#).unwrap();
                stage(db, "build:t", "projects/_build-t", 1, r#"{"mode":"managed","owner":"f"}"#).unwrap();
                assert_eq!(staged(db, "f").unwrap(), Some(Staged { body: r#"{"mode":"managed","owner":"x"}"#.into(), sequence: 1 }));
                assert_eq!(unpublished(db).unwrap(), ["build:t", "f"]);
                reached(db, "f", 1, 1).unwrap();
                assert_eq!(unpublished(db).unwrap(), ["build:t"]);
                // A new snapshot is unpublished again; what the host reached never goes back.
                stage(db, "f", "projects/f", 2, r#"{"mode":"managed"}"#).unwrap();
                reached(db, "f", 0, 0).unwrap();
                reached(db, "f", 1, 2).unwrap();
                assert_eq!(unpublished(db).unwrap(), ["build:t", "f"], "published, and its managed snapshot not applied yet");
                reached(db, "f", 2, 2).unwrap();
                replace(db, "build:t", 2, r#"{"mode":"managed","owner":"f","requested":"stopped"}"#).unwrap();
                replace(db, "none", 9, "{}").unwrap();
                assert_eq!(staged(db, "none").unwrap(), None);
                disown(db, "f").unwrap();
                assert_eq!(staged(db, "build:t").unwrap().unwrap().body, r#"{"mode":"managed","owner":null,"requested":"stopped"}"#);
                Ok(())
            })
            .unwrap();
    }
}
