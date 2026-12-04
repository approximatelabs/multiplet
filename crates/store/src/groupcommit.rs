//! Concurrent WAL fsync tickets. Every wait needs a flush started after its ticket.
//! Requests arriving during a flush share the next flush.
use crate::{Error, Result};
use num_bigint::BigUint;
use std::{
    collections::HashMap,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::Duration,
};
/// fsync of the file; a missing file has nothing to flush.
pub fn fsync_path(path: &Path) -> Result<()> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::value("open: embedded null character in path"));
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(e, Some(path))),
    };
    file.sync_all().map_err(|e| Error::io(e, Some(path)))
}
#[derive(Default, Clone)]
pub struct Tickets {
    pub requested: BigUint,
    pub settled: BigUint,
    pub synced: BigUint,
    pub flushes: BigUint,
    pub error: Option<Error>,
    running: bool,
}
pub struct GroupCommit {
    pub wal: PathBuf,
    tickets: Mutex<Tickets>,
    cond: Condvar,
}
impl GroupCommit {
    fn new(path: &Path) -> Arc<Self> {
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        Arc::new(Self {
            wal: hostbase::system::lexical(Path::new(&wal)),
            tickets: Mutex::default(),
            cond: Condvar::new(),
        })
    }
    pub fn tickets(&self) -> Tickets {
        self.tickets.lock().unwrap().clone()
    }
    pub fn wait(self: &Arc<Self>, timeout: f64) -> Result<()> {
        let mut s = self.tickets.lock().unwrap();
        s.requested += 1u8;
        let ticket = s.requested.clone();
        if !s.running {
            let group = self.clone();
            thread::Builder::new()
                .name("group-commit".into())
                .spawn(move || group.run())
                .map_err(|_| {
                    let e = Error::new("Runtime", "can't start new thread");
                    Error::os_plain(format!("group commit could not start its flusher: {e}")).from_cause(e)
                })?;
            s.running = true;
        }
        self.cond.notify_all();
        let s = if timeout.is_nan() {
            self.cond.wait_while(s, |s| s.settled < ticket).unwrap()
        } else {
            let nanos = timeout.max(0.) * 1e9;
            if nanos >= 9223372036854775808.0 {
                return Err(Error::new(
                    "Overflow",
                    "timestamp out of range for platform time_t",
                ));
            }
            self.cond
                .wait_timeout_while(s, Duration::from_nanos(nanos.ceil() as u64), |s| {
                    s.settled < ticket
                })
                .unwrap()
                .0
        };
        if s.settled < ticket {
            return Err(Error::os_plain(format!(
                "group commit did not finish within {} s",
                timeout
            )));
        }
        if s.synced < ticket {
            return Err(Error::os_plain(format!(
                "group commit failed: {}",
                s.error.as_ref().unwrap()
            )));
        }
        Ok(())
    }
    fn run(self: Arc<Self>) {
        loop {
            let (mut s, _) = self
                .cond
                .wait_timeout_while(
                    self.tickets.lock().unwrap(),
                    Duration::from_secs_f64(multiplet_config::get().database.batch_thread_idle_s),
                    |s| s.requested <= s.settled,
                )
                .unwrap();
            if s.requested <= s.settled {
                s.running = false;
                return;
            }
            let target = s.requested.clone();
            drop(s);
            let result = fsync_path(&self.wal);
            let mut s = self.tickets.lock().unwrap();
            s.settled = target.clone();
            match result {
                Ok(()) => {
                    s.synced = target;
                    s.flushes += 1u8;
                }
                Err(e) => s.error = Some(e),
            }
            self.cond.notify_all();
        }
    }
}
pub fn for_database(database: &Path) -> Arc<GroupCommit> {
    type Registry = Mutex<HashMap<(u32, std::ffi::OsString), Arc<GroupCommit>>>;
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    let normalized = hostbase::system::resolve(database)
        .unwrap_or_else(|_| hostbase::system::lexical(database));
    REGISTRY
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .entry((std::process::id(), normalized.as_os_str().to_owned()))
        .or_insert_with(|| GroupCommit::new(&normalized))
        .clone()
}
