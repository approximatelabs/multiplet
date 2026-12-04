//! Raw SQL on the control database, for tests only (the `testing` feature, which a crate
//! turns on in its dev-dependencies): a test may set up a row no interface writes, or
//! read a table to pin what a change stored. Nothing that ships can name this module.
use rusqlite::{Connection, OptionalExtension};

/// A write in the caller's transaction (one is begun before the first write, as the
/// node's writers do, so the statement commits with the rest). How many rows it changed.
pub fn write(db: &Connection, sql: &str, params: impl rusqlite::Params) -> kernel::Result<usize> {
    if db.is_autocommit() {
        db.execute_batch("BEGIN").map_err(crate::sql::sql_error)?;
    }
    db.execute(sql, params).map_err(crate::sql::sql_error)
}

/// Every row `sql` selects, each read by `row`.
pub fn rows<T>(db: &Connection, sql: &str, params: impl rusqlite::Params, row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>) -> kernel::Result<Vec<T>> {
    let mut statement = db.prepare(sql).map_err(crate::sql::sql_error)?;
    let out = statement.query_map(params, row).map_err(crate::sql::sql_error)?.collect::<rusqlite::Result<Vec<_>>>();
    out.map_err(crate::sql::sql_error)
}

/// The first column of the first row `sql` selects, if there is a row.
pub fn first<T: rusqlite::types::FromSql>(db: &Connection, sql: &str, params: impl rusqlite::Params) -> kernel::Result<Option<T>> {
    db.query_row(sql, params, |r| r.get(0)).optional().map_err(crate::sql::sql_error)
}
