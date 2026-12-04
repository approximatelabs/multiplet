//! The fleets this node knows (`fleets`): one row for each.
//!
//! Beside what a fleet is (its name, its uid, the generation of its document, its
//! workspace), the row holds the node's record of its runtime:
//!
//! - `job`: the lifecycle job in flight, `start` or `stop`, or none;
//! - `observed`: what the host last reported, `live` or `stopped`;
//! - `observed_generation`: the generation that is running;
//! - `accounted_at`: since when its running time is being counted (none while it is not);
//! - `error` and `status_note`: why it is not where it was asked to be.
//!
//! A fleet's phase is not stored: it is computed from this record and what was asked of
//! the fleet (`phases`). Each function below is one thing that happened to a fleet, and
//! writes every column that thing changes.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;

/// A fleet's row as the controller reads it for one decision.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub name: String,
    pub uid: String,
    pub generation: i64,
    pub workspace: Option<String>,
}

/// The fleet named `name`, if this node knows it.
pub fn identity(db: &Database, name: &str) -> Result<Option<Identity>> {
    row(db, "SELECT name,uid,generation,workspace FROM fleets WHERE name=?", [name], |r| {
        Ok(Identity { name: r.get(0)?, uid: r.get(1)?, generation: r.get(2)?, workspace: r.get(3)? })
    })
}

/// A fleet's running time counted so far, in seconds.
pub fn active_seconds(db: &Database, name: &str) -> Result<Option<f64>> {
    row(db, "SELECT active_seconds FROM fleets WHERE name=?", [name], |r| r.get(0))
}

/// A new fleet, at its first generation. Its document is the generation's revision.
pub fn create(db: &Database, name: &str, uid: &str, generation: i64, workspace: &str, now: f64) -> Result<()> {
    write(
        db,
        "INSERT INTO fleets(name,uid,generation,created,updated,workspace) VALUES(?,?,?,?,?,?)",
        rusqlite::params![name, uid, generation, now, now, workspace],
    )
    .map(drop)
}

/// A fleet has a new document: its generation moves, and what was noted against the old
/// one is cleared.
pub fn revise(db: &Database, name: &str, generation: i64, now: f64) -> Result<()> {
    write(db, "UPDATE fleets SET generation=?,updated=?,error=NULL,status_note=NULL WHERE name=?", rusqlite::params![generation, now, name]).map(drop)
}

/// The images of a fleet's generation are ready. Whether the fleet is still at that
/// generation (a later document needs its own).
pub fn prepared(db: &Database, name: &str, generation: i64) -> Result<bool> {
    Ok(write(db, "UPDATE fleets SET prepared=1 WHERE name=? AND generation=?", rusqlite::params![name, generation])? > 0)
}

/// Its running time is counted up to `at`: `seconds` so far, and counting goes on from `at`
/// (none: it is not counted now).
pub fn account(db: &Database, name: &str, seconds: f64, at: Option<f64>) -> Result<()> {
    write(db, "UPDATE fleets SET active_seconds=?,accounted_at=? WHERE name=?", rusqlite::params![seconds, at, name]).map(drop)
}

/// Its running time is not being counted (it is not running).
pub fn stop_accounting(db: &Database, name: &str) -> Result<()> {
    write(db, "UPDATE fleets SET accounted_at=NULL WHERE name=?", [name]).map(drop)
}

/// A stop of the fleet was claimed: stopping is its job.
pub fn stop_claimed(db: &Database, name: &str) -> Result<()> {
    write(db, "UPDATE fleets SET job='stop' WHERE name=?", [name]).map(drop)
}

/// The fleet's job of `kind` ended without changing what runs (its operation was
/// superseded): the next pass acts on what is asked now.
pub fn job_dropped(db: &Database, name: &str, kind: &str) -> Result<()> {
    write(db, "UPDATE fleets SET job=NULL WHERE name=? AND job=?", [name, kind]).map(drop)
}

/// How a start that did not bring the fleet up left it.
#[derive(Clone, Copy, Default)]
pub struct StartEnded {
    /// The host holds nothing of it any more: it is observed stopped.
    pub released: bool,
    /// It waits for room again: its running time is not counted.
    pub requeued: bool,
}

/// A start ended without the fleet running: it has no job.
pub fn start_ended(db: &Database, name: &str, how: StartEnded) -> Result<()> {
    write(
        db,
        "UPDATE fleets SET job=NULL, observed=CASE WHEN ?1 THEN 'stopped' ELSE observed END, \
         accounted_at=CASE WHEN ?2 THEN NULL ELSE accounted_at END WHERE name=?3",
        rusqlite::params![how.released, how.requeued, name],
    )
    .map(drop)
}

/// The fleet is up at `generation`: observed live, its start job done, its running time
/// counted from `now` unless it already is, nothing noted against it.
pub fn started(db: &Database, name: &str, generation: i64, now: f64) -> Result<()> {
    write(
        db,
        "UPDATE fleets SET observed='live',job=NULLIF(job,'start'),observed_generation=?,accounted_at=COALESCE(accounted_at,?),error=NULL,status_note=NULL WHERE name=?",
        rusqlite::params![generation, now, name],
    )
    .map(drop)
}

/// The fleet is down: observed stopped, no job, its running time not counted, nothing
/// noted against it.
pub fn stopped(db: &Database, name: &str) -> Result<()> {
    write(db, "UPDATE fleets SET observed='stopped',job=NULL,accounted_at=NULL,error=NULL,status_note=NULL WHERE name=?", [name]).map(drop)
}

/// Which note against a fleet to clear.
#[derive(Clone, Copy)]
pub enum Note<'a> {
    /// Whatever is noted.
    Any,
    /// Only a note of this kind (`progress`, `waiting`).
    Kind(&'a str),
    /// Whatever is noted, with the time its running is counted from.
    AnyAndAccounting,
}

/// Clear what is noted against a fleet (its error and the note's kind).
pub fn clear_note(db: &Database, name: &str, which: Note<'_>) -> Result<()> {
    match which {
        Note::Any => write(db, "UPDATE fleets SET error=NULL,status_note=NULL WHERE name=?", [name]),
        Note::Kind(kind) => write(db, "UPDATE fleets SET error=NULL,status_note=NULL WHERE name=? AND status_note=?", [name, kind]),
        Note::AnyAndAccounting => write(db, "UPDATE fleets SET accounted_at=NULL,error=NULL,status_note=NULL WHERE name=?", [name]),
    }
    .map(drop)
}

/// The names of every fleet, in the order they were created.
pub fn names(db: &Database) -> Result<Vec<String>> {
    rows(db, "SELECT name FROM fleets ORDER BY seq", [], |r| r.get(0))
}

/// How many fleets this node knows.
pub fn count(db: &Database) -> Result<i64> {
    Ok(row(db, "SELECT count(*) FROM fleets", [], |r| r.get(0))?.unwrap_or(0))
}

/// Remove a fleet's row (its erasure removes what else is the fleet's).
pub fn delete(db: &Database, name: &str) -> Result<()> {
    write(db, "DELETE FROM fleets WHERE name=?", [name]).map(drop)
}

/// Note why a fleet is not where it was asked to be: the text, and the note's kind.
pub fn note(db: &Database, name: &str, message: Option<&str>, kind: &str) -> Result<()> {
    write(db, "UPDATE fleets SET error=?,status_note=? WHERE name=?", rusqlite::params![message, kind, name]).map(drop)
}

/// A start was admitted and its resources are held for it: starting is the fleet's job.
pub fn start_held(db: &Database, name: &str) -> Result<()> {
    write(db, "UPDATE fleets SET job='start',observed='held' WHERE name=?", [name]).map(drop)
}

/// Which fleets a read wants.
#[derive(Clone, Copy)]
pub enum Which<'a> {
    Named(&'a str),
    /// The fleets with this uid (one, but for names a release before uids were the names reused).
    Uid(&'a str),
    /// The fleets created after `seq`, in the order they were created, at most `limit`.
    After { seq: i64, limit: i64 },
    /// Every fleet that is not stopped, oldest first.
    NotStopped,
    /// Every fleet whose record may still change by itself at `now`: not stopped, or
    /// stopped too recently for its last records to have landed.
    Unsettled { now: f64 },
    /// Those of them that were asked to stop.
    StoppedUnsettled { now: f64 },
    /// The unsettled ones, in the order they were created.
    UnsettledInOrder { now: f64 },
    /// Every fleet the full pass looks at: all but the settled stopped ones, in the order
    /// they were created.
    Swept { now: f64 },
}

fn condition<'a>(which: &'a Which<'_>) -> (String, Vec<&'a dyn rusqlite::ToSql>) {
    match which {
        Which::Named(name) => ("f.name=?1".into(), vec![name]),
        Which::Uid(uid) => ("f.uid=?1".into(), vec![uid]),
        Which::After { seq, limit } => ("f.seq>?1 ORDER BY f.seq LIMIT ?2".into(), vec![seq, limit]),
        Which::NotStopped => (format!("{} ORDER BY f.created", crate::phases::not_stopped("f")), vec![]),
        Which::Unsettled { now } => (crate::phases::unsettled_sql("f", "?1"), vec![now]),
        Which::StoppedUnsettled { now } => (
            format!("json_extract(f.intent,'$.requested')='stopped' AND {}", crate::phases::unsettled_sql("f", "?1")),
            vec![now],
        ),
        Which::UnsettledInOrder { now } => (format!("{} ORDER BY f.seq", crate::phases::unsettled_sql("f", "?1")), vec![now]),
        Which::Swept { now } => (format!("{} ORDER BY f.seq", crate::phases::swept("f", "?1")), vec![now]),
    }
}

/// A fleet with its phase, computed from its record and what was asked of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub seq: i64,
    pub name: String,
    pub uid: String,
    pub generation: i64,
    pub workspace: Option<String>,
    pub error: Option<String>,
    pub phase: Option<String>,
}

/// The fleets a read wants, each with its phase.
pub fn list(db: &Database, which: Which<'_>) -> Result<Vec<Listed>> {
    let (condition, args) = condition(&which);
    let sql = format!("SELECT f.seq,f.name,f.uid,f.generation,f.workspace,f.error,{} FROM fleets f WHERE {condition}", crate::phases::sql("f"));
    rows(db, &sql, rusqlite::params_from_iter(args), |r| {
        Ok(Listed { seq: r.get(0)?, name: r.get(1)?, uid: r.get(2)?, generation: r.get(3)?, workspace: r.get(4)?, error: r.get(5)?, phase: r.get(6)? })
    })
}

/// The fleets a read wants, as they are known (their phases are not computed).
pub fn select(db: &Database, which: Which<'_>) -> Result<Vec<Identity>> {
    let (condition, args) = condition(&which);
    rows(db, &format!("SELECT f.name,f.uid,f.generation,f.workspace FROM fleets f WHERE {condition}"), rusqlite::params_from_iter(args), |r| {
        Ok(Identity { name: r.get(0)?, uid: r.get(1)?, generation: r.get(2)?, workspace: r.get(3)? })
    })
}

/// A fleet with its current document and its running time: what its authority snapshot is
/// staged from.
#[derive(Clone, Debug, PartialEq)]
pub struct Accounted {
    pub name: String,
    pub uid: String,
    pub generation: i64,
    pub document: String,
    pub accounted_at: Option<f64>,
    pub active_seconds: f64,
    pub workspace: String,
}

pub fn accounted(db: &Database, name: &str) -> Result<Option<Accounted>> {
    row(
        db,
        "SELECT f.name,f.uid,f.generation,d.spec,f.accounted_at,f.active_seconds,f.workspace FROM fleets f JOIN fleet_documents d ON d.name=f.name WHERE f.name=?",
        [name],
        |r| Ok(Accounted { name: r.get(0)?, uid: r.get(1)?, generation: r.get(2)?, document: r.get(3)?, accounted_at: r.get(4)?, active_seconds: r.get(5)?, workspace: r.get(6)? }),
    )
}

/// What an operation on a fleet freezes of it: its document is the revision of `generation`.
#[derive(Clone, Debug, PartialEq)]
pub struct Frozen {
    pub uid: String,
    pub workspace: String,
    pub generation: i64,
}

pub fn frozen(db: &Database, name: &str) -> Result<Option<Frozen>> {
    row(
        db,
        "SELECT uid, workspace, generation FROM fleets WHERE name=?",
        [name],
        |r| Ok(Frozen { uid: r.get(0)?, workspace: r.get(1)?, generation: r.get(2)? }),
    )
}

/// What a fleet that is not stopped takes from the image store: its images and volumes as
/// its document names them (JSON text), and whether its own copies are prepared.
#[derive(Clone, Debug, PartialEq)]
pub struct Inputs {
    pub workspace: String,
    pub prepared: bool,
    pub images: Option<String>,
    pub volumes: Option<String>,
}

/// The inputs of every fleet that is not stopped; `prepared`: only those, only the others,
/// or all.
pub fn inputs(db: &Database, prepared: Option<bool>) -> Result<Vec<Inputs>> {
    let sql = format!(
        "SELECT f.workspace,f.prepared,json_extract(d.spec,'$.spec.images'),json_extract(d.spec,'$.spec.volumes') \
         FROM fleets f JOIN fleet_documents d ON d.name=f.name WHERE {} AND (?1 IS NULL OR f.prepared=?1)",
        crate::phases::not_stopped("f")
    );
    rows(db, &sql, [prepared], |r| {
        Ok(Inputs { workspace: r.get(0)?, prepared: r.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0, images: r.get(2)?, volumes: r.get(3)? })
    })
}

/// The digests of the datasets the volumes of fleets that are not stopped were seeded
/// from (none for a volume with no seed).
pub fn seed_digests(db: &Database) -> Result<Vec<Option<String>>> {
    let sql = format!(
        "SELECT json_extract(v.value, '$.seed.digest') AS digest FROM fleets f JOIN fleet_documents d ON d.name=f.name, \
         json_each(d.spec, '$.spec.volumes') v WHERE {} AND json_type(d.spec, '$.spec.volumes') = 'object'",
        crate::phases::not_stopped("f")
    );
    rows(db, &sql, [], |r| r.get(0))
}

/// Clear what is noted against a fleet if it is still at `generation` and queued. Whether
/// it was.
pub fn clear_note_if_queued(db: &Database, name: &str, generation: i64) -> Result<bool> {
    let sql = format!("UPDATE fleets SET error=NULL,status_note=NULL WHERE name=? AND generation=? AND {}='queued'", crate::phases::sql("fleets"));
    Ok(write(db, &sql, rusqlite::params![name, generation])? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    fn record(db: &Database, name: &str) -> (String, Option<String>, i64, Option<f64>, Option<String>) {
        row(db, "SELECT observed,job,observed_generation,accounted_at,error FROM fleets WHERE name=?", [name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_fleets_record_follows_what_happened_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                crate::revisions::insert(db, "f", 1, r#"{"spec":{}}"#, 1.0).unwrap();
                create(db, "f", "u-f", 1, "projects/f", 1.0).unwrap();
                assert_eq!(identity(db, "f").unwrap().unwrap(), Identity { name: "f".into(), uid: "u-f".into(), generation: 1, workspace: Some("projects/f".into()) });
                assert_eq!((identity(db, "none").unwrap(), names(db).unwrap()), (None, vec!["f".to_owned()]));
                assert_eq!(record(db, "f"), ("stopped".into(), None, 0, None, None));
                // A start that found no room: nothing held, not counted, no job.
                write(db, "UPDATE fleets SET job='start',accounted_at=5,error='waiting for room',status_note='waiting' WHERE name='f'", []).unwrap();
                start_ended(db, "f", StartEnded { released: true, requeued: true }).unwrap();
                assert_eq!(record(db, "f"), ("stopped".into(), None, 0, None, Some("waiting for room".into())));
                clear_note(db, "f", Note::Kind("progress")).unwrap();
                assert_eq!(record(db, "f").4.as_deref(), Some("waiting for room"), "the note is of another kind");
                clear_note(db, "f", Note::Kind("waiting")).unwrap();
                assert_eq!(record(db, "f").4, None);
                // It starts: live at its generation, counted from then; a second report changes no start time.
                write(db, "UPDATE fleets SET job='start' WHERE name='f'", []).unwrap();
                started(db, "f", 1, 10.0).unwrap();
                started(db, "f", 1, 20.0).unwrap();
                assert_eq!(record(db, "f"), ("live".into(), None, 1, Some(10.0), None));
                account(db, "f", 30.0, Some(40.0)).unwrap();
                assert_eq!(active_seconds(db, "f").unwrap(), Some(30.0));
                // A stop is claimed and done.
                stop_claimed(db, "f").unwrap();
                job_dropped(db, "f", "start").unwrap();
                assert_eq!(record(db, "f").1.as_deref(), Some("stop"), "its job is a stop, not a start");
                stopped(db, "f").unwrap();
                assert_eq!(record(db, "f"), ("stopped".into(), None, 1, None, None));
                // A new document, and its images ready only for that generation.
                crate::revisions::insert(db, "f", 2, r#"{"spec":{"vms":[]}}"#, 50.0).unwrap();
                revise(db, "f", 2, 50.0).unwrap();
                assert!(!prepared(db, "f", 1).unwrap() && prepared(db, "f", 2).unwrap());
                assert_eq!(db.connection().query_row("SELECT spec FROM fleet_documents WHERE name='f'", [], |r| r.get::<_, Option<String>>(0)).unwrap().as_deref(), Some(r#"{"spec":{"vms":[]}}"#));
                Ok(())
            })
            .unwrap();
    }
}
