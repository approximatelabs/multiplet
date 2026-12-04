//! Retention of the node database (node/api/SPEC.md "Database retention").
//!
//! The project_changes table grows as fleets run. Older records accumulate after
//! fleets stop. Retention removes records no longer needed.
//!
//! - ``project_changes``: the per-fleet journal. Triggers (storage._JOURNALED) copy
//!   every insert of revisions, events and archives, and every insert and update of
//!   operations and identities, into it; ``project.sync`` appends each row once
//!   to the fleet's ``history/<stream>.jsonl`` and moves the checkpoint cursor
//!   (``history/projection.json``) past it. The rows are read again only to rebuild a
//!   history file that is missing or shorter than its checkpoint (from cursor 0), and
//!   for each fleet's newest seq (projections.journal_tips).
//!
//! A fleet's model calls are not in the database: they are records of the effects log
//! (``meter::effects::ingest::model_calls``), which retention does not touch.
//!
//! **Which rows go.** A fleet's rows are *retired* once all of these hold:
//!
//! 1. it is stopped (phase ``stopped``);
//! 2. no operation of it is pending, queued or running;
//! 3. its run data is released (``runtime/run-storage.json``: ``local`` released, its
//!    ``saved`` version verified by its destination), cold storage having checked that
//!    version ``n`` covers the run folder,
//!    at least ``afterHours`` ago;
//! 4. its history projection is complete and intact: the checkpoint's cursor is at or
//!    past the fleet's newest journal row, and every history file is exactly the length
//!    the checkpoint recorded (checked under the fleet's folder lock, so no projection
//!    runs meanwhile).
//!
//! Then ``project_changes`` rows up to the cursor are deleted. What they held is in the
//! fleet's history files, which stay on the node (cold storage never releases
//! ``history/``), and in archive ``n`` in object storage. From then on the history
//! files, not the journal, are the fleet's record: a damaged one is never rebuilt from
//! cursor 0 (``project.sync`` keeps what is there and appends only newer rows). Rows
//! the fleet gets afterwards (an event) are kept and projected as before.
//!
//! Other fleets (running, or stopped with their run data on the node) keep every row.
//!
//! **Resume.** A retired fleet is not resumed: its run data has left the node, and its
//! saved run is a dataset a new fleet mounts.
//!
//! **Crash safety.** A fleet's retirement is recorded (``retired_records``: through
//! which seq, archive ``n``) in its own transaction under the fleet's folder lock, before
//! any row goes; from that commit on, a projection treats the history files as the record.
//! Each batch deletes at most ``batchRows`` rows and adds them to the record's counts in
//! one transaction: a crash loses no more than an uncommitted batch, and the next pass
//! continues from the record. Rows are deleted only up to the recorded seq, which the
//! history files cover.
//!
//! **Pace.** The pass runs in the reconciler tick after cold storage: it looks for
//! newly eligible fleets every ``checkSeconds``, and deletes for at most
//! ``budgetSeconds`` per tick, each batch its own short writer-lock hold, so a live
//! fleet's write waits at most one batch.
//!
//! **Space.** SQLite does not shrink the file on DELETE: deleted pages go to its free
//! list and new rows reuse them, so the file stops growing but keeps its size. The
//! operator reclaims the space offline (services stopped) with ``VACUUM``;
//! node/api/SPEC.md "Database retention" has the procedure and measured times.
//!
//! Settings, the config store's ``database`` keys (platform.json ``storage.database`` before)::
//!
//! ```text
//! "storage": {"database": {"enabled": true, "afterHours": 24, "batchRows": 2000,
//!                          "budgetSeconds": 0.5, "checkSeconds": 60, "warnGB": 16}}
//! ```
//!
//! ``warnGB``: the health check warns when the database's live data (its file less its
//! free pages) exceeds this.

// settings: when the last pass looked for eligible fleets
pub const CHECKED: &str = "retention_checked_at";

// settings: the last fleet (`fleets.seq`) a look examined; the next look goes on after it
pub const CURSOR: &str = "retention_cursor";

/// The fleets one look examines: the next ones after the cursor, round the node. A node
/// keeps thousands of stopped fleets, and a look that read every one's storage record
/// (four files each) once a minute was much of an idle node's reading. The cursor gets
/// round every fleet in about an hour (3,500 fleets, a look a minute); a fleet becomes
/// eligible `afterHours` (24 by default) after its release.
pub const WINDOW: usize = 64;

// settings: totals and the last pass (health reads it)
pub const REPORT: &str = "retention";

pub const CHECKPOINT: &str = "history/projection.json";

use crate::{
    coldstore,
    phases::Phase,
    storage::Store,
};
use kernel::{Error, Result};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub fn settings() -> multiplet_config::Database {
    multiplet_config::get().database.clone()
}

fn jsonl(dir: &Path) -> Result<impl Iterator<Item = PathBuf>> {
    Ok(dir
        .read_dir()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|p| p.file_name().as_encoded_bytes().ends_with(b".jsonl"))
        .map(|p| p.path()))
}
/// The cursor of a complete projection. Retirement cannot proceed if a derived
/// log was truncated, lost or added since this checkpoint.
pub fn checkpoint(work: &Path) -> kernel::Result<Option<i64>> {
    let state = match kernel::fs::read::<crate::project::Checkpoint>(&work.join(CHECKPOINT)) {
        Ok(Some(state)) => state,
        Ok(None) => return Ok(None),
        Err(e) if matches!(e.kind, kernel::Kind::Io | kernel::Kind::Invalid) => return Ok(None),
        Err(e) => return Err(e),
    };
    let history = work.join("history");
    for (name, size) in &state.lengths {
        if !fs::metadata(history.join(name)).is_ok_and(|metadata| metadata.len() == *size) {
            return Ok(None);
        }
    }
    let intact = jsonl(&history)?.all(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| state.lengths.contains_key(name))
    });
    Ok(intact.then_some(state.cursor))
}
#[derive(serde::Deserialize)]
struct LogLine {
    #[serde(default)]
    sequence: Option<LineSequence>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum LineSequence {
    Integer(i64),
    Decimal(String),
}

pub fn last_complete(path: &Path) -> kernel::Result<(u64, i64)> {
    let mut file = fs::File::open(path).map_err(|e| kernel::Error::os(&e, Some(path)))?;
    let end = file.seek(SeekFrom::End(0))?;
    let mut size = 1 << 16;
    let mut tail = Vec::new();
    loop {
        let start = end.saturating_sub(size);
        file.seek(SeekFrom::Start(start))?;
        tail.clear();
        (&mut file).take(end - start).read_to_end(&mut tail)?;
        if let Some(cut) = tail.iter().rposition(|&b| b == b'\n') {
            let before = tail[..cut].iter().rposition(|&b| b == b'\n');
            if start == 0 || before.is_some() {
                let text = &tail[before.map_or(0, |i| i + 1)..cut];
                let sequence = serde_json::from_slice::<LogLine>(text)
                    .ok()
                    .and_then(|row| row.sequence);
                let sequence = match sequence {
                    Some(LineSequence::Integer(n)) => n,
                    Some(LineSequence::Decimal(s)) => s.trim().parse().unwrap_or_default(),
                    None => 0,
                };
                return Ok((start + cut as u64 + 1, sequence));
            }
        } else if start == 0 {
            return Ok((0, 0));
        }
        size = size.saturating_mul(2);
    }
}

/// Each derived log (`*.jsonl`) with its length through the last complete line
/// and that line's sequence.
pub fn complete_logs(history: &Path) -> kernel::Result<Vec<(String, (u64, i64))>> {
    jsonl(history)?
        .map(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            Ok((name, last_complete(&path)?))
        })
        .collect()
}

#[derive(Clone, Deserialize)]
pub struct Fleet {
    pub name: String,
    pub uid: String,
    pub workspace: PathBuf,
    pub phase: Phase,
}

pub struct Plan {
    pub source: String,
    pub through: i64,
}

pub enum Eligibility {
    Ready(Plan),
    Waiting(String),
}

pub fn plan(
    store: &Store,
    fleet: &Fleet,
    work: &Path,
    now: f64,
    config: &multiplet_config::Database,
) -> Result<Eligibility> {
    use Eligibility::{Ready, Waiting};
    if fleet.phase != Phase::Stopped {
        return Ok(Waiting("not stopped".into()));
    }
    let in_flight = ::store::operations::Filter { fleet: Some(&fleet.name), statuses: &::store::operations::IN_FLIGHT, ..Default::default() };
    if store.connect(|db| Ok(::store::operations::any(db, &in_flight)?))? {
        return Ok(Waiting("an operation is in flight".into()));
    }
    let current = crate::run_storage::read(work)?;
    if !current.local.released() {
        return Ok(Waiting(format!("run data not released (tier {})", crate::run_storage::tier(&current))));
    }
    let Some(saved) = current.saved.filter(|s| s.verified_remote) else {
        let archive = current.saved.map_or_else(|| "none".to_string(), |s| s.archive.to_string());
        return Ok(Waiting(format!("archive not verified in object storage (archive {archive})")));
    };
    let source = saved.archive.to_string();
    // Released when its owners were recorded (the release's commit).
    let released_at = std::fs::metadata(work.join(coldstore::COMMITTED)).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    if now - released_at < config.retention_after_s as f64 {
        return Ok(Waiting("released less than afterHours ago".into()));
    }
    let Some(cursor) = checkpoint(work)? else {
        return Ok(Waiting("history projection missing or not intact".into()));
    };
    let tip = store.connect(|db| Ok(::store::journal::tip(db, &fleet.name)?))?.unwrap_or(0);
    if cursor < tip {
        return Ok(Waiting(format!(
            "history not projected to the journal's end (cursor {cursor}, journal {tip})"
        )));
    }
    Ok(Ready(Plan {
        source,
        through: cursor,
    }))
}


pub struct Retired {
    pub fleet: String,
    pub done: Option<f64>,
    pub work: Completion,
}

#[derive(Serialize)]
pub struct Completion {
    pub source: String,
    pub through: i64,
    pub changes: i64,
    pub requests: i64,
    pub bytes: i64,
}

impl Retired {
    fn of(record: ::store::retired::Retired) -> Self {
        Self {
            fleet: record.fleet,
            done: record.done,
            work: Completion { source: record.source, through: record.through, changes: record.changes, requests: record.requests, bytes: record.bytes },
        }
    }
}

/// A fleet's retirement, if one was begun.
pub fn retired(store: &Store, name: &str) -> Result<Option<Retired>> {
    Ok(store.connect(|db| Ok(::store::retired::get(db, name)?))?.map(Retired::of))
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Totals {
    pub rows: i64,
    pub bytes: i64,
    pub fleets: usize,
    pub pending: usize,
    pub last: Option<Report>,
    pub checked_at: Option<f64>,
    pub waiting: BTreeMap<String, usize>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Report {
    pub at: f64,
    pub fleets_started: usize,
    pub fleets_done: usize,
    pub rows: i64,
    pub bytes: i64,
    pub waiting: BTreeMap<String, usize>,
    pub seconds: f64,
    pub free_bytes: i64,
    pub freed_bytes: i64,
}

fn setting<T: DeserializeOwned>(store: &Store, key: &str) -> Result<Option<T>> {
    Ok(store.connect(|db| Ok(::store::settings::get(db, key)?))?)
}

fn save(store: &Store, key: &str, record: &impl Serialize) -> Result<()> {
    Ok(store.connect(|db| Ok(::store::settings::set(db, key, record)?))?)
}

fn free_bytes(store: &Store) -> Result<i64> {
    Ok(store.connect(|db| db.free_bytes())?)
}

pub trait Controller {
    fn store(&self) -> &Store;
    /// Called after each write of a batch, inside its transaction (the tests stop a batch
    /// between its two writes).
    fn batch_written(&self, _write: BatchWrite) -> Result<()> {
        Ok(())
    }
    fn fleet_lock(&self, name: &str) -> Result<Box<dyn crate::authority::GateGuard + '_>>;
    fn workspace(&self, fleet: &Fleet) -> Result<PathBuf>;
    /// The fleets after `after` in creation order (`fleets.seq`), at most `limit`, each
    /// with its `seq`, whatever its phase: a range of the fleets' index, not every fleet.
    fn window(&self, after: i64, limit: usize) -> Result<Vec<(i64, Fleet)>>;
    fn event(&self, fleet: &str, kind: &str, body: &Completion) -> Result<()>;
    fn log(&self, message: &str) -> Result<()>;
}

/// The two writes of a batch: the journal rows removed, then counted on the retirement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BatchWrite {
    Removed,
    Counted,
}

fn batch(c: &dyn Controller, name: &str, through: i64, rows: u64) -> Result<(i64, i64)> {
    let _guard = c.store().writer()?;
    Ok(c.store().connect(|db| {
        let Some(slice) = ::store::journal::oldest(db, name, through, rows as i64)? else { return Ok((0, 0)) };
        ::store::journal::remove(db, name, &slice)?;
        c.batch_written(BatchWrite::Removed)?;
        ::store::retired::removed(db, name, slice.rows, slice.bytes)?;
        c.batch_written(BatchWrite::Counted)?;
        Ok((slice.rows, slice.bytes))
    })?)
}

fn begin(
    c: &dyn Controller,
    fleet: &Fleet,
    now: f64,
    config: &multiplet_config::Database,
) -> Result<Option<Retired>> {
    let work = c.workspace(fleet)?;
    {
        let _lock = c.fleet_lock(&fleet.name)?;
        let Eligibility::Ready(plan) = plan(c.store(), fleet, &work, now, config)? else {
            return Ok(None);
        };
        c.store().connect(|db| Ok(::store::retired::begin(db, &fleet.name, plan.through, &plan.source, now)?))?;
    }
    retired(c.store(), &fleet.name)
}

pub fn step(
    c: &dyn Controller,
    now: f64,
    mut monotonic: impl FnMut() -> Result<f64>,
) -> Result<Option<Report>> {
    let config = settings();
    if !config.retention_enabled {
        return Ok(None);
    }
    let store = c.store();
    let mut unfinished: Vec<Retired> = store.connect(|db| Ok(::store::retired::unfinished(db)?))?.into_iter().map(Retired::of).collect();
    let look = now - setting::<f64>(store, CHECKED)?.unwrap_or_default() >= config.check_interval_s;
    if unfinished.is_empty() && !look {
        return Ok(None);
    }
    let begun = monotonic()?;
    let deadline = begun + config.budget_s;
    let mut report = Report {
        at: now,
        ..Default::default()
    };
    let before = free_bytes(store)?;
    if look {
        save(store, CHECKED, &now)?;
        // The next `WINDOW` fleets after the cursor; at the end, the cursor starts again.
        let after = setting::<i64>(store, CURSOR)?.unwrap_or_default();
        let window = c.window(after, WINDOW)?;
        let next = if window.len() < WINDOW { 0 } else { window.last().map_or(0, |(seq, _)| *seq) };
        save(store, CURSOR, &next)?;
        for (_, fleet) in window {
            if fleet.phase != Phase::Stopped || retired(store, &fleet.name)?.is_some() {
                continue;
            }
            match plan(store, &fleet, &c.workspace(&fleet)?, now, &config)? {
                Eligibility::Waiting(reason) => {
                    let key = reason.split(" (").next().unwrap_or(&reason).to_owned();
                    *report.waiting.entry(key).or_default() += 1;
                }
                Eligibility::Ready(_) => {
                    if let Some(record) = begin(c, &fleet, now, &config)? {
                        unfinished.push(record);
                        report.fleets_started += 1;
                    }
                }
            }
        }
    }
    for record in &unfinished {
        while monotonic()? < deadline {
            let (rows, size) = batch(c, &record.fleet, record.work.through, config.batch_rows)?;
            report.rows += rows;
            report.bytes += size;
            if rows > 0 {
                continue;
            }
            let finished = {
                let _lock = store.writer()?;
                store.connect(|db| {
                    ::store::retired::finish(db, &record.fleet, now)?;
                    Ok(::store::retired::get(db, &record.fleet)?.map(Retired::of).ok_or_else(|| Error::other("retirement disappeared during the final batch"))?)
                })?
            };
            c.event(&record.fleet, "storage.records_retired", &finished.work)?;
            report.fleets_done += 1;
            break;
        }
    }
    report.seconds = ((monotonic()? - begun) * 1000.0).round() / 1000.0;
    report.free_bytes = free_bytes(store)?;
    report.freed_bytes = report.free_bytes - before;
    let mut totals: Totals = setting(store, REPORT)?.unwrap_or_default();
    totals.rows += report.rows;
    totals.bytes += report.bytes;
    totals.fleets += report.fleets_done;
    totals.pending = unfinished.len() - report.fleets_done;
    let changed = report.rows > 0 || report.fleets_started > 0;
    if changed {
        totals.last = Some(report.clone());
    }
    if look {
        totals.checked_at = Some(now);
        totals.waiting = report.waiting.clone();
    }
    save(store, REPORT, &totals)?;
    if changed {
        c.log(&format!("database retention: {} rows ({} bytes) of {} released fleets retired in {} s; {} finished, {} to go",
            report.rows, report.bytes, unfinished.len(), report.seconds, report.fleets_done, totals.pending))?;
    }
    Ok(Some(report))
}

