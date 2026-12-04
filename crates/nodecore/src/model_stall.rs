//! Model calls that do not complete: a fleet whose agents wait on a model server that stopped
//! serving says so.
//!
//! A model server can stop serving while it still answers its status endpoints (its front end
//! up, its schedulers gone): every model call then waits forever, the harness keeps its agents
//! in the ``model`` phase and nothing else looks wrong. This module reads the harness's
//! observation (``agents/observed.json``, the run's control-socket status): the calls it has
//! outstanding (``model_active`` running plus ``model_queued`` waiting for admission, or the
//! agents in the ``model`` / ``retrying`` phase when more) and its progress (the agents'
//! summed ``turns`` and ``generated_tokens``). Calls outstanding with no progress for
//! ``driver.model_stall_s`` is a stall: one ``model.stalled`` fleet event; the first progress
//! after it (or no call outstanding any more) is one ``model.recovered``.
//!
//! The host observation calls [`record`] each pass; the episode is the fleet record's
//! `model_stall` section (so one stall is one event however many passes see it) and [`view`]
//! reads it back wherever the fleet is shown.

use crate::memory_failures::Ledger;
use kernel::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use std::path::Path;

/// What the harness's observation says about model calls.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Calls {
    /// Calls outstanding: running, queued for admission, or being retried.
    pub waiting: i64,
    pub active: i64,
    pub queued: i64,
    pub retrying: i64,
    /// Summed turns and generated tokens: either moving is progress.
    pub progress: (i64, i64),
}

fn whole(value: Option<&Json>) -> i64 {
    value.and_then(Json::as_number).and_then(kernel::lenient::whole).unwrap_or(0).max(0)
}

impl Calls {
    /// From the observation's JSON (``{at, model_active, model_queued, agents: [...]}``).
    pub fn of(observed: &Json) -> Calls {
        let active = whole(observed.get("model_active"));
        let queued = whole(observed.get("model_queued"));
        let (mut in_model, mut retrying, mut turns, mut tokens) = (0i64, 0i64, 0i64, 0i64);
        for agent in observed.get("agents").and_then(Json::as_array).into_iter().flatten() {
            match agent.get("state").and_then(Json::as_str) {
                Some("model") => in_model += 1,
                Some("retrying") => retrying += 1,
                _ => {}
            }
            turns = turns.saturating_add(whole(agent.get("turns")));
            tokens = tokens.saturating_add(whole(agent.get("generated_tokens")));
        }
        Calls {
            waiting: (active + queued).max(in_model + retrying),
            active,
            queued,
            retrying,
            progress: (turns, tokens),
        }
    }
}

/// The episode kept between observations.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Progress at the last observation.
    pub progress: Option<(i64, i64)>,
    /// Since when calls have been outstanding with no progress (None: none outstanding, or
    /// progress at the last observation).
    pub since: Option<f64>,
    /// When the ``model.stalled`` event of the current episode was recorded.
    pub stalled_at: Option<f64>,
    /// The outstanding calls at the last observation, for [`view`].
    pub waiting: i64,
}
impl kernel::fleet_record::Section for State {
    const KEY: &'static str = "model_stall";
}

/// One observation's step: the next state and the event to record, if any.
fn step(prior: &State, calls: &Calls, now: f64, stall_s: f64) -> (State, Option<Json>) {
    let moved = prior.progress.is_some_and(|p| p != calls.progress);
    let mut next = State { progress: Some(calls.progress), waiting: calls.waiting, ..prior.clone() };
    if calls.waiting == 0 || moved {
        next.since = (calls.waiting > 0).then_some(now);
        let mut event = None;
        if let Some(stalled_at) = prior.stalled_at {
            let since = prior.since.unwrap_or(stalled_at);
            event = Some(json!({
                "kind":"model.recovered", "severity":"info", "stalled_s":round1(now - since),
                "reason":if moved { "progress" } else { "no_calls" }, "waiting":calls.waiting,
                "detail":format!("model calls completing again after {:.0} s", now - since),
            }));
        }
        next.stalled_at = None;
        return (next, event);
    }
    let since = prior.since.unwrap_or(now);
    next.since = Some(since);
    let seconds = now - since;
    if prior.stalled_at.is_none() && seconds >= stall_s {
        next.stalled_at = Some(now);
        let event = json!({
            "kind":"model.stalled", "severity":"error", "waiting":calls.waiting,
            "active":calls.active, "queued":calls.queued, "retrying":calls.retrying,
            "seconds":round1(seconds), "since":since,
            "detail":format!(
                "{} model calls outstanding ({} running, {} queued, {} retrying) and none completed for {:.0} s: the model server is not serving",
                calls.waiting, calls.active, calls.queued, calls.retrying, seconds),
        });
        return (next, Some(event));
    }
    (next, None)
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn read_state(work: &Path) -> State {
    kernel::fleet_record::read(work).unwrap_or_default()
}

/// Take one observation of a running fleet: keep the episode and append its event (stamped
/// with ``at`` and the fleet's uid) to the fleet's ledger. Returns the event recorded.
pub fn record(ledger: &dyn Ledger, work: &Path, uid: &str, observed: &Json, now: f64, stall_s: f64) -> Result<Option<Json>> {
    let at = observed.get("at").and_then(Json::as_f64);
    if !at.is_some_and(|at| now - at <= multiplet_config::get().driver.observation_stale_s) {
        return Ok(None);
    }
    let prior = read_state(work);
    let (next, mut event) = step(&prior, &Calls::of(observed), now, stall_s);
    // The event first: a state written without it would never record it again.
    if let Some(event) = &mut event {
        event["at"] = now.into();
        event["fleet_uid"] = uid.into();
        ledger.ledger_append(work, event.clone())?;
    }
    kernel::fleet_record::update::<State, _>(work, |state| Ok(*state = next))?;
    Ok(event)
}

/// The current stall, to show with the fleet: ``{since, seconds, waiting}``, or None when model
/// calls complete (or nothing is known).
pub fn view(work: &Path, now: f64) -> Option<Json> {
    let state = read_state(work);
    state.stalled_at?;
    let since = state.since?;
    Some(json!({"since": since, "seconds": round1(now - since), "waiting": state.waiting}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Book(RefCell<Vec<Json>>);
    impl Ledger for Book {
        fn ledger_append(&self, _: &Path, entry: Json) -> Result<()> {
            self.0.borrow_mut().push(entry);
            Ok(())
        }
    }

    fn observed(at: f64, active: i64, queued: i64, turns: i64, tokens: i64) -> Json {
        json!({"at": at, "model_active": active, "model_queued": queued,
               "agents": [{"id": "a", "state": "model", "turns": turns, "generated_tokens": tokens},
                          {"id": "b", "state": "idle", "turns": 1, "generated_tokens": 5}]})
    }

    #[test]
    fn calls_count_running_queued_and_retrying_and_sum_progress() {
        let counts = |doc| Calls::of(&doc);
        assert_eq!(counts(json!({"agents":[[3,7,"a","model"]]})).progress, (0,0));
        let calls = counts(json!({"model_active": 2, "model_queued": 3, "agents": [
            {"state": "retrying", "turns": 4, "generated_tokens": 10}, {"state": "model", "turns": 1}]}));
        assert_eq!(calls, Calls { waiting: 5, active: 2, queued: 3, retrying: 1, progress: (5, 10) });
        // Retrying agents hold no gate slot: they count when the gate shows fewer.
        let calls = counts(json!({"model_active": 0, "agents": [{"state": "retrying"}, {"state": "retrying"}]}));
        assert_eq!(calls.waiting, 2);
        assert_eq!(counts(Json::Null), Calls::default());
    }

    #[test]
    fn calls_outstanding_without_progress_record_one_stall_then_one_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("projects/f");
        let book = Book(RefCell::new(vec![]));
        let rec = |t: f64, o: &Json| record(&book, &work, "uid-1", o, t, 60.0).unwrap();
        assert_eq!(rec(100.0, &observed(100.0, 9, 3, 7, 70)), None);
        assert_eq!(rec(130.0, &observed(130.0, 9, 3, 7, 70)), None);
        assert_eq!(view(&work, 130.0), None);
        let stalled = rec(161.0, &observed(161.0, 9, 3, 7, 70)).unwrap();
        assert_eq!(stalled["kind"], "model.stalled");
        assert_eq!((stalled["waiting"].as_i64(), stalled["seconds"].as_f64()), (Some(12), Some(61.0)));
        assert_eq!(stalled["fleet_uid"], "uid-1");
        let written = kernel::fleet_record::generation(&work).unwrap();
        // Seen again: the same stall, no second event; shown with the fleet.
        assert_eq!(rec(200.0, &observed(200.0, 9, 3, 7, 70)), None);
        assert_eq!(kernel::fleet_record::generation(&work).unwrap(), written); // and nothing written
        assert_eq!(view(&work, 210.0), Some(json!({"since": 100.0, "seconds": 110.0, "waiting": 12})));
        let recovered = rec(230.0, &observed(230.0, 9, 3, 8, 75)).unwrap();
        assert_eq!((recovered["kind"].as_str(), recovered["stalled_s"].as_f64()), (Some("model.recovered"), Some(130.0)));
        assert_eq!(view(&work, 231.0), None);
        assert_eq!(book.0.borrow().len(), 2);
    }

    #[test]
    fn a_busy_server_that_completes_calls_never_stalls() {
        let mut state = State::default();
        for i in 0..20 {
            let t = 100.0 + 30.0 * i as f64;
            let (next, event) = step(&state, &Calls { waiting: 500, active: 256, queued: 244, retrying: 0, progress: (i, 10 * i) }, t, 60.0);
            assert_eq!(event, None, "at {t}");
            state = next;
        }
    }

    #[test]
    fn no_calls_is_never_a_stall_and_ends_one() {
        let (s, e) = step(&State::default(), &Calls::default(), 0.0, 60.0);
        assert_eq!((s.since, e), (None, None));
        let (s, e) = step(&s, &Calls::default(), 1000.0, 60.0);
        assert_eq!((s.since, e), (None, None));
        let stalled = State { progress: Some((1, 1)), since: Some(0.0), stalled_at: Some(60.0), waiting: 3 };
        let (s, e) = step(&stalled, &Calls { progress: (1, 1), ..Calls::default() }, 90.0, 60.0);
        let event = e.unwrap();
        assert_eq!((&event["kind"], &event["reason"]), (&json!("model.recovered"), &json!("no_calls")));
        assert_eq!(s.stalled_at, None);
    }

    #[test]
    fn a_stale_observation_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let book = Book(RefCell::new(vec![]));
        for t in [0.0, 100.0, 200.0, 300.0] {
            assert_eq!(record(&book, dir.path(), "u", &observed(-1000.0, 4, 0, 1, 1), t, 60.0).unwrap(), None);
        }
        assert!(book.0.borrow().is_empty());
    }
}
