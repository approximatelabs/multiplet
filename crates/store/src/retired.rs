//! The retirements (`retired_records`): for each fleet whose journal is being, or was,
//! removed from the database after its folder was archived, how far (`through`), which
//! archive holds the rows (`source`), and what has been removed so far.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;

/// One fleet's retirement.
#[derive(Clone, Debug, PartialEq)]
pub struct Retired {
    pub fleet: String,
    /// The last journal row it covers.
    pub through: i64,
    /// The archive that holds the rows.
    pub source: String,
    /// When it finished; none while rows remain.
    pub done: Option<f64>,
    pub changes: i64,
    pub requests: i64,
    pub bytes: i64,
}

const COLUMNS: &str = "fleet,through,source,done,changes,requests,bytes";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Retired> {
    Ok(Retired { fleet: r.get(0)?, through: r.get(1)?, source: r.get(2)?, done: r.get(3)?, changes: r.get(4)?, requests: r.get(5)?, bytes: r.get(6)? })
}

/// A fleet's retirement, if one was begun.
pub fn get(db: &Database, fleet: &str) -> Result<Option<Retired>> {
    row(db, &format!("SELECT {COLUMNS} FROM retired_records WHERE fleet=?"), [fleet], read)
}

/// The retirements with rows still to remove, oldest first.
pub fn unfinished(db: &Database) -> Result<Vec<Retired>> {
    rows(db, &format!("SELECT {COLUMNS} FROM retired_records WHERE done IS NULL ORDER BY at, fleet"), [], read)
}

/// Begin a fleet's retirement, unless it has one.
pub fn begin(db: &Database, fleet: &str, through: i64, source: &str, now: f64) -> Result<()> {
    write(db, "INSERT OR IGNORE INTO retired_records(fleet,through,source,at) VALUES(?,?,?,?)", rusqlite::params![fleet, through, source, now]).map(drop)
}

/// Count rows removed for a fleet's retirement.
pub fn removed(db: &Database, fleet: &str, rows: i64, bytes: i64) -> Result<()> {
    write(db, "UPDATE retired_records SET changes=changes+?, bytes=bytes+? WHERE fleet=?", rusqlite::params![rows, bytes, fleet]).map(drop)
}

/// A fleet's retirement has no row left to remove.
pub fn finish(db: &Database, fleet: &str, now: f64) -> Result<()> {
    write(db, "UPDATE retired_records SET done=? WHERE fleet=?", rusqlite::params![now, fleet]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn a_retirement_is_begun_once_counted_and_finished() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                assert_eq!(get(db, "f").unwrap(), None);
                begin(db, "f", 40, "archive-1", 10.0).unwrap();
                begin(db, "f", 99, "archive-2", 11.0).unwrap();
                begin(db, "e", 7, "archive-0", 5.0).unwrap();
                assert_eq!(unfinished(db).unwrap().iter().map(|r| r.fleet.as_str()).collect::<Vec<_>>(), ["e", "f"]);
                removed(db, "f", 30, 1000).unwrap();
                removed(db, "f", 10, 500).unwrap();
                finish(db, "f", 20.0).unwrap();
                let expected = Retired { fleet: "f".into(), through: 40, source: "archive-1".into(), done: Some(20.0), changes: 40, requests: 0, bytes: 1500 };
                assert_eq!(get(db, "f").unwrap(), Some(expected));
                assert_eq!(unfinished(db).unwrap().len(), 1);
                Ok(())
            })
            .unwrap();
    }
}
