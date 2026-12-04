//! Security and reliability guards for writer FD containment, fencing, lock order, and ledger integrity.

#[path = "support/host.rs"]
mod host;

use resources::{host::Host, writes, Kind};
use serde_json::json;
use std::fs;

#[test]
fn writer_descriptors_only_inherit_fence_fd() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let fifo = dir.join("blocked");
    let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    let _lock = multiplet_kernel::fs::locked(&dir.join("allocation.lock")).unwrap();
    let fence = fs::File::create(dir.join("launch.lock")).unwrap();
    let mut child = writes::spawn_writer(&fifo, "128", &fence).unwrap();
    let links: Vec<_> = fs::read_dir(format!("/proc/{}/fd", child.pid()))
        .unwrap()
        .filter_map(|p| fs::read_link(p.ok()?.path()).ok())
        .collect();
    child.kill().unwrap();
    child.wait(1.0).unwrap();
    assert!(!links.contains(&dir.join("allocation.lock")));
    assert!(links.contains(&dir.join("launch.lock")));
}

#[test]
fn equivalent_writer_paths_share_fence() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("memory.max");
    fs::write(&target, "max").unwrap();
    let state = temp.path().join("writer");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let folder = state.join(resources::system::sha256_hex(target.to_str().unwrap()));
    let _lock = multiplet_kernel::fs::locked(&folder.join("launch.lock")).unwrap();
    let alias = temp.path().join("./memory.max");
    let err = writes::bounded_write(&alias, "max", Some(&state), 0.0).unwrap_err();
    assert!(err.is(Kind::Unavailable));
    assert!(err.message.contains("still owns its fence"));
}

#[test]
fn settlement_releases_locks_in_order() {
    use std::io::Read;
    use std::os::{fd::{AsRawFd, FromRawFd}, unix::ffi::OsStrExt};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let host: Host = host::node(root);
    let manager = resources::manager::Manager::new(json!({"hostRoot": root}), host).unwrap();
    let me = resources::system::identity_value(std::process::id().into());
    let mut views = Vec::new();
    let mut records = serde_json::Map::new();
    let mut locks = vec![
        ("allocation.lock", root.join("allocation.lock")),
        ("resource-apply.lock", root.join("resource-apply.lock")),
    ];
    for uid in ["A", "B"] {
        let work = root.join("projects").join(uid);
        fs::create_dir_all(work.join("runtime")).unwrap();
        fs::create_dir_all(work.join("vms/v")).unwrap();
        resources::vms::record::update(&work, "v", |held| Ok(held.process = serde_json::from_value(me.clone()).unwrap())).unwrap();
        let mut view = resources::manager::VmView::new(uid, "v", 512, 1024, &work);
        view.process_identity = Some(me.clone());
        view.balloon_actual_mib = Some(512.into());
        views.push(view);
        let cg = work.join("empty");
        fs::create_dir_all(&cg).unwrap();
        // What the kernel shows of each group the settlement caps: nothing held.
        for group in [&cg, &work, &root.join("projects"), &root.to_path_buf()] { fs::write(group.join("memory.current"), "0").unwrap(); }
        records.insert(uid.into(), json!({"vms": [{
            "id": "v", "resourceContract": 1, "cpuQuota": 0.5, "vcpu": 2, "cpuLimit": 2, "cpus": [0, 1, 2, 3], "memoryNodes": [0],
            "memoryMiB": 512, "memoryLimitMiB": 1024, "memoryGrantMiB": 1024, "hostMemoryMiB": 1088, "vmmOverheadMiB": 64,
            "pageCacheMiB": 64, "cgroup": cg}]}));
        manager.ledger.put_grant(uid, "v", 512, "revoking", Some(512), Some(&serde_json::from_value(me.clone()).unwrap())).unwrap();
        locks.push((uid, work.join("runtime/lifecycle.lock")));
    }
    manager.replace(&records).unwrap();
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    let mut events = unsafe { fs::File::from_raw_fd(fd) };
    let mut names = std::collections::HashMap::new();
    for (name, path) in locks {
        fs::File::create(&path).unwrap();
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let watch = unsafe { libc::inotify_add_watch(events.as_raw_fd(), path.as_ptr(), libc::IN_CLOSE_WRITE) };
        assert!(watch >= 0);
        names.insert(watch, name);
    }
    manager.settle_grants(&views).unwrap();
    let mut buf = [0u8; 256];
    let n = events.read(&mut buf).unwrap();
    let closed: Vec<_> = buf[..n]
        .chunks_exact(std::mem::size_of::<libc::inotify_event>())
        .map(|event| names[&i32::from_ne_bytes(event[..4].try_into().unwrap())])
        .collect();
    assert_eq!(closed, vec!["resource-apply.lock", "allocation.lock", "B", "A"]);
}

#[test]
fn ledger_rejects_corrupt_or_changed_intent() {
    let root = tempfile::tempdir().unwrap();
    let db = resources::ledger::Ledger::new(root.path()).unwrap();
    let held = rusqlite::Connection::open(&db.path).unwrap();
    held.execute_batch("insert into transitions values ('op','other','reserved','{',0)").unwrap();
    assert!(db.begin_retirement("op", "f", &[], 0, 0.0, 64).unwrap_err().is(Kind::Control));

    held.execute("insert into transitions values ('numeric','f','reserved',?1,0)", [r#"{"intent":9007199254740992}"#]).unwrap();
    assert!(db.begin_retirement("numeric", "f", &[], 0, 0.0, 64).unwrap_err().is(Kind::Control));
    assert!(!resources::edge::same(&json!(1i64 << 53), &json!((1i64 << 53) + 1)));
    db.begin_retirement("op2", "f", &[(1i64 << 53).to_string()], 0, 0.0, 64).unwrap();
    assert!(db.begin_retirement("op2", "f", &[((1i64 << 53) + 1).to_string()], 0, 0.0, 64).unwrap_err().is(Kind::Control));
}

#[test]
fn cache_fraction_is_read_only_for_matching_ranked_agents() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path();
    let registry = json!({"url":"u","ranks":1,"cache":{"settings":{"contextFraction":null}}});
    let members = json!({"f":{"work":work,"rank_tokens":null}});
    let evaluate = || resources::admission::cache_state(&registry, members.as_object().unwrap());
    assert_eq!(evaluate().unwrap()["cache"]["charged"], json!([0]));
    fs::create_dir_all(work.join("runtime")).unwrap();
    for (url, fails) in [("other", false), ("u", true)] {
        let applied = json!({"model":{"kind":"sglang","url":url},"instances":[{"id":"a","rank":0}]});
        fs::write(work.join("runtime/affordance.json"), applied.to_string()).unwrap();
        assert_eq!(evaluate().is_err(), fails);
    }
}

#[test]
fn composite_residency_orders_decimal_node_keys() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    for (dir, text) in [(&first, "anon N2=1048576 N1=1048576"), (&second, "anon N10=1048576 N0=1048576")] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("memory.numa_stat"), text).unwrap();
    }
    let totals = resources::observe::composite_residency([first.as_path(), second.as_path()]).unwrap();
    assert_eq!(totals.object().keys().cloned().collect::<Vec<_>>(), ["0","1","10","2"]);
}

#[test]
fn cap_assignment_preserves_order_and_extreme_budget_refusals() {
    let demands = || ["z", "a"].map(|uid| Ok((uid.into(), 2, 2)));
    let result = resources::admission::allocate(3, demands()).unwrap();
    assert_eq!(result.iter().map(|(uid, _)| uid.as_str()).collect::<Vec<_>>(), ["z", "a"]);
    assert_eq!(resources::admission::allocate(i64::MIN, demands()).unwrap_err().kind, resources::Kind::Control);
    let assignments = [("z".into(), 4), ("missing".into(), 1)];
    let members = json!({"z":{"static":"bad"}});
    let err = resources::admission::write_caps(members.as_object().unwrap(), &assignments, None).unwrap_err();
    assert!(!err.message.contains("unknown fleet"));
}

#[test]
fn retirement_retries_keep_the_original_evidence() {
    let root = tempfile::tempdir().unwrap();
    let ledger = resources::ledger::Ledger::new(root.path()).unwrap();
    let groups = ["group/β".into(), "group/\"x\"".into()];
    ledger.begin_retirement("op", "fleet", &groups, 1024, 1.5, 64).unwrap();
    ledger.begin_retirement("op", "fleet", &groups, 0, 0.0, 64).unwrap();
    let db = rusqlite::Connection::open(&ledger.path).unwrap();
    let data: String = db.query_row("SELECT data FROM transitions WHERE id='op'", [], |row| row.get(0)).unwrap();
    assert_eq!(data, r#"{"intent":{"retire":["group/β","group/\"x\""]},"pool_before_mib":1.5,"pool_bound_mib":64,"proof":"empty; stranded residue within the pool bound, clean cache and kernel metadata transferred","residue_bytes":1024}"#);
}

#[test]
fn group_reclaim_stops_at_an_occupied_group() {
    let root = tempfile::tempdir().unwrap();
    let groups = ["empty", "idle", "occupied", "later"].map(|name| root.path().join(name));
    for (group, current) in groups.iter().zip([2048, 0, 1024, 4096]) {
        std::fs::create_dir(group).unwrap();
        std::fs::write(group.join("memory.current"), current.to_string()).unwrap();
        std::fs::write(group.join("cgroup.procs"), "").unwrap();
    }
    std::fs::write(groups[2].join("cgroup.procs"), "17\n").unwrap();
    assert!(resources::reclaim_worker::reclaim(&groups).is_err());
    assert_eq!(std::fs::read_to_string(groups[0].join("memory.reclaim")).unwrap(), "2048");
    assert!(groups[1..].iter().all(|group| !group.join("memory.reclaim").exists()));
}

#[test]
fn extreme_cpu_exponents_cannot_wrap_into_the_admissible_range() {
    assert!(resources::model::cpu_units("1e9223372036854775807").is_err());
    assert_eq!(resources::model::cpu_units("1e-9223372036854775808").unwrap(), 1);
}

#[test]
fn retiring_a_numeric_stored_id_drops_its_grant_before_meter_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let manager = resources::manager::Manager::new(host::config(root), host::node(root)).unwrap();
    let work = root.join("projects/f");
    fs::create_dir_all(&work).unwrap();
    let record = json!({"resourceContract":1, "work":work, "vms":[{"id":7, "cgroup":root.join("gone")}]});
    manager.replace(&serde_json::Map::from_iter([("f".into(), record)])).unwrap();
    manager.ledger.put_grant("f", "7", 64, "granted", None, None).unwrap();
    let error = manager.retire("f", None).unwrap_err();
    assert!(error.is(Kind::Invalid), "{error}");
    assert!(manager.ledger.grants().unwrap().is_empty());
}

#[test]
fn pending_status_uses_the_stored_owner_and_preserves_extension_value_types() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = resources::ledger::Ledger::new(temp.path()).unwrap();
    ledger.begin_retirement("op", "f", &[], 0, 0.0, 64).unwrap();
    let db = rusqlite::Connection::open(&ledger.path).unwrap();
    db.execute("UPDATE transitions SET data=?1", [r#"{"uid":"g","id":42,"phase":null}"#]).unwrap();
    assert!(ledger.pending(Some("f")).unwrap().is_empty());
    assert_eq!(ledger.pending(Some("g")).unwrap(), [json!({"id":42,"phase":null})]);
}
