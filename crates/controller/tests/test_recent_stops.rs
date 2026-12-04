//! A stop whose notification to the storage record was lost is archived by the next
//! pass over recently stopped fleets, without a restart; settled fleets are not looked at.
#[path = "support/store.rs"]
mod store;
use ::controller::{effects::*, Controller};
use nodecore::run_storage::{self, Kind};
use std::cell::RefCell;
use std::path::Path;

const RECENT: &str = "00000000-0000-4000-8000-000000000001";
const SETTLED: &str = "00000000-0000-4000-8000-000000000002";

struct Node {
    dir: tempfile::TempDir,
    shown: RefCell<Vec<String>>,
}

impl ColdStore for Node {
    /// The host service's answer: every call compares the durable stop record (here, a
    /// stop at 950) with the storage record, as the real host does.
    fn storage(&self, action: StorageAction, work: &Path, key: &str) -> kernel::Result<StorageAnswer> {
        assert_eq!(action, StorageAction::Status);
        self.shown.borrow_mut().push(key.to_owned());
        run_storage::Fleet::new(&self.dir.path().join("state"), work, key).reconcile(Some(950.0))?;
        Ok(StorageAnswer { wait: None })
    }
}

fn fleet(db: &rusqlite::Connection, name: &str, uid: &str, stopped_at: f64) {
    db.execute(
        "INSERT INTO fleets(name,uid,generation,created,updated,workspace) VALUES(?1,?2,1,0,0,'projects/'||?1)",
        [name, uid],
    )
    .unwrap();
    db.execute(
        "UPDATE fleets SET intent=json_object('requested','stopped','stopped_at',?2) WHERE uid=?1",
        rusqlite::params![uid, stopped_at],
    )
    .unwrap();
}

#[test]
fn a_stop_whose_notification_was_lost_is_archived_by_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::node(dir.path());
    store.connect(|db| {
        fleet(db.connection(), "recent", RECENT, 950.0);
        fleet(db.connection(), "settled", SETTLED, 100.0);
        Ok(())
    })
    .unwrap();
    store::platform(&store, serde_json::json!({"archive": {"root": dir.path().join("archives")}}));
    for name in ["recent", "settled"] {
        std::fs::create_dir_all(dir.path().join("projects").join(name).join("runtime")).unwrap();
    }
    let c = Controller::new(store, Node { dir, shown: RefCell::new(vec![]) });
    assert_eq!(c.reconcile_recent_stops(1000.0).unwrap(), 1);
    let recent = nodecore::coldstore::fleet_key("recent", RECENT).unwrap();
    assert_eq!(*c.effects.shown.borrow(), [recent], "a settled fleet is never looked at");
    let record = run_storage::read(&c.effects.dir.path().join("projects/recent")).unwrap();
    assert_eq!(record.due().map(|d| d.0), Some(Kind::Archive), "the lost stop is archived");
    assert_eq!(c.reconcile_recent_stops(1010.0).unwrap(), 0, "at most once a minute");
}
