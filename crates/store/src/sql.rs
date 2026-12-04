//! The crate's own way to run a statement: nothing outside the crate writes SQL.
use crate::storage::Database;
use rusqlite::OptionalExtension;

/// An SQLite failure: a constraint is a conflict, anything else the database's IO.
pub(crate) fn sql_error(e: rusqlite::Error) -> kernel::Error {
    match &e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => kernel::Error::conflict(e.to_string()),
        _ => kernel::Error::new(kernel::Kind::Io, format!("control database: {e}")),
    }
}

/// A write in the caller's transaction (one is begun before the first write, so the
/// statement commits with the rest of what the caller does). How many rows it changed.
pub(crate) fn write(db: &Database, sql: &str, params: impl rusqlite::Params) -> kernel::Result<usize> {
    // `writing` begins the transaction, for a connection that keeps one (a connection
    // opened to commit each statement by itself is left to).
    db.writing()?.execute(sql, params).map_err(sql_error)
}

/// A write that no caller can conflict with (an append to a log): any failure, a refused
/// constraint included, is the database's fault and not the caller's.
pub(crate) fn append(db: &Database, sql: &str, params: impl rusqlite::Params) -> kernel::Result<usize> {
    let fault = |e: rusqlite::Error| kernel::Error::new(kernel::Kind::Io, format!("control database: {e}"));
    db.writing()?.execute(sql, params).map_err(fault)
}

/// Every row `sql` selects, each read by `row`.
pub(crate) fn rows<T>(
    db: &Database,
    sql: &str,
    params: impl rusqlite::Params,
    row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> kernel::Result<Vec<T>> {
    let mut statement = db.connection().prepare(sql).map_err(sql_error)?;
    let out = statement.query_map(params, row).map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>();
    out.map_err(sql_error)
}

/// The first row `sql` selects, read by `row`, if there is one.
pub(crate) fn row<T>(
    db: &Database,
    sql: &str,
    params: impl rusqlite::Params,
    row: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> kernel::Result<Option<T>> {
    db.connection().query_row(sql, params, row).optional().map_err(sql_error)
}
