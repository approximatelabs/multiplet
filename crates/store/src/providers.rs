//! Provider incidents (`provider_answers`, `provider_affected`): the platform model
//! profiles whose provider refuses this node, and the agents each refusal affected.
//!
//! An incident opens with a refusal and clears when its profile has gone unused for a
//! while; clearing it forgets the agents it affected (a trigger in the schema).
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;
use serde::Serialize;

/// A profile whose provider refuses the node now.
#[derive(Clone, Debug, PartialEq)]
pub struct Incident {
    pub profile: String,
    /// The HTTP status of the refusal, as text.
    pub status: String,
    /// Since when no running fleet has used the profile (none while one does).
    pub unused: Option<f64>,
}

/// An open incident; its HTTP status was stored as an integer or text.
pub fn incident(r: &rusqlite::Row<'_>) -> rusqlite::Result<Incident> {
    let status = match r.get_ref("status")? {
        rusqlite::types::ValueRef::Integer(code) => code.to_string(),
        rusqlite::types::ValueRef::Text(_) => r.get("status")?,
        _ => "?".into(),
    };
    Ok(Incident { profile: r.get("profile")?, status, unused: r.get("unused")? })
}

/// The open incidents, by profile.
pub fn open(db: &Database) -> Result<Vec<Incident>> {
    rows(db, "SELECT profile,status,unused FROM provider_answers WHERE status IS NOT NULL ORDER BY profile", [], incident)
}

/// What a profile's use was seen to be, against what the incident has recorded.
pub enum Use {
    /// A running fleet uses it again: it is no longer unused since `since`.
    Again { since: f64 },
    /// No running fleet uses it, from `now`.
    Stopped { now: f64 },
    /// It has been unused since `since` for long enough: the incident clears at `now`.
    Expired { since: f64, now: f64 },
}

/// Record a profile's use on its open incident. Each change applies only if the incident
/// is still as the caller read it.
pub fn record_use(db: &Database, profile: &str, seen: Use) -> Result<()> {
    match seen {
        Use::Again { since } => write(db, "UPDATE provider_answers SET unused=NULL WHERE profile=? AND unused=?", rusqlite::params![profile, since]),
        Use::Stopped { now } => {
            write(db, "UPDATE provider_answers SET unused=? WHERE profile=? AND status IS NOT NULL AND unused IS NULL", rusqlite::params![now, profile])
        }
        Use::Expired { since, now } => {
            write(db, "UPDATE provider_answers SET status=NULL,unused=NULL,at=? WHERE profile=? AND unused=?", rusqlite::params![now, profile, since])
        }
    }
    .map(drop)
}

/// A provider's refusal of a profile, answered at `at`, and the fleet's agents it affected.
pub struct Refusal<'a> {
    pub profile: &'a str,
    pub status: i64,
    /// The fleet's uid.
    pub fleet: &'a str,
    pub agents: &'a [&'a str],
    pub at: f64,
}

/// Record a refusal: note the agents it affected, and open the profile's incident unless
/// it is open, or was cleared less than `reopen_s` ago, or this answer is older than the
/// incident's last. `opened` is the event to append when it opens (its kind and body).
/// Whether it opened.
pub fn record_refusal(db: &Database, refusal: &Refusal<'_>, now: f64, reopen_s: f64, opened: (&str, &impl Serialize)) -> Result<bool> {
    let previous = row(db, "SELECT status IS NULL, at, since FROM provider_answers WHERE profile=?", [refusal.profile], |r| {
        Ok((r.get::<_, bool>(0)?, r.get::<_, f64>(1)?, r.get::<_, Option<f64>>(2)?))
    })?;
    let opening = previous.is_none_or(|(cleared, _, _)| cleared);
    if previous.is_some_and(|(cleared, last, since)| refusal.at < last || cleared && (refusal.at == last || since.is_some_and(|since| now < since + reopen_s))) {
        return Ok(false);
    }
    if opening {
        crate::events::append(db, None, opened.0, opened.1, now)?;
        write(
            db,
            "INSERT INTO provider_answers(profile,status,at,since) VALUES(?,?,?,?) \
             ON CONFLICT(profile) DO UPDATE SET status=excluded.status, at=excluded.at, since=excluded.since, unused=NULL",
            rusqlite::params![refusal.profile, refusal.status, refusal.at, now],
        )?;
    }
    for agent in refusal.agents {
        write(
            db,
            "INSERT INTO provider_affected VALUES(?,?,?,?) ON CONFLICT(profile,fleet,agent) DO UPDATE SET last_seen=max(last_seen,excluded.last_seen)",
            rusqlite::params![refusal.profile, refusal.fleet, agent, refusal.at],
        )?;
    }
    Ok(opening)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Store;

    fn refusal<'a>(agents: &'a [&'a str], at: f64) -> Refusal<'a> {
        Refusal { profile: "profile", status: 403, fleet: "uid", agents, at }
    }

    /// An incident opens once; a refusal while it is open only adds its agents; a refusal
    /// answered at the very time it was cleared does not reopen it, a later one does, and
    /// clearing forgets the agents the old incident affected.
    #[test]
    fn an_incident_opens_once_and_a_refusal_at_the_clear_time_does_not_reopen_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                let event = ("incident.provider", &serde_json::json!({"profile": "profile"}));
                assert!(record_refusal(db, &refusal(&["one"], 9.0), 9.0, 0.0, event).unwrap());
                assert!(!record_refusal(db, &refusal(&["two"], 10.0), 10.0, 0.0, event).unwrap());
                assert_eq!(open(db).unwrap(), [Incident { profile: "profile".into(), status: "403".into(), unused: None }]);
                write(db, "UPDATE provider_answers SET status=NULL,at=700 WHERE profile='profile'", []).unwrap();
                assert_eq!(open(db).unwrap(), []);
                assert!(!record_refusal(db, &refusal(&["one"], 700.0), 700.0, 0.0, event).unwrap());
                assert!(record_refusal(db, &refusal(&["two"], 701.0), 701.0, 0.0, event).unwrap());
                let agents: Vec<String> = rows(db, "SELECT agent FROM provider_affected ORDER BY agent", [], |r| r.get(0)).unwrap();
                assert_eq!(agents, ["two"]);
                assert_eq!(crate::events::incidents(db, 10).unwrap().len(), 2, "one event for each opening");
                Ok(())
            })
            .unwrap();
    }

    /// A profile's use moves its incident: unused from a time, used again, or expired, each
    /// only if the incident is still as it was read.
    #[test]
    fn a_profiles_use_is_recorded_only_against_the_state_that_was_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        store
            .connect(|db| {
                let event = ("incident.provider", &serde_json::json!({}));
                record_refusal(db, &refusal(&["one"], 1.0), 1.0, 0.0, event).unwrap();
                record_use(db, "profile", Use::Stopped { now: 5.0 }).unwrap();
                assert_eq!(open(db).unwrap()[0].unused, Some(5.0));
                record_use(db, "profile", Use::Stopped { now: 6.0 }).unwrap();
                assert_eq!(open(db).unwrap()[0].unused, Some(5.0), "it was already unused");
                record_use(db, "profile", Use::Expired { since: 4.0, now: 9.0 }).unwrap();
                assert_eq!(open(db).unwrap().len(), 1, "not unused since 4: it stays open");
                record_use(db, "profile", Use::Again { since: 5.0 }).unwrap();
                assert_eq!(open(db).unwrap()[0].unused, None);
                record_use(db, "profile", Use::Stopped { now: 10.0 }).unwrap();
                record_use(db, "profile", Use::Expired { since: 10.0, now: 20.0 }).unwrap();
                assert_eq!(open(db).unwrap(), []);
                Ok(())
            })
            .unwrap();
    }
}
