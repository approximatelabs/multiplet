//! The node's settings (`settings`): one JSON value under each key.
//!
//! Some keys are the node's own (its backend, its capacity, its id). Others are kept here
//! for one fleet or one build: those belong with their fleet or build, and are named, read
//! and written through `kept` (a deletion's work list, `forget:<hash>`, through the erase
//! path).
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;
use serde::{de::DeserializeOwned, Serialize};

/// The value under `key` as JSON text, if the key is set.
pub fn text(db: &Database, key: &str) -> Result<Option<String>> {
    // A value an early release stored as bytes is the same JSON text.
    row(db, "SELECT CAST(value AS TEXT) FROM settings WHERE key=?", [key], |r| r.get(0))
}

/// The value under `key`, if it is set and not null.
pub fn get<T: DeserializeOwned>(db: &Database, key: &str) -> Result<Option<T>> {
    match text(db, key)? {
        None => Ok(None),
        Some(text) => serde_json::from_str::<Option<T>>(&text).map_err(|e| kernel::Error::invalid(format!("setting {key}: {e}"))),
    }
}

/// Set `key` to `value`.
pub fn set<T: Serialize + ?Sized>(db: &Database, key: &str, value: &T) -> Result<()> {
    set_text(db, key, &serde_json::to_string(value)?)
}

/// Set `key` to a value already written as JSON text.
pub fn set_text(db: &Database, key: &str, json: &str) -> Result<()> {
    write(db, "INSERT INTO settings VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", rusqlite::params![key, json]).map(drop)
}

/// Replace the value under `key` if the key is set (a key that was removed stays removed).
/// Whether it was.
pub fn replace_text(db: &Database, key: &str, json: &str) -> Result<bool> {
    Ok(write(db, "UPDATE settings SET value=? WHERE key=?", rusqlite::params![json, key])? > 0)
}

/// Set `key` to `value` unless the key is set. Whether it was set now.
pub fn set_once<T: Serialize + ?Sized>(db: &Database, key: &str, value: &T) -> Result<bool> {
    let json = serde_json::to_string(value)?;
    Ok(write(db, "INSERT OR IGNORE INTO settings VALUES(?,?)", rusqlite::params![key, json])? > 0)
}

/// Remove `key`.
pub fn delete(db: &Database, key: &str) -> Result<()> {
    write(db, "DELETE FROM settings WHERE key=?", [key]).map(drop)
}

/// Set `key` to null if it is set (it stays a key).
pub fn clear(db: &Database, key: &str) -> Result<()> {
    write(db, "UPDATE settings SET value='null' WHERE key=?", [key]).map(drop)
}

/// Set `key` to a map keyed by fleet uid, keeping only the uids of fleets that still exist
/// (a pass that computed the map before a fleet was forgotten must not bring its uid back).
pub fn set_fleet_uid_map(db: &Database, key: &str, values: &impl Serialize) -> Result<()> {
    let json = serde_json::to_string(values)?;
    write(
        db,
        "INSERT OR REPLACE INTO settings SELECT ?, json_group_object(j.key,json(j.value)) FROM json_each(?) j JOIN fleets f ON f.uid=j.key",
        rusqlite::params![key, json],
    )
    .map(drop)
}

/// Every key that starts with `prefix`, with its value as JSON text, in key order: a range
/// of the primary key (from the prefix up to the first string no key with it can reach).
pub fn with_prefix(db: &Database, prefix: &str) -> Result<Vec<(String, String)>> {
    let mut end = prefix.as_bytes().to_vec();
    match end.last_mut() {
        Some(last) if *last < 0x7f => *last += 1,
        _ => return Err(kernel::Error::invalid(format!("not a settings key prefix: {prefix:?}"))),
    }
    let end = String::from_utf8(end).map_err(|e| kernel::Error::invalid(e.to_string()))?;
    rows(db, "SELECT key,CAST(value AS TEXT) FROM settings WHERE key>=?1 AND key<?2 ORDER BY key", [prefix, end.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn a_setting_is_set_read_cleared_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                assert_eq!(get::<i64>(db, "none").unwrap(), None);
                set(db, "capacity", &serde_json::json!({"cpu": 8})).unwrap();
                assert_eq!(get::<serde_json::Value>(db, "capacity").unwrap(), Some(serde_json::json!({"cpu": 8})));
                assert_eq!(text(db, "capacity").unwrap().as_deref(), Some(r#"{"cpu":8}"#));
                assert!(!set_once(db, "capacity", &1).unwrap() && set_once(db, "node_id", "n1").unwrap());
                assert_eq!(get::<String>(db, "node_id").unwrap().as_deref(), Some("n1"));
                clear(db, "capacity").unwrap();
                assert_eq!((get::<serde_json::Value>(db, "capacity").unwrap(), text(db, "capacity").unwrap().as_deref()), (None, Some("null")));
                set(db, "forget:b", &2).unwrap();
                set(db, "forget:a", &1).unwrap();
                set(db, "forgetful", &3).unwrap();
                assert_eq!(with_prefix(db, "forget:").unwrap(), [("forget:a".to_owned(), "1".to_owned()), ("forget:b".to_owned(), "2".to_owned())]);
                delete(db, "forget:a").unwrap();
                assert_eq!(with_prefix(db, "forget:").unwrap().len(), 1);
                assert_eq!(get::<i64>(db, "node_id").unwrap_err().kind, kernel::Kind::Invalid, "a value of another type is an error");
                Ok(())
            })
            .unwrap();
    }
}
