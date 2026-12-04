//! A fleet's run data as the controller sees it (nodecore::run_storage): it tells the
//! host service's record of each lasting stop, each start and each resume, reads why a
//! start waits on it, and drops what goes with released runs (secrets, journal rows).
//! The host service owns the record and runs the archive, release and restore jobs.
use crate::effects::{ColdStore, Exports};
use crate::fleet::{Fleet, RunState};
use crate::{Controller, Value};
use kernel::Result;
use nodecore::run_storage::{Reading, Wait};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// What the controller tells the host service's storage record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageAction {
    /// A lasting stop: the run folder is a new revision, to be archived.
    Stopped,
    /// The destination verified this archive version.
    Verified(u64),
    /// A start wants the run folder (refused if its files have left this node).
    Start,
    Delete,
    Status,
}
impl StorageAction {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageAction::Stopped => "stopped",
            StorageAction::Verified(_) => "verified",
            StorageAction::Start => "start",
            StorageAction::Delete => "delete",
            StorageAction::Status => "status",
        }
    }
}

/// The host's answer: for a start, whether it may go now.
#[derive(Clone, Debug, PartialEq)]
pub struct StorageAnswer {
    pub wait: Option<Wait>,
}

impl<E: ColdStore> Controller<E> {
    /// Tell the host service's storage record; a refusal is logged and answered with
    /// no wait.
    pub fn storage_on(&self, action: StorageAction, name: &str, work: &Path, key: &str) -> Result<StorageAnswer> {
        match self.effects.storage(action, work, key) {
            Err(e) if e.is_control() => {
                self.log(&format!("storage {} of {name}: {e}", action.as_str()))?;
                Ok(StorageAnswer { wait: None })
            }
            r => r,
        }
    }
    pub(crate) fn storage_for(&self, action: StorageAction, fleet: &Fleet) -> Result<StorageAnswer> {
        let key = nodecore::coldstore::fleet_key(&fleet.name, &fleet.uid)?;
        self.storage_on(action, &fleet.name, &self.work(fleet), &key)
    }
    /// Every lasting stop is a saved run (US-16): a stop that is not a passing
    /// hold is told to the record, which archives it.
    pub fn storage_stopped(&self, fleet: &Fleet) -> Result<()> {
        if fleet.requested() == RunState::Stopped && self.archive_settings()?.enabled {
            self.storage_for(StorageAction::Stopped, fleet)?;
        }
        Ok(())
    }

    pub fn archive_root(&self) -> Result<Option<PathBuf>> {
        Ok(self.archive_settings()?.root)
    }

    /// The data filesystem's fullness; None when it cannot be read.
    fn disk_percent(&self) -> Result<Option<f64>> {
        match nodecore::coldstore::usage_percent(self.root()) {
            Err(e) if e.is_os() => Ok(None),
            r => Ok(Some(r?)),
        }
    }

    /// Why a fleet that would start cannot use its run data, else None: a released run
    /// does not start again; above the admission watermark nothing starts.
    pub fn storage_wait_for(&self, fleet: &Fleet) -> Result<Option<String>> {
        match self.storage_for(StorageAction::Start, fleet)?.wait {
            Some(Wait::Failed(why)) => return Ok(Some(why)),
            Some(Wait::Ready) | None => (),
        }
        let settings = nodecore::coldstore::settings();
        let percent = if settings.enabled && self.archive_root()?.is_some() { self.disk_percent()? } else { None };
        let limit = settings.watermarks.admission;
        Ok(percent.filter(|p| *p >= limit).map(|p| {
            format!("waiting for disk space: the node's data filesystem is {p:.1}% full (starts wait at {limit}%)")
        }))
    }
}

impl<E: ColdStore> Controller<E> {
    /// Why `resume` cannot continue the fleet: `(reason, message)` with a reason of the
    /// spec's NOT_RESUMABLE words, or None.
    pub(crate) fn resume_refusal(&self, workspace: &str, control: Option<&crate::fleet::ControlView>,
                                 mode: crate::fleet::LifetimeMode, remaining: Option<f64>) -> Result<Option<(String, String)>> {
        let refusal = |why: &str| -> Result<Option<(String, String)>> {
            let message = multiplet_spec::phases::NOT_RESUMABLE.iter().find(|(reason, _)| *reason == why).map_or(why, |(_, m)| *m);
            Ok(Some((why.into(), message.to_owned())))
        };
        let stop_reason = control.and_then(|c| c.stop_reason.as_deref());
        if stop_reason == Some("runtime_incompatible") {
            return refusal("runtime_incompatible");
        }
        if mode != crate::fleet::LifetimeMode::Manual && remaining.is_some_and(|r| r <= 0.0) {
            return refusal("lifetime_spent");
        }
        if stop_reason == Some("placement_failed") && control.and_then(|c| c.constraint(crate::PLACEMENT.key)).is_some() {
            return Ok(Some((
                "nothing_to_resume".into(),
                "Its placement here was given up on: it never ran on this node.".into(),
            )));
        }
        if let Some(root) = self.archive_root()? {
            if run_deleted(&self.workspace(workspace), &root)? {
                return refusal("run_deleted");
            }
        }
        // A fleet resumes only while its run is on this node: afterwards its saved run is a
        // dataset a new fleet mounts.
        if self.run_left(workspace)? {
            return refusal("run_archived");
        }
        Ok(None)
    }
    /// The fleet's run has left this node: its files were released, or a release has
    /// committed to removing them. Such a fleet does not start again.
    pub fn run_left(&self, workspace: &str) -> Result<bool> {
        let record = nodecore::run_storage::read(&self.workspace(workspace))?;
        let committed = |j: &nodecore::run_storage::Job| j.kind == nodecore::run_storage::Kind::Release && j.checkpoint.is_some();
        Ok(record.local.released() || record.job.as_ref().is_some_and(committed))
    }
}

impl<E: Exports> Controller<E> {
    /// Before reading export directories of a fleet's workspace `work` (a writable
    /// volume's `volumes/<name>`): the reader holds the fleet's mounts for as long as the
    /// returned reading lives; one whose image is not mounted (a stopped fleet's) is
    /// mounted by the host service, and the last holder to let go has it unmounted.
    /// Unavailable when it still cannot be read, by the host's answer (root tells an image
    /// from a tenant's file of that name). Otherwise one stat each.
    pub fn readable_exports(&self, work: &Path, paths: &[PathBuf]) -> Result<Reading> {
        let paths = paths.iter().map(|p| driver::system::lexical(p)).collect::<Vec<_>>();
        let hold = nodecore::run_storage::hold(work, "reader")?;
        let linger = std::time::Duration::from_secs(multiplet_config::get().storage.read_mounts_linger_s);
        let reading = Reading::held(hold, self.effects.let_go(work)).lingering(linger);
        for path in &paths {
            if self.effects.export_unavailable(path)? {
                let problems = self.effects.mount_exports(work)?;
                for p in &paths {
                    if let Some(cause) = problems.get(&p.to_string_lossy().into_owned()) {
                        return Err(kernel::Error::unavailable(format!("this fleet's files cannot be read now: {cause}")));
                    }
                }
                break;
            }
        }
        Ok(reading)
    }
}

impl<E> Controller<E> {
    /// Drop the secret values of fleets whose run data was released, every `controller.secrets_check_s`: they
    /// go with it, and the control plane sends them again when it resumes the fleet.
    pub fn step_secrets(&self, now: f64) -> Result<()> {
        let checked: Option<f64> = self.connect(|db| Ok(::store::settings::get(db, "secrets_checked_at").ok().flatten()))?;
        if now - checked.unwrap_or(0.0) < multiplet_config::get().controller.secrets_check_s {
            return Ok(());
        }
        self.connect(|db| Ok(::store::settings::set(db, "secrets_checked_at", &now)?))?;
        // Asked only of the fleets holding secrets: it read every fleet's storage record.
        let keep = |name: &str| -> kernel::Result<bool> {
            let workspace: Option<Option<String>> = self.connect(|db| {
                Ok(::store::fleets::identity(db, name)?.map(|fleet| fleet.workspace))
            }).map_err(kernel::Error::from)?;
            let Some(workspace) = workspace else { return Ok(false) };
            Ok(!nodecore::run_storage::read(&self.root().join(workspace.unwrap_or_default()))?.local.released())
        };
        nodecore::fleet_secrets::prune(self.root(), &keep, now).map_err(Into::into)
    }

    /// Retire the journal rows of cold stopped fleets whose archive is verified and
    /// whose history covers them, in short batches; a resume ends the retirement. A
    /// failure is counted (metric multiplet_upkeep_failures_total) and said; it never stops the tick.
    pub fn step_retention(&self, now: f64) -> Result<()> {
        let retention = Retention { controller: self, store: self.store.clone() };
        match nodecore::retention::step(&retention, now, || Ok(kernel::clock::monotonic())) {
            Err(e) if e.is_common() => Ok(upkeep_failed("database retention", &e)),
            Err(e) => Err(e),
            Ok(_) => Ok(()),
        }
    }
}

impl<E: crate::effects::Backend + ColdStore + Exports> Controller<E> {
    /// Recently stopped fleets are shown to the storage record (`reconcile_recent_stops`).
    /// At the stop watermark, stop the running fleet whose disk grew most (disk_full).
    /// Archives, releases (early, above the reclaim watermark) and restores are the host
    /// service's due jobs: nothing here looks at every fleet.
    pub fn step_storage(
        &self,
        now: f64,
        command: impl FnOnce(&str, &Value) -> crate::Result<Value>,
    ) -> Result<()> {
        if self.archive_settings()?.enabled {
            self.reconcile_recent_stops(now)?;
        }
        let settings = nodecore::coldstore::settings();
        if self.archive_root()?.is_none() || !settings.enabled {
            return Ok(());
        }
        if let Some(percent) = self.disk_percent()?.filter(|p| *p >= settings.watermarks.stop) {
            self.stop_fastest_growing(now, percent, command)?;
        }
        Ok(())
    }
}

impl<E: ColdStore> Controller<E> {
    /// The fleets asked to stop that are not settled yet (`phases::settled_sql`: their
    /// stop is under ten minutes old or something is unfinished), at most every
    /// `controller.recent_stops_s`: each is shown to the storage record, which compares its durable
    /// stop record and archives a stop whose notification was lost. Settled fleets are
    /// never looked at. Returns how many were shown.
    pub fn reconcile_recent_stops(&self, now: f64) -> Result<usize> {
        let rows: Option<Vec<(String, String, Option<String>)>> = self.connect(|db| {
            let at: Option<f64> = ::store::settings::get(db, "recent_stops_at").ok().flatten();
            if now - at.unwrap_or(0.0) < multiplet_config::get().controller.recent_stops_s {
                return Ok(None);
            }
            ::store::settings::set(db, "recent_stops_at", &now)?;
            let stopped = ::store::fleets::select(db, ::store::fleets::Which::StoppedUnsettled { now })?;
            Ok(Some(stopped.into_iter().map(|fleet| (fleet.name, fleet.uid, fleet.workspace)).collect()))
        })?;
        let rows = rows.unwrap_or_default();
        for (name, uid, workspace) in &rows {
            let key = nodecore::coldstore::fleet_key(name, uid)?;
            let work = self.root().join(workspace.as_deref().unwrap_or_default());
            self.storage_on(StorageAction::Status, name, &work, &key)?;
        }
        Ok(rows.len())
    }
}

/// The released run cannot be restored: no local archive pack and no verified copy.
fn run_deleted(work: &Path, archive_root: &Path) -> Result<bool> {
    let record = nodecore::run_storage::read(work)?;
    let here = |n: u64| nodecore::coldstore::archive_path(archive_root, work, n).join("manifest.json").is_file();
    Ok(record.local.released() && !record.saved.is_some_and(|s| s.verified_remote || here(s.archive)))
}

/// Platform archive configuration read directly from `platform.json` without pulling in `hostmisc`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveSettings {
    pub enabled: bool,
    pub root: Option<PathBuf>,
}

impl<E> Controller<E> {
    /// Where the archive job packs stopped runs (the platform's `archive`), and whether it
    /// packs at all.
    pub fn archive_settings(&self) -> Result<ArchiveSettings> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Stated {
            root: Option<PathBuf>,
            enabled: Option<bool>,
        }
        let config = self.platform()?;
        let stated: Stated = Option::deserialize(&config["archive"])
            .map_err(|e| kernel::Error::invalid(format!("archive settings: {e}")))?
            .unwrap_or_default();
        let control_root = config
            .get("controlRoot")
            .and_then(Value::as_str)
            .filter(|root| !root.is_empty());
        let root = stated
            .root
            .filter(|root| !root.as_os_str().is_empty())
            .or_else(|| control_root.map(|root| Path::new(root).join("run-archives")));
        Ok(ArchiveSettings {
            enabled: root.is_some() && stated.enabled.unwrap_or(true),
            root,
        })
    }
}

impl<E> Controller<E> {
    /// The fleet's request, token, queue and resource totals (`nodecore::archives`).
    pub(crate) fn run_summary(&self, name: &str) -> Result<nodecore::archives::Summary> {
        let fleet = self.view(&self.fleet(name)?.name)?;
        nodecore::archives::summary(&self.store, &nodecore::archives::FleetView {
            name: fleet.name,
            uid: Some(fleet.uid),
            generation: fleet.generation.into(),
            active_seconds: fleet.active_seconds.into(),
            workspace: fleet.workspace,
            spec: nodecore::archives::SpecDoc::deserialize(&fleet.spec)?,
        })
    }
}

/// An upkeep pass that failed: counted (metric multiplet_upkeep_failures_total) and said.
pub(crate) fn upkeep_failed(source: &str, error: &kernel::Error) {
    kernel::metrics::UPKEEP_FAILURES.inc(&[source]);
    eprintln!("node: {source} failed: {error}");
}

/// The controller as nodecore's retention reads it: the node store, its writer and
/// fleet locks, the fleets' index in creation order, events and log lines.
struct Retention<'a, E> {
    controller: &'a Controller<E>,
    store: nodecore::storage::Store,
}

impl<E> nodecore::retention::Controller for Retention<'_, E> {
    fn store(&self) -> &nodecore::storage::Store {
        &self.store
    }
    fn fleet_lock(&self, name: &str) -> Result<Box<dyn nodecore::authority::GateGuard + '_>> {
        Ok(Box::new(crate::orchestration::projections::fleet_lock(&self.store.root, name)?))
    }
    fn workspace(&self, fleet: &nodecore::retention::Fleet) -> Result<PathBuf> {
        Ok(kernel::fs::normalize(self.store.root.join(&fleet.workspace)))
    }
    fn window(&self, after: i64, limit: usize) -> Result<Vec<(i64, nodecore::retention::Fleet)>> {
        let rows = self.store.connect(|db| Ok(::store::fleets::list(db, ::store::fleets::Which::After { seq: after, limit: limit as i64 })?))?;
        // A fleet without a phase is not stopped: never eligible.
        Ok(rows.into_iter().filter_map(|fleet| {
            let phase = nodecore::phases::Phase::parse(fleet.phase.as_deref()?)?;
            Some((fleet.seq, nodecore::retention::Fleet { name: fleet.name, uid: fleet.uid, workspace: fleet.workspace.unwrap_or_default().into(), phase }))
        }).collect())
    }
    fn event(&self, fleet: &str, kind: &str, body: &nodecore::retention::Completion) -> Result<()> {
        Ok(self.controller.event(fleet, kind, &crate::values::to_value(body)?)?)
    }
    fn log(&self, message: &str) -> Result<()> {
        Ok(self.controller.log(message)?)
    }
}
