//! The operation queue (`operations`): every piece of work the controller asks the host
//! for (a start, a stop, a recover, a reconcile, a build, a message, a clone), with what it
//! was asked with and how it ended.
//!
//! An operation is `pending` until a controller claims it (`running`), and ends `done`,
//! `failed` (it waits for an explicit retry) or `superseded` (something later replaced it).
//! `retry` is a claimed operation the host could not take yet. A caller's request key maps
//! to one operation, so a request sent twice is one operation.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;
use serde::Serialize;

/// The statuses an operation can still leave by itself.
pub const UNFINISHED: [&str; 4] = ["pending", "queued", "running", "retry"];
/// The statuses of work the host has or is about to get: a fleet with one is not erased
/// or retired under it.
pub const IN_FLIGHT: [&str; 3] = ["pending", "queued", "running"];
/// The lifecycle kinds: the operations that change what a fleet runs.
pub const LIFECYCLE: [&str; 4] = ["start", "reconcile", "stop", "recover"];

/// The queue states that a lifecycle reader recognizes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Pending,
    Queued,
    Running,
    Retry,
    Done,
    Failed,
    Superseded,
    Cancelled,
    #[serde(untagged)]
    Unknown(String),
}

/// An operation as stored: `payload`, `result` and `context` are JSON text.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Operation {
    pub id: String,
    pub request_key: Option<String>,
    pub fingerprint: String,
    pub fleet: Option<String>,
    pub kind: String,
    pub payload: String,
    pub status: OperationStatus,
    pub attempts: i64,
    pub result: Option<String>,
    pub error: Option<String>,
    /// The inputs frozen when it was queued (the revision, the permission).
    pub context: Option<String>,
    pub created: f64,
    pub updated: f64,
}

impl OperationStatus {
    pub fn parse(status: String) -> Self {
        [Self::Pending, Self::Queued, Self::Running, Self::Retry, Self::Done, Self::Failed,
         Self::Superseded, Self::Cancelled].into_iter().find(|s| s.as_str() == status).unwrap_or(Self::Unknown(status))
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Pending => "pending",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Retry => "retry",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Superseded => "superseded",
            Self::Cancelled => "cancelled",
            Self::Unknown(text) => text,
        }
    }
}

const COLUMNS: &str = "id,request_key,fingerprint,fleet,kind,payload,status,attempts,result,error,context,created,updated";

pub fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Operation> {
    Ok(Operation {
        id: r.get("id")?,
        request_key: r.get("request_key")?,
        fingerprint: r.get("fingerprint")?,
        fleet: r.get("fleet")?,
        kind: r.get("kind")?,
        payload: r.get("payload")?,
        status: OperationStatus::parse(r.get("status")?),
        attempts: r.get("attempts")?,
        result: r.get("result")?,
        error: r.get("error")?,
        context: r.get("context")?,
        created: r.get("created")?,
        updated: r.get("updated")?,
    })
}

fn list(values: &[&str]) -> Result<String> {
    Ok(serde_json::to_string(values)?)
}

/// Which operations a query wants. Every part that is set must hold.
#[derive(Clone, Copy, Default)]
pub struct Filter<'a> {
    pub fleet: Option<&'a str>,
    /// One of these kinds (any kind when empty).
    pub kinds: &'a [&'a str],
    /// Not one of these kinds.
    pub not_kinds: &'a [&'a str],
    /// One of these statuses (any status when empty).
    pub statuses: &'a [&'a str],
    /// Not one of these statuses.
    pub not_statuses: &'a [&'a str],
}

/// The order operations come back in.
#[derive(Clone, Copy)]
pub enum Order {
    /// Oldest first, as they were queued.
    Queued,
    /// Oldest first, by id among those queued at the same time.
    Created,
    /// Newest first.
    Newest,
    /// The last one queued first.
    LastQueued,
    /// Most recently created first.
    Recent,
    /// Most recently changed first.
    Changed,
}

/// The unfinished statuses as the `operations_unfinished` index spells them: a query
/// that names exactly these reads only that index.
const UNFINISHED_SQL: &str = "status IN ('pending','queued','running','retry')";

fn one_of(terms: &mut Vec<String>, args: &mut Vec<String>, column: &str, not: bool, values: &[&str]) {
    if values.is_empty() {
        return;
    }
    if column == "status" && !not && values == UNFINISHED.as_slice() {
        return terms.push(UNFINISHED_SQL.to_owned());
    }
    terms.push(format!("{column} {}IN ({})", if not { "NOT " } else { "" }, vec!["?"; values.len()].join(",")));
    args.extend(values.iter().map(|value| (*value).to_owned()));
}

/// A filter as SQL the planner can read: each part that is set is one plain term. (A term
/// written `? IS NULL OR fleet=?`, or a list passed as JSON, hides the column from the
/// planner: every query then reads the whole table, which holds the operations of every
/// fleet the node has had. `crates/node/tests/scale.rs` verifies this.)
fn select(what: &str, filter: &Filter<'_>, order: Option<Order>, limit: Option<i64>) -> (String, Vec<String>) {
    let (mut terms, mut args) = (Vec::new(), Vec::new());
    if let Some(fleet) = filter.fleet {
        terms.push("fleet=?".to_owned());
        args.push(fleet.to_owned());
    }
    one_of(&mut terms, &mut args, "kind", false, filter.kinds);
    one_of(&mut terms, &mut args, "kind", true, filter.not_kinds);
    one_of(&mut terms, &mut args, "status", false, filter.statuses);
    one_of(&mut terms, &mut args, "status", true, filter.not_statuses);
    let condition = if terms.is_empty() { String::new() } else { format!(" WHERE {}", terms.join(" AND ")) };
    let order = match order {
        None => "",
        Some(Order::Queued) => " ORDER BY created,rowid",
        Some(Order::Created) => " ORDER BY created,id",
        Some(Order::Newest) => " ORDER BY created DESC, rowid DESC",
        Some(Order::LastQueued) => " ORDER BY rowid DESC",
        Some(Order::Recent) => " ORDER BY created DESC",
        Some(Order::Changed) => " ORDER BY updated DESC",
    };
    let limit = limit.map_or(String::new(), |n| format!(" LIMIT {n}"));
    (format!("SELECT {what} FROM operations{condition}{order}{limit}"), args)
}

/// The operation with this id.
pub fn get(db: &Database, id: &str) -> Result<Option<Operation>> {
    row(db, &format!("SELECT {COLUMNS} FROM operations WHERE id=?"), [id], read)
}

/// The operation a request key maps to.
pub fn by_key(db: &Database, request_key: &str) -> Result<Option<Operation>> {
    row(db, &format!("SELECT {COLUMNS} FROM operations WHERE request_key=?"), [request_key], read)
}

/// The operations a filter selects.
pub fn find(db: &Database, filter: &Filter<'_>, order: Order, limit: Option<i64>) -> Result<Vec<Operation>> {
    let (sql, args) = select(COLUMNS, filter, Some(order), limit);
    rows(db, &sql, rusqlite::params_from_iter(args), read)
}

/// Whether a filter selects any operation.
pub fn any(db: &Database, filter: &Filter<'_>) -> Result<bool> {
    let (sql, args) = select("1", filter, None, Some(1));
    Ok(row(db, &sql, rusqlite::params_from_iter(args), |_| Ok(()))?.is_some())
}

/// Whether a fleet has work that is not finished: an operation other than a message that
/// is neither done nor superseded (a failed recovery aside: that waits to be retried).
pub fn busy(db: &Database, fleet: &str) -> Result<bool> {
    let sql = "SELECT 1 FROM operations WHERE fleet=? AND kind!='message' AND status NOT IN ('done','superseded') \
               AND NOT (kind='recover' AND status='failed') LIMIT 1";
    Ok(row(db, sql, [fleet], |_| Ok(()))?.is_some())
}

/// The failed recovery of a fleet to retry: the one with this id when one is selected,
/// else its newest (by id among those queued at the same time).
pub fn failed_recovery(db: &Database, fleet: &str, selected: Option<&str>) -> Result<Option<String>> {
    match selected {
        Some(id) => row(db, "SELECT id FROM operations WHERE fleet=? AND kind='recover' AND status='failed' AND id=?", [fleet, id], |r| r.get(0)),
        None => row(db, "SELECT id FROM operations WHERE fleet=? AND kind='recover' AND status='failed' ORDER BY created DESC, id DESC LIMIT 1", [fleet], |r| r.get(0)),
    }
}

/// The error of the start of a fleet that changed last, among its starts that have one
/// (the rows of the `start_errors` index: one seek).
pub fn latest_start_error(db: &Database, fleet: &str) -> Result<Option<String>> {
    row(db, "SELECT error FROM operations WHERE fleet=? AND kind='start' AND error IS NOT NULL ORDER BY updated DESC LIMIT 1", [fleet], |r| r.get(0))
}

/// Those of `ids` that have one of `statuses`, as they were queued.
pub fn among(db: &Database, ids: &[&str], statuses: &[&str]) -> Result<Vec<Operation>> {
    rows(
        db,
        &format!(
            "SELECT {COLUMNS} FROM operations WHERE id IN (SELECT value FROM json_each(?1)) \
             AND (?2='[]' OR status IN (SELECT value FROM json_each(?2))) ORDER BY created,rowid"
        ),
        [list(ids)?, list(statuses)?],
        read,
    )
}

/// The fleets that have an operation a filter selects.
pub fn fleets_with(db: &Database, filter: &Filter<'_>) -> Result<Vec<String>> {
    let (sql, args) = select("DISTINCT fleet", filter, None, None);
    Ok(rows(db, &sql, rusqlite::params_from_iter(args), |r| r.get::<_, Option<String>>(0))?.into_iter().flatten().collect())
}

/// An operation to queue.
pub struct New<'a> {
    pub id: &'a str,
    pub request_key: Option<&'a str>,
    pub fingerprint: &'a str,
    pub fleet: &'a str,
    pub kind: &'a str,
    /// Its payload as canonical JSON text.
    pub payload: &'a str,
    pub context: &'a str,
    pub now: f64,
}

/// Queue an operation, `pending`.
pub fn insert(db: &Database, new: &New<'_>) -> Result<()> {
    write(
        db,
        "INSERT INTO operations(id,request_key,fingerprint,fleet,kind,payload,status,created,updated,context) VALUES(?,?,?,?,?,?,'pending',?,?,?)",
        rusqlite::params![new.id, new.request_key, new.fingerprint, new.fleet, new.kind, new.payload, new.now, new.now, new.context],
    )
    .map(drop)
}

/// Claim an operation: it becomes `running` if it is still as the caller read it (its
/// status and the time it last changed). A claim of one that was not running counts as an
/// attempt. Whether this caller has it.
pub fn claim(db: &Database, read: &Operation, now: f64) -> Result<bool> {
    let claimed = write(
        db,
        "UPDATE operations SET status='running',attempts=attempts+?,updated=? WHERE id=? AND status=? AND updated=?",
        rusqlite::params![i32::from(read.status != OperationStatus::Running), now, read.id, read.status.as_str(), read.updated],
    )?;
    Ok(claimed > 0)
}

/// Claim those of `ids` that are pending, each counted as an attempt. The ones claimed.
pub fn claim_pending(db: &Database, ids: &[&str], now: f64) -> Result<Vec<String>> {
    let pending: Vec<String> =
        rows(db, "SELECT id FROM operations WHERE status='pending' AND id IN (SELECT value FROM json_each(?))", [list(ids)?], |r| r.get(0))?;
    for id in &pending {
        write(db, "UPDATE operations SET status='running',attempts=attempts+1,updated=? WHERE id=?", rusqlite::params![now, id])?;
    }
    Ok(pending)
}

/// Give a claim back: a running operation is pending again and the attempt is not counted.
pub fn unclaim(db: &Database, id: &str) -> Result<()> {
    write(db, "UPDATE operations SET status='pending',attempts=attempts-1 WHERE id=? AND status='running'", [id]).map(drop)
}

/// Put a claimed operation back as it was read (the host could not take it yet).
pub fn restore(db: &Database, read: &Operation, now: f64) -> Result<()> {
    write(db, "UPDATE operations SET status=?,attempts=?,updated=? WHERE id=?", rusqlite::params![read.status.as_str(), read.attempts, now, read.id]).map(drop)
}

/// The operation ended: its status (`failed`, or `retry` when it is tried again) and why.
pub fn fail(db: &Database, id: &str, status: &str, error: &str, now: f64) -> Result<()> {
    write(db, "UPDATE operations SET status=?,error=?,updated=? WHERE id=?", rusqlite::params![status, error, now, id]).map(drop)
}

/// A superseded operation is failed after all, with why. Whether it was superseded.
pub fn fail_superseded(db: &Database, id: &str, error: &str, now: f64) -> Result<bool> {
    Ok(write(db, "UPDATE operations SET status='failed',error=?,updated=? WHERE id=? AND status='superseded'", rusqlite::params![error, now, id])? > 0)
}

/// The operation is done, with its result (JSON text). With `claimed`, only if it is running.
/// Whether it was recorded.
pub fn finish(db: &Database, id: &str, result: &str, now: f64, claimed: bool) -> Result<bool> {
    let done = write(
        db,
        "UPDATE operations SET status='done',result=?,error=NULL,updated=? WHERE id=? AND (NOT ?4 OR status='running')",
        rusqlite::params![result, now, id, claimed],
    )?;
    Ok(done > 0)
}

/// How an operation is superseded.
#[derive(Clone, Copy, Default)]
pub struct Superseding {
    /// Only if it is failed.
    pub failed_only: bool,
    /// Free its request key for the next attempt.
    pub free_key: bool,
    /// Clear its error.
    pub clear_error: bool,
    /// The time to record as its last change (none: it keeps the one it has).
    pub at: Option<f64>,
}

/// Supersede an operation, recording why as its result (JSON text). Whether it changed.
pub fn supersede(db: &Database, id: &str, result: &str, how: Superseding) -> Result<bool> {
    let changed = write(
        db,
        "UPDATE operations SET status='superseded', result=?1, \
         request_key=CASE WHEN ?2 THEN NULL ELSE request_key END, error=CASE WHEN ?3 THEN NULL ELSE error END, updated=coalesce(?4,updated) \
         WHERE id=?5 AND (NOT ?6 OR status='failed')",
        rusqlite::params![result, how.free_key, how.clear_error, how.at, id, how.failed_only],
    )?;
    Ok(changed > 0)
}

/// Supersede every failed operation of `kind` of a fleet, freeing their request keys.
pub fn supersede_failed(db: &Database, fleet: &str, kind: &str, result: &str, now: f64) -> Result<()> {
    write(
        db,
        "UPDATE operations SET status='superseded',request_key=NULL,result=?,updated=? WHERE fleet=? AND kind=? AND status='failed'",
        rusqlite::params![result, now, fleet, kind],
    )
    .map(drop)
}

/// A failed operation is asked for again: pending, its attempts and error forgotten.
pub fn retry(db: &Database, id: &str) -> Result<()> {
    write(db, "UPDATE operations SET status='pending',attempts=0,error=NULL WHERE id=?", [id]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    fn queue(db: &Database, id: &str, fleet: &str, kind: &str, key: Option<&str>, now: f64) {
        insert(db, &New { id, request_key: key, fingerprint: "fp", fleet, kind, payload: "{}", context: "{}", now }).unwrap();
    }

    #[test]
    fn an_operation_is_queued_claimed_once_and_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                queue(db, "op1", "f", "start", Some("k1"), 1.0);
                queue(db, "op2", "f", "message", None, 2.0);
                queue(db, "op3", "g", "stop", None, 3.0);
                assert_eq!(by_key(db, "k1").unwrap().unwrap().id, "op1");
                let read = get(db, "op1").unwrap().unwrap();
                assert!(claim(db, &read, 5.0).unwrap());
                assert!(!claim(db, &read, 6.0).unwrap(), "it is no longer as it was read");
                let running = get(db, "op1").unwrap().unwrap();
                assert_eq!((running.status.as_str(), running.attempts, running.updated), ("running", 1, 5.0));
                // The host cannot take it yet: back as it was read, the attempt not counted.
                restore(db, &read, 7.0).unwrap();
                assert_eq!(get(db, "op1").unwrap().unwrap().attempts, 0);
                let read = get(db, "op1").unwrap().unwrap();
                assert!(claim(db, &read, 8.0).unwrap());
                assert!(finish(db, "op1", r#"{"ok":true}"#, 9.0, true).unwrap());
                assert!(!finish(db, "op1", "{}", 10.0, true).unwrap(), "it is not running any more");
                let done = get(db, "op1").unwrap().unwrap();
                assert_eq!((done.status.as_str(), done.result.as_deref(), done.error), ("done", Some(r#"{"ok":true}"#), None));
                // Filters.
                let lifecycle = Filter { kinds: &LIFECYCLE, ..Default::default() };
                assert_eq!(find(db, &lifecycle, Order::Created, None).unwrap().iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["op1", "op3"]);
                assert!(any(db, &Filter { fleet: Some("g"), statuses: &UNFINISHED, ..Default::default() }).unwrap());
                assert!(!any(db, &Filter { fleet: Some("f"), kinds: &LIFECYCLE, statuses: &UNFINISHED, ..Default::default() }).unwrap());
                assert_eq!(fleets_with(db, &Filter { not_kinds: &["message"], not_statuses: &["done"], ..Default::default() }).unwrap(), ["g"]);
                assert_eq!(claim_pending(db, &["op2", "op1", "none"], 11.0).unwrap(), ["op2"]);
                unclaim(db, "op2").unwrap();
                assert_eq!(among(db, &["op2", "op3"], &["pending"]).unwrap().len(), 2);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_failed_operation_waits_is_superseded_or_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                queue(db, "op1", "f", "start", Some("k1"), 1.0);
                queue(db, "op2", "f", "build", Some("k2"), 2.0);
                fail(db, "op1", "failed", "no room", 3.0).unwrap();
                fail(db, "op2", "failed", "bad setup", 3.0).unwrap();
                assert!(!supersede(db, "none", "{}", Superseding::default()).unwrap());
                retry(db, "op1").unwrap();
                let again = get(db, "op1").unwrap().unwrap();
                assert_eq!((again.status.as_str(), again.attempts, again.error), ("pending", 0, None));
                assert!(!supersede(db, "op1", "{}", Superseding { failed_only: true, ..Default::default() }).unwrap(), "it is not failed");
                assert!(supersede(db, "op1", r#"{"cancelled_by_stop":true}"#, Superseding { free_key: true, at: Some(4.0), ..Default::default() }).unwrap());
                let gone = get(db, "op1").unwrap().unwrap();
                assert_eq!((gone.status.as_str(), gone.request_key, gone.updated), ("superseded", None, 4.0));
                assert!(fail_superseded(db, "op1", "start_failed", 5.0).unwrap() && !fail_superseded(db, "op1", "again", 6.0).unwrap());
                supersede_failed(db, "f", "build", "{}", 7.0).unwrap();
                assert_eq!(get(db, "op2").unwrap().unwrap().status, OperationStatus::Superseded);
                assert!(by_key(db, "k2").unwrap().is_none(), "its key is free for the next build");
                Ok(())
            })
            .unwrap();
    }
}
