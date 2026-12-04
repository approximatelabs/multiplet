//! The names a fleet has used (`identities`): its agents' and its VMs' ids. A name that
//! leaves the fleet's document is retired, not removed, so it is never given to another.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;

/// A fleet's names of a kind (`agents`, `vms`): the active ones, or the retired ones.
pub fn names(db: &Database, fleet: &str, kind: &str, retired: bool) -> Result<Vec<String>> {
    rows(db, "SELECT name FROM identities WHERE fleet=? AND kind=? AND retired=?", rusqlite::params![fleet, kind, retired], |r| r.get(0))
}

/// Whether a fleet has ever used `name` for a kind.
pub fn known(db: &Database, fleet: &str, kind: &str, name: &str) -> Result<bool> {
    Ok(row(db, "SELECT 1 FROM identities WHERE fleet=? AND kind=? AND name=?", rusqlite::params![fleet, kind, name], |_| Ok(()))?.is_some())
}

/// How many names of a kind a fleet has ever used.
pub fn count(db: &Database, fleet: &str, kind: &str) -> Result<usize> {
    Ok(rows(db, "SELECT name FROM identities WHERE fleet=? AND kind=?", rusqlite::params![fleet, kind], |r| r.get::<_, String>(0))?.len())
}

/// The fleet's document now names exactly `wanted` for a kind: an active name that is no
/// longer wanted is retired, and a wanted one that is new is added (one that was retired
/// stays retired).
pub fn follow(db: &Database, fleet: &str, kind: &str, wanted: &[&str]) -> Result<()> {
    for name in names(db, fleet, kind, false)? {
        if !wanted.contains(&name.as_str()) {
            write(db, "UPDATE identities SET retired=1 WHERE fleet=? AND kind=? AND name=?", rusqlite::params![fleet, kind, name])?;
        }
    }
    for name in wanted {
        write(db, "INSERT OR IGNORE INTO identities(fleet,kind,name) VALUES(?,?,?)", rusqlite::params![fleet, kind, name])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn a_name_that_leaves_the_document_is_retired_and_never_active_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                follow(db, "f", "agents", &["amy", "zed"]).unwrap();
                follow(db, "f", "vms", &["vm-0"]).unwrap();
                assert_eq!(names(db, "f", "agents", false).unwrap(), ["amy", "zed"]);
                follow(db, "f", "agents", &["amy", "bob"]).unwrap();
                assert_eq!((names(db, "f", "agents", false).unwrap(), names(db, "f", "agents", true).unwrap()), (vec!["amy".to_owned(), "bob".to_owned()], vec!["zed".to_owned()]));
                // A retired name that comes back in the document stays retired.
                follow(db, "f", "agents", &["amy", "zed"]).unwrap();
                assert_eq!(names(db, "f", "agents", false).unwrap(), ["amy"]);
                assert_eq!(names(db, "f", "agents", true).unwrap(), ["bob", "zed"]);
                assert!(known(db, "f", "agents", "zed").unwrap() && !known(db, "g", "agents", "zed").unwrap());
                assert_eq!((count(db, "f", "agents").unwrap(), count(db, "f", "vms").unwrap()), (3, 1));
                Ok(())
            })
            .unwrap();
    }
}
