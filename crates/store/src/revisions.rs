//! Fleet documents (`revisions`, and the `fleet_documents` view over them): a fleet's
//! document is stored once for each generation; the fleet's row names the current one.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;

/// Store the document of a fleet's generation (JSON text).
pub fn insert(db: &Database, fleet: &str, generation: i64, document: &str, at: f64) -> Result<()> {
    write(db, "INSERT INTO revisions VALUES(?,?,?,?)", rusqlite::params![fleet, generation, document, at]).map(drop)
}

/// The document of a fleet's generation, if it is stored.
pub fn document(db: &Database, fleet: &str, generation: i64) -> Result<Option<String>> {
    row(db, "SELECT spec FROM revisions WHERE fleet=? AND generation=?", rusqlite::params![fleet, generation], |r| r.get(0))
}

/// Every stored document of a fleet.
pub fn documents(db: &Database, fleet: &str) -> Result<Vec<String>> {
    rows(db, "SELECT spec FROM revisions WHERE fleet=?", [fleet], |r| r.get(0))
}

/// A fleet's current document (a fleet from before documents were stored by generation
/// Every document of one fleet, current or stored: each distinct text once.
pub fn every_of(db: &Database, fleet: &str) -> Result<Vec<String>> {
    rows(db, "SELECT spec FROM fleet_documents WHERE name=?1 UNION SELECT spec FROM revisions WHERE fleet=?1", [fleet], |r| r.get(0))
}

/// Lightweight `(fleet, generation, length(spec))` index of every revision except `fleet`'s,
/// allowing callers to reuse cached asset extraction without reading every 100 KB spec blob.
pub fn every_but_meta(db: &Database, fleet: Option<&str>) -> Result<Vec<(String, i64, i64)>> {
    let fleet = fleet.unwrap_or("");
    rows(db, "SELECT fleet, generation, length(spec) FROM revisions WHERE fleet<>?1", [fleet], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
}

/// Any fleet document present in `fleet_documents` that is not backed by a `revisions` row
/// (empty on normal databases; handles legacy/synthetic test fixtures).
pub fn unrevised_fleet_docs(db: &Database, fleet: Option<&str>) -> Result<Vec<String>> {
    let fleet = fleet.unwrap_or("");
    rows(
        db,
        "SELECT d.spec FROM fleet_documents d WHERE d.name<>?1 AND NOT EXISTS (SELECT 1 FROM revisions r WHERE r.fleet=d.name AND r.spec=d.spec)",
        [fleet],
        |r| r.get(0),
    )
}
