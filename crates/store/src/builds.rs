//! The image build queue (`builds`): one row for each content tag, however many fleets
//! or submissions ask for that image.
//!
//! Which moves between phases are legal is `nodecore::buildqueue`'s table. This module is
//! where a row is read and where each move is written; nothing else names the table.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::{Error, Kind, Result};
use serde::{Deserialize, Serialize};

/// Every value stored in `builds.phase`.
///
/// A build walks `queued -> building -> built` (the build VM is asynchronous, so the
/// dispatched operation reports pending before the bytes land); a host that answers a
/// build at once jumps `queued -> built` in one step. A failed build parks at `failed`
/// until it is queued again. A built image the store evicted is `evicted`: the row keeps
/// what it was built from, and the next demand for the tag queues it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildPhase {
    /// Needs a build VM; not yet dispatched.
    Queued,
    /// The build operation is in flight.
    Building,
    /// The content tag's bytes are in the image store.
    Built,
    /// The build operation failed; fleets referencing it fail cleanly.
    Failed,
    /// It was built; the image store has since evicted its bytes.
    Evicted,
}

impl BuildPhase {
    pub const ALL: [BuildPhase; 5] = [BuildPhase::Queued, BuildPhase::Building, BuildPhase::Built, BuildPhase::Failed, BuildPhase::Evicted];

    pub fn as_str(self) -> &'static str {
        match self {
            BuildPhase::Queued => "queued",
            BuildPhase::Building => "building",
            BuildPhase::Built => "built",
            BuildPhase::Failed => "failed",
            BuildPhase::Evicted => "evicted",
        }
    }

    pub fn parse(text: &str) -> Option<BuildPhase> {
        BuildPhase::ALL.into_iter().find(|p| p.as_str() == text)
    }
}

/// A row of the queue. `seed` and `config` are JSON text, read by whoever builds.
/// Its serialized fields are the queue details in a build-status response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Build {
    #[serde(skip)]
    pub tag: String,
    #[serde(skip)]
    pub image: String,
    pub base: String,
    /// The setup script's asset, if the image has one.
    pub setup: Option<String>,
    pub seed: Option<String>,
    #[serde(skip)]
    pub config: String,
    #[serde(skip)]
    pub phase: BuildPhase,
    #[serde(skip)]
    pub workspace: String,
    /// The fleet, request or command that asked for it; none once that fleet is forgotten.
    pub submitted_by: Option<String>,
    /// The attempt in flight, kept so that a poll of a pending build names the same one.
    pub operation_id: Option<String>,
    #[serde(skip)]
    pub attempts: i64,
    #[serde(skip)]
    pub size_mib: Option<i64>,
    pub error: Option<String>,
    pub created: f64,
    pub updated: f64,
}

const COLUMNS: &str = "tag,image,base,setup,seed,config,phase,error,workspace,submitted_by,operation_id,attempts,size_mib,created,updated";

/// A row as stored, its phase still text.
fn stored(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Build, String)> {
    let phase: String = r.get("phase")?;
    let build = Build {
        tag: r.get("tag")?,
        image: r.get("image")?,
        base: r.get("base")?,
        setup: r.get("setup")?,
        seed: r.get("seed")?,
        config: r.get("config")?,
        phase: BuildPhase::Queued,
        error: r.get("error")?,
        workspace: r.get("workspace")?,
        submitted_by: r.get("submitted_by")?,
        operation_id: r.get("operation_id")?,
        attempts: r.get("attempts")?,
        size_mib: r.get("size_mib")?,
        created: r.get("created")?,
        updated: r.get("updated")?,
    };
    Ok((build, phase))
}

fn typed((build, phase): (Build, String)) -> Result<Build> {
    let phase = BuildPhase::parse(&phase).ok_or_else(|| Error::new(Kind::Corrupt, format!("unknown build phase {phase:?}")))?;
    Ok(Build { phase, ..build })
}

/// The build of `tag`, if the queue has one.
pub fn get(db: &Database, tag: &str) -> Result<Option<Build>> {
    row(db, &format!("SELECT {COLUMNS} FROM builds WHERE tag=?"), [tag], stored)?.map(typed).transpose()
}

/// Every build, oldest first.
pub fn all(db: &Database) -> Result<Vec<Build>> {
    rows(db, &format!("SELECT {COLUMNS} FROM builds ORDER BY created,tag"), [], stored)?.into_iter().map(typed).collect()
}

/// The builds in one of `phases`, oldest first.
pub fn in_phases(db: &Database, phases: &[BuildPhase]) -> Result<Vec<Build>> {
    let wanted = serde_json::to_string(&phases.iter().map(|p| p.as_str()).collect::<Vec<_>>())?;
    let sql = format!("SELECT {COLUMNS} FROM builds WHERE phase IN (SELECT value FROM json_each(?)) ORDER BY created,tag");
    rows(db, &sql, [wanted], stored)?.into_iter().map(typed).collect()
}

/// The builds `submitter` asked for, oldest first.
pub fn submitted_by(db: &Database, submitter: &str) -> Result<Vec<Build>> {
    rows(db, &format!("SELECT {COLUMNS} FROM builds WHERE submitted_by=? ORDER BY created,tag"), [submitter], stored)?.into_iter().map(typed).collect()
}

/// The tags someone submitted as a build of its own (a request or the build-submit
/// command), not as part of a fleet.
pub fn submitted_alone(db: &Database) -> Result<Vec<String>> {
    rows(db, "SELECT tag FROM builds WHERE submitted_by LIKE 'request:%' OR submitted_by='build-submit'", [], |r| r.get(0))
}

/// A build to queue.
pub struct NewBuild<'a> {
    pub tag: &'a str,
    pub image: &'a str,
    pub base: &'a str,
    pub setup: Option<&'a str>,
    pub seed: Option<String>,
    pub size_mib: Option<i64>,
    pub config: String,
    pub workspace: String,
    pub submitted_by: Option<&'a str>,
    pub now: f64,
}

/// Queue a build of a tag the queue does not have.
pub fn insert(db: &Database, new: &NewBuild<'_>) -> Result<()> {
    write(
        db,
        "INSERT INTO builds(tag,image,base,setup,seed,size_mib,config,phase,workspace,submitted_by,created,updated) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![new.tag, new.image, new.base, new.setup, new.seed, new.size_mib, new.config, BuildPhase::Queued.as_str(), new.workspace,
                          new.submitted_by, new.now, new.now],
    )
    .map(drop)
}

/// What a move changes beside the phase. The error is always written (cleared when none).
#[derive(Default)]
pub struct Move<'a> {
    pub error: Option<&'a str>,
    /// Forget the attempt's operation: the next attempt gets a new one.
    pub new_attempt: bool,
    pub attempts: Attempts,
    /// A new submitter (`Some(None)`: none).
    pub submitted_by: Option<Option<&'a str>>,
}

#[derive(Default)]
pub enum Attempts {
    #[default]
    Keep,
    Add(i64),
    Reset,
}

/// Move `tag` to `to` if it is in one of `from` (whatever its phase when `from` is empty).
/// Whether a row moved.
pub fn moved(db: &Database, tag: &str, from: &[BuildPhase], to: BuildPhase, change: &Move<'_>, now: f64) -> Result<bool> {
    let (reset, add) = match change.attempts {
        Attempts::Keep => (false, 0),
        Attempts::Add(n) => (false, n),
        Attempts::Reset => (true, 0),
    };
    let (resubmitted, submitter) = match change.submitted_by {
        Some(submitter) => (true, submitter),
        None => (false, None),
    };
    let from = serde_json::to_string(&from.iter().map(|p| p.as_str()).collect::<Vec<_>>())?;
    let changed = write(
        db,
        "UPDATE builds SET phase=?1, error=?2, updated=?3, \
         operation_id=CASE WHEN ?4 THEN NULL ELSE operation_id END, \
         attempts=CASE WHEN ?5 THEN 0 ELSE attempts+?6 END, \
         submitted_by=CASE WHEN ?7 THEN ?8 ELSE submitted_by END \
         WHERE tag=?9 AND (?10='[]' OR phase IN (SELECT value FROM json_each(?10)))",
        rusqlite::params![to.as_str(), change.error, now, change.new_attempt, reset, add, resubmitted, submitter, tag, from],
    )?;
    Ok(changed > 0)
}

/// When `tag` was queued and when a build of it started, in order: each `build.queued` and
/// `build.started` event that names it, as (kind, time).
pub fn queued_and_started(db: &Database, tag: &str) -> Result<Vec<(String, f64)>> {
    rows(
        db,
        "SELECT kind,at FROM events WHERE +fleet IS NULL AND kind IN ('build.queued','build.started') AND json_extract(body,'$.tag')=? ORDER BY seq",
        [tag],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// Record the operation of the attempt in flight.
pub fn set_operation(db: &Database, tag: &str, operation_id: &str, now: f64) -> Result<()> {
    write(db, "UPDATE builds SET operation_id=?,updated=? WHERE tag=?", rusqlite::params![operation_id, now, tag]).map(drop)
}

/// `submitter` is forgotten: its builds stay, submitted by no one.
pub fn disown(db: &Database, submitter: &str) -> Result<()> {
    write(db, "UPDATE builds SET submitted_by=NULL WHERE submitted_by=?", [submitter]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    fn queue() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        (dir, store)
    }

    fn new<'a>(tag: &'a str, submitter: Option<&'a str>, now: f64) -> NewBuild<'a> {
        NewBuild { tag, image: "image", base: "golden", setup: Some("asset-1"), seed: None, size_mib: Some(4096), config: "{}".into(),
                   workspace: format!("_build-{tag}"), submitted_by: submitter, now }
    }

    #[test]
    fn a_build_is_queued_read_and_moved_only_from_the_phases_named() {
        let (_dir, store) = queue();
        store
            .connect(|db| {
                insert(db, &new("t1", Some("fleet-a"), 10.0)).unwrap();
                insert(db, &new("t2", Some("build-submit"), 11.0)).unwrap();
                let first = get(db, "t1").unwrap().unwrap();
                assert_eq!((first.phase, first.attempts, first.created, first.setup.as_deref()), (BuildPhase::Queued, 0, 10.0, Some("asset-1")));
                assert_eq!(get(db, "none").unwrap(), None);
                assert_eq!(all(db).unwrap().iter().map(|b| b.tag.as_str()).collect::<Vec<_>>(), ["t1", "t2"]);
                assert_eq!(submitted_alone(db).unwrap(), ["t2"]);
                assert_eq!(submitted_by(db, "fleet-a").unwrap().len(), 1);
                // Dispatched, then failed with a reason.
                set_operation(db, "t1", "op-1", 12.0).unwrap();
                assert!(moved(db, "t1", &[BuildPhase::Queued], BuildPhase::Building, &Move::default(), 12.0).unwrap());
                assert!(!moved(db, "t1", &[BuildPhase::Queued], BuildPhase::Built, &Move::default(), 13.0).unwrap(), "it is building, not queued");
                assert!(moved(db, "t1", &[], BuildPhase::Failed, &Move { error: Some("no room"), ..Default::default() }, 14.0).unwrap());
                let failed = get(db, "t1").unwrap().unwrap();
                assert_eq!((failed.phase, failed.error.as_deref(), failed.operation_id.as_deref(), failed.updated), (BuildPhase::Failed, Some("no room"), Some("op-1"), 14.0));
                assert_eq!(in_phases(db, &[BuildPhase::Failed, BuildPhase::Building]).unwrap().len(), 1);
                // A new attempt: the error and the operation go, the attempt is counted.
                let again = Move { new_attempt: true, attempts: Attempts::Add(1), ..Default::default() };
                assert!(moved(db, "t1", &[BuildPhase::Failed], BuildPhase::Queued, &again, 15.0).unwrap());
                let queued = get(db, "t1").unwrap().unwrap();
                assert_eq!((queued.phase, queued.error, queued.operation_id, queued.attempts), (BuildPhase::Queued, None, None, 1));
                // Submitted again by someone else: attempts start over.
                let resubmitted = Move { new_attempt: true, attempts: Attempts::Reset, submitted_by: Some(Some("fleet-b")), ..Default::default() };
                assert!(moved(db, "t1", &[BuildPhase::Queued], BuildPhase::Queued, &resubmitted, 16.0).unwrap());
                let queued = get(db, "t1").unwrap().unwrap();
                assert_eq!((queued.attempts, queued.submitted_by.as_deref()), (0, Some("fleet-b")));
                disown(db, "fleet-b").unwrap();
                assert_eq!(get(db, "t1").unwrap().unwrap().submitted_by, None);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_phase_the_code_does_not_know_is_reported_as_corrupt() {
        let (_dir, store) = queue();
        store
            .connect(|db| {
                insert(db, &new("t1", None, 1.0)).unwrap();
                write(db, "UPDATE builds SET phase='paused'", []).unwrap();
                let err = get(db, "t1").unwrap_err();
                assert_eq!((err.kind, err.message.as_str()), (Kind::Corrupt, "unknown build phase \"paused\""));
                Ok(())
            })
            .unwrap();
    }
}
