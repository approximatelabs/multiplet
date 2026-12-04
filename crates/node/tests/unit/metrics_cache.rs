use super::*;
use std::sync::mpsc;

fn fleet(uid: &str) -> FleetView {
    FleetView {
        seq: 0, name: "f".into(), uid: uid.into(), generation: 0, spec: json!({}), active_seconds: 0.0,
        error: None, created: 0.0, workspace: "projects/f".into(), phase: Phase::Stopped, backend: None,
        project_path: "projects/f".into(), stored: None, index: None, control: None, recovery: None,
        usage: None, lifetime_mode: "finite".into(), remaining_seconds: None, funding: None,
    }
}

#[test]
fn test_a_fleets_metrics_are_reused_for_the_cache_window() {
    let mut calls = Vec::new();
    let mut read = |w: i64| {
        metrics_route(
            &Params::from_iter([("window_s".into(), w.to_string().into())]),
            "f",
            |id| {
                assert_eq!(id, "f");
                Ok(fleet("u1"))
            },
            multiplet_config::get().api.metrics_cache_s,
            || Ok(1000.),
            |_, w| {
                calls.push(w);
                Ok((200, json!({"w": w})))
            },
        )
        .unwrap()
    };
    assert_eq!(
        (read(300), read(300)),
        ((200, json!({"w": 300})), (200, json!({"w": 300})))
    );
    assert_eq!(read(60), (200, json!({"w": 60})));
    forget_metrics("u1").unwrap();
    assert_eq!(read(300), (200, json!({"w": 300})));
    assert_eq!(calls, [300, 60, 300]);
}

#[test]
fn test_one_computation_at_a_time_and_stale_results_while_it_runs() {
    // Its own cache: in the process-wide one, another test computing metrics (with its own
    // clock) prunes the entries seeded here, and the waiter below then never looks at its clock.
    let cache = &Mutex::<MetricsCache>::default();
    let key = ("u2".to_owned(), 300);
    let seed = |age| {
        cache
            .lock()
            .unwrap()
            .entries
            .insert(key.clone(), (1000. - age, (200, json!({"n": 0}))));
    };
    seed(60.);
    let (started, enter) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let (waiting, wait_enter) = mpsc::channel();
    let calls = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let calls_ref = &calls;
        let resolve = |id: &str| {
            assert_eq!(id, "f");
            Ok(fleet("u2"))
        };
        let first = scope.spawn(move || {
            metrics_route_in(
                cache,
                &Params::new(),
                "f",
                resolve,
                multiplet_config::get().api.metrics_cache_s,
                || Ok(1000.),
                move |_, w| {
                    calls_ref.lock().unwrap().push(w);
                    started.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(60)).unwrap();
                    Ok((200, json!({"n": 1})))
                },
            )
        });
        enter.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(
            metrics_route_in(
                cache,
                &Params::new(),
                "f",
                resolve,
                multiplet_config::get().api.metrics_cache_s,
                || Ok(1000.),
                |_, _| panic!("second computation")
            )
            .unwrap(),
            (200, json!({"n": 0}))
        );
        seed(600.);
        let second = scope.spawn(move || {
            metrics_route_in(
                cache,
                &Params::new(),
                "f",
                resolve,
                multiplet_config::get().api.metrics_cache_s,
                || {
                    let _ = waiting.send(());
                    Ok(1000.)
                },
                |_, _| panic!("expired waiter computed again"),
            )
        });
        wait_enter.recv_timeout(Duration::from_secs(60)).unwrap();
        release.send(()).unwrap();
        let expected = (200, json!({"n": 1}));
        assert_eq!(
            (
                first.join().unwrap().unwrap(),
                second.join().unwrap().unwrap()
            ),
            (expected.clone(), expected)
        );
    });
    assert_eq!(calls.into_inner().unwrap(), [300]);
}

#[test]
fn test_metrics_second_lookup_age_check_during_eviction() {
    let cache = Mutex::<MetricsCache>::default();
    let key = ("second-lookup-a".to_string(), 300);
    cache
        .lock()
        .unwrap()
        .entries
        .insert(key.clone(), (600., (200, "A".into())));
    let reads = std::cell::Cell::new(0);
    let result = cached_metrics_in(
        &cache,
        key.clone(),
        multiplet_config::get().api.metrics_cache_s,
        || {
            reads.set(reads.get() + 1);
            if reads.get() == 2 {
                assert!(
                    cache.try_lock().is_ok(),
                    "age check held the global cache lock"
                );
                cached_metrics_in(
                    &cache,
                    ("second-lookup-b".into(), 300),
                    multiplet_config::get().api.metrics_cache_s,
                    || Ok(1000.),
                    || Ok((200, "B".into())),
                )
                .unwrap();
                Ok(605.)
            } else {
                Ok(700.)
            }
        },
        || panic!("lost the hit"),
    )
    .unwrap();
    assert_eq!(result, (200, json!("A")));
    assert!(!cache.lock().unwrap().entries.contains_key(&key));
}

#[test]
fn test_metrics_retry_after_compute_failure() {
    let cache = Mutex::<MetricsCache>::default();
    let count = std::cell::Cell::new(0);
    let call = || {
        cached_metrics_in(
            &cache,
            ("retry".into(), 300),
            multiplet_config::get().api.metrics_cache_s,
            || Ok(100.),
            || {
                count.set(count.get() + 1);
                if count.get() == 1 {
                    return Err(resources::Error::invalid("compute").into());
                }
                Ok((200, json!({"done": true})))
            },
        )
    };
    assert_eq!(call().unwrap_err().message(), "compute");
    assert_eq!(call().unwrap(), (200, json!({"done": true})));
    assert_eq!(call().unwrap(), (200, json!({"done": true})));
    assert_eq!(count.get(), 2);
}

#[test]
fn test_clock_failure_during_metrics_prune_preserves_the_cache() {
    for (fail_at, expected_keys) in [
        (1u64, vec!["a", "b"]),
        (2, vec!["a", "b", "c"]),
        (3, vec!["a", "b", "c"]),
        (4, vec!["a", "b", "c"]),
    ] {
        let cache = Mutex::<MetricsCache>::default();
        for key in ["a", "b"] {
            cache
                .lock()
                .unwrap()
                .entries
                .insert((key.to_string(), 300), (0., (200, key.into())));
        }
        let reads = std::cell::Cell::new(0u64);
        let key = ("c".to_string(), 300);
        let err = cached_metrics_in(
            &cache,
            key.clone(),
            multiplet_config::get().api.metrics_cache_s,
            || {
                reads.set(reads.get() + 1);
                if reads.get() == fail_at {
                    Err(resources::Error::io("clock failed").into())
                } else {
                    Ok(500.)
                }
            },
            || Ok((200, "c".into())),
        )
        .unwrap_err();
        assert!(err.message().contains("clock failed"));
        let state = cache.lock().unwrap();
        let keys: Vec<_> = state.entries.keys().map(|(id, _)| id.as_str()).collect();
        assert_eq!(keys, expected_keys);
        assert!(state.locks[&key].try_lock().is_ok());
    }
}
