//! A fleet's open usage interval is billed up to the newest frame of its own log (and the
//! node log's boot frame), never to another fleet's: one definition in the fleet's own fold
//! (`NodeFold::scoped`), in the node's whole fold and in the usage reports.
//!
//! The reference is the definition every release used before: the whole fold's newest
//! frame in any log (`fold::usage` at the union's `mono_ns`). On a recorded node of four
//! fleets that start, call models, stop and start again between the host's heartbeats, at
//! every step: a closed counter bills exactly what the reference bills, an open one at most
//! one heartbeat interval (`usage.heartbeat_s`) less, the fleet's own fold reads the same as
//! the whole fold's view of it, and the node-wide report is the fleets' own reports.

use multiplet_meter::effects::heartbeat::Recorder;
use multiplet_meter::effects::schema::{AgentRef, Effect, ModelCall, VmUnit};
use multiplet_meter::effects::{capture, fleets, fold, log};
use multiplet_meter::execution_meter::{self, Meter};
use num_bigint::BigInt;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

fn id(n: usize) -> String {
    format!("01900000-0000-7000-8000-0000000000c{n}")
}

fn key(n: usize) -> String {
    format!("projects/{}", id(n))
}

fn started(n: usize, uid: &str) -> Vec<Effect> {
    let (fleet, counter) = (key(n), format!("u:{uid}"));
    let vms = vec![VmUnit { id: "box".into(), cpu_units: 100.into(), memory_mib: 512.into() }];
    vec![
        Effect::VmStarted { fleet: fleet.clone(), counter: counter.clone(), vms, uid: Some(uid.into()) },
        Effect::HarnessStarted { fleet: fleet.clone(), counter: counter.clone(), agents: vec![AgentRef::new("a0", "box")], uid: Some(uid.into()) },
        Effect::Ready { fleet, counter, ready: true },
    ]
}

fn stopped(n: usize, uid: &str) -> Vec<Effect> {
    let (fleet, counter) = (key(n), format!("u:{uid}"));
    vec![
        Effect::HarnessExited { fleet: fleet.clone(), counter: counter.clone(), cause: "stopped".into() },
        Effect::VmExited { fleet, counter, vms: vec!["box".into()], cause: "stopped".into() },
    ]
}

fn call(n: usize, request: u64) -> Effect {
    Effect::ModelCall(ModelCall {
        fleet: key(n), agent: "a0".into(), request_id: format!("r{request}"), mark_ns: request, model: "m".into(),
        usage: true, input_tokens: 10, output_tokens: 3, latency_ns: 1_000_000, ..ModelCall::default()
    })
}

/// Checks every counter at this instant; the largest lag of an open one behind the reference.
fn check(root: &Path, heartbeat_ns: &BigInt) -> BigInt {
    let whole = execution_meter::projection(root).unwrap().snapshot();
    let mut lag_seen = BigInt::from(0);
    for (k, f) in &whole.fleets {
        let reference = fold::usage(&whole, k, &whole.boot, whole.mono_ns.clone()).unwrap();
        let own = fold::usage(&whole, k, &whole.boot, fold::clock(&whole, k)).unwrap();
        let scoped = execution_meter::fleet_projection(root, &f.fleet).unwrap().snapshot();
        assert_eq!(scoped.fleets.get(k), Some(f), "{k}: the fleet's own fold folds the same records");
        assert_eq!(fold::usage(&scoped, k, &scoped.boot, fold::clock(&scoped, k)).unwrap(), own,
                   "{k}: its own fold bills it as the node's fold does");
        if f.open() {
            let lag = &reference.active_ns - &own.active_ns;
            assert!(lag >= 0.into() && &lag <= heartbeat_ns, "{k}: open, {lag} ns behind the reference");
            let billed = reference.billable_ns() - own.billable_ns();
            assert!(billed >= 0.into() && billed <= lag, "{k}: billable {billed} ns behind, active {lag}");
            lag_seen = lag_seen.max(lag);
        } else {
            assert_eq!(own, reference, "{k}: a closed counter bills as before");
        }
    }
    // The node-wide report is the fleets' own reports, at the same instant.
    let meter = Meter::new();
    let mut node: Vec<String> = meter.all_usage_reports(root, None, None).unwrap().iter().map(|r| r.to_string()).collect();
    let mut each: Vec<String> = (0..4)
        .flat_map(|n| meter.all_usage_reports(root, Some(&id(n)), None).unwrap())
        .map(|r| r.to_string())
        .collect();
    node.sort();
    each.sort();
    assert_eq!(node, each, "the node's report is the sum of the fleets' own");
    lag_seen
}

#[test]
fn a_fleets_clock_is_its_own_log() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("control.sqlite"), b"").unwrap();
    let ns = Arc::new(AtomicI64::new(1_000_000_000));
    let clock = ns.clone();
    log::use_clock(&capture::log_path(root), "boot-1", Arc::new(move || clock.load(Ordering::SeqCst) as i128));
    let heartbeat_ns = (multiplet_config::get().usage.heartbeat_s * 1e9) as i64;
    let mut recorder = Recorder::new(root, false);
    recorder.boot().unwrap();

    // A fixed schedule: each step moves the clock by a step of `gaps` (shorter and longer
    // than a heartbeat) and one fleet starts, calls a model or stops; the host beats every
    // `heartbeat_ns` on the way.
    let gaps = [0.3, 4.0, 11.0, 0.05, 19.0, 7.5, 2.0, 31.0, 0.9, 14.9];
    let (mut open, mut generation) = ([None::<String>, None, None, None], [0usize; 4]);
    let (mut next_beat, mut max_lag, mut closed_seen) = (ns.load(Ordering::SeqCst) + heartbeat_ns, BigInt::from(0), 0);
    for step in 0..120usize {
        let to = ns.load(Ordering::SeqCst) + (gaps[step % gaps.len()] * 1e9) as i64;
        while next_beat <= to {
            ns.store(next_beat, Ordering::SeqCst);
            recorder.beat().unwrap();
            max_lag = max_lag.max(check(root, &BigInt::from(heartbeat_ns)));
            next_beat += heartbeat_ns;
        }
        ns.store(to, Ordering::SeqCst);
        let n = (step * 7 + step / 4) % 4;
        let effects = match &open[n] {
            None => {
                generation[n] += 1;
                let uid = format!("u{n}g{}", generation[n]);
                open[n] = Some(uid.clone());
                started(n, &uid)
            }
            Some(uid) if step % 5 == 0 => {
                closed_seen += 1;
                let effects = stopped(n, uid);
                open[n] = None;
                effects
            }
            Some(_) => vec![call(n, step as u64)],
        };
        fleets::append(root, &effects).unwrap();
        max_lag = max_lag.max(check(root, &BigInt::from(heartbeat_ns)));
    }
    assert!(closed_seen >= 8, "the schedule closes counters ({closed_seen})");
    assert!(max_lag > 0.into(), "the schedule lets other fleets' frames run ahead of a quiet fleet's");
    println!("largest lag of an open interval behind the whole-node clock: {:.3} s of a {:.0} s heartbeat",
             max_lag.to_string().parse::<f64>().unwrap() / 1e9, heartbeat_ns as f64 / 1e9);
}
