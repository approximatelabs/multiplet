//! The controller's collector of finished host jobs: one thread and one host connection
//! per host socket, however many jobs are pending. The host lists every job that ends
//! (`backends::ended`); a pending job's fleet is woken (`wake`) when its id appears. A
//! host that refuses (an older one) is not asked again: its jobs wait for the full pass.
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

/// Ended ids kept for a job registered after the host already listed it.
const RECENT: usize = 4096;

#[derive(Default)]
struct Collector {
    pending: HashMap<String, (PathBuf, String)>,
    recent: VecDeque<String>,
    refused: bool,
}
type Shared = Arc<Mutex<Collector>>;
static COLLECTORS: LazyLock<Mutex<HashMap<PathBuf, Shared>>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Wake `fleet` of the node at `root` when the host job `id` ends.
pub fn watch(socket: &Path, root: &Path, id: &str, fleet: &str) {
    let collector = lock(&COLLECTORS)
        .entry(socket.to_path_buf())
        .or_insert_with(|| collect(socket.to_path_buf()))
        .clone();
    let mut c = lock(&collector);
    if c.refused {
        return;
    }
    if c.recent.iter().any(|r| r == id) {
        drop(c);
        return crate::wake::fleet(root, fleet);
    }
    c.pending.insert(id.to_owned(), (root.to_path_buf(), fleet.to_owned()));
}

/// The jobs the collector of `socket` waits on; None once its host refused.
pub fn watching(socket: &Path) -> Option<usize> {
    let collector = lock(&COLLECTORS).get(socket)?.clone();
    let c = lock(&collector);
    (!c.refused).then_some(c.pending.len())
}

fn collect(socket: PathBuf) -> Shared {
    let shared = Shared::default();
    let collector = shared.clone();
    let spawned = std::thread::Builder::new().name("host-jobs".into()).spawn(move || {
        let mut after = -1;
        loop {
            let config = multiplet_config::get();
            match crate::backends::ended(&socket, after, config.controller.result_wait_s) {
                Ok((ids, next)) => {
                    after = next;
                    let mut woken = vec![];
                    let mut c = lock(&collector);
                    for id in ids {
                        match c.pending.remove(&id) {
                            Some(fleet) => woken.push(fleet),
                            None => {
                                c.recent.push_back(id);
                                if c.recent.len() > RECENT {
                                    c.recent.pop_front();
                                }
                            }
                        }
                    }
                    drop(c);
                    for (root, fleet) in woken {
                        crate::wake::fleet(&root, &fleet);
                    }
                }
                Err(e) if e.class == "Refused" => {
                    let mut c = lock(&collector);
                    c.refused = true;
                    c.pending.clear();
                    return;
                }
                // The host restarting: ask again after a pass; the pass covers the jobs.
                Err(_) => std::thread::sleep(std::time::Duration::from_secs_f64(config.controller.pass_interval_s)),
            }
        }
    });
    if spawned.is_err() {
        lock(&shared).refused = true;
    }
    shared
}
