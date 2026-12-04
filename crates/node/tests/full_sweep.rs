//! The lifecycle lane's full sweep (`controller::controller::FULL_SWEEP_S`): the safety
//! net for a fleet whose state changed without a wake (a wake lost with its process, a
//! write by another process). It looks only at the fleets `nodecore::phases::swept`
//! finds in the database. Each test makes a settled, stopped fleet of a real node (the
//! scale fixture: a fleet driven through start and stop by the controller, then aged and
//! copied) need work in exactly one of the ways the sweep looks for, loses its wake, and
//! checks that the lane's normal turn leaves it and the sweep repairs it as a turn of the
//! fleet does. The last test holds a stopped fleet's usage through sweeps.
#[path = "support/many_fleets.rs"]
mod many_fleets;

use many_fleets::{build, controller, Fixture};
use nodecore::wake::Woken;

/// A node with `n` settled stopped fleets beside its two running ones.
fn node(n: usize) -> Fixture {
    build(n)
}

/// The lane's turn with every fleet asked (as after each full pass): `sweep` makes the
/// full sweep due. Wakes left by the setup are dropped first: the change was not woken.
fn turn(x: &Fixture, sweep: bool) {
    nodecore::wake::take_fleets(&x.control);
    let mut swept = if sweep { 0.0 } else { kernel::clock::wall_time() };
    controller(&x.control).lane(Woken { fleets: Default::default(), all: true }, &mut swept).unwrap();
}

/// The lane's turn of the woken fleet `name` alone: what every full sweep did for each fleet.
fn serve(x: &Fixture, name: &str) {
    nodecore::wake::take_fleets(&x.control);
    let fleets = [name.to_owned()].into_iter().collect();
    controller(&x.control).lane(Woken { fleets, all: false }, &mut kernel::clock::wall_time()).unwrap();
}

fn count(x: &Fixture, sql: &str, name: &str) -> i64 {
    x.db().query_row(sql, [name], |r| r.get(0)).unwrap()
}

fn events(x: &Fixture, name: &str, kind: &str) -> i64 {
    x.db().query_row("SELECT count(*) FROM events WHERE fleet=?1 AND kind=?2", [name, kind], |r| r.get(0)).unwrap()
}

/// The fleet's rows and events: what a turn that did nothing leaves as it was.
fn record(x: &Fixture, name: &str) -> (i64, i64, String) {
    let db = x.db();
    let events = count(x, "SELECT count(*) FROM events WHERE fleet=?", name);
    let operations = count(x, "SELECT count(*) FROM operations WHERE fleet=?", name);
    let head: String = db.query_row("SELECT intent FROM fleets WHERE name=?", [name], |r| r.get(0)).unwrap();
    (events, operations, head)
}

/// A settled stopped fleet is not looked at: a sweep leaves its record as it was.
#[test]
fn a_sweep_leaves_a_settled_stopped_fleet_as_it_was() {
    let x = node(2);
    let name = x.name(1);
    let before = record(&x, &name);
    turn(&x, true);
    turn(&x, true);
    assert_eq!(record(&x, &name), before);
    assert_eq!(controller(&x.control).fleet(&name).unwrap().phase.as_str(), "stopped");
}

/// What a turn of a fleet leaves to compare between two fleets: its phase, the keys of
/// its constraints, its operations (kind, status) and its events' kinds.
fn shape(x: &Fixture, name: &str) -> (String, Vec<String>, Vec<(String, String)>, Vec<String>) {
    let db = x.db();
    let head: serde_json::Value = serde_json::from_str(&record(x, name).2).unwrap();
    let constraints = head["constraints"].as_object().map(|c| c.keys().cloned().collect()).unwrap_or_default();
    let operations = db.prepare("SELECT kind,status FROM operations WHERE fleet=? ORDER BY rowid").unwrap()
        .query_map([name], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
    let events = db.prepare("SELECT kind FROM events WHERE fleet=? ORDER BY seq").unwrap()
        .query_map([name], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    (controller(&x.control).fleet(name).unwrap().phase.as_str().to_owned(), constraints, operations, events)
}

/// Two settled stopped fleets changed by `change` in the same one way without a wake: the
/// lane's normal turn leaves both; a turn of the second (woken by name, as every sweep
/// visited every fleet) repairs it; then the sweep repairs the first the same way.
fn repaired_as_a_turn_of_the_fleet_does(change: impl Fn(&Fixture, usize)) -> Fixture {
    let x = node(3);
    let (swept, served) = (x.name(1), x.name(2));
    let before = shape(&x, &swept);
    change(&x, 1);
    change(&x, 2);
    let changed = shape(&x, &swept);
    turn(&x, false);
    assert_eq!(shape(&x, &swept), changed, "the lane's normal turn does not look at a settled fleet");
    serve(&x, &served);
    turn(&x, true);
    let after = shape(&x, &swept);
    assert_ne!(after, changed, "the sweep repairs it");
    assert_ne!(after, before);
    assert_eq!(after, shape(&x, &served), "as a turn of the fleet does");
    x
}

/// Observed running though stopped and settled (`fleets.observed`, as the observation
/// step writes it): the sweep drives its stop.
#[test]
fn a_sweep_drives_the_stop_of_a_stopped_fleet_observed_running() {
    repaired_as_a_turn_of_the_fleet_does(|x, i| {
        let _ = x.db().execute("UPDATE fleets SET observed='live' WHERE name=?", [x.name(i)]).unwrap();
    });
}

/// A failed start of a stopped fleet (finished after the fleet settled, its wake lost):
/// the sweep cancels it.
#[test]
fn a_sweep_cancels_a_failed_start_of_a_stopped_fleet() {
    let x = repaired_as_a_turn_of_the_fleet_does(|x, i| {
        let _ = x.db().execute("UPDATE operations SET status='failed' WHERE fleet=? AND kind='start'", [x.name(i)]).unwrap();
    });
    assert_eq!(events(&x, &x.name(1), "operation.cancelled_by_stop"), 1);
}

/// A fleet-wide recovery failure recorded for a stopped fleet (`recovery:<uid>`), not yet
/// parked: the sweep parks it with the `recovery-failed` gate, and then no longer looks at it.
#[test]
fn a_sweep_parks_a_stopped_fleet_whose_recovery_failed() {
    let state = serde_json::json!({"runtime": {"kind": "runtime", "status": "failed", "attempts": 3, "error": "gone"}}).to_string();
    let x = repaired_as_a_turn_of_the_fleet_does(|x, i| {
        let _ = x.db().execute("UPDATE fleets SET recovery=?2 WHERE uid=?1", [x.uid(i), state.clone()]).unwrap();
    });
    let name = x.name(1);
    assert_eq!(events(&x, &name, "recovery.parked"), 1);
    assert!(controller(&x.control).fleet(&name).unwrap().constraint("recovery-failed").is_some());
    let parked = record(&x, &name);
    turn(&x, true);
    assert_eq!(record(&x, &name), parked, "a parked fleet is not looked at again");
}

/// Billing: a fleet stopped before the sweep keeps the same usage (its meter view, its
/// accounted seconds, the node's answer to `get`) through sweeps, and through the turns of
/// that fleet every sweep made before it looked only at fleets that may have work.
#[test]
fn a_stopped_fleets_usage_is_the_same_after_sweeps() {
    let x = node(2);
    let name = x.name(1);
    let usage = || {
        let work = x.control.join("projects").join(&name);
        let view = multiplet_meter::execution_meter::Meter::new().view(&work, Default::default()).unwrap();
        let accounted: (f64, Option<f64>) = x.db().query_row("SELECT active_seconds,accounted_at FROM fleets WHERE name=?", [&name], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let get = many_fleets::command(&x.control, "get", serde_json::json!({"name": name}).into());
        (format!("{view:?}"), accounted, serde_json::to_string(&get["usage"]).unwrap())
    };
    let before = usage();
    for _ in 0..3 {
        turn(&x, true);
    }
    assert_eq!(usage(), before, "after sweeps");
    for _ in 0..3 {
        serve(&x, &name);
    }
    assert_eq!(usage(), before, "after the turns of the fleet the earlier sweeps made");
}
