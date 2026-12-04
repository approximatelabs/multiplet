//! What is kept for one fleet beside what was asked of it and what the host observed: its
//! recovery state, its start backoff, the times of its start's stages and its placement
//! epoch. Each is a JSON value in a column of the fleet's own row, so it is there exactly
//! while the fleet is, and goes with the row when the fleet is erased.
//!
//! A build's allowance is kept the same way for a build, under a settings key until builds
//! have a column for it.
//!
//! Every such value is named here and read and written here only.
use crate::settings;
use crate::sql::{row, write};
use crate::storage::Database;
use kernel::Result;
use serde::{de::DeserializeOwned, Serialize};

/// One kept value, and whose it is.
#[derive(Clone, Copy, Debug)]
pub enum Kept<'a> {
    /// A fleet's recovery state: each failed component by its scope. By the fleet's uid.
    Recovery(&'a str),
    /// How a fleet's starts were cancelled or refused, for its backoff. By the fleet's uid.
    StartCancels(&'a str),
    /// When each stage of a fleet's start was reached. By the fleet's name.
    Stages(&'a str),
    /// The epoch of the placement a control plane gave a fleet. By the fleet's name.
    Placement(&'a str),
    /// What an image build may spend. By the build's tag.
    BuildAuthorization(&'a str),
}

/// Where a kept value is.
enum Place<'a> {
    /// A column of the row of the fleet whose `by` (`uid` or `name`) is `id`.
    Fleet { column: &'static str, by: &'static str, id: &'a str },
    Setting(String),
}

impl<'a> Kept<'a> {
    fn place(self) -> Place<'a> {
        match self {
            Self::Recovery(id) => Place::Fleet { column: "recovery", by: "uid", id },
            Self::StartCancels(id) => Place::Fleet { column: "start_cancels", by: "uid", id },
            Self::Stages(id) => Place::Fleet { column: "stages", by: "name", id },
            Self::Placement(id) => Place::Fleet { column: "placement", by: "name", id },
            Self::BuildAuthorization(tag) => Place::Setting(format!("build-authorization:{tag}")),
        }
    }
}

/// The value, if one is kept.
pub fn get<T: DeserializeOwned>(db: &Database, kept: Kept<'_>) -> Result<Option<T>> {
    match kept.place() {
        Place::Setting(key) => settings::get(db, &key),
        Place::Fleet { column, by, id } => {
            let text = row(db, &format!("SELECT {column} FROM fleets WHERE {by}=?"), [id], |r| r.get::<_, Option<String>>(0))?.flatten();
            match text {
                None => Ok(None),
                Some(text) => serde_json::from_str::<Option<T>>(&text).map_err(|e| kernel::Error::invalid(format!("fleet {id}: its {column}: {e}"))),
            }
        }
    }
}

/// Keep `value` (in place of what was kept). A fleet that has no row keeps nothing: a value
/// for one (a fleet erased while its last pass was still running) is dropped.
pub fn set<T: Serialize + ?Sized>(db: &Database, kept: Kept<'_>, value: &T) -> Result<()> {
    match kept.place() {
        Place::Setting(key) => settings::set(db, &key, value),
        Place::Fleet { column, by, id } => {
            let text = serde_json::to_string(value)?;
            write(db, &format!("UPDATE fleets SET {column}=? WHERE {by}=?"), [text.as_str(), id]).map(drop)
        }
    }
}

/// Keep nothing.
pub fn clear(db: &Database, kept: Kept<'_>) -> Result<()> {
    match kept.place() {
        Place::Setting(key) => settings::delete(db, &key),
        Place::Fleet { column, by, id } => write(db, &format!("UPDATE fleets SET {column}=NULL WHERE {by}=?"), [id]).map(drop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    #[test]
    fn each_value_is_kept_in_its_fleets_row_and_goes_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(dir.path()).unwrap();
        store
            .connect(|db| {
                let all = |name: &'static str, uid: &'static str| {
                    [Kept::Recovery(uid), Kept::StartCancels(uid), Kept::Stages(name), Kept::Placement(name)]
                };
                // Nothing is kept for a fleet that has no row.
                set(db, Kept::Stages("f"), &1)?;
                assert_eq!(get::<usize>(db, Kept::Stages("f"))?, None);
                for (name, uid) in [("f", "uid-f"), ("g", "uid-g")] {
                    crate::fleets::create(db, name, uid, 1, &format!("projects/{name}"), 1.0)?;
                }
                for (n, kept) in all("f", "uid-f").into_iter().chain(all("g", "uid-g")).enumerate() {
                    assert_eq!(get::<usize>(db, kept)?, None);
                    set(db, kept, &n)?;
                }
                set(db, Kept::BuildAuthorization("t"), &serde_json::json!({"seconds": 60}))?;
                assert_eq!((get::<usize>(db, Kept::Stages("f"))?, get::<usize>(db, Kept::Stages("g"))?), (Some(2), Some(6)));
                clear(db, Kept::StartCancels("uid-f"))?;
                assert_eq!((get::<usize>(db, Kept::StartCancels("uid-f"))?, get::<usize>(db, Kept::StartCancels("uid-g"))?), (None, Some(5)));
                // The fleet's row gone, so is everything kept for it; the other fleet's stays.
                crate::fleets::delete(db, "f")?;
                for kept in all("f", "uid-f") {
                    assert_eq!(get::<usize>(db, kept)?, None, "{kept:?}");
                }
                assert_eq!(get::<usize>(db, Kept::Recovery("uid-g"))?, Some(4));
                assert_eq!(get::<serde_json::Value>(db, Kept::BuildAuthorization("t"))?, Some(serde_json::json!({"seconds": 60})));
                Ok(())
            })
            .unwrap();
    }
}
