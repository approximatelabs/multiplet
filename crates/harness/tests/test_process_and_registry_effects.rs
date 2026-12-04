//! Native Rust tests for registry locks, cgroup cleanup, pidfd signaling, rebinding,
//! and partial cgroup resource write error handling.
mod common;

use harness::doc::{NodeConfig, ProcessId, ResolvedModel};
use harness::errors;
use harness::{harness as hs, model_cache as mc, system};
use serde_json::json;
use std::path::Path;

/// A harness outside the harness pool is killed by signal, and its cgroup is left alone.
#[test]
fn test_kill_outside_the_pool_signals_the_process() {
    let root = tempfile::tempdir().unwrap();
    let (mut host, _) = common::host(root.path());
    host.harness_cg = root.path().join("outside");
    let mut harness = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let identity = ProcessId::of(harness.id().into()).unwrap();
    let reaper = std::thread::spawn(move || harness.wait().unwrap());
    hs::kill(&host, &identity).unwrap();
    assert!(!reaper.join().unwrap().success());
}

#[test]
fn test_observe_and_estimate_stored_deployment_and_trace() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path();
    let member = json!({"work": work, "registration": "r", "process": resources::system::identity_value(std::process::id().into())});
    let registry = json!({"url": "m", "ranks": 2, "members": {"fleet": member}});
    let config = json!({"hostRoot": work, "models": {"model": {"mode": "remote", "url": "m", "cache": {"contextFraction": 0.5}}}});
    let model = json!({"kind": "sglang", "url": "m", "ranks": 2});
    let estimate = resources::admission::member_estimate(&config, &model).unwrap();

    assert!(resources::admission::observe_members(&registry).unwrap().is_empty());
    assert_eq!(estimate(&member).unwrap(), json!({"rank_tokens": [0, 0], "rank_agents": [0, 0]}));

    let deployment = json!({
        "model": {"kind": "sglang", "url": "m"},
        "models": {"alt": {"kind": "sglang", "url": "other"}},
        "instances": [
            {"id": "a", "rank": 1, "props": {"c_hi": 12000}},
            {"id": "b", "rank": 0},
            {"id": "c", "rank": 1, "model": "alt"}
        ]
    });
    system::atomic_json(&work.join("runtime/affordance.json"), &deployment).unwrap();
    std::fs::create_dir_all(work.join("agents/a")).unwrap();
    std::fs::write(
        work.join("agents/a/trace.jsonl"),
        "{\"t\":\"render\",\"prompt_tokens\":17}\n{\"t\":\"generate\",\"prompt_tokens\":31}\nsplit JSON\n{\"t\":\"render\",\"tag\":\"summary\",\"prompt_tokens\":111}",
    )
    .unwrap();

    assert_eq!(resources::admission::observe_members(&registry).unwrap()["fleet"], json!(["r", [0, 31]]));
    assert_eq!(
        estimate(&member).unwrap(),
        json!({"rank_tokens": [32000, 6000], "rank_agents": [1, 1]})
    );
}

#[test]
fn test_concurrent_reservations_lock_exclusively_and_report_io_failures() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path();
    let model: ResolvedModel = serde_json::from_value(json!({"kind": "sglang", "url": "http://server", "ranks": 1})).unwrap();
    let config: NodeConfig = serde_json::from_value(json!({
        "models": {"m": {"kind": "sglang", "url": "http://server", "ranks": 1, "cache": {"tokensPerRank": 100, "tailsPerAgent": 0, "buffer": 0}}}
    }))
    .unwrap();

    let reserve = |dir: &Path, uid: &str, fail: bool| {
        mc::admit(
            uid,
            &work.join(uid),
            &config,
            dir,
            &model,
            &[("a".into(), 60)],
            &|ids, _, _| {
                if fail {
                    std::fs::create_dir(dir.join("registry.json")).unwrap();
                }
                Ok(ids.iter().cloned().map(|id| (id, 0i64)).collect())
            },
            &|_, _| Ok(Default::default()),
            None,
            Some(1000.0),
            None,
        )
    };

    let barrier = std::sync::Barrier::new(2);
    let race = work.join("race");
    let mut outcomes = std::thread::scope(|scope| {
        ["first", "second"].map(|uid| {
            scope.spawn(|| {
                barrier.wait();
                match reserve(&race, uid, false) {
                    Ok(Some(_)) => String::from("ok"),
                    Err(error) => errors::public_class(&error).to_owned(),
                    Ok(None) => panic!("no reservation"),
                }
            })
        }).map(|join| join.join().unwrap())
    });
    outcomes.sort();
    assert_eq!(outcomes, ["Capacity", "ok"]);
    let record: harness::doc::Registry = system::read_json(&race.join("registry.json")).unwrap().unwrap();
    assert_eq!(record.reservations.len(), 1);

    let locked = work.join("lock");
    std::fs::create_dir_all(locked.join("registry.lock")).unwrap();
    assert!(reserve(&locked, "a", false).is_err());
    let failed = work.join("write");
    assert!(reserve(&failed, "a", true).is_err());
    let mut entries: Vec<_> = std::fs::read_dir(failed).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    entries.sort();
    assert_eq!(entries, ["registry.json", "registry.lock"]);
}

#[test]
fn test_partial_resource_writes_stop_at_the_first_refused_file() {
    let order = ["memory.min", "memory.max", "memory.swap.max", "memory.oom.group", "cpu.weight"];
    for (stop_idx, stop) in order.iter().enumerate() {
        let group = tempfile::tempdir().unwrap();
        std::fs::write(group.path().join("memory.current"), "0").unwrap();
        // The kernel refuses this file: a directory stands where it is.
        std::fs::create_dir(group.path().join(stop)).unwrap();
        let err = hs::limit_group(group.path(), 6, None).unwrap_err();
        assert!(err.message.contains(stop), "{err}");
        for later in &order[stop_idx + 1..] {
            assert!(!group.path().join(later).exists(), "{later} was written after {stop} failed");
        }
    }
}
