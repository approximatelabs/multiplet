//! The event log (`events`): what happened on the node and to each fleet, in order.
//!
//! An event is appended in the transaction of the change it reports, and is never
//! rewritten (a fleet's erasure removes the fleet's, and its name from node events).
use crate::sql::{append as write, row, rows};
use crate::storage::Database;
use kernel::Result;
use serde::Serialize;

/// One event: `fleet` is none for a node event; `body` is its JSON text.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub seq: i64,
    pub fleet: Option<String>,
    pub kind: String,
    pub body: String,
    pub at: f64,
}

pub fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event { seq: r.get("seq")?, fleet: r.get("fleet")?, kind: r.get("kind")?, body: r.get("body")?, at: r.get("at")? })
}

/// Append an event (its body as canonical JSON).
pub fn append(db: &Database, fleet: Option<&str>, kind: &str, body: &impl Serialize, at: f64) -> Result<()> {
    kernel::metrics::EVENTS.inc(&[kind]);
    let body = kernel::json::canonical_text(body)?;
    write(db, "INSERT INTO events(fleet,kind,body,at) VALUES(?,?,?,?)", rusqlite::params![fleet, kind, body, at]).map(drop)
}

/// Append a fleet's event of `kind` unless the fleet already has one. Whether it was appended.
pub fn append_first(db: &Database, fleet: &str, kind: &str, body: &impl Serialize, at: f64) -> Result<bool> {
    let body = kernel::json::canonical_text(body)?;
    let appended = write(
        db,
        "INSERT INTO events(fleet,kind,body,at) SELECT ?1,?2,?3,?4 WHERE NOT EXISTS (SELECT 1 FROM events WHERE fleet=?1 AND kind=?2)",
        rusqlite::params![fleet, kind, body, at],
    )?;
    if appended > 0 {
        kernel::metrics::EVENTS.inc(&[kind]);
    }
    Ok(appended > 0)
}

/// A fleet's events after `after`, oldest first, at most `limit`.
pub fn of_fleet(db: &Database, fleet: &str, after: i64, limit: i64) -> Result<Vec<Event>> {
    rows(db, "SELECT seq,fleet,kind,body,at FROM events WHERE fleet=? AND seq>? ORDER BY seq LIMIT ?", rusqlite::params![fleet, after, limit], read)
}

/// A fleet's newest events, newest first, at most `limit`.
pub fn newest_of_fleet(db: &Database, fleet: &str, limit: i64) -> Result<Vec<Event>> {
    rows(db, "SELECT seq,fleet,kind,body,at FROM events WHERE fleet=? ORDER BY seq DESC LIMIT ?", rusqlite::params![fleet, limit], read)
}

/// The newest events of `kind`, of one fleet or of every fleet, newest first, at most `limit`.
pub fn of_kind(db: &Database, kind: &str, fleet: Option<&str>, limit: i64) -> Result<Vec<Event>> {
    // Two statements, so that each names its columns plainly and reads one index.
    match fleet {
        Some(fleet) => rows(db, "SELECT seq,fleet,kind,body,at FROM events WHERE fleet=? AND kind=? ORDER BY seq DESC LIMIT ?", rusqlite::params![fleet, kind, limit], read),
        None => rows(db, "SELECT seq,fleet,kind,body,at FROM events WHERE kind=? ORDER BY seq DESC LIMIT ?", rusqlite::params![kind, limit], read),
    }
}

/// The newest incidents (kinds under `incident.`), newest first, at most `limit`.
pub fn incidents(db: &Database, limit: i64) -> Result<Vec<Event>> {
    rows(db, "SELECT seq,fleet,kind,body,at FROM events WHERE kind>='incident.' AND kind<'incident/' ORDER BY seq DESC LIMIT ?", [limit], read)
}

/// When the fleet's newest `fleet.stage` event for one of `stages` happened.
pub fn stage_at(db: &Database, fleet: &str, stages: &[&str]) -> Result<Option<f64>> {
    let stages = serde_json::to_string(stages)?;
    row(
        db,
        "SELECT at FROM events WHERE fleet=? AND kind='fleet.stage' AND json_extract(body,'$.stage') IN (SELECT value FROM json_each(?)) \
         ORDER BY seq DESC LIMIT 1",
        rusqlite::params![fleet, stages],
        |r| r.get(0),
    )
}

/// The sequence of the newest node event of `kind` (0 when there is none).
pub fn newest_node_seq(db: &Database, kind: &str) -> Result<i64> {
    Ok(row(db, "SELECT coalesce(max(seq), 0) FROM events WHERE fleet IS NULL AND kind=?", [kind], |r| r.get(0))?.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn events_are_appended_in_order_and_read_by_fleet_kind_and_stage() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                append(db, Some("f"), "fleet.stage", &serde_json::json!({"stage": "built"}), 1.0).unwrap();
                append(db, Some("f"), "incident.agent_lost", &serde_json::json!({"agent": "a"}), 2.0).unwrap();
                append(db, None, "queue.hold", &serde_json::json!({"held": true}), 3.0).unwrap();
                append(db, Some("g"), "fleet.stage", &serde_json::json!({"stage": "admitted"}), 4.0).unwrap();
                assert!(append_first(db, "f", "volumes.waiting", &serde_json::json!({}), 5.0).unwrap());
                assert!(!append_first(db, "f", "volumes.waiting", &serde_json::json!({}), 6.0).unwrap(), "the fleet has one already");
                let kinds = |events: Vec<Event>| events.into_iter().map(|e| e.kind).collect::<Vec<_>>();
                assert_eq!(kinds(of_fleet(db, "f", 0, 10).unwrap()), ["fleet.stage", "incident.agent_lost", "volumes.waiting"]);
                assert_eq!(kinds(of_fleet(db, "f", 1, 1).unwrap()), ["incident.agent_lost"]);
                assert_eq!(kinds(newest_of_fleet(db, "f", 2).unwrap()), ["volumes.waiting", "incident.agent_lost"]);
                assert_eq!(kinds(incidents(db, 10).unwrap()), ["incident.agent_lost"]);
                assert_eq!(stage_at(db, "f", &["built", "admitted"]).unwrap(), Some(1.0));
                assert_eq!(stage_at(db, "f", &["booted"]).unwrap(), None);
                assert_eq!((newest_node_seq(db, "queue.hold").unwrap(), newest_node_seq(db, "none").unwrap()), (3, 0));
                assert_eq!(of_fleet(db, "f", 0, 1).unwrap()[0].body, r#"{"stage":"built"}"#);
                Ok(())
            })
            .unwrap();
    }
}
