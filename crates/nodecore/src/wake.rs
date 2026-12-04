//! What wakes a node's lifecycle lane: a command that changed a fleet, a host job of a
//! fleet that finished, or the full pass asking for every fleet (the safety net). One
//! registry per state directory, in the process that serves it. A hint, not a fact: the
//! lane reads every fleet's state again, so a lost or extra wake costs only latency.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

/// The fleets woken since the lane last took them.
#[derive(Default, Debug)]
pub struct Woken {
    pub fleets: BTreeSet<String>,
    /// every fleet: the safety-net pass
    pub all: bool,
}

#[derive(Default)]
struct Registry {
    woken: Mutex<(HashMap<PathBuf, Woken>, u64)>,
    changed: Condvar,
}
static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::default);

/// One key per state directory, however it is named.
fn key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn registry() -> MutexGuard<'static, (HashMap<PathBuf, Woken>, u64)> {
    REGISTRY.woken.lock().unwrap_or_else(|p| p.into_inner())
}

fn wake(root: &Path, fleet: Option<&str>) {
    let root = key(root);
    let entry = &mut *registry();
    let woken = entry.0.entry(root).or_default();
    match fleet {
        Some(name) => drop(woken.fleets.insert(name.to_owned())),
        None => woken.all = true,
    }
    REGISTRY.changed.notify_all();
}

/// `name` changed: serve it now.
pub fn fleet(root: &Path, name: &str) {
    wake(root, Some(name))
}

/// Serve every fleet.
pub fn all(root: &Path) {
    wake(root, None)
}

/// End every `wait` now with nothing (its caller is stopping).
pub fn interrupt() {
    registry().1 += 1;
    REGISTRY.changed.notify_all();
}

/// Take what was woken, waiting up to `timeout` for something or an `interrupt`.
pub fn wait(root: &Path, timeout: Duration) -> Option<Woken> {
    let root = key(root);
    let guard = registry();
    let epoch = guard.1;
    let (mut guard, _) = REGISTRY
        .changed
        .wait_timeout_while(guard, timeout, |w| w.1 == epoch && !w.0.contains_key(&root))
        .unwrap_or_else(|p| p.into_inner());
    guard.0.remove(&root)
}

/// Take the fleets woken so far, without the safety-net request (which waits for the
/// lane's next turn).
pub fn take_fleets(root: &Path) -> BTreeSet<String> {
    let root = key(root);
    let mut guard = registry();
    let Some(entry) = guard.0.get_mut(&root) else {
        return BTreeSet::new();
    };
    let fleets = std::mem::take(&mut entry.fleets);
    if !entry.all {
        guard.0.remove(&root);
    }
    fleets
}
