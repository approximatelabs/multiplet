//! The node database's lookup indexes, and how to add them to a live node.
//!
//! Per-fleet operations and events queries use these indexes to avoid full table
//! scans. A cold scan can hold the writer lock while reading the database from disk.
//!
//! Creating an index holds the SQLite and node writer locks for the full build.
//! The builder warms the indexed columns using a read-only WAL connection first to
//! shorten the time other writers wait.

/// indexes.INDEXES: the lookup indexes and the console's control index, after the fleet
/// console summaries' table (`DOCUMENTS`).
pub const INDEXES: &str = r###"
CREATE INDEX IF NOT EXISTS fleets_by_uid ON fleets(uid);
CREATE INDEX IF NOT EXISTS fleets_console ON fleets(seq,name,uid,generation,active_seconds,created,workspace,error);
CREATE INDEX IF NOT EXISTS node_request_owners ON node_requests(fleet)
 WHERE kind='create' AND status!='withdrawn' AND fleet IS NOT NULL;
CREATE INDEX IF NOT EXISTS start_errors ON operations(fleet, updated DESC) WHERE kind='start' AND error IS NOT NULL;
CREATE INDEX IF NOT EXISTS operations_by_fleet ON operations(fleet,kind,status);
CREATE INDEX IF NOT EXISTS operations_by_kind ON operations(kind,status);
CREATE INDEX IF NOT EXISTS events_by_fleet ON events(fleet,seq);
CREATE INDEX IF NOT EXISTS events_by_kind ON events(kind,seq);
CREATE INDEX IF NOT EXISTS events_by_fleet_kind ON events(fleet,kind,seq);
CREATE INDEX IF NOT EXISTS affected_by_fleet ON provider_affected(fleet);
CREATE INDEX IF NOT EXISTS builds_by_submitter ON builds(submitted_by) WHERE submitted_by IS NOT NULL;
CREATE INDEX IF NOT EXISTS control_by_owner ON control_outbox(json_extract(body,'$.owner'))
 WHERE json_extract(body,'$.owner') IS NOT NULL;
CREATE INDEX IF NOT EXISTS console_control ON control_outbox(scope,json_object('requested', json_extract(body,'$.requested'),'constraints', json_extract(body,'$.constraints'),'budget', json_object('ceiling_seconds', json_extract(body,'$.budget.ceiling_seconds'))));
CREATE INDEX IF NOT EXISTS outbox_unapplied ON control_outbox(scope) WHERE published_sequence<sequence OR applied_sequence<sequence;
CREATE INDEX IF NOT EXISTS outbox_unpublished_stops ON control_outbox(scope) WHERE json_extract(body,'$.requested')='stopped' AND json_type(body,'$.stopped_at') IS NULL;
"###;

/// Each fleet's document and the fleet console summaries made from it (a table, two views
/// and the triggers that keep the table). A fleet's document is its revision,
/// `revisions(name, generation)`; every reader selects it from `fleet_documents`. A change
/// of document writes the next revision and then the row's generation, so the summary is
/// made again when the generation is written.
pub const DOCUMENTS: &str = r###"
CREATE VIEW IF NOT EXISTS fleet_documents AS
 SELECT f.seq, f.name, f.generation, r.spec AS spec
 FROM fleets f LEFT JOIN revisions r ON r.fleet=f.name AND r.generation=f.generation;

CREATE TABLE IF NOT EXISTS fleet_console_specs(seq INTEGER PRIMARY KEY, summary TEXT NOT NULL);
CREATE VIEW IF NOT EXISTS fleet_console_documents AS
 SELECT seq, json_object('state',json_extract(spec,'$.spec.state'),
    'lifetime',json_extract(spec,'$.spec.lifetime'),
    'agents',json_array_length(spec,'$.spec.agents'), 'vms',json_array_length(spec,'$.spec.vms'),
    'models',(SELECT json_group_array(model) FROM (
        SELECT model FROM (
            SELECT -1 AS position, json_extract(spec,'$.spec.model.profile') AS model
            UNION ALL
            SELECT a.key, json_extract(a.value,'$.model')
              FROM json_each(f.spec,'$.spec.agents') a WHERE json_extract(a.value,'$.model') > ''
        ) GROUP BY model ORDER BY min(position)
    ))) AS summary FROM fleet_documents f;

CREATE TRIGGER IF NOT EXISTS console_spec_insert AFTER INSERT ON fleets BEGIN
    INSERT INTO fleet_console_specs SELECT * FROM fleet_console_documents WHERE seq=NEW.seq
      ON CONFLICT(seq) DO UPDATE SET summary=excluded.summary;
END;

CREATE TRIGGER IF NOT EXISTS console_spec_update AFTER UPDATE OF generation ON fleets BEGIN
    INSERT INTO fleet_console_specs SELECT * FROM fleet_console_documents WHERE seq=NEW.seq
      ON CONFLICT(seq) DO UPDATE SET summary=excluded.summary;
END;

CREATE TRIGGER IF NOT EXISTS console_spec_delete AFTER DELETE ON fleets BEGIN
    DELETE FROM fleet_console_specs WHERE seq=OLD.seq;
END;
"###;

/// `DOCUMENTS` on `db`, in the caller's transaction: made where missing on a new database.
pub fn documents(db: &Database) -> Result<()> {
    db.executescript(DOCUMENTS)
}

/// The lifecycle record's indexes (`phases::maybe_active`): the few fleets that may not be
/// settled or not stopped, found without reading every fleet's row. Made where the
/// fleet's row has its lifecycle columns (`lifecycle_script`).
pub const LIFECYCLE_INDEXES: &str = r###"
CREATE INDEX IF NOT EXISTS fleets_asked ON fleets(seq) WHERE intent IS NOT NULL AND (json_extract(intent,'$.requested') IS NOT 'stopped' OR json_extract(intent,'$.effective') IS NOT 'stopped' OR json_type(intent,'$.constraints."cleanup-pending"') IS NOT NULL);
CREATE INDEX IF NOT EXISTS fleets_by_stop ON fleets(json_extract(intent,'$.stopped_at'));
CREATE INDEX IF NOT EXISTS fleets_headless ON fleets(seq) WHERE intent IS NULL;
CREATE INDEX IF NOT EXISTS fleets_unsettled ON fleets(seq) WHERE observed IS NOT 'stopped' OR job IS NOT NULL;
CREATE INDEX IF NOT EXISTS operations_unfinished ON operations(status,fleet) WHERE status IN ('pending','queued','running','retry');
CREATE INDEX IF NOT EXISTS stops_by_time ON operations(kind,updated,fleet);
CREATE INDEX IF NOT EXISTS fleets_recovery_failed ON fleets(seq) WHERE recovery IS NOT NULL AND instr(recovery,'"failed"')>0;
"###;

/// `LIFECYCLE_INDEXES` where the fleet's row has every column they index, else nothing: a
/// database this release has not opened yet (a deploy builds indexes before the new node
/// starts) gets them once the node's first open has brought its row to this release.
pub fn lifecycle_script(db: &Database) -> Result<&'static str> {
    for column in ["observed", "job", "intent", "recovery"] {
        if db.first("SELECT 1 FROM pragma_table_info('fleets') WHERE name=?", &[text(column)])?.is_none() {
            return Ok("");
        }
    }
    Ok(LIFECYCLE_INDEXES)
}

/// ``_TABLES``: each indexed table, the columns its prewarm reads, and its indexes.
pub const TABLES: &[(&str, &str, &[&str])] = &[
    ("node_requests", "fleet,kind,status", &["node_request_owners"]),
    ("operations", "fleet,kind,status", &["operations_by_fleet", "operations_by_kind", "start_errors"]),
    ("events", "fleet,kind", &["events_by_fleet", "events_by_kind", "events_by_fleet_kind"]),
    ("fleets", "name", &["fleets_by_uid", "fleets_console"]),
    ("control_outbox", "body", &["console_control", "control_by_owner", "outbox_unapplied", "outbox_unpublished_stops"]),
    ("provider_affected", "fleet", &["affected_by_fleet"]),
    ("builds", "submitted_by", &["builds_by_submitter"]),
];

pub const NAMES: &[&str] = &[
    "node_request_owners",
    "operations_by_fleet", "operations_by_kind", "start_errors",
    "events_by_fleet", "events_by_kind", "events_by_fleet_kind",
    "fleets_by_uid", "fleets_console",
    "console_control", "control_by_owner", "outbox_unapplied", "outbox_unpublished_stops", "affected_by_fleet", "builds_by_submitter",
    "fleets_asked", "fleets_by_stop", "fleets_headless", "fleets_unsettled", "operations_unfinished", "stops_by_time", "fleets_recovery_failed",
];

// A prewarm pass this fast read from the page cache.
pub const PREWARM_CACHED_S: f64 = 1.0;
use crate::{
    storage::{text, Database},
    Error, Result,
};
use std::{fs::OpenOptions, path::Path, time::Instant};
pub fn missing(db: &Database) -> Result<Vec<&'static str>> {
    let present = db.rows("SELECT name FROM sqlite_master WHERE type='index'", &[])?;
    let lifecycle = !lifecycle_script(db)?.is_empty();
    Ok(NAMES
        .iter()
        .copied()
        .filter(|n| lifecycle || !LIFECYCLE_INDEXES.contains(&format!(" {n} ON ")))
        .filter(|n| !present.iter().any(|r| r.columns[0].1 == text(n)))
        .collect())
}
pub fn prewarm(path: &Path) -> Result<()> {
    let uri = format!("file:{}?mode=ro", path.display());
    let db = Database::open(Path::new(&uri), true, 30.0, true)?;
    // Only the tables whose indexes are missing are read.
    let read = (|| {
        let needed = missing(&db)?;
        for (table, cols, names) in TABLES {
            if names.iter().all(|n| !needed.contains(n)) {
                continue;
            }
            db.drain(&format!("SELECT {cols} FROM {table} NOT INDEXED"))?;
        }
        Ok(())
    })();
    db.close()?;
    read
}
pub fn writer_lock<T>(root: &Path, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let path = root.join("writer.lock");
    let f = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|e| Error::io(e, Some(&path)))?;
    kernel::fs::flock(&f, libc::LOCK_EX)?;
    let result = run();
    kernel::fs::flock(&f, libc::LOCK_UN)?;
    result
}
pub trait Clock {
    fn monotonic(&self) -> f64;
}
pub struct Monotonic(Instant);
impl Monotonic {
    pub fn new() -> Self {
        Self(Instant::now())
    }
}
impl Clock for Monotonic {
    fn monotonic(&self) -> f64 {
        self.0.elapsed().as_secs_f64()
    }
}
pub fn build(root: &Path) -> Result<f64> {
    build_with(root, |f| writer_lock(root, f), &Monotonic::new())
}
pub fn build_with(
    root: &Path,
    lock: impl FnOnce(&mut dyn FnMut() -> Result<f64>) -> Result<f64>,
    clock: &dyn Clock,
) -> Result<f64> {
    let path = root.join("control.sqlite");
    let db = Database::open(&path, false, 30.0, true)?;
    let absent = missing(&db);
    db.close()?;
    if absent?.is_empty() {
        return Ok(0.);
    }
    for _ in 0..3 {
        let start = clock.monotonic();
        prewarm(&path)?;
        if clock.monotonic() - start < PREWARM_CACHED_S {
            break;
        }
    }
    lock(&mut || {
        let start = clock.monotonic();
        let db = Database::open(&path, false, 30.0, true)?;
        let result = (|| {
            documents(&db)?;
            if !missing(&db)?.is_empty() {
                db.executescript(INDEXES)?;
                db.executescript(lifecycle_script(&db)?)?;
            }
            db.commit()
        })();
        db.close()?;
        result?;
        Ok(clock.monotonic() - start)
    })
}
// map: held -> bin/indexes.rs::main::held
