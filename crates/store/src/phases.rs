//! A fleet's phase: a pure function of its lifecycle record (``sql``): the fleet's L1 head
//! (``effective``, the ``cleanup-pending`` constraint), what the host holds of it
//! (``fleets.observed``: ``stopped``, ``held`` (what a start provisioned) or ``live``), its
//! one lifecycle job (``fleets.job``: ``start``, ``stop`` or none) and ``fleets.prepared``.
//!
//! ``building -> queued`` (images prepared) ``-> starting`` (its start job queued)
//! ``-> running`` (the start done); a stop in L1 is ``stopping`` while the host holds
//! anything (and while ``cleanup-pending``), then ``stopped``. The controller writes
//! ``observed`` and ``job`` in the transactions that record its jobs' outcomes; a new L1
//! epoch ends a start job (``intents::record``). The function is
//! ``core_verified::fleet_phase::phase``, proved to move only along its table (`allowed`);
//! SQL calls it as ``fleet_phase`` (``register``). A record that does not have a phase gives
//! NULL, which ``Phase::of`` makes an error. ``reported`` gives the public words.

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};

/// A fleet's lifecycle phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Building,
    Queued,
    Starting,
    Running,
    Stopping,
    Stopped,
}

/// The phases that hold a controller reservation (admission's capacity check).
pub const RESERVED: [Phase; 3] = [Phase::Running, Phase::Starting, Phase::Stopping];

impl Phase {
    pub const ALL: [Phase; 6] = [Phase::Building, Phase::Queued, Phase::Starting, Phase::Running, Phase::Stopping, Phase::Stopped];

    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Building => "building",
            Phase::Queued => "queued",
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopping => "stopping",
            Phase::Stopped => "stopped",
        }
    }

    pub fn parse(text: &str) -> Option<Phase> {
        Phase::ALL.into_iter().find(|p| p.as_str() == text)
    }

    /// The phase a reader selected; NULL (no head, an unknown value) is an error.
    pub fn of(name: &str, folded: Option<&str>) -> Result<Self> {
        let folded = folded.ok_or_else(|| Error::control(format!(
            "fleet {name}: its lifecycle record has no phase (no L1 head or an unknown value)")))?;
        Phase::parse(folded).ok_or_else(|| Error::invalid(format!("fleet {name}: unknown phase {folded:?}")))
    }
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

raw! {
/// The phase of the ``fleets`` row named ``f`` (a table name or alias), as a SQL
/// expression: NULL when its record has no phase.
pub fn sql(f: &str) -> String {
    format!("fleet_phase({f}.intent,{f}.observed,{f}.job,{f}.prepared)")
}
}

raw! {
/// Registers ``fleet_phase(head, observed, job, prepared)`` on a connection: ``core_verified::fleet_phase::phase``.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    use core_verified::fleet_phase::{phase, Effective, Head, Job, Observed, Record};
    use rusqlite::functions::FunctionFlags;
    db.create_scalar_function("fleet_phase", 4, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |c| {
        let text = |i| c.get_raw(i).as_str().ok();
        let head = text(0).and_then(|h| serde_json::from_str::<serde_json::Value>(h).ok()).map(|h| Head {
            effective: match h["effective"].as_str() { Some("running") => Effective::Running, Some("stopped") => Effective::Stopped, _ => Effective::Unknown },
            cleanup_pending: h["constraints"].get("cleanup-pending").is_some(),
        });
        let observed = match text(1) { Some("stopped") => Observed::Stopped, Some("held") => Observed::Held, Some("live") => Observed::Live, _ => Observed::Unknown };
        let job = text(2).map(|j| match j { "start" => Job::Start, "stop" => Job::Stop, _ => Job::Unknown });
        let prepared = c.get::<Option<bool>>(3)?.unwrap_or(false);
        Ok(phase(Record { head, observed, job, prepared }).ok().map(|p| p.as_str()))
    })
}
}

raw! {
/// SQL true for a fleet of table alias `f` that is settled at time `now` (a parameter
/// expression): asked to stop, no operation unfinished, and its stop (asked, or the last
/// one done) over `controller.stop_settle_s` ago. A settled fleet changes only through a new intent or
/// operation, so the every-second passes (accounting, lifecycle) skip it instead of
/// repeatedly scanning thousands of stopped fleets.
pub fn settled_sql(f: &str, now: &str) -> String {
    let settle = multiplet_config::get().controller.stop_settle_s;
    format!(
        "(json_extract({f}.intent,'$.requested')='stopped' \
AND NOT EXISTS(SELECT 1 FROM operations WHERE fleet={f}.name AND status IN ('pending','queued','running','retry')) \
AND max(coalesce(json_extract({f}.intent,'$.stopped_at'),0), \
coalesce((SELECT max(updated) FROM operations WHERE fleet={f}.name AND kind='stop'),0)) < {now}-{settle})"
    )
}
}

/// SQL over `operations`: unfinished (the `operations_unfinished` index).
pub(crate) const UNFINISHED: &str = "status IN ('pending','queued','running','retry')";

/// The candidates of [`maybe_unstopped`], a `SELECT` of `fleets.seq`.
const UNSTOPPED: &str = "SELECT rowid FROM fleets WHERE observed IS NOT 'stopped' OR job IS NOT NULL \
UNION SELECT rowid FROM fleets WHERE intent IS NOT NULL AND (json_extract(intent,'$.requested') IS NOT 'stopped' OR json_extract(intent,'$.effective') IS NOT 'stopped' OR json_type(intent,'$.constraints.\"cleanup-pending\"') IS NOT NULL)";

raw! {
/// SQL true for every fleet of table alias `f` that may not be stopped ([`sql`] not
/// `stopped`, or asked to run), from the lifecycle record's indexes: no fleet's head is
/// read. A fleet without a head (no phase) is not among them. Narrow it with the phase.
pub fn maybe_unstopped(f: &str) -> String {
    format!("{f}.rowid IN ({UNSTOPPED})")
}
}

raw! {
/// SQL true for every fleet of table alias `f` that may not be settled at `now`
/// ([`settled_sql`]) or may not be stopped ([`maybe_unstopped`]), from the lifecycle
/// record's indexes: the fleets whose head, record or operations say so, never a read of
/// every fleet. Narrow it with the exact predicate ([`unsettled_sql`]).
pub fn maybe_active(f: &str, now: &str) -> String {
    format!("{f}.rowid IN ({})", maybe_active_rows(now))
}
}

raw! {
/// The `SELECT` of the `fleets.rowid`s [`maybe_active`] finds, to join with other
/// candidates in one `rowid IN (... UNION ...)`: an `OR` of such terms reads every fleet.
pub fn maybe_active_rows(now: &str) -> String {
    let settle = multiplet_config::get().controller.stop_settle_s;
    format!(
        "{UNSTOPPED} \
UNION SELECT rowid FROM fleets WHERE json_extract(intent,'$.stopped_at') >= {now}-{settle} \
UNION SELECT x.rowid FROM operations o JOIN fleets x ON x.name=o.fleet WHERE {UNFINISHED} \
UNION SELECT x.rowid FROM operations o JOIN fleets x ON x.name=o.fleet WHERE o.kind='stop' AND o.updated >= {now}-{settle}"
    )
}
}

raw! {
/// SQL true for a fleet of table alias `f` that is not settled at `now`: exactly
/// `NOT settled_sql`, looking only at the fleets [`maybe_active`] finds.
pub fn unsettled_sql(f: &str, now: &str) -> String {
    format!("({} AND NOT {})", maybe_active(f, now), settled_sql(f, now))
}
}

raw! {
/// SQL true for a fleet of table alias `f` that the lifecycle lane's full sweep looks at
/// at `now`: every fleet a lifecycle turn may have work for, found in the database. The
/// sweep is the safety net for a fleet changed without being woken (a wake lost with its
/// process, a write by another process): it reads no file of a fleet to find out, and a
/// fleet outside it is settled and stopped, with nothing a turn would do:
/// - [`maybe_active`]: not settled ([`settled_sql`]), or a record that may not be
///   stopped (asked to run, running or held, a job, `effective` not stopped,
///   cleanup-pending): a stop to drive, a lifetime, a build, an operation to resolve;
/// - a failed start or reconcile, which a turn cancels when the fleet is to stop;
/// - a fleet-wide recovery failure (`crate::FLEET_WIDE`) not yet parked with
///   the `recovery-failed` gate (the `recovery_failed` index holds the recovery states
///   with a failure, so the many without one are not read).
///
/// A fleet without a lifecycle head is not among them unless one of these finds it: a turn
/// can do nothing for it (reading its phase fails), and it says so where it is shown.
pub fn swept(f: &str, now: &str) -> String {
    let wide = crate::FLEET_WIDE.iter().map(|k| format!("'{}'", k.as_str())).collect::<Vec<_>>().join(",");
    format!(
        "{f}.rowid IN ({active} \
UNION SELECT x.rowid FROM operations o JOIN fleets x ON x.name=o.fleet WHERE o.kind IN ('start','reconcile') AND o.status='failed' \
UNION SELECT x.rowid FROM fleets x WHERE x.recovery IS NOT NULL AND instr(x.recovery,'\"failed\"')>0 \
AND EXISTS(SELECT 1 FROM json_each(x.recovery) c WHERE json_extract(c.value,'$.kind') IN ({wide}) AND json_extract(c.value,'$.status')='failed') \
AND json_type(x.intent,'$.constraints.\"recovery-failed\"') IS NULL)",
        active = maybe_active_rows(now)
    )
}
}

raw! {
/// SQL over the ``fleets`` row ``f``: the fleet is not stopped (its machines run, or it
/// is to run: requested running, a passing hold included). A fleet whose record has no
/// phase counts as not stopped, so nothing of it is released on a guess. Only the
/// candidates of [`maybe_unstopped`] are read, and the fleets without a head (their own
/// small index).
pub fn not_stopped(f: &str) -> String {
    format!(
        "({f}.rowid IN ({UNSTOPPED} UNION SELECT rowid FROM fleets WHERE intent IS NULL) \
AND (COALESCE({phase},'') != 'stopped' OR json_extract({f}.intent,'$.requested') = 'running'))",
        phase = sql(f)
    )
}
}

/// The public words of a phase: `core_verified::fleet_phase::reported`, proved
/// (with Verus) to report `stopped` exactly when the fleet's requested state is stopped.
pub fn reported(phase: Phase, requested_stopped: bool, degraded: bool) -> (&'static str, &'static str, bool) {
    use core_verified::fleet_phase as verified;
    let phase = verified::Phase::parse(phase.as_str()).expect("every phase is a verified phase");
    let requested = if requested_stopped { verified::Requested::Stopped } else { verified::Requested::Running };
    let out = verified::reported(phase, requested, degraded);
    (out.state.as_str(), out.phase.as_str(), out.shows_waiting_for)
}

#[cfg(test)]
mod settled_tests {
    use super::*;

    /// Whether fleet `name` is settled at `now`, for a head (`requested`, `stopped_at`) and
    /// its operations (kind, status, updated).
    fn settled(head: &str, operations: &[(&str, &str, f64)], now: f64) -> bool {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE fleets(seq INTEGER PRIMARY KEY, name TEXT, uid TEXT, intent TEXT);
             CREATE TABLE operations(fleet TEXT, kind TEXT, status TEXT, updated REAL);",
        )
        .unwrap();
        db.execute("INSERT INTO fleets(name, uid, intent) VALUES('a', 'u', ?1)", [head]).unwrap();
        for (kind, status, updated) in operations {
            db.execute("INSERT INTO operations VALUES('a', ?1, ?2, ?3)", rusqlite::params![kind, status, updated]).unwrap();
        }
        db.query_row(&format!("SELECT {} FROM fleets f", settled_sql("f", "?1")), [now], |row| row.get(0)).unwrap()
    }

    #[test]
    fn a_fleet_is_settled_only_stopped_long_enough_with_nothing_unfinished() {
        let stopped = r#"{"requested":"stopped","stopped_at":1000}"#;
        assert!(settled(stopped, &[("stop", "done", 1100.0)], 1100.0 + multiplet_config::get().controller.stop_settle_s + 1.0));
        assert!(!settled(stopped, &[("stop", "done", 1100.0)], 1100.0 + multiplet_config::get().controller.stop_settle_s - 1.0)); // its stop's last records may land
        assert!(!settled(stopped, &[("stop", "done", 1100.0), ("delete", "queued", 1200.0)], 5000.0)); // work pending
        assert!(!settled(stopped, &[("stop", "retry", 1100.0)], 5000.0));
        assert!(!settled(r#"{"requested":"running"}"#, &[], 5000.0)); // a running fleet is always looked at
        assert!(settled(r#"{"requested":"stopped","stopped_at":1000}"#, &[], 1000.0 + multiplet_config::get().controller.stop_settle_s + 1.0)); // created stopped
    }
}

#[cfg(test)]
mod maybe_active_tests {
    use super::*;

    /// Every combination of head, record and operations: `unsettled_sql` is exactly `NOT
    /// settled_sql`, every fleet not stopped is in `maybe_active`, and neither reads every fleet.
    #[test]
    fn the_indexed_candidates_hold_every_unsettled_and_every_unstopped_fleet() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::storage::Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        let now = 100_000.0;
        let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
        register(&db).unwrap();
        let mut n = 0;
        for requested in [Some("stopped"), Some("running"), None] {
            for effective in [Some("stopped"), Some("running"), None] {
                for cleanup in [false, true] {
                    for stopped_at in [Some(now - 5000.0), Some(now - 10.0), None] {
                        for observed in ["stopped", "live", "held"] {
                            for job in [None, Some("start"), Some("stop")] {
                                for ops in 0..5 {
                                    n += 1;
                                    let (name, uid) = (format!("f{n}"), format!("u{n}"));
                                    let mut head = serde_json::json!({"constraints": {}});
                                    if let Some(r) = requested { head["requested"] = r.into(); }
                                    if let Some(e) = effective { head["effective"] = e.into(); }
                                    if cleanup { head["constraints"]["cleanup-pending"] = serde_json::json!({}); }
                                    if let Some(at) = stopped_at { head["stopped_at"] = at.into(); }
                                    db.execute("INSERT INTO fleets(name,uid,generation,created,updated,observed,job) VALUES(?1,?2,1,0,0,?3,?4)",
                                        rusqlite::params![name, uid, observed, job]).unwrap();
                                    db.execute("UPDATE fleets SET intent=?2 WHERE uid=?1", rusqlite::params![uid, head.to_string()]).unwrap();
                                    let op = |kind: &str, status: &str, updated: f64| {
                                        db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES(?1,'',?2,?3,'{}',?4,0,?5)",
                                            rusqlite::params![format!("{name}-{kind}"), name, kind, status, updated]).unwrap();
                                    };
                                    match ops {
                                        1 => op("stop", "done", now - 5000.0),
                                        2 => op("stop", "done", now - 10.0),
                                        3 => op("delete", "queued", now - 5000.0),
                                        4 => op("start", "failed", now - 10.0),
                                        _ => (),
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // A fleet without a head has no phase: counted as not stopped.
        db.execute("INSERT INTO fleets(name,uid,generation,created,updated) VALUES('headless','none',1,0,0)", []).unwrap();
        drop(store);
        let names = |sql: &str| -> std::collections::BTreeSet<String> {
            db.prepare(&format!("SELECT name FROM fleets f WHERE {sql}")).unwrap()
                .query_map([now], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        let unsettled = names(&format!("NOT {}", settled_sql("f", "?1")));
        assert!(!unsettled.is_empty() && unsettled.len() < n);
        assert_eq!(names(&unsettled_sql("f", "?1")), unsettled);
        let unstopped = names(&format!("(coalesce({},'') != 'stopped' OR json_extract(f.intent,'$.requested')='running') AND ?1>0", sql("f")));
        assert!(!unstopped.is_empty() && unstopped.len() < n);
        let headed: std::collections::BTreeSet<String> = unstopped.iter().filter(|n| *n != "headless").cloned().collect();
        assert!(headed.is_subset(&names(&format!("{} AND ?1>0", maybe_unstopped("f")))));
        assert!(headed.is_subset(&names(&maybe_active("f", "?1"))));
        assert_eq!(names(&format!("{} AND ?1>0", not_stopped("f"))), unstopped);
        for query in [unsettled_sql("f", "?1"), maybe_active("f", "?1")] {
            let plan: Vec<String> = db.prepare(&format!("EXPLAIN QUERY PLAN SELECT name FROM fleets f WHERE {query}")).unwrap()
                .query_map([now], |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
            // Only the partial indexes, which hold the candidates alone, are read whole.
            let whole = |step: &String| step.starts_with("SCAN ") && !step.contains("fleets_unsettled") && !step.contains("fleets_asked");
            assert!(!plan.iter().any(whole), "{plan:#?}");
        }
        // The fleets without a head are looked for only while some fleet has none.
        assert_eq!(names(&format!("{} AND ?1>0", not_stopped("f"))).len(), unstopped.len());
        db.execute("DELETE FROM fleets WHERE name='headless'", []).unwrap();
        let unstopped = names(&format!("{} AND ?1>0", not_stopped("f")));
        assert_eq!(unstopped, headed);
        let plan: Vec<String> = db.prepare(&format!("EXPLAIN QUERY PLAN SELECT name FROM fleets f WHERE {}", not_stopped("f"))).unwrap()
            .query_map([], |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
        assert!(!plan.iter().any(|step| step == "SCAN f" || step.starts_with("SCAN f ")), "{plan:#?}");
    }
}

#[cfg(test)]
mod swept_tests {
    use super::*;

    /// The full sweep holds every fleet a lifecycle turn may work on and no settled stopped
    /// fleet, from the indexes.
    #[test]
    fn the_full_sweep_holds_every_fleet_a_turn_may_work_on_and_no_settled_stopped_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::storage::Store::new(dir.path(), crate::intents::SCHEMA).unwrap();
        let now = 100_000.0;
        let db = rusqlite::Connection::open(dir.path().join("control.sqlite")).unwrap();
        register(&db).unwrap();
        let stopped = || serde_json::json!({"requested": "stopped", "effective": "stopped", "stopped_at": now - 5000.0, "constraints": {}});
        let failed = |kind: &str| serde_json::json!({"s": {"kind": kind, "status": "failed"}});
        // name, head, observed, job, operation (kind, status, updated), recovery state
        type Case = (&'static str, Option<serde_json::Value>, &'static str, Option<&'static str>, Option<(&'static str, &'static str, f64)>, Option<serde_json::Value>);
        let with = |f: &dyn Fn(&mut serde_json::Value)| { let mut h = stopped(); f(&mut h); Some(h) };
        let cases: Vec<(Case, bool)> = vec![
            (("settled", Some(stopped()), "stopped", None, Some(("stop", "done", now - 5000.0)), None), false),
            (("created stopped", Some(stopped()), "stopped", None, None, None), false),
            (("a failed stop", Some(stopped()), "stopped", None, Some(("stop", "failed", now - 5000.0)), None), false), // waits for its retry
            (("a vm failure", Some(stopped()), "stopped", None, None, Some(failed("vm"))), false), // not fleet-wide
            (("parked", with(&|h| h["constraints"]["recovery-failed"] = serde_json::json!({})), "stopped", None, None, Some(failed("runtime"))), false),
            (("running", with(&|h| { h["requested"] = "running".into(); h["effective"] = "running".into(); }), "live", None, None, None), true),
            (("queued", with(&|h| h["requested"] = "running".into()), "stopped", None, Some(("start", "queued", now - 5000.0)), None), true),
            (("observed live", Some(stopped()), "live", None, None, None), true),
            (("held", Some(stopped()), "held", None, None, None), true),
            (("effective running", with(&|h| h["effective"] = "running".into()), "stopped", None, None, None), true),
            (("cleanup pending", with(&|h| h["constraints"]["cleanup-pending"] = serde_json::json!({})), "stopped", None, None, None), true),
            (("a job", Some(stopped()), "stopped", Some("stop"), None, None), true),
            (("stopped lately", with(&|h| h["stopped_at"] = (now - 10.0).into()), "stopped", None, None, None), true),
            (("a stop done lately", Some(stopped()), "stopped", None, Some(("stop", "done", now - 10.0)), None), true),
            (("work queued", Some(stopped()), "stopped", None, Some(("delete", "queued", now - 5000.0)), None), true),
            (("a failed start", Some(stopped()), "stopped", None, Some(("start", "failed", now - 5000.0)), None), true),
            (("a failed reconcile", Some(stopped()), "stopped", None, Some(("reconcile", "failed", now - 5000.0)), None), true),
            (("a runtime failure", Some(stopped()), "stopped", None, None, Some(failed("runtime"))), true),
            (("an egress failure", Some(stopped()), "stopped", None, None, Some(failed("egress"))), true),
            (("headless", None, "stopped", None, None, None), false), // a turn cannot read its phase
            (("headless and live", None, "live", None, None, None), true),
        ];
        for (i, ((name, head, observed, job, op, recovery), _)) in cases.iter().enumerate() {
            let uid = format!("u{i}");
            db.execute("INSERT INTO fleets(name,uid,generation,created,updated,observed,job) VALUES(?1,?2,1,0,0,?3,?4)",
                rusqlite::params![name, uid, observed, job]).unwrap();
            if let Some(head) = head {
                db.execute("UPDATE fleets SET intent=?2 WHERE uid=?1", rusqlite::params![uid, head.to_string()]).unwrap();
            }
            if let Some((kind, status, updated)) = op {
                db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,created,updated) VALUES(?1,'',?2,?3,'{}',?4,0,?5)",
                    rusqlite::params![format!("op{i}"), name, kind, status, updated]).unwrap();
            }
            if let Some(state) = recovery {
                db.execute("UPDATE fleets SET recovery=?2 WHERE uid=?1", rusqlite::params![uid, state.to_string()]).unwrap();
            }
        }
        drop(store);
        let visited: std::collections::BTreeSet<String> = db.prepare(&format!("SELECT name FROM fleets f WHERE {}", swept("f", "?1"))).unwrap()
            .query_map([now], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        for ((name, ..), expected) in &cases {
            assert_eq!(visited.contains(*name), *expected, "{name}");
        }
        // The normal pass's fleets are among them.
        let unsettled: std::collections::BTreeSet<String> = db.prepare(&format!("SELECT name FROM fleets f WHERE {}", unsettled_sql("f", "?1"))).unwrap()
            .query_map([now], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        assert!(unsettled.is_subset(&visited));
        // No table is read whole.
        let plan: Vec<String> = db.prepare(&format!("EXPLAIN QUERY PLAN SELECT name FROM fleets f WHERE {}", swept("f", "?1"))).unwrap()
            .query_map([now], |r| r.get(3)).unwrap().map(|r| r.unwrap()).collect();
        // Read whole: the partial indexes, which hold the candidates alone, and the
        // components of a recovery state with a failure.
        let whole = |step: &String| step.starts_with("SCAN ") && !step.contains("fleets_unsettled") && !step.contains("fleets_asked")
            && !step.contains("recovery_failed") && !step.starts_with("SCAN c VIRTUAL TABLE");
        assert!(!plan.iter().any(whole), "{plan:#?}");
        // The recovery states are found by the index of those with a failure, not read each.
        assert!(plan.iter().any(|step| step.contains("recovery_failed")), "{plan:#?}");
    }
}
