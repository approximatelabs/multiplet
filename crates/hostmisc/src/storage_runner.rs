//! Shared background run-storage runner (`runpack` v2 archive jobs + cold-disk releases)
//! parameterized over [`VolumeImages`] so Firecracker (loop-mounted ext4 images) and
//! POSIX/NFS host daemons share one implementation.

use crate::{archive_job, storage_health};
use hostbase::errors::{Error, Result};
use hostbase::hostops::{Storage as StorageReq, StorageAction};
use hostbase::system;
use multiplet_kernel as kernel;
use nodecore::coldstore::{self, VolumeImages};
use nodecore::run_storage::{self, Kind, Record, Wait};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// No-op [`VolumeImages`] for backends whose fleet volumes are plain POSIX directories
/// rather than loop-mounted ext4 images.
pub struct NoopVolumeImages;

impl VolumeImages for NoopVolumeImages {
    fn mount_workspace(&self, _work: &Path) -> Result<()> {
        Ok(())
    }

    fn unavailable(&self, _path: &Path) -> Result<Option<String>> {
        Ok(None)
    }

    fn release_image(&self, _path: &Path) -> Result<()> {
        Ok(())
    }
}

/// Typed wire reply for a host `storage` request (`stopped`/`start`/`delete`/`verified`/`status`).
#[derive(Clone, Debug, Serialize)]
pub struct StorageReply {
    pub record: Record,
    pub tier: &'static str,
    pub wait: Option<StorageWait>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum StorageWait {
    Ready { ready: bool },
    Failed { failed: String },
}

/// Background `runpack` archive + cold-release worker pool shared by multiple host backends.
pub struct StorageRunner<V: VolumeImages + Send + Sync + 'static> {
    cold: Arc<V>,
    archive: Arc<crate::node::Node>,
    check_let_go: bool,
    /// Wakes the runner when a storage call adds or advances a job.
    wake: Condvar,
    /// Monotonic wake counter so notifications arriving during `run_once` are never lost.
    woken: Mutex<u64>,
    /// Jobs currently in flight across workers.
    running: run_storage::Running,
    /// Platform config file path recorded at `run()` time (used on delete to find archive root).
    platform: OnceLock<PathBuf>,
}

fn state_root(work: &Path) -> PathBuf {
    kernel::paths::NodePaths::of_work(work)
        .map(|node| node.state().to_owned())
        .unwrap_or_default()
}

fn archive_error(err: kernel::Error) -> Error {
    Error::from(err)
}

impl<V: VolumeImages + Send + Sync + 'static> StorageRunner<V> {
    pub fn new(cold: Arc<V>, archive: Arc<crate::node::Node>, check_let_go: bool) -> Self {
        Self {
            cold,
            archive,
            check_let_go,
            wake: Condvar::new(),
            woken: Mutex::new(0),
            running: Default::default(),
            platform: OnceLock::new(),
        }
    }

    pub fn set_platform(&self, platform: PathBuf) {
        let _ = self.platform.set(platform);
    }

    /// Start the startup reconciliation thread and the Archive/Release worker threads.
    pub fn run(self: &Arc<Self>, platform: PathBuf, control_root: PathBuf, label: &'static str) -> Result<()> {
        self.set_platform(platform.clone());
        let node = kernel::paths::NodePaths::of_control(&control_root);
        let control = node
            .as_ref()
            .map(|n| n.control().to_owned())
            .unwrap_or_else(|| control_root.clone());
        let state = node
            .as_ref()
            .map(|n| n.state().to_owned())
            .unwrap_or_else(|| control_root.clone());

        let leftovers = run_storage::remove_leftovers(&state);
        if leftovers > 0 {
            println!("{label}: removed {leftovers} temporary file(s) an earlier service left in the due folder");
        }

        let (start_state, projects) = (state.clone(), control.join("projects"));
        std::thread::Builder::new()
            .name(format!("{label}-start"))
            .spawn(move || {
                let stopped_since =
                    |work: &Path| multiplet_meter::authority::stopped_since(work).ok().flatten();
                match run_storage::reconcile_all(&start_state, &projects, stopped_since) {
                    Ok(0) => (),
                    Ok(n) => eprintln!("{label}: {n} stops not yet recorded are archived now"),
                    Err(error) => eprintln!("{label}: stops not reconciled: {error}"),
                }
            })
            .map_err(|e| Error::io(e, None))?;

        let workers = multiplet_config::get().storage.job_workers.max(1) as usize;
        for (kind, count) in [(Kind::Archive, workers), (Kind::Release, 1)] {
            for worker in 0..count {
                let (this, platform, state) = (self.clone(), platform.clone(), state.clone());
                std::thread::Builder::new()
                    .name(format!("{label}-{kind:?}-{worker}").to_lowercase())
                    .spawn(move || loop {
                        let seen = *this.woken.lock().unwrap();
                        if let Err(error) = this.run_once(kind, &platform, &state) {
                            eprintln!("{label}: {kind:?} jobs: {error}");
                        }
                        let now = kernel::clock::wall_time();
                        let idle = multiplet_config::get().storage.idle_check_s as f64;
                        let wait = run_storage::next_due(&state, kind)
                            .map_or(idle, |at| (at - now).clamp(1.0, idle));
                        let held = this.woken.lock().unwrap();
                        if *held == seen {
                            drop(this.wake.wait_timeout(held, Duration::from_secs_f64(wait)));
                        }
                    })
                    .map_err(|e| Error::io(e, None))?;
            }
        }
        Ok(())
    }

    pub fn run_once(&self, kind: Kind, platform: &Path, state: &Path) -> Result<()> {
        let Some(config) = system::read_platform(platform)? else {
            return Ok(());
        };
        let settings = archive_job::settings(&config).map_err(archive_error)?;
        let Some(root) = settings.root else {
            return Ok(());
        };
        let policy = coldstore::settings();
        let now = kernel::clock::wall_time();
        let early = kind == Kind::Release
            && coldstore::usage_percent(state).is_ok_and(|p| p >= policy.watermarks.reclaim);
        if kind == Kind::Release && !policy.enabled {
            return Ok(());
        }
        let check_let_go = self.check_let_go;
        let ready = |fleet: &run_storage::Fleet| {
            if check_let_go {
                archive_job::let_go_pending(self.archive.as_ref(), &fleet.work)
            } else {
                None
            }
        };
        run_storage::run_due_when(state, kind, now, early, &self.running, ready, |fleet, attempt| {
            match kind {
                Kind::Archive => archive_job::archive(self.archive.as_ref(), fleet, attempt, &config),
                Kind::Release => coldstore::release(
                    self.cold.as_ref(),
                    fleet,
                    attempt,
                    &root,
                    policy.keep_local_archive || !coldstore::linked(&fleet.work),
                ),
            }
        })?;
        Ok(())
    }

    pub fn health_status(&self) -> storage_health::Health {
        storage_health::status()
    }

    pub fn before_start(
        &self,
        work: &Path,
        config: &(impl serde::Serialize + ?Sized),
    ) -> Result<Option<String>> {
        let raw = serde_json::to_value(config).map_err(|e| Error::value(e.to_string()))?;
        archive_job::before_start(self.archive.as_ref(), work, &raw).map_err(archive_error)
    }

    /// Reconcile a fleet's storage record, apply `action`, wake the worker threads, and
    /// return the updated record/tier/wait summary.
    pub fn handle_action(
        &self,
        action: &str,
        work: &Path,
        fleet: &str,
        archive: Option<u64>,
    ) -> Result<StorageReply> {
        let state = state_root(work);
        let record = run_storage::Fleet::new(&state, work, fleet);
        let stopped_since = multiplet_meter::authority::stopped_since(work).ok().flatten();
        record.reconcile(stopped_since)?;
        let wait = match action {
            "stopped" => None,
            "start" => Some(record.update(Record::start_wanted)?),
            "delete" => {
                match self
                    .platform
                    .get()
                    .map(|p| system::read_platform(p))
                    .transpose()?
                    .flatten()
                {
                    Some(config) => archive_job::deleted(self.archive.as_ref(), &record, &config)
                        .map_err(archive_error)?,
                    None => record.update(Record::deleted)?,
                }
                None
            }
            "verified" => {
                let archive =
                    archive.ok_or_else(|| kernel::Error::invalid("verified needs the archive version"))?;
                let at = multiplet_meter::authority::stopped_since(work)
                    .ok()
                    .flatten()
                    .map(run_storage::release_at);
                record.update(|r| r.verified(archive, at))?;
                None
            }
            _ => None,
        };
        *self.woken.lock().unwrap() += 1;
        self.wake.notify_all();
        let current = record.read()?;
        let wait = match wait {
            Some(Wait::Ready) => Some(StorageWait::Ready { ready: true }),
            Some(Wait::Failed(failed)) => Some(StorageWait::Failed { failed }),
            None => None,
        };
        Ok(StorageReply {
            tier: run_storage::tier(&current),
            record: current,
            wait,
        })
    }

    /// Validate and dispatch a typed `hostops::Storage` request (non-`Forget` actions).
    pub fn handle_request(&self, req: &StorageReq, control_root: &Path) -> Result<Option<StorageReply>> {
        let Some(work) = validate_storage_request(req, control_root)? else {
            return Ok(None);
        };
        let action = match req.action {
            StorageAction::Stopped => "stopped",
            StorageAction::Start => "start",
            StorageAction::Delete => "delete",
            StorageAction::Verified => "verified",
            StorageAction::Status => "status",
            StorageAction::Forget | StorageAction::VerifyForget => {
                return Err(Error::control("forget/verify-forget must be handled by the host eraser"));
            }
        };
        self.handle_action(action, &work, &req.fleet, req.archive).map(Some)
    }
}

/// Validate a `hostops::Storage` request's workspace (under `<controlRoot>/projects`) and
/// 36-char UUID fleet id. Returns `Ok(None)` for node-internal workspaces (`_build-*`, `preparations/*`).
pub fn validate_storage_request(req: &StorageReq, control_root: &Path) -> Result<Option<PathBuf>> {
    let work = system::resolve(&system::lexical(&req.workspace))?;
    let projects = system::resolve(&system::lexical(&control_root.join("projects")))?;
    if !system::is_relative_to(&work, &projects) {
        return Err(Error::control("storage outside project root"));
    }
    let fleet = &req.fleet;
    let valid = fleet.len() == 36
        && fleet
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    if !valid {
        return Err(Error::control("storage needs the fleet id"));
    }
    if system::node_work(&work) {
        return Ok(None);
    }
    Ok(Some(work))
}
