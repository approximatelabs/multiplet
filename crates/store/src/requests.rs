//! Node API requests (`node_requests`): one row for each caller request id, so that the
//! same request sent twice is applied once and answered the same way.
//!
//! A request is claimed (`applying`) before its effect runs. The effect records, in its
//! own transaction, what it did (`anchor`: the response and the target the operation
//! status is read from), so a request interrupted after its effect can be finished from
//! the row. It ends `recorded`, `done` or `failed`; a create its caller took back is
//! `withdrawn`.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;

/// Where a request is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestStatus {
    Applying,
    Recorded,
    Withdrawn,
    Done,
    Failed,
    Other(String),
}

impl RequestStatus {
    pub fn parse(text: String) -> Self {
        match text.as_str() {
            "applying" => Self::Applying,
            "recorded" => Self::Recorded,
            "withdrawn" => Self::Withdrawn,
            "done" => Self::Done,
            "failed" => Self::Failed,
            _ => Self::Other(text),
        }
    }
    pub fn as_str(&self) -> &str {
        match self {
            Self::Applying => "applying",
            Self::Recorded => "recorded",
            Self::Withdrawn => "withdrawn",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Other(text) => text,
        }
    }
}

/// A request as stored. `response` and `target` are JSON text.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub request_id: String,
    /// None for a request about no fleet (a build, an asset).
    pub fleet: Option<String>,
    pub kind: String,
    /// The digest of the request's body: the same id with another body is a conflict.
    pub body_sha256: String,
    pub status: RequestStatus,
    pub response: Option<String>,
    pub target: Option<String>,
    pub error: Option<String>,
    pub created: f64,
    pub updated: f64,
}

const COLUMNS: &str = "request_id,fleet,kind,body_sha256,status,response,target,error,created,updated";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Request> {
    Ok(Request {
        request_id: r.get("request_id")?,
        fleet: r.get("fleet")?,
        kind: r.get("kind")?,
        body_sha256: r.get("body_sha256")?,
        status: RequestStatus::parse(r.get("status")?),
        response: r.get("response")?,
        target: r.get("target")?,
        error: r.get("error")?,
        created: r.get("created")?,
        updated: r.get("updated")?,
    })
}

/// The request with this id, if there is one.
pub fn get(db: &Database, request_id: &str) -> Result<Option<Request>> {
    row(db, &format!("SELECT {COLUMNS} FROM node_requests WHERE request_id=?"), [request_id], read)
}

/// The request with this id about `fleet`, if there is one.
pub fn of_fleet(db: &Database, request_id: &str, fleet: &str) -> Result<Option<Request>> {
    row(db, &format!("SELECT {COLUMNS} FROM node_requests WHERE request_id=? AND fleet=?"), [request_id, fleet], read)
}

/// A new request.
pub struct New<'a> {
    pub request_id: &'a str,
    pub fleet: Option<&'a str>,
    pub kind: &'a str,
    pub body_sha256: &'a str,
    pub status: RequestStatus,
    /// What it is answered with and read from, when it is recorded already answered.
    pub response: Option<&'a str>,
    pub target: Option<&'a str>,
    pub now: f64,
}

/// Record a request under an id that has none (a second one with the id is a conflict).
pub fn insert(db: &Database, new: &New<'_>) -> Result<()> {
    write(
        db,
        "INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,response,target,created,updated) VALUES(?,?,?,?,?,?,?,?,?)",
        rusqlite::params![new.request_id, new.fleet, new.kind, new.body_sha256, new.status.as_str(), new.response, new.target, new.now, new.now],
    )
    .map(drop)
}

/// The effect records what it did, in its own transaction: the response and the target.
/// The request's status is not changed.
pub fn anchor(db: &Database, request_id: &str, response: &str, target: &str, now: f64) -> Result<()> {
    write(db, "UPDATE node_requests SET response=?,target=?,updated=? WHERE request_id=?", rusqlite::params![response, target, now, request_id]).map(drop)
}

/// How a request ends.
pub struct Outcome<'a> {
    pub status: RequestStatus,
    pub response: &'a str,
    /// A new target, or none to keep the one it has.
    pub target: Option<&'a str>,
    /// Its error text, or none to keep what it has.
    pub error: Option<Option<&'a str>>,
}

/// End a request, only if its status is `from` when one is given. Whether a row changed.
pub fn finish(db: &Database, request_id: &str, from: Option<RequestStatus>, outcome: &Outcome<'_>, now: f64) -> Result<bool> {
    let (set_error, error) = match outcome.error {
        Some(error) => (true, error),
        None => (false, None),
    };
    let changed = write(
        db,
        "UPDATE node_requests SET status=?1, response=?2, target=coalesce(?3,target), error=CASE WHEN ?4 THEN ?5 ELSE error END, updated=?6 \
         WHERE request_id=?7 AND (?8 IS NULL OR status=?8)",
        rusqlite::params![outcome.status.as_str(), outcome.response, outcome.target, set_error, error, now, request_id, from.as_ref().map(RequestStatus::as_str)],
    )?;
    Ok(changed > 0)
}

/// Give up a claim whose effect did not happen: the row goes if it is still `applying` and
/// its effect recorded no anchor. Whether it went.
pub fn release(db: &Database, request_id: &str) -> Result<bool> {
    let gone = write(
        db,
        "DELETE FROM node_requests WHERE request_id=? AND status='applying' AND COALESCE(json_extract(target,'$._accepted'),0)=0",
        [request_id],
    )?;
    Ok(gone > 0)
}

/// The fleets a create request names that was not withdrawn.
pub fn created_fleets(db: &Database) -> Result<Vec<String>> {
    rows(db, "SELECT DISTINCT fleet FROM node_requests WHERE kind='create' AND status!='withdrawn' AND fleet IS NOT NULL", [], |r| r.get(0))
}

/// Whether a create request that was not withdrawn names `fleet`.
pub fn creates(db: &Database, fleet: &str) -> Result<bool> {
    Ok(row(db, "SELECT 1 FROM node_requests WHERE fleet=? AND kind='create' AND status!='withdrawn' LIMIT 1", [fleet], |_| Ok(()))?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    fn new<'a>(request_id: &'a str, fleet: Option<&'a str>, kind: &'a str, status: RequestStatus) -> New<'a> {
        New { request_id, fleet, kind, body_sha256: "digest", status, response: None, target: None, now: 1.0 }
    }

    #[test]
    fn a_request_is_claimed_anchored_and_finished_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                insert(db, &new("r1", Some("f"), "create", RequestStatus::Applying)).unwrap();
                assert_eq!(insert(db, &new("r1", Some("f"), "create", RequestStatus::Applying)).unwrap_err().kind, kernel::Kind::Conflict);
                let claimed = get(db, "r1").unwrap().unwrap();
                assert_eq!((claimed.status, claimed.response, claimed.created), (RequestStatus::Applying, None, 1.0));
                assert_eq!(of_fleet(db, "r1", "other").unwrap(), None);
                assert!(creates(db, "f").unwrap() && created_fleets(db).unwrap() == ["f"]);
                // The effect ran and recorded what it did; the request is still applying.
                anchor(db, "r1", r#"{"fleet_id":"f"}"#, r#"{"_accepted":true}"#, 2.0).unwrap();
                assert!(!release(db, "r1").unwrap(), "an anchored request is not given up");
                let recorded = Outcome { status: RequestStatus::Recorded, response: r#"{"fleet_id":"f"}"#, target: None, error: None };
                assert!(finish(db, "r1", Some(RequestStatus::Applying), &recorded, 3.0).unwrap());
                assert!(!finish(db, "r1", Some(RequestStatus::Applying), &recorded, 4.0).unwrap(), "it is no longer applying");
                let done = Outcome { status: RequestStatus::Done, response: "{}", target: None, error: Some(None) };
                assert!(finish(db, "r1", Some(RequestStatus::Recorded), &done, 5.0).unwrap());
                let ended = get(db, "r1").unwrap().unwrap();
                assert_eq!((ended.status.as_str(), ended.target.as_deref(), ended.updated), ("done", Some(r#"{"_accepted":true}"#), 5.0));
                // A claim whose effect never happened is released; a withdrawn create is no create.
                insert(db, &new("r2", None, "build", RequestStatus::Applying)).unwrap();
                assert!(release(db, "r2").unwrap() && get(db, "r2").unwrap().is_none());
                insert(db, &new("r3", Some("g"), "create", RequestStatus::Withdrawn)).unwrap();
                assert!(!creates(db, "g").unwrap());
                Ok(())
            })
            .unwrap();
    }
}
