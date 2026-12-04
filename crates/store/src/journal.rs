//! A fleet's journal (`project_changes`): what happened to it, row by row, until the rows
//! are written into the fleet's folder (`history/`) and, once the folder is archived,
//! retired from here.
//!
//! Beside the rows, each fleet's row records how far its folder is known to be current
//! (`fleets.projected_seq`, in which folder format): a pass that finds the record at the
//! journal's tip reads no file.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;
use std::collections::{HashMap, HashSet};

/// One journal row.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub seq: i64,
    /// The stream (the file under `history/`) it belongs to.
    pub stream: String,
    /// The row as JSON text.
    pub record: String,
}

pub fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Change> {
    Ok(Change { seq: r.get("seq")?, stream: r.get("stream")?, record: r.get("record")? })
}

/// A fleet's rows after `cursor`, oldest first, at most `limit`.
pub fn after(db: &Database, fleet: &str, cursor: i64, limit: i64) -> Result<Vec<Change>> {
    rows(
        db,
        "SELECT seq,stream,record FROM project_changes WHERE fleet=? AND seq>? ORDER BY seq LIMIT ?",
        rusqlite::params![fleet, cursor, limit],
        read,
    )
}

/// A fleet's newest row, if it has one.
pub fn tip(db: &Database, fleet: &str) -> Result<Option<i64>> {
    Ok(row(db, "SELECT max(seq) FROM project_changes WHERE fleet=?", [fleet], |r| r.get(0))?.flatten())
}

/// The newest row of each fleet that has one (an indexed seek for each fleet).
pub fn tips(db: &Database) -> Result<HashMap<String, i64>> {
    let all = rows(
        db,
        "SELECT name, (SELECT seq FROM project_changes WHERE fleet=fleets.name ORDER BY seq DESC LIMIT 1) FROM fleets",
        [],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
    )?;
    Ok(all.into_iter().filter_map(|(name, seq)| Some((name, seq?))).collect())
}

/// The newest fleet (`fleets.seq`) and the newest journal row of any fleet: nothing is
/// new to a reader that has seen both.
pub fn newest(db: &Database) -> Result<(i64, i64)> {
    Ok(row(db, "SELECT (SELECT coalesce(max(seq),0) FROM fleets),(SELECT coalesce(max(seq),0) FROM project_changes)", [], |r| Ok((r.get(0)?, r.get(1)?)))?
        .unwrap_or_default())
}

/// A slice of a fleet's oldest rows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slice {
    pub first: i64,
    pub last: i64,
    pub rows: i64,
    /// The bytes of the rows' records.
    pub bytes: i64,
}

/// A fleet's oldest rows up to `through`, at most `limit` of them; none when it has none.
pub fn oldest(db: &Database, fleet: &str, through: i64, limit: i64) -> Result<Option<Slice>> {
    let got = rows(
        db,
        "SELECT seq, length(record) FROM project_changes WHERE fleet=? AND seq<=? ORDER BY seq LIMIT ?",
        rusqlite::params![fleet, through, limit],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )?;
    let (Some(first), Some(last)) = (got.first(), got.last()) else { return Ok(None) };
    Ok(Some(Slice { first: first.0, last: last.0, rows: got.len() as i64, bytes: got.iter().map(|(_, bytes)| bytes).sum() }))
}

/// Remove a slice of a fleet's rows.
pub fn remove(db: &Database, fleet: &str, slice: &Slice) -> Result<()> {
    write(db, "DELETE FROM project_changes WHERE fleet=? AND seq BETWEEN ? AND ?", rusqlite::params![fleet, slice.first, slice.last]).map(drop)
}

/// The folders recorded current in `format`: each fleet's name and the journal row its
/// folder is current as of; of the fleets named in `only` when given.
pub fn recorded_current(db: &Database, format: i64, only: Option<&[&str]>) -> Result<HashMap<String, i64>> {
    let read = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?));
    let all = match only {
        None => rows(db, "SELECT name, projected_seq FROM fleets WHERE projected_format=?1 AND projected_seq IS NOT NULL", [format], read)?,
        Some(names) => rows(
            db,
            "SELECT name, projected_seq FROM fleets WHERE projected_format=?1 AND projected_seq IS NOT NULL AND name IN (SELECT value FROM json_each(?2))",
            rusqlite::params![format, serde_json::to_string(names)?],
            read,
        )?,
    };
    Ok(all.into_iter().collect())
}

/// The fleets (by `seq`) whose row or usage may change without a journal row at `now`
/// (`phases::maybe_active`).
pub fn maybe_active(db: &Database, now: f64) -> Result<HashSet<i64>> {
    Ok(rows(db, &crate::phases::maybe_active_rows(&format!("{now:.3}")), [], |r| r.get(0))?.into_iter().collect())
}

/// Record each named folder current as of a journal row, in `format`. A fleet whose
/// journal has moved past that row meanwhile is left as it was. One transaction.
pub fn record_current(db: &Database, current: &[(String, i64)], format: i64) -> Result<()> {
    for (name, seq) in current {
        write(
            db,
            "UPDATE fleets SET projected_seq=?1, projected_format=?2 WHERE name=?3 \
             AND coalesce((SELECT max(seq) FROM project_changes WHERE fleet=?3),0) <= ?1",
            rusqlite::params![seq, format, name],
        )?;
    }
    Ok(())
}

/// Whether a settled fleet's folder is recorded as anything but current as of `seq` in
/// `format` (a fleet that may still change at `now` is never recorded: false).
pub fn settled_and_stale(db: &Database, name: &str, seq: i64, format: i64, now: f64) -> Result<bool> {
    let sql = format!(
        "SELECT count(*) FROM fleets f WHERE name=?1 AND NOT {} AND (projected_seq IS NOT ?2 OR projected_format IS NOT ?3)",
        crate::phases::maybe_active("f", &format!("{now:.3}"))
    );
    Ok(row(db, &sql, rusqlite::params![name, seq, format], |r| r.get::<_, i64>(0))?.unwrap_or(0) > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn a_journal_is_read_from_a_cursor_and_retired_from_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                crate::fleets::create(db, "f", "u-f", 1, "projects/f", 1.0).unwrap();
                crate::fleets::create(db, "g", "u-g", 1, "projects/g", 2.0).unwrap();
                for (fleet, stream, record) in [("f", "events", "{\"a\":1}"), ("g", "events", "{}"), ("f", "requests", "{\"b\":22}"), ("f", "events", "{}")] {
                    write(db, "INSERT INTO project_changes(fleet,stream,record) VALUES(?,?,?)", [fleet, stream, record]).unwrap();
                }
                let all = after(db, "f", 0, 10).unwrap();
                assert_eq!(all.iter().map(|c| (c.seq, c.stream.as_str())).collect::<Vec<_>>(), [(1, "events"), (3, "requests"), (4, "events")]);
                assert_eq!(after(db, "f", 1, 1).unwrap(), [Change { seq: 3, stream: "requests".into(), record: "{\"b\":22}".into() }]);
                assert_eq!((tip(db, "f").unwrap(), tip(db, "none").unwrap()), (Some(4), None));
                assert_eq!(tips(db).unwrap(), HashMap::from([("f".to_owned(), 4), ("g".to_owned(), 2)]));
                assert_eq!(newest(db).unwrap(), (2, 4));
                // The folder is recorded current only while the journal has not moved past the row.
                record_current(db, &[("f".to_owned(), 3), ("g".to_owned(), 2)], 7).unwrap();
                assert_eq!(recorded_current(db, 7, None).unwrap(), HashMap::from([("g".to_owned(), 2)]));
                record_current(db, &[("f".to_owned(), 4)], 7).unwrap();
                assert_eq!(recorded_current(db, 7, Some(&["f"])).unwrap(), HashMap::from([("f".to_owned(), 4)]));
                assert!(recorded_current(db, 8, None).unwrap().is_empty(), "another folder format is not current");
                // The oldest rows go, a slice at a time.
                let slice = oldest(db, "f", 3, 10).unwrap().unwrap();
                assert_eq!(slice, Slice { first: 1, last: 3, rows: 2, bytes: 15 });
                remove(db, "f", &slice).unwrap();
                assert_eq!((oldest(db, "f", 3, 10).unwrap(), after(db, "f", 0, 10).unwrap().len(), tip(db, "g").unwrap()), (None, 1, Some(2)));
                Ok(())
            })
            .unwrap();
    }
}
