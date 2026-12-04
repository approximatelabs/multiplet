//! What the node's admission hold is read from: the node's intent head and the newest
//! `queue.hold` event.
//!
//! The node reads it, and so does the release tool from outside the node, before a
//! switch, through a database that may be from a release that had neither table.
use crate::sql::row;
use crate::storage::Database;
use kernel::Result;

/// The node's intent head as stored (JSON text; none before the node's first intent), and
/// the sequence of the newest `queue.hold` event (0 when there is none).
#[derive(Clone, Debug, PartialEq)]
pub struct Recorded {
    pub head: Option<String>,
    pub event_seq: i64,
}

pub fn recorded(db: &Database) -> Result<Recorded> {
    let head = if db.has_table("intent_heads")? { row(db, "SELECT state FROM intent_heads WHERE scope='node'", [], |r| r.get(0))? } else { None };
    let event_seq = if db.has_table("events")? {
        row(db, "SELECT coalesce(max(seq), 0) FROM events WHERE fleet IS NULL AND kind='queue.hold'", [], |r| r.get(0))?.unwrap_or(0)
    } else {
        0
    };
    Ok(Recorded { head, event_seq })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn the_hold_record_is_read_from_a_database_with_or_without_its_tables() {
        let bare = Database::open(std::path::Path::new(":memory:"), false, 1.0, false).unwrap();
        assert_eq!(recorded(&bare).unwrap(), Recorded { head: None, event_seq: 0 });
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                assert_eq!(recorded(db).unwrap(), Recorded { head: None, event_seq: 0 });
                crate::events::append(db, None, "queue.hold", &serde_json::json!({"enabled": true}), 1.0).unwrap();
                crate::events::append(db, Some("f"), "queue.hold", &serde_json::json!({}), 2.0).unwrap();
                assert_eq!(recorded(db).unwrap().event_seq, 1, "a fleet's event is not the node's");
                Ok(())
            })
            .unwrap();
    }
}
