use multiplet_config::store::Store;
use serde_json::json;

static BOUND: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_change_is_versioned_validated_and_undone_by_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    assert_eq!(store.snapshot().unwrap().version, 0);
    let done = store.set(&[("resources.host_reserve_mib", json!(8192))], "alice (uid 1000, local)", "small box").unwrap();
    assert_eq!((done[0].version, &done[0].old, &done[0].new), (1, &json!(null), &json!(8192)));
    store.set(&[("limits.max_vm_cpu", json!(8))], "alice", "").unwrap();
    let snap = store.snapshot().unwrap();
    assert_eq!((snap.version, snap.config.resources.host_reserve_mib, snap.config.limits.max_vm_cpu), (2, 8192, 8));
    // Refused: out of range, wrong type, unknown key, a key no node sets.
    for (key, value) in [("limits.max_vm_cpu", json!(33)), ("limits.max_vm_cpu", json!("8")), ("nope.key", json!(1)),
                         ("limits.total_fleets", json!(5)), ("limits.max_spec_depth", json!(64))] {
        assert!(store.set(&[(key, value.clone())], "alice", "").is_err(), "{key} {value}");
    }
    // Unchanged values write nothing; null goes back to the default.
    assert!(store.set(&[("limits.max_vm_cpu", json!(8))], "alice", "").unwrap().is_empty());
    store.set(&[("limits.max_vm_cpu", json!(null))], "alice", "").unwrap();
    assert_eq!(store.snapshot().unwrap().config.limits.max_vm_cpu, 16);
    // Back to version 1: the reserve stays, the CPU change (and its reset) is undone.
    let changes = store.rollback_changes(1).unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    let changes = store.rollback_changes(0).unwrap();
    assert_eq!(changes, vec![("resources.host_reserve_mib".to_string(), json!(null))]);
    assert_eq!(store.revisions().unwrap().len(), 3);
}

#[test]
fn a_dry_run_candidate_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    let candidate = store.candidate(&[("admission.period_s", json!(30))]).unwrap();
    assert_eq!(candidate.admission.period_s, 30.0);
    assert!(store.revisions().unwrap().is_empty());
    assert!(store.candidate(&[("admission.period_s", json!(0))]).is_err());
}

#[test]
fn platform_values_are_imported_once_and_bad_ones_reported() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    let platform = json!({"controlRoot": "/x", "hostReserveMiB": 4096, "limits": {"max_vm_cpu": 99},
                          "diskQuota": {"fleetMiB": 2048}, "memoryAdmission": {"headroomFraction": 0.1}});
    assert_eq!(store.pending(&platform).unwrap().len(), 3);
    let report = store.import(&platform, "/etc/platform.json", false).unwrap();
    assert_eq!(report.imported.len(), 3, "{report:?}");
    assert_eq!(report.refusals.len(), 1, "{report:?}");
    assert_eq!(report.refusals[0].key, "limits.max_vm_cpu");
    assert!(report.refusals[0].message.contains("99"));
    assert!(store.pending(&platform).unwrap().is_empty());
    let snap = store.snapshot().unwrap();
    assert_eq!(snap.config.resources.host_reserve_mib, 4096);
    assert_eq!(snap.config.limits.default_fleet_disk_mib, 2048);
    assert_eq!(snap.config.resources.burst_headroom_fraction, 0.1);
    assert_eq!(store.last_import().unwrap().messages().collect::<Vec<_>>(), report.messages().collect::<Vec<_>>());
    // The store wins: the operator's change stands over the unchanged file...
    store.set(&[("resources.host_reserve_mib", json!(6144))], "alice", "").unwrap();
    let again = store.import(&platform, "/etc/platform.json", false).unwrap();
    assert!(again.imported.is_empty() && again.conflicts.iter().any(|e| e.contains("conflicts")), "{again:?}");
    assert_eq!(store.snapshot().unwrap().config.resources.host_reserve_mib, 6144);
    // ... and over a changed one, which is reported, until an explicit import applies it.
    let edited = json!({"hostReserveMiB": 2048});
    let report = store.import(&edited, "/etc/platform.json", false).unwrap();
    assert!(report.imported.is_empty() && report.conflicts[0].contains("conflicts with the store's resources.host_reserve_mib = 6144"));
    assert_eq!(store.import(&edited, "/etc/platform.json", true).unwrap().imported.len(), 1);
    assert_eq!(store.snapshot().unwrap().config.resources.host_reserve_mib, 2048);
    // The rest of the node never sees what the store owns.
    let boot = multiplet_config::bootstrap(platform);
    assert_eq!(boot, json!({"controlRoot": "/x"}));
}

#[test]
fn a_bound_process_sees_a_commit_at_its_next_read() {
    let _guard = BOUND.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    multiplet_config::bind(dir.path(), Some("test"));
    assert_eq!(multiplet_config::get().limits.max_agents_per_fleet, 4096);
    // Another process (here another handle) commits.
    Store::open(dir.path()).set(&[("limits.max_agents_per_fleet", json!(8))], "bob", "").unwrap();
    assert_eq!(multiplet_config::get().limits.max_agents_per_fleet, 8);
    assert_eq!(Store::open(dir.path()).oldest_start(), Some(0));
    // A scoped snapshot (a dry run) wins on this thread only, and only inside.
    let candidate = multiplet_config::config_with(json!({"limits.max_agents_per_fleet": 2}));
    multiplet_config::with(candidate, || assert_eq!(multiplet_config::get().limits.max_agents_per_fleet, 2));
    assert_eq!(multiplet_config::get().limits.max_agents_per_fleet, 8);
}

/// A service that starts before any node process after an upgrade (host service,
/// reclaimer) imports the node's platform.json itself and runs on its values, never on
/// the product defaults; without a control root it refuses to start.
#[test]
fn a_service_starting_first_runs_on_the_platform_values() {
    let _guard = BOUND.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("platform.json");
    let control = dir.path().join("control");
    std::fs::write(&file, json!({"controlRoot": control, "hostReserveMiB": 131072,
        "memoryReclaim": {"enabled": true, "floorMiB": 65536, "hysteresisMiB": 16384, "intervalS": 3}}).to_string()).unwrap();
    let report = multiplet_config::start_file(&file, "memreclaim").unwrap();
    assert_eq!(report.imported.len(), 5, "{report:?}");
    let config = multiplet_config::get();
    assert_eq!((config.resources.host_reserve_mib, config.reclaim.floor_mib, config.reclaim.hysteresis_mib), (131072, Some(65536), Some(16384)));
    // The next service imports nothing again; the admission daemon binds what is there.
    assert!(multiplet_config::start_file(&file, "host").unwrap().imported.is_empty());
    multiplet_config::start_imported(&control, "admission").unwrap();
    assert_eq!(multiplet_config::get().resources.host_reserve_mib, 131072);
    std::fs::write(&file, json!({"hostReserveMiB": 131072}).to_string()).unwrap();
    assert!(multiplet_config::start_file(&file, "host").unwrap_err().contains("no controlRoot"));
    assert!(multiplet_config::start_imported(&dir.path().join("elsewhere"), "admission").is_err());
}

/// A whole number written as a float means the integer: 2.0 for an integer key is
/// imported, not refused (a refusal silently left the reclaimer on its defaults).
#[test]
fn a_whole_float_for_an_integer_key_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    let platform = json!({"controlRoot": "/x", "memoryReclaim": {"intervalS": 2.0, "floorMiB": 10000.0, "hysteresisMiB": 1024.0}});
    let report = store.import(&platform, "p.json", false).unwrap();
    assert!(report.messages().next().is_none(), "{report:?}");
    let snap = store.snapshot().unwrap();
    assert_eq!((snap.config.reclaim.interval_s, snap.config.reclaim.floor_mib), (2, Some(10000)));
    // A fraction is still not an integer.
    let refused = store.import(&json!({"memoryReclaim": {"statsIntervalS": 2.5}}), "p.json", false).unwrap();
    assert_eq!(refused.refusals[0].key, "reclaim.stats_interval_s");
}

/// A refused value in a safety-critical section stops the service at start, with the
/// reason, instead of letting it run on the default; elsewhere it is reported only.
#[test]
fn a_refused_safety_critical_value_refuses_to_start() {
    let _guard = BOUND.lock().unwrap();
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("platform.json");
    let write = |v: serde_json::Value| std::fs::write(&file, v.to_string()).unwrap();
    let control = root.path().join("control");

    write(json!({"controlRoot": control, "memoryReclaim": {"intervalS": 999}}));
    let error = multiplet_config::start_file(&file, "memreclaim").unwrap_err();
    assert!(error.contains("refusing to start") && error.contains("reclaim.interval_s"), "{error}");
    // The admission daemon, which reads the store without the file, refuses as well.
    let error = multiplet_config::start_imported(&control, "admission").unwrap_err();
    assert!(error.contains("reclaim.interval_s"), "{error}");

    // The same store operation as config set allows either service to start, even
    // before a subsequent import rewrites the report.
    let store = Store::of_node(&control);
    store.set(&[("reclaim.interval_s", json!(3))], "alice", "").unwrap();
    assert_eq!(store.last_import().unwrap().refusals[0].key, "reclaim.interval_s");
    multiplet_config::start_imported(&control, "admission").unwrap();
    assert!(multiplet_config::problems().is_empty());
    let report = multiplet_config::start_file(&file, "memreclaim").unwrap();
    assert!(report.refusals.is_empty() && report.conflicts.len() == 1, "{report:?}");
    assert_eq!(multiplet_config::get().reclaim.interval_s, 3);

    // Outside the safety sections: reported, the service starts.
    let other = root.path().join("other");
    write(json!({"controlRoot": other, "limits": {"max_vm_cpu": 99}}));
    let report = multiplet_config::start_file(&file, "host").unwrap();
    assert_eq!(report.refusals[0].key, "limits.max_vm_cpu");
    assert!(multiplet_config::problems().iter().any(|p| p.contains("limits.max_vm_cpu")));
}

/// A key memory reclaim no longer has is reported when a platform.json still names it,
/// and a store that still holds one reads as if it did not (nothing can unset it).
#[test]
fn a_removed_reclaim_key_is_reported_and_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    let report = store.import(&json!({"memoryReclaim": {"maxTier": 2, "intervalS": 3}}), "p.json", false).unwrap();
    assert!(report.refusals.is_empty(), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(multiplet_config::removed(&json!({"memoryReclaim": {"maxTier": 2}}))[0].contains("memoryReclaim.maxTier is no longer read"));
    let layer = serde_json::Map::from_iter([("reclaim.max_tier".to_string(), json!(2))]);
    let (config, problems) = multiplet_config::Config::default().with_layer(&layer, multiplet_config::Scope::Node);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(config, multiplet_config::Config::default());
}

/// The health engine's keys are gone (docs/health.md): a platform.json naming them is warned
/// about and imports, and a store still holding one reads as if it did not.
#[test]
fn a_removed_health_key_is_reported_and_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path());
    let platform = json!({"health": {"budgets": {"starting": 300}, "units": ["a.service"], "models": {}}, "storage": {"database": {"warnGB": 8}}});
    let report = store.import(&platform, "p.json", false).unwrap();
    assert!(report.refusals.is_empty() && report.errors.is_empty(), "{report:?}");
    let warned = multiplet_config::removed(&platform);
    for path in ["health.budgets.starting", "health.units", "storage.database.warnGB"] {
        assert!(warned.iter().any(|w| w.starts_with(&format!("{path} is no longer read: node health is /healthz"))), "{warned:?}");
    }
    let layer = serde_json::Map::from_iter([("health.starting_budget_s".to_string(), json!(300)), ("health.model_answer_s".to_string(), json!(2))]);
    let (config, problems) = multiplet_config::Config::default().with_layer(&layer, multiplet_config::Scope::Node);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(config, multiplet_config::Config::default());
}

/// A log written by a release that had fewer keys still loads: every key it never
/// recorded reads as its default.
#[test]
fn a_log_from_before_a_key_existed_loads_with_its_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let line = r#"{"version":1,"key":"resources.host_reserve_mib","old":null,"new":8192,"actor":"import","reason":"","at":1.0}"#;
    std::fs::write(dir.path().join("revisions.jsonl"), format!("{line}\n")).unwrap();
    let snap = Store::open(dir.path()).snapshot().unwrap();
    assert!(snap.problems.is_empty(), "{:?}", snap.problems);
    assert_eq!(snap.config.resources.host_reserve_mib, 8192);
    for k in multiplet_config::KEYS.iter().filter(|k| k.name != "resources.host_reserve_mib") {
        assert_eq!(snap.config.value(k.name), Some(k.default()), "{}", k.name);
    }
}

#[cfg(unix)]
#[test]
fn applying_a_layer_preserves_an_unrelated_native_path() {
    use std::os::unix::ffi::OsStringExt;
    let mut base = multiplet_config::Config::default();
    base.network.wireguard_dir = Some(std::ffi::OsString::from_vec(vec![0xff]).into());
    let layer = serde_json::Map::from_iter([("limits.max_vm_cpu".into(), json!(8))]);
    let (updated, problems) = base.with_layer(&layer, multiplet_config::Scope::Node);
    assert!(problems.is_empty());
    assert_eq!(updated.limits.max_vm_cpu, 8);
    assert_eq!(updated.network.wireguard_dir, base.network.wireguard_dir);
}
