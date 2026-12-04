//! Test the controller reader through the unprivileged export filesystem checks.
#[path = "support/store.rs"]
mod store;
use ::controller::{effects::*, Controller};
use multiplet_disk::exports::exportfs;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

struct Reader {
    dir: tempfile::TempDir,
    asks: RefCell<Vec<PathBuf>>,
    answer: RefCell<BTreeMap<String, String>>,
    let_goes: Arc<std::sync::atomic::AtomicUsize>,
}
impl Reader {
    fn new() -> Controller<Self> {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("work/volumes/shared")).unwrap();
        Controller::new(store::node(dir.path()), Self {
            dir,
            asks: Default::default(),
            answer: Default::default(),
            let_goes: Default::default(),
        })
    }
    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }
}
impl Exports for Reader {
    fn mount_exports(&self, work: &Path) -> kernel::Result<BTreeMap<String, String>> {
        self.asks.borrow_mut().push(work.to_owned());
        Ok(self.answer.borrow().clone())
    }
    fn let_go(&self, _: &Path) -> Box<dyn FnOnce() + Send> {
        let count = self.let_goes.clone();
        Box::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    }
    fn export_unavailable(&self, path: &Path) -> ::controller::Result<bool> {
        let unavailable = multiplet_disk::disk_quota::exportfs().unavailable(path).map_err(|e| {
            let mut error = hostbase::errors::Error::new(e.class(), e.to_string());
            if let multiplet_disk::exports::errors::Error::Os { errno, .. } = &e {
                error.errno = Some(*errno);
            }
            ::controller::Error::from(error)
        })?;
        Ok(unavailable.is_some())
    }
}
#[test]
fn test_a_reader_of_plain_exports_asks_nothing() {
    let c = Reader::new();
    let shared = c.effects.work().join("volumes/shared");
    fs::write(shared.join("results.txt"), "x").unwrap();
    let _ = c.readable_exports(&c.effects.work(), &[shared]).unwrap();
    assert!(c.effects.asks.borrow().is_empty());
}
#[test]
fn test_the_hosts_answer_decides_and_a_reader_of_mounted_images_asks_nothing() {
    let c = Reader::new();
    let shared = c.effects.work().join("volumes/shared");
    fs::write(shared.join(exportfs::IMAGE), "a tenant's file").unwrap();
    let read = || c.readable_exports(&c.effects.work(), std::slice::from_ref(&shared));
    let _ = read().unwrap();
    assert_eq!(c.effects.asks.borrow().as_slice(), &[c.effects.work()]);
    c.effects.answer.borrow_mut().insert(
        shared.to_str().unwrap().into(),
        "the storage image of volumes/shared is not mounted".into(),
    );
    let error = read().unwrap_err();
    assert_eq!(error.kind, kernel::Kind::Unavailable);
    assert!(error.message.contains("not mounted"));
    c.effects.answer.borrow_mut().clear();
    fs::write(shared.join("results.txt"), "x").unwrap();
    let _ = read().unwrap();
    assert_eq!(c.effects.asks.borrow().len(), 2);
}

#[test]
fn a_reader_holds_the_images_and_the_last_to_let_go_has_them_unmounted() {
    multiplet_config::set_thread(multiplet_config::config_with(serde_json::json!({"storage.read_mounts_linger_s": 0})));
    let c = Reader::new();
    let n = &c.effects;
    let shared = n.work().join("volumes/shared");
    let first = c.readable_exports(&n.work(), std::slice::from_ref(&shared)).unwrap();
    let second = c.readable_exports(&n.work(), std::slice::from_ref(&shared)).unwrap();
    drop(first);
    assert_eq!(n.let_goes.load(std::sync::atomic::Ordering::SeqCst), 0, "another reader still holds them");
    drop(second);
    assert_eq!(n.let_goes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(n.asks.borrow().is_empty(), "nothing needed mounting");
}

#[test]
fn nothing_waits_for_a_put_off_unmount_and_a_fleet_going_away_cancels_it() {
    multiplet_config::set_thread(multiplet_config::config_with(serde_json::json!({"storage.read_mounts_linger_s": 1})));
    let c = Reader::new();
    let n = &c.effects;
    let shared = n.work().join("volumes/shared");
    drop(c.readable_exports(&n.work(), std::slice::from_ref(&shared)).unwrap());
    // Nothing holds the mounts while the unmount is put off: a start or a delete does not wait.
    assert!(nodecore::run_storage::unheld(&n.work(), None).unwrap());
    nodecore::run_storage::drop_kept(&n.work());
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(n.let_goes.load(std::sync::atomic::Ordering::SeqCst), 0, "the one that asked removes the mounts itself");
}

/// A stopped fleet's files are read one request after another: each read unmounted the
/// images and the next mounted them again (two to three seconds a read on a live node).
#[test]
fn the_images_stay_mounted_for_a_while_after_the_last_reader_and_are_then_let_go() {
    multiplet_config::set_thread(multiplet_config::config_with(serde_json::json!({"storage.read_mounts_linger_s": 1})));
    let c = Reader::new();
    let n = &c.effects;
    let shared = n.work().join("volumes/shared");
    let let_goes = || n.let_goes.load(std::sync::atomic::Ordering::SeqCst);
    for _ in 0..3 {
        drop(c.readable_exports(&n.work(), std::slice::from_ref(&shared)).unwrap());
        assert_eq!(let_goes(), 0, "the next read finds them mounted");
    }
    // A reader that arrives while they are kept holds them past the time.
    let late = c.readable_exports(&n.work(), std::slice::from_ref(&shared)).unwrap();
    let waited = std::time::Instant::now();
    while let_goes() == 0 && waited.elapsed() < std::time::Duration::from_secs(3) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(let_goes(), 0, "a reader still holds them");
    drop(late);
    let waited = std::time::Instant::now();
    while let_goes() == 0 && waited.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(let_goes(), 1, "let go once, after the last reader's time was up");
    assert!(waited.elapsed() >= std::time::Duration::from_millis(900), "{:?}", waited.elapsed());
}
