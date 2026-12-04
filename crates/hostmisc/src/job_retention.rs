//! Collect old host job directories after checking the worker identity and launch lock.
//! Rename each eligible directory under its lock before removing it. The next pass
//! finishes removals that were interrupted after the rename.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use multiplet_kernel::process::Identity;
use multiplet_kernel::{fs as kfs, Error, Result};


fn os(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::os(&e, Some(path))
}

/// The newest modification time of the directory `job` and its entries (seconds).
fn newest(job: &Path) -> Result<f64> {
    let seconds = |meta: fs::Metadata| meta.modified().ok().and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    let mut newest = seconds(fs::symlink_metadata(job).map_err(os(job))?);
    for entry in fs::read_dir(job).map_err(os(job))? {
        let path = entry.map_err(os(job))?.path();
        newest = newest.max(seconds(fs::symlink_metadata(&path).map_err(os(&path))?));
    }
    Ok(newest)
}

/// A job directory's name: an operation id, 32 lowercase hex digits.
fn operation(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Rename `job` aside under its launch lock when it is old enough, no call holds it and
/// its worker is gone: the renamed path and its size, or None.
fn claim(jobs: &Path, name: &str, now: f64, keep_s: f64) -> Result<Option<(PathBuf, u64)>> {
    let job = jobs.join(name);
    if !job.symlink_metadata().is_ok_and(|m| m.is_dir()) || now - newest(&job)? < keep_s {
        return Ok(None);
    }
    let lock = kfs::open_append(&job.join("launch.lock"))?;
    let renamed = (|| {
        match kfs::flock(&lock, libc::LOCK_EX | libc::LOCK_NB) {
            Err(e) if e.is_blocking() => return Ok(None), // a call for this operation is in flight
            other => other?,
        }
        if kfs::read::<Identity>(&job.join("process.json"))?.is_some_and(|worker| worker.alive()) {
            return Ok(None);
        }
        let mut size = 0;
        for entry in fs::read_dir(&job).map_err(os(&job))? {
            let path = entry.map_err(os(&job))?.path();
            size += fs::symlink_metadata(&path).map_err(os(&path))?.len();
        }
        let gone = jobs.join(format!(".collect-{name}"));
        fs::rename(&job, &gone).map_err(os(&job))?;
        Ok(Some((gone, size)))
    })();
    kfs::release(lock).and(renamed)
}

/// Remove the finished jobs under `<root>/jobs` older than `keep_s`. Returns
/// `(removed, bytes)`. Only operation directories (32 hex digits) are looked at,
/// and what an earlier pass left renamed but not yet removed. A job that cannot be
/// looked at is reported and the pass goes on; a damaged process record ends it.
pub fn collect(root: &Path, now: Option<f64>, keep_s: f64, report: &dyn Fn(&str)) -> Result<(u64, u64)> {
    let jobs = root.join("jobs");
    let now = now.unwrap_or_else(multiplet_kernel::clock::wall_time);
    let mut names: Vec<String> = match fs::read_dir(&jobs) {
        Ok(entries) => entries.map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned())).collect::<std::io::Result<_>>().map_err(os(&jobs))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(Error::os(&e, Some(&jobs))),
    };
    names.sort();
    let (mut removed, mut freed) = (0, 0);
    for name in names {
        let one = if name.starts_with(".collect-") {
            // a pass that stopped part way
            fs::remove_dir_all(jobs.join(&name)).map_err(os(&jobs)).map(|()| None)
        } else if operation(&name) {
            claim(&jobs, &name, now, keep_s).and_then(|claimed| match claimed {
                Some((gone, size)) => fs::remove_dir_all(&gone).map_err(os(&gone)).map(|()| Some(size)),
                None => Ok(None),
            })
        } else {
            Ok(None)
        };
        match one {
            Ok(Some(size)) => {
                removed += 1;
                freed += size;
            }
            Ok(None) => {}
            Err(error) if error.kind == multiplet_kernel::Kind::Io => report(&format!("job retention: {name}: {error}")),
            Err(error) => return Err(error),
        }
    }
    Ok((removed, freed))
}

/// Set to end the collection thread.
#[derive(Clone, Default)]
pub struct Stopped(Arc<(Mutex<bool>, Condvar)>);

impl Stopped {
    pub fn set(&self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }
    pub fn is_set(&self) -> bool {
        *self.0.0.lock().unwrap()
    }
    /// Wait at most `seconds` for it to be set; whether it is.
    pub fn wait(&self, seconds: f64) -> bool {
        let guard = self.0.0.lock().unwrap();
        let timeout = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX);
        *self.0.1.wait_timeout_while(guard, timeout, |set| !*set).unwrap().0
    }
}

/// The host service's collection thread: a pass now and every `storage.host_job_pass_s` over the jobs of
/// `hostRoot` in the platform config.
pub fn start(config: &serde_json::Value) -> Result<Stopped> {
    let root = config.get("hostRoot").and_then(|root| root.as_str()).map(PathBuf::from);
    start_with(root, multiplet_config::get().storage.host_job_pass_s, Arc::new(|line: &str| eprintln!("{line}")))
}

/// `start` with the pause between passes and where lines are reported.
pub fn start_with(root: Option<PathBuf>, pass_s: f64, report: Arc<dyn Fn(&str) + Send + Sync>) -> Result<Stopped> {
    let stopped = Stopped::default();
    let flag = stopped.clone();
    let serve = move || {
        while !flag.is_set() {
            // never the end of the thread
            match &root {
                None => report("job retention: pass failed: the platform config names no hostRoot"),
                Some(root) => match collect(root, None, multiplet_config::get().storage.host_job_keep_s, &|line| report(line)) {
                    Ok((0, _)) => {}
                    Ok((removed, freed)) => report(&format!("job retention: removed {removed} finished jobs ({} MiB)", freed >> 20)),
                    Err(error) => report(&format!("job retention: pass failed ({}: {})", error.class(), error.message)),
                },
            }
            flag.wait(pass_s);
        }
    };
    std::thread::Builder::new().name("job-retention".into()).spawn(serve).map_err(|e| Error::os(&e, None))?;
    Ok(stopped)
}
