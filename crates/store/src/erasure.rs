//! Everything of one fleet in the database, listed in one place: what a deletion counts
//! for its receipt, what it erases, and what the check afterwards must find gone are the
//! same rows.
//!
//! A table that holds anything of a fleet is named in `owned`. Rows are erased a few at
//! a time, each slice its own short commit, so that erasing a large fleet does not hold
//! the database from the rest of the node.
use crate::sql::{row, rows, write};
use crate::storage::{Database, Store};
use kernel::Result;
use rusqlite::{params_from_iter, ToSql};

/// The rows of one table that are a fleet's.
#[derive(Clone, Debug)]
pub struct Owned {
    table: &'static str,
    predicate: &'static str,
    args: Vec<String>,
}

impl Owned {
    /// The table these rows are in.
    pub fn table(&self) -> &'static str {
        self.table
    }
}

fn of(table: &'static str, predicate: &'static str, args: &[&str]) -> Owned {
    Owned { table, predicate, args: args.iter().map(|value| (*value).to_owned()).collect() }
}

/// What is a fleet's, table by table. `uid` is empty when it is not known.
pub fn owned(fleet: &str, uid: &str) -> Vec<Owned> {
    let uid_or_fleet = if uid.is_empty() { fleet } else { uid };
    let mut owned: Vec<_> = ["revisions", "events", "operations", "identities", "project_changes", "node_requests", "retired_records"]
        .into_iter()
        .map(|table| of(table, "fleet=?", &[fleet]))
        .collect();
    // The writer of these rows names the fleet by its uid (the controller's refusal
    // record); a row that names it by its name is the fleet's too.
    owned.push(of("provider_affected", "fleet=? OR fleet=?", &[fleet, uid_or_fleet]));
    owned.extend([
        of(
            "events",
            "kind IN ('build.queued','build.completed') AND fleet IS NULL AND \
             (json_extract(body,'$.submitted_by')=? OR json_extract(body,'$.built_by')=?)",
            &[fleet, fleet],
        ),
        of("fleets", "name=?", &[fleet]),
        of("control_outbox", "scope=?", &[fleet]),
        of(
            "settings",
            "instr(':'||key||':',?) OR instr(':'||key||':',?) OR (key='run_next' AND value=?)",
            &[&format!(":{fleet}:"), &format!(":{uid_or_fleet}:"), &format!("\"{fleet}\"")],
        ),
    ]);
    if !uid.is_empty() {
        let scope = format!("fleet:{uid}");
        owned.push(of("intents", "scope=?", &[&scope]));
    }
    // The fleets delete trigger owns cleanup of its console summary.
    owned
}

/// How many rows of a table are a fleet's, and the bytes of their columns.
pub fn count(db: &Database, owned: &Owned) -> Result<(i64, i64)> {
    let Owned { table, predicate, args } = owned;
    let columns = rows(db, &format!("PRAGMA table_info({table})"), [], |r| r.get::<_, String>(1))?;
    let size = columns.iter().map(|c| format!("coalesce(length(cast(\"{c}\" AS blob)),0)")).collect::<Vec<_>>().join("+");
    let sql = format!("SELECT count(*),coalesce(sum({size}),0) FROM {table} WHERE {predicate}");
    Ok(row(db, &sql, params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?)))?.unwrap_or_default())
}

/// Erase a fleet's rows of one table. The candidates are found without a write
/// transaction; each is checked again by rowid as it is deleted; a commit holds at most
/// 64 rows or 25 ms of SQLite work.
pub fn erase(store: &Store, owned: &Owned) -> Result<()> {
    let Owned { table, predicate, args } = owned;
    // The intent log refuses deletes by a trigger: dropped and restored in the same commit.
    let trigger = (*table == "intents").then_some("intents_insert_only_delete");
    let mut last: i64 = -1;
    loop {
        let select = args.iter().map(|a| a as &dyn ToSql).chain([&last as &dyn ToSql]);
        let sql = format!("SELECT rowid FROM {table} WHERE ({predicate}) AND rowid>? ORDER BY rowid LIMIT 64");
        let candidates: Vec<i64> = store.connect(|db| Ok(rows(db, &sql, params_from_iter(select), |r| r.get(0))?))?;
        if candidates.is_empty() {
            return Ok(());
        }
        store.connect(|db| {
            db.begin_immediate()?;
            let mut ddl = None;
            if let Some(trigger) = trigger {
                ddl = row(db, "SELECT sql FROM sqlite_schema WHERE name=?", [trigger], |r| r.get::<_, Option<String>>(0))?.flatten();
                if ddl.is_some() {
                    db.execute(&format!("DROP TRIGGER {trigger}"), &[])?;
                }
            }
            let until = std::time::Instant::now() + std::time::Duration::from_millis(25);
            for rowid in &candidates {
                last = *rowid;
                let delete = [rowid as &dyn ToSql].into_iter().chain(args.iter().map(|a| a as &dyn ToSql));
                db.writing()?.execute(&format!("DELETE FROM {table} WHERE rowid=? AND ({predicate})"), params_from_iter(delete))
                    .map_err(crate::storage::db_error)?;
                if std::time::Instant::now() >= until {
                    break;
                }
            }
            if let Some(ddl) = ddl {
                db.execute(&ddl, &[])?;
            }
            Ok(())
        })?;
    }
}

const UID_MAPS: &str = "'cold_growth','overhead_growth','resource_queue_waits'";

/// The members a fleet has in settings that are maps over many fleets: which keys, and
/// the member's JSON path.
fn shared_members(fleet: &str, uid: &str) -> [(String, String); 3] {
    let digest = hostbase::values::sha256_hex(fleet);
    [
        (format!("key IN ({UID_MAPS})"), format!("$.\"{uid}\"")),
        ("key='exports_asked'".into(), format!("$.\"{fleet}\"")),
        ("key='exports_asked'".into(), format!("$.\"{digest}\"")),
    ]
}

/// Remove a fleet from the records it shares with other fleets, which stay: its member in
/// each settings map, and its id in older node-wide maintenance events.
pub fn clear_shared(db: &Database, fleet: &str, uid: &str) -> Result<()> {
    for (keys, member) in shared_members(fleet, uid) {
        write(db, &format!("UPDATE settings SET value=json_remove(value,?1) WHERE {keys} AND json_type(value,?1) IS NOT NULL"), [member])?;
    }
    write(
        db,
        "UPDATE events SET body=json_replace(json_remove(body,?2),'$.fleets',
        (SELECT json_group_array(value) FROM json_each(events.body,'$.fleets') WHERE value<>?1))
        WHERE fleet IS NULL AND kind IN ('maintenance.requested','maintenance.cleared') AND instr(body,?1)>0",
        [fleet, &format!("$.failed.\"{fleet}\"")],
    )?;
    Ok(())
}

/// The first table that still holds something of a fleet, if any does.
pub fn remaining(db: &Database, fleet: &str, uid: &str) -> Result<Option<&'static str>> {
    let has_table = |table: &str| Ok::<_, kernel::Error>(row(db, "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", [table], |_| Ok(()))?.is_some());
    let by_uid = (!uid.is_empty()).then(|| of("fleets", "uid=?", &[uid]));
    let others = [
        of("builds", "submitted_by=?", &[fleet]),
        of("control_outbox", "json_extract(body,'$.owner')=?", &[fleet]),
        of("public_fleets", "fleet_id=?", &[fleet]),
        of("seeds", "fleet_id=?", &[fleet]),
        of("exports", "fleet_id=?", &[fleet]),
        of("copies", "fleet_id=?", &[fleet]),
    ];
    for Owned { table, predicate, args } in owned(fleet, uid).into_iter().chain(by_uid).chain(others) {
        // A node created before a table existed has nothing of the fleet in it.
        if !has_table(table)? {
            continue;
        }
        if row(db, &format!("SELECT 1 FROM {table} WHERE {predicate} LIMIT 1"), params_from_iter(&args), |_| Ok(()))?.is_some() {
            return Ok(Some(table));
        }
    }
    if has_table("settings")? {
        for (keys, member) in shared_members(fleet, uid) {
            if row(db, &format!("SELECT 1 FROM settings WHERE {keys} AND json_type(value,?) IS NOT NULL"), [member], |_| Ok(()))?.is_some() {
                return Ok(Some("settings"));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_of(db: &Database, fleet: &str, uid: &str, table: &str) -> i64 {
        owned(fleet, uid).iter().filter(|o| o.table == table).map(|o| count(db, o).unwrap().0).sum()
    }

    #[test]
    fn what_is_a_fleets_is_counted_erased_and_then_gone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                for (name, uid) in [("a", "uid-a"), ("b", "uid-b")] {
                    crate::revisions::insert(db, name, 1, "{}", 1.0).unwrap();
                    crate::fleets::create(db, name, uid, 1, &format!("projects/{name}"), 1.0).unwrap();
                    crate::events::append(db, Some(name), "fleet.stage", &serde_json::json!({"stage": "built"}), 1.0).unwrap();
                    crate::outbox::stage(db, name, &format!("projects/{name}"), 1, "{}").unwrap();
                    crate::kept::set(db, crate::kept::Kept::Recovery(uid), &serde_json::json!({})).unwrap();
                    crate::settings::set(db, &format!("agent_replacements:{name}"), &serde_json::json!({})).unwrap();
                    write(db, "INSERT INTO project_changes(fleet,stream,record) VALUES(?,'events','{}')", [name]).unwrap();
                }
                crate::settings::set(db, "overhead_growth", &serde_json::json!({"uid-a": 1, "uid-b": 2})).unwrap();
                assert_eq!((count_of(db, "a", "uid-a", "events"), count_of(db, "a", "uid-a", "settings")), (1, 1));
                assert_eq!(remaining(db, "a", "uid-a").unwrap(), Some("revisions"));
                Ok(())
            })
            .unwrap();
        for rows in owned("a", "uid-a") {
            erase(&store, &rows).unwrap();
        }
        store
            .connect(|db| {
                assert_eq!(remaining(db, "a", "uid-a").unwrap(), Some("settings"), "its member of a shared map is still there");
                clear_shared(db, "a", "uid-a").unwrap();
                assert_eq!(remaining(db, "a", "uid-a").unwrap(), None);
                // The other fleet keeps everything, its member of the shared map included.
                assert_eq!(crate::settings::text(db, "overhead_growth").unwrap().as_deref(), Some(r#"{"uid-b":2}"#));
                for table in ["revisions", "events", "fleets", "control_outbox", "settings", "project_changes"] {
                    assert!(count_of(db, "b", "uid-b", table) >= 1, "{table}");
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_fleet_leaves_older_maintenance_records_and_the_others_in_them_stay() {
        let db = Database::open(std::path::Path::new(":memory:"), false, 1.0, false).unwrap();
        db.executescript(
            r#"CREATE TABLE settings(key TEXT, value TEXT);
            CREATE TABLE events(fleet TEXT, kind TEXT, body TEXT);
            INSERT INTO events VALUES(NULL,'maintenance.requested','{"fleets":["old","keep"],"failed":{"old":"failed old","keep":"busy"}}'),
                (NULL,'maintenance.cleared','{"failed":{"old":"failed old"}}');"#,
        )
        .unwrap();
        for _ in 0..2 {
            clear_shared(&db, "old", "").unwrap();
        }
        let bodies = rows(&db, "SELECT body FROM events ORDER BY rowid", [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(bodies, [r#"{"fleets":["keep"],"failed":{"keep":"busy"}}"#, r#"{"failed":{}}"#]);
    }
}
