//! A fleet's run data: kept on this machine, saved as archive versions, and released
//! (US-05, US-11, US-16, US-17, SR-09). A released fleet does not start
//! again: its saved run is a dataset a new fleet mounts.
//!
//! One record per fleet (`runtime/run-storage.json`), changed only here, under the
//! fleet's storage lock:
//!
//! - `local`: the run folder on this machine, `Present` or `Released`, and the revision
//!   it holds (each stop is a new revision).
//! - `saved`: the newest archive version, the revision it covers, and whether its
//!   destination verified it (the archive root itself on a single machine, object
//!   storage on a hosted node).
//! - `job`: at most one: `Archive` (pack and seal a stop) or `Release` (remove the local
//!   copy once a verified save covers it).
//!
//! **Due jobs.** Every fleet with a runnable job has an entry in `<state>/storage-jobs/`,
//! written before the record names the job and removed after; the runner lists that
//! directory, never the fleets. An entry whose record no longer names a runnable job is
//! dropped when it is read. After a crash every job in the record is simply due again: a
//! job's checkpoint says how far it got (the archive version it works on; for a release,
//! that it committed to removing data).
//!
//! **One retry rule.** A failed attempt is due again after `backoff(attempt)`. A
//! permanent failure parks the job, with its reason, after one retry; any failure parks it
//! after `storage.job_attempts`. Nothing parked is run again until the next stop, start or delete
//! replaces it.
//!
//! **Mounts** are held by their users: a running fleet (its lifecycle), and a job or
//! reader through a `Hold` (a locked file under `holds/`, released on drop or
//! when its process dies). The last holder to let go unmounts; after a service restart
//! a mount nobody holds is released (`unheld`). A job that mounts begins only once the
//! previous mount of its images has let go (`run_due_when`): it does not fail on the mount.

use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

pub const RECORD: &str = "runtime/run-storage.json";
pub const LOCK: &str = "runtime/run-storage.lock";
/// At the top of the workspace (see `hold`); it never leaves the node.
pub const HOLDS: &str = "holds";
/// Under the node's state root: one entry per fleet with a runnable job.
pub const DUE: &str = "storage-jobs";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Local {
    Present { revision: u64 },
    Released { revision: u64 },
}

impl Local {
    pub fn revision(self) -> u64 {
        match self {
            Local::Present { revision } | Local::Released { revision } => revision,
        }
    }
    pub fn released(self) -> bool {
        matches!(self, Local::Released { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// The stop revision the archive holds.
    pub revision: u64,
    /// Its version number under the archive root (`<root>/<fleet>/<archive>`).
    pub archive: u64,
    pub verified_remote: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Archive,
    Release,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub kind: Kind,
    /// Tells this job from an earlier one: a worker's report about another is ignored.
    pub id: u64,
    /// Attempts begun.
    pub attempt: u32,
    pub next_at: f64,
    /// The archive version the job works on once fixed; a release's is set when it
    /// commits to removing data (it then finishes, whatever asks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<u64>,
    /// Why it was asked for, or why its last attempt failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parked: bool,
    /// Archive: the packer process working on this attempt, written by the service right
    /// after it starts the packer and gone with the attempt. A service that begins the job
    /// while it lives adopts it (no new attempt); a packer no longer named here ends itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packer: Option<kernel::process::Identity>,
}

impl Job {
    /// Whether a failure of its current attempt (`permanent`: a retry cannot help) parks it:
    /// the one retry rule (`Record::finish`).
    pub fn parks(&self, permanent: bool) -> bool {
        (permanent && self.attempt >= 2) || self.attempt >= multiplet_config::get().storage.job_attempts as u32
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub local: Local,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<Saved>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Job>,
    /// Jobs created so far (the next one's id).
    #[serde(default)]
    pub jobs: u64,
    /// When the newest stop this record holds happened (the durable stop record's time):
    /// a later stop it was not told of is found by comparing (`reconcile`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<f64>,
    /// The folder was saved again because a release found it changed since its save. A release
    /// that still finds a change after that second save keeps the folder here: what two saves
    /// of a stopped fleet did not cover, a third will not (a name the archive cannot hold, a
    /// directory that cannot be read), and saving again would repeat for ever.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saved_again: bool,
    /// What the newest save could not read, by run-folder path: it is not in that save (the
    /// version's run record says why), and the folder is not released while it is there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsaved: Vec<String>,
}

impl Default for Record {
    fn default() -> Self {
        Record { local: Local::Present { revision: 0 }, saved: None, job: None, jobs: 0, stopped_at: None, saved_again: false, unsaved: Vec::new() }
    }
}

/// A worker's claim on the job it runs: its reports count only while the record still
/// names that job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub kind: Kind,
    pub id: u64,
    pub attempt: u32,
    /// The revision `local` held when it began (what an archive covers).
    pub revision: u64,
    pub checkpoint: Option<u64>,
    pub saved: Option<Saved>,
}

/// How an attempt ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Archive: version `archive` holds the attempt's revision; `verified` when its
    /// destination already verified it (the local archive root).
    Saved { archive: u64, verified: bool, release_at: f64, unsaved: Vec<String> },
    /// Release done.
    Done,
    /// Release: the run folder changed since its save, which no longer covers it.
    Changed(String),
    /// Release: the run folder holds what cannot be read (listed or opened), which no save
    /// covers: it stays here with the reason, and nothing is saved again for it.
    Unreadable(String),
    /// It may work next time (`permanent` false), or cannot (a corrupt input, a refusal).
    Failed { reason: String, permanent: bool },
}

/// Whether a start may use the run folder, or why not.
#[derive(Clone, Debug, PartialEq)]
pub enum Wait {
    Ready,
    Failed(String),
}

pub fn backoff(attempt: u32) -> f64 {
    let config = multiplet_config::get();
    (config.storage.job_backoff_s * 4f64.powi(attempt.saturating_sub(1).min(8) as i32)).min(config.storage.job_backoff_max_s)
}

impl Record {
    fn schedule(&mut self, kind: Kind, next_at: f64, reason: &str) {
        self.jobs += 1;
        self.job = Some(Job { kind, id: self.jobs, attempt: 0, next_at, checkpoint: None, reason: Some(reason.into()), parked: false, packer: None });
    }

    fn active(&self, kind: Kind) -> bool {
        self.job.as_ref().is_some_and(|j| j.kind == kind && !j.parked)
    }

    /// The runnable job's kind and due time, if any.
    pub fn due(&self) -> Option<(Kind, f64)> {
        self.job.as_ref().filter(|j| !j.parked).map(|j| (j.kind, j.next_at))
    }

    /// The fleet stopped at `at` (its durable stop record's time): its run folder is a new
    /// revision, to be saved. Told twice of one stop, nothing changes. An archive under
    /// way finishes first (it saves the revision it began on); the next one is asked
    /// for when it does.
    pub fn stopped(&mut self, at: f64) {
        if self.stopped_at.is_some_and(|seen| at <= seen) {
            return;
        }
        self.stopped_at = Some(at);
        let now = at;
        let revision = self.local.revision() + 1;
        self.local = Local::Present { revision };
        self.saved_again = false;
        if !self.active(Kind::Archive) {
            self.schedule(Kind::Archive, now, "stopped");
        }
    }

    /// A start wants the run folder. A release that has not committed is called off. One
    /// that has committed, or is done, means the run has left this node: the fleet does
    /// not start again (its resume is refused before it gets here), and the start fails
    /// with that reason.
    pub fn start_wanted(&mut self) -> Wait {
        const LEFT: &str = "its run was saved and its files have left this node: mount the saved run into a new fleet as a dataset";
        match self.job.as_ref().filter(|j| j.kind == Kind::Release).map(|j| j.checkpoint.is_some()) {
            Some(true) => return Wait::Failed(LEFT.into()),
            Some(false) => self.job = None,
            None => (),
        }
        if self.local.released() {
            Wait::Failed(LEFT.into())
        } else {
            Wait::Ready
        }
    }

    /// The fleet is deleted: its job is cancelled (a worker's later reports are ignored).
    pub fn deleted(&mut self) {
        self.job = None;
    }

    /// The destination verified archive version `archive`: once it covers the run
    /// folder, the local copy may go at `release_at`. A fleet started again since has no
    /// such time: its folder stays, and its next stop saves it anew.
    pub fn verified(&mut self, archive: u64, release_at: Option<f64>) -> bool {
        let Some(saved) = self.saved.as_mut().filter(|s| s.archive == archive) else { return false };
        saved.verified_remote = true;
        let covered = saved.revision == self.local.revision() && !self.local.released() && self.job.is_none();
        if let Some(at) = release_at.filter(|_| covered) {
            self.schedule(Kind::Release, at, "saved and verified");
        }
        true
    }

    /// Begin the job if it is `kind` and due by `now` (or `early`, a release under
    /// disk pressure): the attempt is counted before any work.
    pub fn begin(&mut self, kind: Kind, now: f64, early: bool) -> Option<Attempt> {
        let (revision, saved) = (self.local.revision(), self.saved);
        let job = self.job.as_mut().filter(|j| j.kind == kind && !j.parked && (j.next_at <= now || early))?;
        // A packer that a service before this one started goes on as the same attempt.
        if job.packer.is_none() {
            job.attempt += 1;
        }
        Some(Attempt { kind, id: job.id, attempt: job.attempt, revision, checkpoint: job.checkpoint, saved })
    }

    fn current(&mut self, attempt: &Attempt) -> Option<&mut Job> {
        self.job.as_mut().filter(|j| j.id == attempt.id && j.attempt == attempt.attempt && !j.parked)
    }

    /// Record how far the attempt got; false when its job is gone (cancelled).
    /// The packer `packer` works on `attempt` (`Job::packer`).
    pub fn packer_started(&mut self, attempt: &Attempt, packer: kernel::process::Identity) -> bool {
        self.current(attempt).map(|job| job.packer = Some(packer)).is_some()
    }
    pub fn checkpoint(&mut self, attempt: &Attempt, archive: u64) -> bool {
        match self.current(attempt) {
            Some(job) => {
                job.checkpoint = Some(archive);
                true
            }
            None => false,
        }
    }

    /// Settle the attempt; false when its job is gone (cancelled), and nothing changes.
    pub fn finish(&mut self, attempt: &Attempt, outcome: Outcome, now: f64) -> bool {
        let saved_again = self.saved_again;
        let Some(job) = self.current(attempt) else { return false };
        match outcome {
            Outcome::Failed { reason, permanent } => {
                job.packer = None;
                if job.parks(permanent) {
                    job.parked = true;
                } else {
                    job.next_at = now + backoff(job.attempt);
                }
                job.reason = Some(reason);
                return true;
            }
            Outcome::Saved { archive, verified, release_at, unsaved } => {
                self.job = None;
                self.unsaved = unsaved;
                self.saved = Some(Saved { revision: attempt.revision, archive, verified_remote: verified });
                if attempt.revision < self.local.revision() {
                    self.schedule(Kind::Archive, now, "stopped again while it was saved");
                } else if verified {
                    self.schedule(Kind::Release, release_at, "saved and verified");
                }
            }
            Outcome::Unreadable(reason) => {
                job.parked = true;
                job.reason = Some(format!("kept here, not saved: {reason}"));
            }
            Outcome::Changed(reason) if saved_again => {
                job.parked = true;
                job.reason = Some(format!("kept here, saved twice and still changed since its save: {reason}"));
            }
            Outcome::Changed(reason) => {
                let revision = self.local.revision() + 1;
                self.job = None;
                self.local = Local::Present { revision };
                self.saved_again = true;
                self.schedule(Kind::Archive, now, &format!("changed since its save: {reason}"));
            }
            Outcome::Done => {
                let revision = self.local.revision();
                self.job = None;
                self.local = match attempt.kind {
                    Kind::Release => Local::Released { revision },
                    Kind::Archive => self.local,
                };
            }
        }
        true
    }
}

// ----------------------------------------------------------------- on disk ---

/// One fleet's storage: its workspace, its id, and the node's state root.
#[derive(Clone, Debug)]
pub struct Fleet {
    pub state: PathBuf,
    pub work: PathBuf,
    pub key: String,
}

#[derive(Serialize, Deserialize)]
struct DueEntry {
    work: PathBuf,
    #[serde(default)]
    key: String,
    kind: Kind,
    next_at: f64,
}

impl Fleet {
    pub fn new(state: &Path, work: &Path, key: &str) -> Self {
        Fleet { state: state.to_owned(), work: work.to_owned(), key: key.to_owned() }
    }

    fn due_entry(&self) -> PathBuf {
        self.state.join(DUE).join(self.work.file_name().unwrap_or_default())
    }

    /// The record; a workspace without one holds a fleet that never stopped (the default).
    pub fn read(&self) -> kernel::Result<Record> {
        match kernel::fs::read::<Record>(&self.work.join(RECORD))? {
            Some(record) => Ok(record),
            None => Ok(Record::default()),
        }
    }

    /// Change the record under the fleet's storage lock; the due index follows it.
    /// A run folder that is gone (its fleet erased) has no record to change: the change is
    /// made on an empty record, nothing is written and its due entry goes. The run folder is
    /// made by the fleet's start and removed only by its deletion (host_forget), never here.
    pub fn update<T>(&self, change: impl FnOnce(&mut Record) -> T) -> kernel::Result<T> {
        match fs::create_dir(self.work.join("runtime")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                remove(&self.due_entry())?;
                return Ok(change(&mut Record::default()));
            }
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(kernel::Error::os(&e, Some(&self.work))),
            _ => (),
        }
        let _lock = kernel::fs::locked(&self.work.join(LOCK))?;
        let before = self.read()?;
        let mut record = before.clone();
        let out = change(&mut record);
        if record != before || !self.work.join(RECORD).exists() {
            if let Some((kind, next_at)) = record.due() {
                let entry = DueEntry { work: self.work.clone(), key: self.key.clone(), kind, next_at };
                kernel::fs::mkdirs(&self.state.join(DUE))?;
                kernel::fs::atomic_json(&self.due_entry(), &entry)?;
            }
            kernel::fs::atomic_json(&self.work.join(RECORD), &record)?;
            if record.due().is_none() {
                remove(&self.due_entry())?;
            }
        }
        Ok(out)
    }

    /// Under the lock: the due entry is made to say what the record says, or goes if the
    /// record names no runnable job.
    fn resync_entry(&self) -> kernel::Result<()> {
        let _lock = kernel::fs::locked(&self.work.join(LOCK))?;
        match self.read()?.due() {
            Some((kind, next_at)) => {
                let entry = DueEntry { work: self.work.clone(), key: self.key.clone(), kind, next_at };
                kernel::fs::atomic_json(&self.due_entry(), &entry)
            }
            None => remove(&self.due_entry()),
        }
    }

    /// Hold the fleet's mounts for as long as the returned hold lives (or its process).
    pub fn hold(&self, holder: &str) -> kernel::Result<Hold> {
        hold(&self.work, holder)
    }
}

/// Hold the mounts of the workspace `work` for as long as the returned hold lives (or its
/// process).
///
/// The holds folder sits at the top of the workspace, which the node's (unprivileged)
/// service owns, not under `runtime/`, which the root host service owns: both services
/// take holds there. Made by root, it is given to the workspace's owner.
pub fn hold(work: &Path, holder: &str) -> kernel::Result<Hold> {
    use std::os::unix::fs::MetadataExt;
    let dir = work.join(HOLDS);
    holds_folder(work, &dir)?;
    // One file per hold, so two holders in one process are two holders.
    static HOLDS_TAKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = HOLDS_TAKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!("{holder}-{}-{n}", std::process::id()));
    loop {
        let file = File::options().create(true).append(true).open(&path).map_err(|e| unholdable(work, &e))?;
        kernel::fs::flock(&file, libc::LOCK_SH)?;
        // `unheld` may have removed the file between its creation and the lock.
        let held = file.metadata().map_err(|e| kernel::Error::os(&e, Some(&path)))?;
        if fs::metadata(&path).is_ok_and(|m| m.ino() == held.ino() && m.dev() == held.dev()) {
            return Ok(Hold { work: work.to_owned(), path, file: Some(kernel::fs::Locked::held(file)) });
        }
    }
}

/// The holds folder of `work`, made if missing; under root, owned by the workspace's owner
/// (also when an earlier root service made it its own).
fn holds_folder(work: &Path, dir: &Path) -> kernel::Result<()> {
    use std::os::unix::fs::MetadataExt;
    fs::create_dir_all(dir).map_err(|e| unholdable(work, &e))?;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let owner = fs::metadata(work).map_err(|e| kernel::Error::os(&e, Some(work)))?;
    let now = fs::symlink_metadata(dir).map_err(|e| kernel::Error::os(&e, Some(dir)))?;
    if (now.uid(), now.gid()) != (owner.uid(), owner.gid()) {
        std::os::unix::fs::lchown(dir, Some(owner.uid()), Some(owner.gid())).map_err(|e| kernel::Error::os(&e, Some(dir)))?;
    }
    Ok(())
}

/// A hold that cannot be taken, said with what and who: the reader cannot go on without it.
fn unholdable(work: &Path, e: &std::io::Error) -> kernel::Error {
    let fleet = work.file_name().unwrap_or_default().to_string_lossy();
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let mut error = kernel::Error::new(
        kernel::Kind::Io,
        format!("cannot take a hold on the files of run folder {fleet}: its {HOLDS}/ folder is not writable by this service (uid {uid}): {e}"),
    );
    error.errno = e.raw_os_error();
    error
}

/// Whether a name in the due folder is an entry. An entry is written through a temporary
/// file beside it (`<name>.<random>.tmp`, kernel::fs::atomic_json): one left there by a
/// service that died mid-write is not an entry.
fn is_entry(name: &str) -> bool {
    !name.starts_with('.') && !name.ends_with(".tmp")
}

/// The service starts: the temporary files a service that died mid-write left in the due
/// folder go (nothing writes an entry before the runners start). How many went.
pub fn remove_leftovers(state: &Path) -> usize {
    let Ok(entries) = fs::read_dir(state.join(DUE)) else { return 0 };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .filter(|entry| fs::remove_file(entry.path()).is_ok())
        .count()
}

/// The fleets whose `kind` job is due by `now` (every one of that kind when `early`), in
/// the order they are to run (below). An entry says its job's kind and time (written with
/// the record, `update`), so an entry of another kind or one not due yet is passed over
/// without reading its fleet's record. An entry its record contradicts is made to say what
/// the record says.
pub fn due(state: &Path, kind: Kind, now: f64, early: bool) -> kernel::Result<Vec<Fleet>> {
    let dir = state.join(DUE);
    let names = match fs::read_dir(&dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.file_name()).collect::<Vec<_>>(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(kernel::Error::os(&e, Some(&dir))),
    };
    let mut found = vec![];
    for name in names {
        let Some(name) = name.to_str().filter(|n| is_entry(n)) else { continue };
        let Ok(Some(entry)) = kernel::fs::read::<DueEntry>(&dir.join(name)) else { continue };
        if entry.kind != kind || (entry.next_at > now && !early) {
            continue;
        }
        let fleet = Fleet::new(state, &entry.work, &entry.key);
        let record = match fleet.work.join(RECORD).exists().then(|| fleet.read()).transpose()? {
            Some(record) => record,
            // No record. A fleet's first save writes its entry, then its record, under the
            // fleet's lock (`update`): the entry is judged under that lock, or this pass would
            // drop the entry of a save that is being recorded and nothing would run it.
            None if fleet.work.join("runtime").is_dir() => {
                fleet.resync_entry()?;
                continue;
            }
            // The run folder is gone (its fleet erased): there is no lock to take.
            None => {
                remove(&fleet.due_entry())?;
                continue;
            }
        };
        match record.due() {
            // The order: saves of the most recent stop first (a user who just stopped a fleet
            // is waiting for its saved run; a backlog of old stops can wait a while longer),
            // releases soonest due first.
            Some((k, at)) if k == kind && (at <= now || early) => {
                let order = if kind == Kind::Archive { -record.stopped_at.unwrap_or(0.0) } else { at };
                found.push((order, fleet))
            }
            // The record names another job or another time than its entry said.
            _ => fleet.resync_entry()?,
        }
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(found.into_iter().map(|(_, f)| f).collect())
}

/// The soonest due time among the `kind` jobs that are waiting, by the due entries alone: how
/// long a runner may sleep. A time already past is a job that is due and could not begin yet
/// (its fleet's images are still let go of, or another worker has it): the runner looks
/// again shortly.
pub fn next_due(state: &Path, kind: Kind) -> Option<f64> {
    fs::read_dir(state.join(DUE))
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| is_entry(&entry.file_name().to_string_lossy()))
        .filter_map(|entry| kernel::fs::read::<DueEntry>(&entry.path()).ok().flatten())
        .filter(|entry| entry.kind == kind)
        .map(|entry| entry.next_at)
        .min_by(f64::total_cmp)
}

/// A holder of a fleet's mounts; dropping it lets go and removes its hold file.
pub struct Hold {
    work: PathBuf,
    path: PathBuf,
    file: Option<kernel::fs::Locked>,
}

impl Hold {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // Release the flock first, then unlink this hold's unique file.
        // Each hold uses a unique `<holder>-<pid>-<seq>` path, so no other live holder
        // opens this path, and `unheld` ignores `NotFound`.
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

/// Nobody but `except` (a hold being let go) holds the fleet's mounts: every other hold
/// file can be locked exclusively, so no live process has it. Sweeps all unlocked stale
/// hold files even when another hold is still active.
pub fn unheld(work: &Path, except: Option<&Path>) -> kernel::Result<bool> {
    let dir = work.join(HOLDS);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(kernel::Error::os(&e, Some(&dir))),
    };
    let mut held = false;
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if Some(path.as_path()) == except {
            continue;
        }
        let Ok(file) = File::open(&path) else { continue };
        match kernel::fs::flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => remove(&path)?,
            Err(e) if e.is_blocking() => held = true,
            Err(e) => return Err(e),
        }
    }
    Ok(!held)
}

fn remove(path: &Path) -> kernel::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(kernel::Error::os(&e, Some(path))),
        _ => Ok(()),
    }
}

/// The workspaces whose job a worker of this service is running: several workers run one
/// kind of job, and none begins a job a sibling has.
pub type Running = std::sync::Mutex<std::collections::BTreeSet<PathBuf>>;

/// Run every `kind` job due by `now` (every one when `early`) that no other worker has
/// (`running`), in `due`'s order, one after another: begin (the attempt is counted first, so a
/// crash mid-job is replayed as the next attempt), `work`, then settle. A job cancelled
/// meanwhile settles nothing. Several workers calling this with one `running` set run that
/// many jobs at once, so a long job does not hold up the ones due behind it.
pub fn run_due(state: &Path, kind: Kind, now: f64, early: bool, running: &Running, work: impl FnMut(&Fleet, &Attempt) -> Outcome) -> kernel::Result<usize> {
    run_due_when(state, kind, now, early, running, |_| None, work)
}

/// `run_due` with a precondition: a job whose fleet is not `ready` (Some: why not; a
/// stopped fleet's images still held by its file server's namespace) is not begun, so no
/// attempt is counted and nothing fails: the runner's next pass looks again. Past
/// `volumes.unmount_stuck_s` after its due time the let-go counts as stuck, and the job
/// begins anyway: it then fails with that reason under the one retry rule.
pub fn run_due_when(
    state: &Path,
    kind: Kind,
    now: f64,
    early: bool,
    running: &Running,
    mut ready: impl FnMut(&Fleet) -> Option<String>,
    mut work: impl FnMut(&Fleet, &Attempt) -> Outcome,
) -> kernel::Result<usize> {
    let stuck_s = multiplet_config::get().volumes.unmount_stuck_s;
    let mut ran = 0;
    for fleet in due(state, kind, now, early)? {
        if !running.lock().unwrap().insert(fleet.work.clone()) {
            continue;
        }
        let done = (|| -> kernel::Result<bool> {
            if ready(&fleet).is_some() && fleet.read()?.due().is_some_and(|(_, at)| now < at + stuck_s) {
                return Ok(false);
            }
            let Some(attempt) = fleet.update(|r| r.begin(kind, now, early))? else { return Ok(false) };
            let outcome = work(&fleet, &attempt);
            let at = kernel::clock::wall_time().max(now);
            fleet.update(|r| r.finish(&attempt, outcome, at))?;
            Ok(true)
        })();
        running.lock().unwrap().remove(&fleet.work);
        ran += usize::from(done?);
    }
    Ok(ran)
}

/// A reader's hold on a stopped fleet's mounts: dropping it lets go, and the last holder
/// to let go has them unmounted (`let_go`, the host service's `exports let-go`), at once or
/// after the reading's linger.
#[must_use = "the mounts are held only while the reading lives"]
pub struct Reading {
    hold: Option<Hold>,
    let_go: Option<Box<dyn FnOnce() + Send>>,
    linger: std::time::Duration,
}

impl Reading {
    pub fn held(hold: Hold, let_go: Box<dyn FnOnce() + Send>) -> Self {
        Reading { hold: Some(hold), let_go: Some(let_go), linger: std::time::Duration::ZERO }
    }

    /// Put the unmount off for `after` once this reader is done, so the next read of the
    /// fleet finds the images mounted. (Unmounted after each read and mounted again for the next, a read
    /// of a stopped fleet's file took two to three seconds, most of it inside the request.)
    pub fn lingering(mut self, after: std::time::Duration) -> Self {
        self.linger = after;
        self
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        let Some(hold) = self.hold.take() else { return };
        match self.let_go.take() {
            Some(let_go) if !self.linger.is_zero() => kept::keep(hold, let_go, self.linger),
            let_go => release(hold, let_go),
        }
    }
}

/// Forget the unmount put off for `work`'s mounts: the caller is about to remove them
/// itself (a fleet being deleted).
pub fn drop_kept(work: &Path) {
    kept::forget(work);
}

/// End a hold; its holder was the last: have the mounts unmounted.
fn release(hold: Hold, let_go: Option<Box<dyn FnOnce() + Send>>) {
    let (work, path) = (hold.work.clone(), hold.path.clone());
    drop(hold);
    if let Some(let_go) = let_go {
        if unheld(&work, Some(&path)).unwrap_or(false) {
            let_go();
        }
    }
}

/// The unmounts put off after a reader finished, one per workspace: a later reader's
/// replaces an earlier one's, and the time starts again. No hold is kept meanwhile: whatever
/// needs the mounts (a start, a delete) is not made to wait. When the time is up the mounts
/// are let go only if nobody holds them then.
mod kept {
    use super::{unheld, Hold};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    struct Kept {
        until: Instant,
        let_go: Box<dyn FnOnce() + Send>,
    }
    static KEPT: Mutex<BTreeMap<PathBuf, Kept>> = Mutex::new(BTreeMap::new());
    static CHANGED: Condvar = Condvar::new();
    static RELEASER: OnceLock<bool> = OnceLock::new();

    pub(super) fn keep(hold: Hold, let_go: Box<dyn FnOnce() + Send>, after: Duration) {
        let running = *RELEASER.get_or_init(|| std::thread::Builder::new().name("read-mounts".into()).spawn(let_go_when_due).is_ok());
        if !running {
            return super::release(hold, Some(let_go));
        }
        let work = hold.work.clone();
        drop(hold);
        KEPT.lock().unwrap().insert(work, Kept { until: Instant::now() + after, let_go });
        CHANGED.notify_one();
    }

    pub(super) fn forget(work: &std::path::Path) {
        KEPT.lock().unwrap().remove(work);
    }

    /// Sleeps until the earliest unmount is due (or one is added), then has the due let go.
    fn let_go_when_due() {
        let mut kept = KEPT.lock().unwrap();
        loop {
            let now = Instant::now();
            let due: Vec<PathBuf> = kept.iter().filter(|(_, k)| k.until <= now).map(|(work, _)| work.clone()).collect();
            if !due.is_empty() {
                let gone: Vec<(PathBuf, Kept)> = due.into_iter().filter_map(|work| kept.remove(&work).map(|k| (work, k))).collect();
                drop(kept);
                for (work, k) in gone {
                    if unheld(&work, None).unwrap_or(false) {
                        (k.let_go)();
                    }
                }
                kept = KEPT.lock().unwrap();
                continue;
            }
            kept = match kept.values().map(|k| k.until).min() {
                Some(next) => CHANGED.wait_timeout(kept, next.saturating_duration_since(now)).unwrap().0,
                None => CHANGED.wait(kept).unwrap(),
            };
        }
    }
}

impl std::fmt::Debug for Reading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reading").field("hold", &self.hold.as_ref().map(Hold::path)).finish()
    }
}

// ------------------------------------------------------------- the policy ---

/// When a stop at `stopped_at`, once saved and verified, may leave this machine (the
/// hot-disk retention, `storage.hot_disk_retention_s`).
pub fn release_at(stopped_at: f64) -> f64 {
    stopped_at + multiplet_config::get().storage.hot_disk_retention_s as f64
}

/// The record of the workspace `work` as stored.
pub fn read(work: &Path) -> kernel::Result<Record> {
    Fleet::new(Path::new(""), work, "").read()
}

// ------------------------------------------- views for the node API (as before) ---

/// The newest stop's archive job or the version it saved.
pub enum Pack<'a> {
    Job(&'a Job),
    Saved(u64),
}

impl Record {
    pub fn pack(&self) -> Option<Pack<'_>> {
        match self.job.as_ref().filter(|job| job.kind == Kind::Archive) {
            Some(job) => Some(Pack::Job(job)),
            None => self.saved.map(|s| Pack::Saved(s.archive)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackState { Packing, Retrying, Failed, Saved }

impl Pack<'_> {
    pub fn state(&self) -> PackState {
        match self {
            Self::Job(job) if job.parked => PackState::Failed,
            Self::Job(job) if job.attempt > 0 && job.reason.is_some() => PackState::Retrying,
            Self::Job(_) => PackState::Packing,
            Self::Saved(_) => PackState::Saved,
        }
    }

    pub fn number(&self) -> Option<u64> {
        match self { Self::Job(job) => job.checkpoint, Self::Saved(number) => Some(*number) }
    }
}

/// The archive of the fleet's last stop, in the node API's words (`GET /fleets/{id}/archives`
/// "pack"): packing, retrying, failed, or saved, with its version folder under `base`.
pub fn pack_view(record: &Record, base: &Path) -> serde_json::Value {
    use serde_json::json;
    let Some(pack) = record.pack() else { return serde_json::Value::Null };
    let mut view = json!({"state": pack.state()});
    if let Pack::Job(job) = &pack {
        view["attempts"] = job.attempt.into();
        view["gave_up"] = job.parked.into();
    }
    if let Some(n) = pack.number() {
        view["path"] = json!(base.join(n.to_string()));
    }
    match pack {
        Pack::Job(job) if job.attempt > 0 && job.reason.as_deref() != Some("stopped") => view["error"] = json!(job.reason),
        Pack::Saved(_) if !record.unsaved.is_empty() => view["unsaved"] = json!(record.unsaved),
        _ => (),
    }
    view
}

/// Why the fleet's stop is to be archived, if it is (`pack_due`).
pub fn pack_due(record: &Record) -> Option<String> {
    record.job.as_ref().filter(|j| j.kind == Kind::Archive && !j.parked).map(|j| j.reason.clone().unwrap_or_default())
}

/// The storage tier as the node API names it: hot, releasing or archived.
pub fn tier(record: &Record) -> &'static str {
    match (record.local, record.job.as_ref()) {
        (Local::Present { .. }, Some(j)) if j.kind == Kind::Release && j.checkpoint.is_some() => "releasing",
        (Local::Present { .. }, _) => "hot",
        (Local::Released { .. }, _) => "archived",
    }
}

// ------------------------------------------------------------ reconcile ---

impl Fleet {
    /// Compare the fleet's durable stop record (`stopped_since`: when its lasting stop
    /// happened, None while it runs or holds) with the record: a stop the record was not
    /// told of is recorded now, so no saved run depends on one notification.
    pub fn reconcile(&self, stopped_since: Option<f64>) -> kernel::Result<()> {
        match stopped_since {
            Some(at) if self.read()?.stopped_at.is_none_or(|seen| at > seen) => self.update(|r| r.stopped(at)),
            _ => Ok(()),
        }
    }
}

/// The service starts: every workspace's durable stop record compared with its storage
/// record (`Fleet::reconcile`), once. This covers a stop whose notification was lost
/// while the service was down. An archive job does not need the fleet id; the
/// controller's next call names it again. How many stops it scheduled.
pub fn reconcile_all(state: &Path, projects: &Path, stopped_since: impl Fn(&Path) -> Option<f64>) -> kernel::Result<usize> {
    let mut scheduled = 0;
    let Ok(entries) = fs::read_dir(projects) else { return Ok(0) };
    for entry in entries.filter_map(|e| e.ok()) {
        let work = entry.path();
        if !work.is_dir() {
            continue;
        }
        let fleet = Fleet::new(state, &work, "");
        let before = fleet.read()?.jobs;
        fleet.reconcile(stopped_since(&work))?;
        scheduled += usize::from(fleet.read()?.jobs != before);
    }
    Ok(scheduled)
}

#[cfg(test)]
mod hold_hygiene_tests {
    use super::*;

    #[test]
    fn hold_drop_unlinks_and_unheld_sweeps_stale_files_even_while_held() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let h1 = hold(&work, "reader").unwrap();
        let p1 = h1.path().to_path_buf();
        assert!(p1.exists());
        drop(h1);
        assert!(!p1.exists(), "Hold::drop must unlink its hold file");

        let active = hold(&work, "job").unwrap();
        // Simulate stale unlocked files left by crashed processes.
        let stale_a = work.join(HOLDS).join("reader-0-0");
        let stale_z = work.join(HOLDS).join("zzz-reader-0-1");
        fs::write(&stale_a, b"").unwrap();
        fs::write(&stale_z, b"").unwrap();
        assert!(!unheld(&work, None).unwrap(), "active hold still held");
        assert!(!stale_a.exists() && !stale_z.exists(), "unheld must sweep all unlocked stale files even when another hold is active");
        drop(active);
        assert!(unheld(&work, None).unwrap());
    }
}
