//! SQLite owns intent and events; the provider owns observed execution state.

pub const SCHEMA: &str = r###"
CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS fleets(
 seq INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE NOT NULL, uid TEXT NOT NULL,
 generation INTEGER NOT NULL, observed_generation INTEGER NOT NULL DEFAULT 0,
 active_seconds REAL NOT NULL DEFAULT 0,
 accounted_at REAL, prepared INTEGER NOT NULL DEFAULT 0, error TEXT,
 created REAL NOT NULL, updated REAL NOT NULL, workspace TEXT, status_note TEXT,
 observed TEXT NOT NULL DEFAULT 'stopped', job TEXT, projected_seq INTEGER, projected_format INTEGER, intent TEXT, recovery TEXT, start_cancels TEXT, stages TEXT, placement TEXT);
CREATE TABLE IF NOT EXISTS revisions(fleet TEXT, generation INTEGER, spec TEXT, at REAL,
 PRIMARY KEY(fleet,generation));
CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY AUTOINCREMENT, fleet TEXT,
 kind TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS operations(id TEXT PRIMARY KEY, request_key TEXT UNIQUE,
 fingerprint TEXT NOT NULL, fleet TEXT, kind TEXT NOT NULL, payload TEXT NOT NULL,
 status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, result TEXT, error TEXT, context TEXT,
 created REAL NOT NULL, updated REAL NOT NULL);
CREATE TABLE IF NOT EXISTS identities(fleet TEXT, kind TEXT, name TEXT, retired INTEGER DEFAULT 0,
 PRIMARY KEY(fleet,kind,name));
CREATE TABLE IF NOT EXISTS project_changes(seq INTEGER PRIMARY KEY AUTOINCREMENT,
 fleet TEXT NOT NULL, stream TEXT NOT NULL, record TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS project_changes_by_fleet ON project_changes(fleet,seq);
-- Standalone image-build queue. A build is keyed by its content
-- tag (base+setup+config), so two fleets -- or a build-submission -- needing the
-- same tag converge on ONE row and the build VM runs once. This is a separate
-- lifecycle from a fleet (queued/building/built/failed/evicted); it
-- is deliberately NOT per-fleet, so it does not participate in project journaling.
-- `seed` is the JSON `{volume: {digest, mount}}` of the dataset versions
-- the build VM mounts read-only (the seeded volumes of the fleet whose mounts its
-- setup.sh names), so a setup that reads seed files (e.g. baking a baseline DB)
-- works at build time; they are also hashed into the content tag so different
-- seeds resolve to different tags. Nullable (no seed).
-- `attempts` counts capped retries after a transient build failure.
-- A placement refusal leaves the retry budget intact. Fresh builds start at 0.
CREATE TABLE IF NOT EXISTS builds(
 tag TEXT PRIMARY KEY, image TEXT NOT NULL, base TEXT NOT NULL, setup TEXT,
 seed TEXT, config TEXT NOT NULL, phase TEXT NOT NULL, error TEXT,
 workspace TEXT NOT NULL, submitted_by TEXT, operation_id TEXT,
 attempts INTEGER NOT NULL DEFAULT 0, size_mib INTEGER,
 created REAL NOT NULL, updated REAL NOT NULL);
-- Node API idempotency records. One row per caller request_id (a UUID);
-- the same id with the same body returns ``response``; a different body is a
-- conflict. ``target`` holds what the operation-status read needs (target
-- generation, controller operation id). Not journaled into project_changes: it
-- is a node-API concern, not fleet history. ``fleet`` is NULL for builds/assets.
CREATE TABLE IF NOT EXISTS node_requests(
 request_id TEXT PRIMARY KEY, fleet TEXT, kind TEXT NOT NULL, body_sha256 TEXT NOT NULL,
 status TEXT NOT NULL, response TEXT, target TEXT, error TEXT,
 created REAL NOT NULL, updated REAL NOT NULL);
CREATE INDEX IF NOT EXISTS node_requests_by_fleet ON node_requests(fleet,created);
CREATE TABLE IF NOT EXISTS control_outbox(scope TEXT PRIMARY KEY, workspace TEXT NOT NULL,
 sequence INTEGER NOT NULL, body TEXT NOT NULL, applied_sequence INTEGER NOT NULL DEFAULT 0, published_sequence INTEGER NOT NULL DEFAULT 0);
"###;

// Released stopped fleets whose project_changes rows were retired:
// through which journal seq, after which verified archive, and what was deleted. From
// then on the fleet's history files, not the journal, are its record. An existing
// database of this schema version gets it without a version change (_ensure_indexes).
/// Last answer from each model profile's provider and the agents it affects.
pub const PROVIDER_ANSWERS: &str = r###"
CREATE TABLE IF NOT EXISTS provider_answers(profile TEXT PRIMARY KEY, at REAL NOT NULL,
 status INTEGER, since REAL, unused REAL);
CREATE TABLE IF NOT EXISTS provider_affected(profile TEXT, fleet TEXT, agent TEXT, last_seen REAL NOT NULL,
 PRIMARY KEY(profile,fleet,agent));
CREATE TRIGGER IF NOT EXISTS provider_cleared AFTER UPDATE OF status ON provider_answers
 WHEN OLD.status IS NOT NULL AND NEW.status IS NULL BEGIN
 DELETE FROM provider_affected WHERE profile=NEW.profile; END;
"###;
pub const RETIRED: &str = r###"
CREATE TABLE IF NOT EXISTS retired_records(fleet TEXT PRIMARY KEY, through INTEGER NOT NULL,
 source TEXT NOT NULL, at REAL NOT NULL, done REAL, changes INTEGER NOT NULL DEFAULT 0,
 requests INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0);
-- The retirements under way, which retention reads every pass: not every one ever made.
CREATE INDEX IF NOT EXISTS retired_unfinished ON retired_records(at, fleet) WHERE done IS NULL;
"###;

// The project-journaling triggers are created in code (they depend on the live
// column list of each table) rather than in SCHEMA. Only these per-fleet tables
// journal their changes into project_changes.
pub const _JOURNALED: &[&str] = &[
    "revisions",
    "events",
    "operations",
    "identities",
];

// Schema 14 derives the lifecycle phase from the record (store::phases).
pub const VERSION: i64 = 14;

// Writer-lock turn-taking between the reconciler and other threads of a process.
pub const LOCK_YIELD_S: f64 = 5.0;

// Anything that waits for, or holds, the writer lock (or one SQLite transaction)
// longer than this is logged with its call site: stalls over 1 s are treated as bugs,
// and the holder must be nameable while it holds.
pub const LOCK_SLOW_S: f64 = 1.0;

pub const TRANSACTION_SLOW_S: f64 = 1.0;

// The last thread of this process to hold the lock, and from when to when (UTC).
// A slow waiter logs it: if that hold ended just now it was the blocker, and its
// own "held"/"holding" lines name the work; if it ended long before, another
// process (an operator CLI) held the lock.

pub const GROUP_COMMIT_TIMEOUT_S: f64 = 30.0;

pub use hostbase::doc::encode;
pub fn read_json(path: &Path, default: serde_json::Value) -> Result<serde_json::Value> {
    match hostbase::system::read(path) {
        Ok(v) => Ok(v.unwrap_or(default)),
        Err(e) if e.is_os() || e.is_value() => Ok(default),
        Err(e) => Err(e),
    }
}
pub fn atomic_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    hostbase::system::atomic_json(&hostbase::system::lexical(path),value)
}

use crate::{doc, Error, Result};
use rusqlite::{types::{Value, ValueRef}, Batch, Connection, OpenFlags, Row as SqlRow, Statement};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};

pub fn db_error(e: rusqlite::Error) -> Error {
    let mut class = "DatabaseError";
    if let Some(code) = e.sqlite_error_code() {
        use rusqlite::ErrorCode::*;
        class = match code {
            ConstraintViolation | TypeMismatch => "IntegrityError",
            DatabaseCorrupt | NotADatabase => "DatabaseCorrupt",
            OutOfMemory => "OutOfMemory",
            TooBig => "DataError",
            ApiMisuse | ParameterOutOfRange => "InterfaceError",
            _ => "DatabaseError",
        };
    }
    let msg = match &e {
        rusqlite::Error::SqliteFailure(_, Some(msg))
        | rusqlite::Error::SqlInputError { msg, .. } => msg.clone(),
        _ => e.to_string(),
    };
    Error::new(class, msg)
}
/// SQL rows retain column order and SQLite BLOBs with case-insensitive name lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub columns: Vec<(String, Value)>,
}
impl Row {
    pub fn get(&self, name: &str) -> Result<&Value> {
        self.columns
            .iter()
            .find(|(k, _)| k == name || k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
            .ok_or_else(|| Error::index("No item with that key"))
    }
    pub fn index(&self, i: usize) -> Result<&Value> {
        self.columns
            .get(i)
            .map(|(_, v)| v)
            .ok_or_else(|| Error::index("column index out of range"))
    }
}
fn bind(stmt: &mut Statement<'_>, args: &[Value]) -> Result<()> {
    let count = stmt.parameter_count();
    if count != args.len() {
        return Err(db_error(rusqlite::Error::InvalidParameterCount(args.len(), count)));
    }
    for (index, value) in (1..).zip(args) {
        stmt.raw_bind_parameter(index, value).map_err(db_error)?;
    }
    Ok(())
}

/// Whether a statement's first word, past comments, is one of `keywords`.
fn opens(sql: &str, keywords: &[&str]) -> bool {
    let mut start = sql;
    loop {
        start = start.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';');
        if let Some(comment) = start.strip_prefix("--") {
            start = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = start.strip_prefix("/*") {
            start = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            break;
        }
    }
    keywords.iter().any(|keyword| start.get(..keyword.len()).is_some_and(|s| s.eq_ignore_ascii_case(keyword)))
}

fn column(row: &SqlRow<'_>, index: usize) -> Result<Value> {
    let value = row.get_ref(index).map_err(db_error)?;
    if let ValueRef::Text(text) = value {
        return std::str::from_utf8(text)
            .map(|s| Value::Text(s.to_owned()))
            .map_err(|e| Error::new("DatabaseError", e.to_string()));
    }
    Ok(value.into())
}

pub struct Database {
    db: Connection,
    implicit_transactions: bool,
    /// How many `connect`s made inside another are running on this connection as part of
    /// its transaction (their savepoints are numbered by it).
    joined: Cell<u32>,
    /// The node state directory whose writer lock guards this database (a store's
    /// connection); none for a database opened on its own.
    guarded: Option<PathBuf>,
    /// This connection's own hold on that lock, for the transaction it is writing.
    writing: RefCell<Option<WriterHeld>>,
}
impl Database {
    pub fn read_only(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW)
            .map_err(db_error)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(db_error)?;
        crate::phases::register(&db).map_err(db_error)?;
        Ok(Self { db, implicit_transactions: false, joined: Cell::new(0), guarded: None, writing: RefCell::new(None) })
    }

    /// Open, read-only, a database another process may have open, with its schema version
    /// (`user_version`). A reader that arrives while the last writer closes the log is
    /// refused for a moment (a file locking failure): it asks again for up to ten seconds.
    pub fn read_only_with_version(path: &Path) -> Result<(Self, i64)> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)?;
        let _ = db.busy_timeout(Duration::from_secs(5));
        crate::phases::register(&db).map_err(db_error)?;
        let mut retries = 20;
        let version = loop {
            match db.query_row("PRAGMA user_version", [], |r| r.get(0)) {
                Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::FileLockingProtocolFailed) && retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(Duration::from_millis(500));
                }
                result => break result.map_err(db_error)?,
            }
        };
        Ok((Self { db, implicit_transactions: false, joined: Cell::new(0), guarded: None, writing: RefCell::new(None) }, version))
    }
    /// Whether the database has a table of this name.
    pub fn has_table(&self, name: &str) -> Result<bool> {
        self.db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)", [name], |r| r.get(0)).map_err(db_error)
    }
    /// Whether the database holds nothing: no table has a row (`or_any_table`: it has no
    /// table at all). What an interrupted first install leaves.
    pub fn holds_nothing(&self, or_any_table: bool) -> Result<bool> {
        let mut statement = self.db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*'").map_err(db_error)?;
        let tables = statement.query_map([], |r| r.get::<_, String>(0)).map_err(db_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)?;
        for table in tables {
            let quoted = table.replace('"', "\"\"");
            if or_any_table || self.db.query_row(&format!("SELECT EXISTS (SELECT 1 FROM \"{quoted}\")"), [], |r| r.get::<_, bool>(0)).map_err(db_error)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    /// Whether the database answers a read.
    pub fn answers(&self) -> Result<()> {
        self.db.query_row("SELECT 1", [], |_| Ok(())).map_err(db_error)
    }

    /// The node normally uses timeout=30. Read-only prewarm uses a file: URI.
    pub fn open(path: &Path, uri: bool, timeout: f64, implicit_transactions: bool) -> Result<Self> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if uri {
            flags |= OpenFlags::SQLITE_OPEN_URI
        }
        let db = Connection::open_with_flags(path, flags).map_err(db_error)?;
        crate::phases::register(&db).map_err(db_error)?;
        db.busy_timeout(Duration::from_millis((timeout * 1000.0) as u64))
            .map_err(db_error)?;
        db.pragma_update(None, "secure_delete", "ON")
            .map_err(db_error)?;
        Ok(Self {
            db,
            implicit_transactions,
            joined: Cell::new(0),
            guarded: None,
            writing: RefCell::new(None),
        })
    }
    pub fn close(self) -> Result<()> {
        self.db.close().map_err(|(_, e)| db_error(e))
    }
    /// A write transaction begins. On a store's connection it holds the database's writer
    /// lock from here until it ends, beside whatever its caller holds: no write is made
    /// without the lock, and no transaction outlives it.
    fn begin(&self, statement: &str) -> Result<()> {
        if let Some(root) = &self.guarded {
            let held = hold(root, &MONITOR)?;
            *self.writing.borrow_mut() = Some(held);
        }
        self.db.execute_batch(statement).map_err(db_error).inspect_err(|_| drop(self.writing.take()))
    }
    /// No transaction is open on this connection: the lock it took for one is given back.
    fn ended(&self) -> Result<()> {
        self.writing.take().map_or(Ok(()), WriterHeld::release)
    }
    /// The lock for what writes outside a transaction (a schema statement, a script).
    fn alone(&self) -> Result<Option<WriterHeld>> {
        self.guarded.as_ref().map(|root| hold(root, &MONITOR)).transpose()
    }
    pub fn commit(&self) -> Result<()> {
        if !self.db.is_autocommit() {
            self.db.execute_batch("COMMIT").map_err(db_error)?
        }
        self.ended()
    }
    /// Begin a write transaction now (the body that follows decides on what it has just
    /// read, so no other writer may come between). Inside a transaction that is already
    /// writing there is nothing to begin.
    pub fn begin_immediate(&self) -> Result<()> {
        if self.db.is_autocommit() {
            self.begin("BEGIN IMMEDIATE")?;
        }
        Ok(())
    }
    /// Run `f` for a `connect` made inside another on this connection.
    ///
    /// While the outer one has written nothing, the inner one is a transaction of its own:
    /// what it writes is committed when it returns. Once the outer one is writing, the
    /// inner one is part of that transaction: it reads what the outer wrote, and what it
    /// writes commits or rolls back with the outer; a savepoint keeps its own failure from
    /// undoing more than its own writes.
    fn joined<T>(&self, f: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
        if self.db.is_autocommit() {
            return match f(self) {
                Ok(value) => match self.commit() {
                    Ok(()) => Ok(value),
                    Err(e) => {
                        self.rollback()?;
                        Err(e)
                    }
                },
                Err(e) => {
                    self.rollback()?;
                    Err(e)
                }
            };
        }
        let depth = self.joined.get();
        self.joined.set(depth + 1);
        let result = (|| {
            self.db.execute_batch(&format!("SAVEPOINT joined_{depth}")).map_err(db_error)?;
            match f(self) {
                Ok(value) => {
                    self.db.execute_batch(&format!("RELEASE joined_{depth}")).map_err(db_error)?;
                    Ok(value)
                }
                Err(e) => {
                    // The outer transaction may have been rolled back whole by the failure.
                    if !self.db.is_autocommit() {
                        self.db.execute_batch(&format!("ROLLBACK TO joined_{depth}; RELEASE joined_{depth}")).map_err(db_error)?;
                    }
                    Err(e)
                }
            }
        })();
        self.joined.set(depth);
        result
    }
    /// The bytes of the database file that hold nothing (its free pages).
    pub fn free_bytes(&self) -> Result<i64> {
        let pragma = |name: &str| self.db.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0)).map_err(db_error);
        Ok(pragma("freelist_count")? * pragma("page_size")?)
    }
    pub fn rollback(&self) -> Result<()> {
        if !self.db.is_autocommit() {
            self.db.execute_batch("ROLLBACK").map_err(db_error)?
        }
        self.ended()
    }
    raw! {
    pub fn executescript(&self, sql: &str) -> Result<()> {
        if self.implicit_transactions {
            self.commit()?;
        }
        let held = self.alone()?;
        let result = self.db.execute_batch(sql).map_err(db_error);
        result.and(held.map_or(Ok(()), WriterHeld::release))
    }
    }
    raw! {
    pub fn connection(&self) -> &Connection {
        &self.db
    }
    }
    raw! {
    /// The connection for a write in the caller's transaction: one is begun before the
    /// first write, as `execute` does, so the write commits with the rest of the body (a
    /// write through the bare connection would commit on its own, its own fsync, and a
    /// failure after it would leave it behind).
    pub fn writing(&self) -> Result<&Connection> {
        if self.implicit_transactions && self.db.is_autocommit() {
            self.begin("BEGIN")?;
        }
        Ok(&self.db)
    }
    }
    fn prepare(&self, sql: &str) -> Result<Option<Statement<'_>>> {
        let mut batch = Batch::new(&self.db, sql);
        let Some(stmt) = batch.next().map_err(db_error)? else {
            return Ok(None);
        };
        if !matches!(batch.next(), Ok(None)) {
            return Err(Error::new("ProgrammingError", "You can only execute one statement at a time."));
        }
        if self.implicit_transactions && self.db.is_autocommit() && opens(sql, &["INSERT", "UPDATE", "DELETE", "REPLACE"]) {
            self.begin("BEGIN")?;
        }
        Ok(Some(stmt))
    }

    raw! {
    pub fn execute(&self, sql: &str, args: &[Value]) -> Result<usize> {
        let Some(mut stmt) = self.prepare(sql)? else { return Ok(0) };
        let schema = self.db.is_autocommit() && opens(sql, &["CREATE", "DROP", "ALTER"]);
        let held = if schema { self.alone()? } else { None };
        bind(&mut stmt, args)?;
        let result = stmt.raw_query().next().map(drop).map_err(db_error);
        result.and(held.map_or(Ok(()), WriterHeld::release))?;
        Ok(self.db.changes() as usize)
    }
    }

    raw! {
    pub fn rows(&self, sql: &str, args: &[Value]) -> Result<Vec<Row>> {
        let Some(mut stmt) = self.prepare(sql)? else { return Ok(vec![]) };
        bind(&mut stmt, args)?;
        let names: Vec<_> = stmt.column_names().into_iter().map(str::to_owned).collect();
        let mut rows = stmt.raw_query();
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(db_error)? {
            let columns = names.iter().enumerate()
                .map(|(index, name)| Ok((name.clone(), column(row, index)?)))
                .collect::<Result<_>>()?;
            out.push(Row { columns });
        }
        Ok(out)
    }
    }

    raw! {
    pub fn first(&self, sql: &str, args: &[Value]) -> Result<Option<Value>> {
        let Some(mut stmt) = self.prepare(sql)? else { return Ok(None) };
        bind(&mut stmt, args)?;
        let mut rows = stmt.raw_query();
        rows.next().map_err(db_error)?.map(|row| column(row, 0)).transpose()
    }
    }
}
/// The columns an operation's change journals: what changes after it is queued. Its
/// inputs (payload, context) are journaled once, when it is queued; a copy at every status
/// change wrote the operation's whole row (the fleet document with it) three times more.
const OPERATION_CHANGE: &[&str] = &["id", "fleet", "kind", "status", "attempts", "result", "error", "updated"];

/// The journaling triggers (name, `CREATE TRIGGER` text as SQLite keeps it) of the tables
/// this database has.
fn journal_triggers(db: &Database) -> Result<Vec<(String, String)>> {
    let mut names = db.db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND typeof(name)='text'").map_err(db_error)?;
    let tables = names.query_map([], |r| r.get::<_, String>(0)).map_err(db_error)?
        .collect::<rusqlite::Result<std::collections::HashSet<_>>>().map_err(db_error)?;
    let mut triggers = vec![];
    for &table in _JOURNALED {
        if !tables.contains(table) {
            continue;
        }
        let mut statement = db.db.prepare(&format!("PRAGMA table_info({table})")).map_err(db_error)?;
        let columns = statement.query_map([], |r| r.get::<_, String>(1)).map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)?;
        let pairs = |only: Option<&[&str]>| {
            columns.iter().filter(|c| only.is_none_or(|o| o.contains(&c.as_str())))
                .map(|c| format!("'{c}',NEW.{c}")).collect::<Vec<_>>().join(",")
        };
        let actions: &[(&str, Option<&[&str]>)] = match table {
            "operations" => &[("INSERT", None), ("UPDATE", Some(OPERATION_CHANGE))],
            "identities" => &[("INSERT", None), ("UPDATE", None)],
            _ => &[("INSERT", None)],
        };
        for &(action, only) in actions {
            let name = format!("project_{table}_{}", action.to_lowercase());
            let sql = format!("CREATE TRIGGER {name} AFTER {action} ON {table} WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'{table}',json_object({})); END", pairs(only));
            triggers.push((name, sql));
        }
    }
    Ok(triggers)
}
pub fn project_triggers(db: &Database) -> Result<()> {
    for (_, sql) in journal_triggers(db)? {
        db.execute(&sql, &[])?;
    }
    Ok(())
}
/// Replace journaling triggers that differ from this release's definitions. Idempotent.
fn replace_journal_triggers(db: &Database) -> Result<bool> {
    let mut replaced = false;
    for (name, sql) in journal_triggers(db)? {
        if db.first("SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?", &[text(&name)])? != Some(text(&sql)) {
            db.execute(&format!("DROP TRIGGER IF EXISTS {name}"), &[])?;
            db.execute(&sql, &[])?;
            replaced = true;
        }
    }
    Ok(replaced)
}
pub fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}
static INDEXED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
thread_local! {
    static THREAD_DBS:RefCell<HashMap<(u32,PathBuf),Database>>=RefCell::new(HashMap::new());
    /// The databases whose writer lock this thread holds. The lock is taken once, shared
    /// by all that ask for it on the thread, and given back when the last of them lets go.
    static WRITERS:RefCell<HashMap<PathBuf,Holding>>=RefCell::default();
    /// The connection each `connect` now running on this thread works on, by database. A
    /// `connect` made inside another finds the outer one's here and joins it.
    static ACTIVE:RefCell<HashMap<(u32,PathBuf),std::rc::Rc<Database>>>=RefCell::new(HashMap::new());
    static DEFERRED:Cell<bool>=const{Cell::new(false)};
}
pub fn deferred_durability_on() -> bool {
    DEFERRED.get()
}
#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    /// Made only by `open` (and `new`, which opens) or `unopened`: a store is never built by
    /// hand, so every program's store brought its database to this release first.
    _opened: (),
}

/// True when `db` is of this schema version; false when it is empty (no table yet); else
/// the error saying which release can read it.
fn current_schema(db: &Database) -> Result<bool> {
    let version: i64 = db.db.query_row("PRAGMA user_version", [], |row| row.get(0)).map_err(db_error)?;
    if version == VERSION {
        return Ok(true);
    }
    if (1..VERSION).contains(&version) {
        return Err(Error::new("Runtime", format!("database is of schema version {version}, not the current schema version {VERSION}; upgrading from an earlier one is no longer supported")));
    }
    if version != 0 || db.first("SELECT 1 FROM sqlite_master WHERE type='table'", &[])?.is_some() {
        return Err(Error::new("Runtime", "database does not match the current schema"));
    }
    Ok(false)
}
/// True when `db` lacks non-index schema objects (tables, views, triggers) expected by this
/// release or has stale trigger definitions. Read-only, O(1) against `sqlite_master`.
fn stale_objects(db: &Database) -> Result<bool> {
    let named = |kind: &str, name: &str| -> Result<bool> {
        Ok(db.first("SELECT 1 FROM sqlite_master WHERE type=? AND name=?", &[text(kind), text(name)])?.is_some())
    };
    if !named("table", "provider_answers")?
        || !named("table", "provider_affected")?
        || !named("trigger", "provider_cleared")?
        || !named("table", "retired_records")?
        || !named("view", "fleet_documents")?
    {
        return Ok(true);
    }
    for table in crate::public::TABLES {
        if !named("table", table)? {
            return Ok(true);
        }
    }
    for (name, sql) in journal_triggers(db)? {
        if db.first("SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?", &[text(&name)])? != Some(text(&sql)) {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Idempotently add missing non-index schema objects and update changed journaling triggers
/// under the writer lock. Never builds indexes on filled tables.
fn bring_objects(db: &Database) -> Result<()> {
    db.executescript(PROVIDER_ANSWERS)?;
    db.executescript(crate::public::SCHEMA)?;
    if db.first("SELECT 1 FROM sqlite_master WHERE type='table' AND name='retired_records'", &[])?.is_none() {
        db.executescript(RETIRED)?;
    }
    crate::indexes::documents(db)?;
    replace_journal_triggers(db)?;
    Ok(())
}
/// The `CREATE INDEX` statement of the lookup index `name`.
fn index_statement(name: &str) -> Option<String> {
    let on = format!(" {name} ON ");
    [crate::indexes::INDEXES, crate::indexes::LIFECYCLE_INDEXES, RETIRED]
        .iter()
        .flat_map(|script| script.split(';'))
        .find(|statement| statement.contains(&on))
        .map(|statement| format!("{};", statement.trim()))
}
impl Store {
    /// The store at `root`, its database created with this release's schema where it has
    /// none yet (`multiplet-node init`), then opened (`open`).
    pub fn create(root: &Path) -> Result<Self> {
        Self::with_schema(root, crate::intents::SCHEMA)
    }
    raw! {
    /// `create`, with the intent log's part of the schema given by the caller: for tests
    /// (one that needs no intent log passes none).
    pub fn new(root: &Path, intents_schema: &str) -> Result<Self> {
        Self::with_schema(root, intents_schema)
    }
    }
    fn with_schema(root: &Path, intents_schema: &str) -> Result<Self> {
        let root = hostbase::system::resolve(root)?;
        if let Some(parent) = root.parent() {
            hostbase::system::mkdir_p(parent)?;
        }
        match DirBuilder::new().mode(0o700).create(&root) {
            Err(e) if !root.is_dir() => return Err(Error::io(e, Some(&root))),
            _ => (),
        }
        let store = Self::unopened(root);
        if !store.connect(current_schema)? {
            store.locked(|| store.connect(|db| {
                if current_schema(db)? {
                    return Ok(()); // another process created it first
                }
                db.executescript(&[SCHEMA,RETIRED,PROVIDER_ANSWERS,crate::public::SCHEMA,intents_schema,crate::indexes::DOCUMENTS,crate::indexes::INDEXES].concat())?;
                db.executescript(crate::indexes::lifecycle_script(db)?)?;
                project_triggers(db)?;
                db.execute(&format!("PRAGMA user_version={VERSION}"), &[])?;
                Ok(())
            }))?;
        }
        Self::open(store.root)
    }
    /// The store at `root`: the one way a program opens it. The first open of a database
    /// in a process brings its schema objects to this release (an earlier release's
    /// triggers and views replaced, tables it lacked added), under the writer lock only
    /// when something differs; a database of another schema version is refused here. A
    /// database that is not there is not created. Missing lookup indexes are not built
    /// here (`build_missing_indexes`).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let store = Self::unopened(root.into());
        if !INDEXED.lock().unwrap().contains(&store.root) && store.root.join("control.sqlite").exists() {
            store.upkeep()?;
        }
        Ok(store)
    }
    /// A store whose database is not read: a placeholder a test never opens, and `new`
    /// before the database has a schema to bring.
    pub fn unopened(root: PathBuf) -> Self {
        let root = hostbase::system::resolve(&root).unwrap_or_else(|_| hostbase::system::lexical(&root));
        Self { root, _opened: () }
    }
    fn upkeep(&self) -> Result<()> {
        // Read first: a database that cannot be read or is of another schema version fails
        // here, before any writer lock leaves a file beside it.
        let stale = self.connect(|db| Ok(if current_schema(db)? { Some(stale_objects(db)?) } else { None }))?;
        let Some(stale) = stale else { return Ok(()) };
        if stale {
            if self.holds_writer() {
                return Err(Error::new("Runtime", format!(
                    "{}: the first open in this process found schema objects to refresh while this thread holds the writer lock; open the store before taking it",
                    self.root.display()
                )));
            }
            self.locked(|| self.connect(bring_objects))?;
        }
        INDEXED.lock().unwrap().insert(self.root.clone());
        Ok(())
    }
    /// The lookup indexes this database lacks (a database only ever opened by an earlier
    /// node service), built one at a time, each holding the writer lock for its own build
    /// (logged), after a read-only pass warmed their tables. The build reads the whole
    /// table, so the node runs it once its server answers (`serve`), never at open. A
    /// database with every index changes nothing.
    pub fn build_missing_indexes(&self) -> Result<Vec<(&'static str, f64)>> {
        let path = self.root.join("control.sqlite");
        let missing = self.connect(|db| {
            let mut missing = crate::indexes::missing(db)?;
            if db.first("SELECT 1 FROM sqlite_master WHERE type='index' AND name='retired_unfinished'", &[])?.is_none() {
                missing.push("retired_unfinished");
            }
            Ok(missing)
        })?;
        if missing.is_empty() {
            return Ok(vec![]);
        }
        crate::indexes::prewarm(&path)?;
        let mut built = vec![];
        for name in missing {
            let Some(statement) = index_statement(name) else { continue };
            let held = self.locked(|| {
                let started = std::time::Instant::now();
                self.connect(|db| db.executescript(&statement))?;
                Ok(started.elapsed().as_secs_f64())
            })?;
            eprintln!("control.sqlite: built index {name} holding the writer lock {held:.2}s");
            built.push((name, held));
        }
        Ok(built)
    }
    fn _open(&self) -> Result<Database> {
        let mut db = Database::open(&self.root.join("control.sqlite"), false, 30.0, true)?;
        db.guarded = Some(self.root.clone());
        db.first("PRAGMA journal_mode=WAL", &[])?;
        db.execute("PRAGMA synchronous=FULL", &[])?;
        Ok(db)
    }
    #[track_caller]
    pub fn connect<T>(&self, f: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
        self.connect_with(&MONITOR, f)
    }
    #[track_caller]
    pub fn connect_with<T>(
        &self,
        monitor: &LockMonitor,
        f: impl FnOnce(&Database) -> Result<T>,
    ) -> Result<T> {
        let key = (std::process::id(), self.root.clone());
        // Inside another `connect` on this thread: the same connection, so that this one
        // reads what the outer wrote and never waits on the outer's own write lock.
        if let Some(outer) = ACTIVE.with_borrow(|active| active.get(&key).cloned()) {
            return outer.joined(f);
        }
        let db = std::rc::Rc::new(match THREAD_DBS.with_borrow_mut(|idle| idle.remove(&key)) {
            Some(db) => db,
            None => self._open()?,
        });
        ACTIVE.with_borrow_mut(|active| active.insert(key.clone(), db.clone()));
        /// Takes the connection out of `ACTIVE` when its `connect` ends, however it ends.
        struct Leave<'a>(&'a (u32, PathBuf));
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                ACTIVE.with_borrow_mut(|active| active.remove(self.0));
            }
        }
        let leave = Leave(&key);
        let started = kernel::clock::monotonic();
        let deferred = deferred_durability_on();
        let result = (|| {
            if deferred {
                db.execute("PRAGMA synchronous=NORMAL", &[])?;
            }
            let value = match f(&db) {
                Ok(v) => v,
                Err(e) => {
                    db.rollback()?;
                    return Err(e);
                }
            };
            if let Err(e) = db.commit() {
                db.rollback()?;
                return Err(e);
            }
            if deferred {
                db.execute("PRAGMA synchronous=FULL", &[])?;
            }
            Ok(value)
        })();
        drop(leave);
        let db = std::rc::Rc::try_unwrap(db).map_err(|_| Error::new("Runtime", "a database connection outlived the call it was made for"))?;
        let failed = result.is_err();
        let mut db = Some(db);
        if failed {
            db.take().unwrap().close()?;
        }
        let elapsed = kernel::clock::monotonic() - started;
        let thread = std::thread::current();
        if elapsed > monitor.transaction_slow {
            eprintln!(
                "sqlite transaction: {} took {elapsed:.1}s at {}",
                thread_name(),
                site(std::panic::Location::caller(), 4)
            );
        }
        let value = result?;
        let db = db.unwrap();
        THREAD_DBS.with_borrow_mut(|idle| {
            if idle.contains_key(&key)
                || thread.name() == Some("http")
            {
                return db.close();
            }
            for (_, other) in idle.drain() {
                other.close()?;
            }
            idle.insert(key, db);
            Ok(())
        })?;
        Ok(value)
    }
    pub fn deferred_durability<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                DEFERRED.set(self.0);
            }
        }
        let _restore = Restore(DEFERRED.replace(true));
        f()
    }
    /// Wait until the WAL holding every commit so far is on disk (the process's shared group commit).
    pub fn durable(&self, timeout: Option<f64>) -> Result<()> {
        crate::groupcommit::for_database(&self.root.join("control.sqlite")).wait(timeout.unwrap_or(GROUP_COMMIT_TIMEOUT_S))
    }
    pub fn setting(&self, key: &str, default: serde_json::Value) -> Result<serde_json::Value> {
        match self.connect(|db| db.first("SELECT value FROM settings WHERE key=?", &[text(key)]))? {
            None => Ok(default),
            Some(Value::Text(s)) => doc::loads(&s),
            Some(Value::Blob(b)) => hostbase::doc::loads_bytes(&b),
            Some(v) => Err(Error::type_error(format!(
                "expected JSON text or bytes, got {}",
                match v { Value::Integer(_) => "int", Value::Real(_) => "float", _ => "null" }
            ))),
        }
    }
    pub fn set(&self, key: &str, value: &serde_json::Value) -> Result<()> {
        self.connect(|db|db.execute("INSERT INTO settings VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",&[text(key),text(&encode(value)?)]).map(|_|()))
    }
    pub fn event(&self, fleet: Value, kind: Value, body: &serde_json::Value, at: Value) -> Result<()> {
        self.connect(|db| {
            db.execute(
                "INSERT INTO events(fleet,kind,body,at) VALUES(?,?,?,?)",
                &[fleet, kind, text(&encode(body)?), at],
            )
            .map(|_| ())
        })
    }
    raw! {
    pub fn rows(&self, sql: &str, args: &[Value]) -> Result<Vec<Row>> {
        self.connect(|db| db.rows(sql, args))
    }
    }
    #[track_caller]
    pub fn locked<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.locked_with(&MONITOR, f)
    }
    #[track_caller]
    pub fn locked_with<T>(
        &self,
        monitor: &std::sync::Arc<LockMonitor>,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let held = self.writer_with(monitor)?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        held.release()?;
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
    /// The writer lock held until the guard is released or dropped (``with store.locked():``
    /// across several statements), with the same fairness and slow-hold accounting.
    #[track_caller]
    pub fn writer(&self) -> Result<WriterHeld> {
        self.writer_with(&MONITOR)
    }
    /// Whether this thread holds this database's writer lock.
    pub fn holds_writer(&self) -> bool {
        WRITERS.with_borrow(|held| held.contains_key(&self.root))
    }
    #[track_caller]
    pub fn writer_with(&self, monitor: &std::sync::Arc<LockMonitor>) -> Result<WriterHeld> {
        hold(&self.root, monitor)
    }
}

/// The writer lock of the database at `root` as a thread holds it.
struct Holding {
    file: fs::File,
    /// The guards that share it: callers' (`Store::writer`, `Store::locked`), and a
    /// connection's for the transaction it is writing.
    holders: usize,
    monitor: std::sync::Arc<LockMonitor>,
    ident: usize,
    acquired: f64,
    wall: f64,
    location: &'static std::panic::Location<'static>,
}

/// Hold the writer lock of the database at `root` on this thread: taken (waited for) if
/// the thread holds none, shared if it does.
#[track_caller]
fn hold(root: &Path, monitor: &std::sync::Arc<LockMonitor>) -> Result<WriterHeld> {
    let held = || WriterHeld { root: Some(root.to_owned()), _here: std::marker::PhantomData };
    if WRITERS.with_borrow_mut(|all| all.get_mut(root).map(|holding| holding.holders += 1).is_some()) {
        return Ok(held());
    }
    struct WaitingGuard<'a> {
        monitor: &'a LockMonitor,
        active: bool,
    }
    impl<'a> WaitingGuard<'a> {
        fn enter(monitor: &'a LockMonitor, track: bool) -> Self {
            if track {
                *monitor.waiting.lock().unwrap() += 1;
            }
            Self { monitor, active: track }
        }
        fn leave(&mut self) {
            if self.active {
                self.active = false;
                *self.monitor.waiting.lock().unwrap() -= 1;
                self.monitor.turn.notify_all();
            }
        }
    }
    impl Drop for WaitingGuard<'_> {
        fn drop(&mut self) {
            self.leave();
        }
    }
    let name = thread_name();
    let reconcile = name.ends_with("(reconcile)") || name.ends_with("(lifecycle)");
    let mut waiting = WaitingGuard::enter(monitor, !reconcile);
    let started = kernel::clock::monotonic();
    let lock = root.join("writer.lock");
    let file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&lock)
        .map_err(|e| Error::io(e, Some(&lock)))?;
    if reconcile {
        loop {
            let waited = kernel::clock::monotonic() - started;
            drop(
                monitor
                    .turn
                    .wait_timeout_while(
                        monitor.waiting.lock().unwrap(),
                        Duration::from_secs_f64((LOCK_YIELD_S - waited).max(0.0)),
                        |v| *v != 0,
                    )
                    .unwrap(),
            );
            match kernel::fs::flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
                Err(e) if e.is_blocking() && waited < multiplet_config::get().driver.lock_wait_s => std::thread::sleep(Duration::from_millis(5)),
                Err(e) if e.is_blocking() => return Err(kernel::fs::lock_timeout(&file, &lock, waited).into()),
                other => {
                    other?;
                    break;
                }
            }
        }
    } else {
        let acquired = kernel::fs::flock_within(&file, &lock, libc::LOCK_EX, multiplet_config::lock_wait());
        waiting.leave();
        acquired?;
    }
    let acquired = kernel::clock::monotonic();
    let waited = acquired - started;
    let location = std::panic::Location::caller();
    if waited > monitor.lock_slow {
        kernel::metrics::WRITER_LOCK_SLOW.inc(&["wait"]);
        let site = site(location, 4);
        let last = monitor.state.lock().unwrap().last.clone();
        eprintln!("writer lock: {name} waited {waited:.1}s at {site}; last held in this process by {last}");
    }
    let ident = thread_ident();
    let hold = Hold {
        name: name.clone(),
        acquired,
        next: monitor.lock_slow,
        site: location,
    };
    {
        let mut state = monitor.state.lock().unwrap();
        if let Some((_, old)) = state.holds.iter_mut().find(|(id, _)| *id == ident) {
            *old = hold
        } else {
            state.holds.push((ident, hold))
        }
    }
    let wall = kernel::clock::wall_time();
    monitor.watch_holds()?;
    WRITERS.with_borrow_mut(|all| all.insert(root.to_owned(), Holding { file, holders: 1, monitor: monitor.clone(), ident, acquired, wall, location }));
    Ok(held())
}

/// One holder of a database's writer lock on the thread that made it (`Store::writer`).
/// Released explicitly (errors reported) or on drop; the thread's last gives the lock back.
pub struct WriterHeld {
    /// The database, until the guard is released.
    root: Option<PathBuf>,
    /// The guard belongs to the thread that took it (what the thread holds is counted there).
    _here: std::marker::PhantomData<*const ()>,
}
impl WriterHeld {
    pub fn release(mut self) -> Result<()> {
        self.release_held()
    }
    fn release_held(&mut self) -> Result<()> {
        let Some(root) = self.root.take() else { return Ok(()) };
        let last = WRITERS.with_borrow_mut(|all| {
            let holding = all.get_mut(&root)?;
            holding.holders -= 1;
            if holding.holders == 0 { all.remove(&root) } else { None }
        });
        let Some(Holding { file, monitor, ident, acquired, wall, location, .. }) = last else { return Ok(()) };
        let held = kernel::clock::monotonic() - acquired;
        {
            let mut state = monitor.state.lock().unwrap();
            state.holds.retain(|(id, _)| *id != ident);
            state.last = format!(
                "{} (pid {}) {}Z-{}Z",
                thread_name(),
                std::process::id(),
                _utc(wall),
                _utc(wall + held)
            );
        }
        kernel::fs::flock(&file, libc::LOCK_UN)?;
        if held > monitor.lock_slow {
            kernel::metrics::WRITER_LOCK_SLOW.inc(&["hold"]);
            eprintln!(
                "writer lock: {} held {held:.1}s at {}",
                thread_name(),
                site(location, 4)
            )
        }
        Ok(())
    }
}
impl Drop for WriterHeld {
    fn drop(&mut self) {
        let _ = self.release_held();
    }
}
impl Database {
    pub(crate) fn drain(&self, sql: &str) -> Result<()> {
        let Some(mut stmt) = self.prepare(sql)? else {
            return Ok(());
        };
        bind(&mut stmt, &[])?;
        let mut rows = stmt.raw_query();
        while rows.next().map_err(db_error)?.is_some() {}
        Ok(())
    }
}
pub fn sql_value(v: &serde_json::Value) -> Result<Value> {
    Ok(match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Integer(*b as i64),
        // A number written with a point or an exponent is a float, as it was read.
        serde_json::Value::Number(n) if n.to_string().contains(['.', 'e', 'E']) => Value::Real(n.to_string().parse().unwrap_or(f64::NAN)),
        serde_json::Value::Number(_) => Value::Integer(v.as_i64().ok_or_else(|| {
            Error::new("Overflow", "integer too large to store as an SQLite INTEGER")
        })?),
        serde_json::Value::String(s) => Value::Text(s.clone()),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            return Err(Error::new(
                "ProgrammingError",
                format!(
                    "Error binding parameter 1: type '{}' is not supported",
                    if v.is_array() { "array" } else { "object" }
                ),
            ))
        }
    })
}
pub fn from_sql(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Text(s) => serde_json::Value::String(s.clone()),
        Value::Blob(b) => serde_json::Value::String(String::from_utf8_lossy(b).into_owned()),
        Value::Integer(n) => (*n).into(),
        Value::Real(x) => (*x).into(),
    }
}
impl Row {
    pub fn as_dict(&self) -> serde_json::Value {
        let mut d = serde_json::Map::new();
        for (k, v) in &self.columns {
            d.entry(k.as_str()).or_insert_with(|| from_sql(v));
        }
        d.into()
    }
}

pub fn _utc(wall: f64) -> String {
    let t = wall.floor() as libc::time_t;
    let mut out = std::mem::MaybeUninit::uninit();
    if unsafe { libc::gmtime_r(&t, out.as_mut_ptr()) }.is_null() {
        return "?".into();
    }
    let out = unsafe { out.assume_init() };
    format!("{:02}:{:02}:{:02}", out.tm_hour, out.tm_min, out.tm_sec)
}
/// Where the writer lock was taken: up to `depth` resolved frames outside this module
/// (innermost first), else the caller's location.
fn site(location: &'static std::panic::Location<'static>, depth: usize) -> String {
    let mut sites = vec![];
    backtrace::trace(|frame| {
        backtrace::resolve_frame(frame, |s| {
            let Some(path) = s.filename() else { return };
            let name = s.name().map(|n| format!("{n:#}")).unwrap_or_default();
            if name.starts_with("backtrace::")
                || name.contains("store::storage::")
                || name.starts_with("std::")
                || name.starts_with("core::")
            {
                return;
            }
            sites.push(format!(
                "{}:{} {name}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                s.lineno().unwrap_or(0)
            ));
        });
        sites.len() < depth
    });
    sites.truncate(depth);
    if sites.is_empty() {
        location_site(location)
    } else {
        sites.join(" < ")
    }
}
fn thread_name() -> String {
    std::thread::current().name().unwrap_or("MainThread").into()
}
fn thread_ident() -> usize {
    unsafe { libc::pthread_self() as usize }
}
fn location_site(loc: &std::panic::Location<'_>) -> String {
    format!(
        "{}:{}",
        Path::new(loc.file())
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        loc.line()
    )
}
struct Hold {
    name: String,
    acquired: f64,
    next: f64,
    site: &'static std::panic::Location<'static>,
}
struct HoldState {
    holds: Vec<(usize, Hold)>,
    last: String,
    watch_started: bool,
}
pub struct LockMonitor {
    state: Mutex<HoldState>,
    turn: std::sync::Condvar,
    waiting: Mutex<u64>,
    automatic: bool,
    lock_slow: f64,
    transaction_slow: f64,
}
static MONITOR: LazyLock<std::sync::Arc<LockMonitor>> = LazyLock::new(|| {
    LockMonitor::new(
        LOCK_SLOW_S,
        TRANSACTION_SLOW_S,
        true,
    )
});
impl LockMonitor {
    /// How many ordinary (non-reconcile) writers are waiting for the lock now.
    pub fn waiting(&self) -> u64 {
        *self.waiting.lock().unwrap()
    }
    pub fn new(
        lock_slow: f64,
        transaction_slow: f64,
        automatic: bool,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: Mutex::new(HoldState {
                holds: vec![],
                last: "no thread".into(),
                watch_started: false,
            }),
            turn: std::sync::Condvar::new(),
            waiting: Mutex::new(0),
            automatic,
            lock_slow,
            transaction_slow,
        })
    }
    fn watch_holds(self: &std::sync::Arc<Self>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.watch_started || !self.automatic {
            return Ok(());
        }
        state.watch_started = true;
        drop(state);
        let monitor = self.clone();
        std::thread::Builder::new()
            .name("writer-lock-watchdog".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(500));
                monitor.watchdog_tick();
            })
            .map(|_| ())
            .map_err(|e| Error::io(e, None))
    }
    pub fn watchdog_tick(&self) {
        let now = kernel::clock::monotonic();
        let due: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .holds
            .iter_mut()
            .filter_map(|(_, h)| {
                let elapsed = now - h.acquired;
                if elapsed < h.next {
                    return None;
                }
                h.next = (h.next * 4.).max(elapsed);
                Some((h.name.clone(), elapsed, h.site))
            })
            .collect();
        for (name, held, location) in due {
            eprintln!(
                "writer lock: {name} (pid {}) holding for {held:.1}s since {}Z at {}",
                std::process::id(),
                _utc(kernel::clock::wall_time() - held),
                location_site(location)
            );
        }
    }
}

#[cfg(test)]
mod db_error_tests {
    use super::db_error;

    #[test]
    fn corrupt_and_not_a_database_map_to_corrupt_not_io() {
        for raw_code in [rusqlite::ffi::SQLITE_CORRUPT, rusqlite::ffi::SQLITE_NOTADB] {
            let raw = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(raw_code), Some("corrupt".into()));
            let err = db_error(raw);
            assert_eq!(err.class, "DatabaseCorrupt");
            assert_eq!(err.kind(), kernel::Kind::Corrupt);
            assert!(!err.is_transient_fault());
        }
    }
}
