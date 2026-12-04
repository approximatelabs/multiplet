//! A SQLite database file that is not this store's own (the node's public catalog, the
//! host's resource ledger), read for the check of a deletion: whether a table of it still
//! has a row for a key, and the truncation of its write-ahead log. The caller names the
//! tables and the key's column; no statement is written outside this crate.
use kernel::{Error, Kind, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

fn sqlite(err: rusqlite::Error) -> Error {
    Error::new(Kind::Io, err.to_string())
}

fn open(path: &Path, flags: OpenFlags) -> Result<Connection> {
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW).map_err(sqlite)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(sqlite)?;
    Ok(db)
}

/// The tables among `tables` of the database at `path` that still have a row whose `column`
/// is one of `keys`. None when the file is not there; a table that is not there has none.
pub fn tables_with_rows(path: &Path, tables: &[&str], column: &str, keys: &[&str]) -> Result<Vec<String>> {
    if !path.is_file() || keys.is_empty() {
        return Ok(Vec::new());
    }
    let db = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let marks = vec!["?"; keys.len()].join(",");
    let mut found = Vec::new();
    for table in tables {
        let there: i64 = db
            .query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?", [table], |r| r.get(0))
            .map_err(sqlite)?;
        if there == 0 {
            continue;
        }
        let rows: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table} WHERE {column} IN ({marks})"), rusqlite::params_from_iter(keys), |r| r.get(0))
            .map_err(sqlite)?;
        if rows > 0 {
            found.push((*table).to_owned());
        }
    }
    Ok(found)
}

/// Checkpoint the WAL of the SQLite database at `path` and truncate it, so that no older
/// copy of a page a secure delete zeroed is left in it. False while a reader still needs
/// the old pages (ask again).
pub fn truncate_wal(path: &Path) -> Result<bool> {
    if !path.is_file() {
        return Ok(true);
    }
    let db = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    match db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(0)) {
        Ok(busy) => Ok(busy == 0),
        Err(err) if matches!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)) => Ok(false),
        Err(err) => Err(sqlite(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_with_a_row_for_a_key_is_named_and_a_missing_file_or_table_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.sqlite");
        assert_eq!(tables_with_rows(&path, &["a"], "owner", &["x"]).unwrap(), Vec::<String>::new());
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE a(owner TEXT); CREATE TABLE b(owner TEXT); INSERT INTO a VALUES('x'); INSERT INTO b VALUES('y');").unwrap();
        drop(db);
        assert_eq!(tables_with_rows(&path, &["a", "b", "none"], "owner", &["x"]).unwrap(), ["a"]);
        assert_eq!(tables_with_rows(&path, &["a", "b"], "owner", &["x", "y"]).unwrap(), ["a", "b"]);
        assert_eq!(tables_with_rows(&path, &["a", "b"], "owner", &["z"]).unwrap(), Vec::<String>::new());
        assert_eq!(tables_with_rows(&path, &["a"], "owner", &[]).unwrap(), Vec::<String>::new());
        assert!(truncate_wal(&path).unwrap());
        assert!(truncate_wal(&dir.path().join("absent.sqlite")).unwrap());
    }
}
