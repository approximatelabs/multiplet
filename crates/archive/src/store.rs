//! Archive index schema and search-table shard helpers.
use multiplet_spec::{Error, Result};

#[cfg(feature = "pack")]
pub(crate) const SCHEMA: &str = "
PRAGMA secure_delete=ON;
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE objects(id INTEGER PRIMARY KEY, sha256 TEXT UNIQUE NOT NULL, size INTEGER NOT NULL, text INTEGER NOT NULL);
CREATE TABLE files(path TEXT PRIMARY KEY, parent TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
                   size INTEGER NOT NULL, mode INTEGER, mtime REAL, object INTEGER, target TEXT);
CREATE INDEX files_parent ON files(parent);
CREATE INDEX files_object ON files(object);
CREATE TABLE calls(id INTEGER PRIMARY KEY, agent TEXT NOT NULL, seq INTEGER NOT NULL, at REAL,
                   seconds REAL, model TEXT, status TEXT, finish TEXT, input_tokens INTEGER,
                   cached_tokens INTEGER, output_tokens INTEGER, cost_microdollars INTEGER,
                   tool_calls INTEGER, path TEXT NOT NULL, line INTEGER NOT NULL, profile TEXT);
CREATE INDEX calls_agent ON calls(agent, seq);
CREATE TABLE metrics(id INTEGER PRIMARY KEY, metric TEXT NOT NULL, agent TEXT, t REAL, value REAL NOT NULL,
                     labels TEXT, note TEXT, path TEXT NOT NULL, line INTEGER NOT NULL);
CREATE INDEX metrics_metric ON metrics(metric, t);
CREATE TABLE metric_defs(metric TEXT PRIMARY KEY, better TEXT, unit TEXT, description TEXT, reference REAL,
                         reference_label TEXT);
CREATE VIRTUAL TABLE text USING fts5(content, tokenize='trigram', content='', detail=none);
CREATE VIRTUAL TABLE calls_text USING fts5(content, tokenize='trigram', content='', detail=none);";

/// The k-th shard of search table ``table``.
pub fn shard(table: &str, k: usize) -> String {
    if k == 0 { table.to_string() } else { format!("{table}_{k}") }
}

/// The shard tables of search table ``table`` in an index.
pub fn search_tables(db: &rusqlite::Connection, table: &str) -> Result<Vec<String>> {
    let count: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key='search_shards'", [], |r| r.get::<_, rusqlite::types::Value>(0))
        .map(|v| match v {
            rusqlite::types::Value::Text(s) => Some(s),
            rusqlite::types::Value::Integer(n) => Some(n.to_string()),
            _ => None,
        })
        .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })
        .map_err(sql_error)?;
    let n = match count {
        Some(text) => text.trim().parse::<usize>().map_err(|_| Error::new("InvalidValue", format!("invalid integer: {text:?}")))?,
        None => 1,
    };
    Ok((0..n).map(|k| shard(table, k)).collect())
}

/// Convert an SQLite error into an archive error.
pub fn sql_error(e: rusqlite::Error) -> Error {
    Error::new("DatabaseError", e.to_string())
}
