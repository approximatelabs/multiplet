#[path = "support/host.rs"]
mod host;
use host::{node, put, read, MIB};
use resources::host::Host;
use resources::{
    enforce,
    ledger::Ledger,
    manager::Manager,
    model, observe,
    Kind,
};
use serde_json::{json, Map, Value};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn vector(name: &str) -> Value {
    serde_json::from_str::<Value>(r#"{"test_empty_node_funds_harness_pool_bookkeeping":[64],"test_reclaim_gives_up_at_its_deadline":[false,true],"test_a_refused_write_is_not_reported_as_done":[false,true],"test_a_released_group_goes_and_its_slot_stays_for_the_next_fleet":[false,true,false,true,["0","\n"],"7449083904",true,true,"@ROOT@/cgroup/multiplet.slice/multiplet-host.service/harness/slot-0/c"],"test_idle_slots_are_the_pools_and_their_percpu_is_funded":[false,24.0,true],"test_capacity_health_reads_the_slice_budget":["available",{"state":"degraded","reason":"workload and service RAM exceed the multiplet budget"}],"test_allocations_recorded_in_the_old_tree_are_refused_not_moved":[[]],"test_open_transitions_are_found_by_index":[[],["op-3"],"transitions_open"],"test_pool_overhead_is_charged_once_in_controller_and_host_admission":[{"cpu":4,"memoryMiB":65472,"vms":100},65472,576],"test_a_writer_holding_longer_than_the_old_two_second_timeout_does_not_fail_others":[1,"",30]}"#).unwrap()[name].clone()
}

fn manager(root: &Path, host: Host) -> Manager {
    Manager::new(json!({"hostRoot":root.join("host"), "capacity":{"cpu":4,"memoryMiB":65536,"vms":100},
        "hostReserveMiB":8192, "vmOverheadMiB":64,"resourceContract":{"version":1,"workerCpus":[0,1,2,3],
        "harnessCpus":[4],"controlCpus":[5],"domainSize":4}}), host).unwrap()
}

#[test]
fn test_reclaim_gives_up_at_its_deadline() {
    let d = tempfile::tempdir().unwrap();
    let fifo = d.path().join("memory.reclaim");
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let start = Instant::now();
    let done = enforce::reclaim(d.path(), 4096, 0.3).unwrap();
    assert_eq!(
        json!([done, start.elapsed() < Duration::from_secs(3)]),
        vector("test_reclaim_gives_up_at_its_deadline")
    );
}

#[test]
fn test_a_refused_write_is_not_reported_as_done() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("memory.reclaim");
    std::os::unix::fs::symlink("/dev/full", &path).unwrap();
    let refused = enforce::reclaim(d.path(), 4096, 5.).unwrap();
    fs::remove_file(&path).unwrap();
    put(&path, "");
    let done = enforce::reclaim(d.path(), 4096, 5.).unwrap();
    assert_eq!(read(&path), "4096");
    assert_eq!(
        json!([refused, done]),
        vector("test_a_refused_write_is_not_reported_as_done")
    );
}

#[test]
fn test_a_cap_below_usage_reclaims_the_excess_first() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().to_owned();
    put(&root.join("memory.current"), (900 * MIB).to_string());
    put(&root.join("memory.reclaim"), "");
    put(&root.join("memory.max"), "max");
    // The kernel is asked for the excess (900 - 512 MiB); here nothing comes back, so the
    // cap is not written over a group still holding more than it.
    let held = enforce::safe_memory_cap(d.path(), 512).unwrap_err();
    assert_eq!(held.kind, Kind::ReclaimNeeded);
    assert_eq!(read(&root.join("memory.reclaim")), (388 * MIB).to_string());
    assert_eq!(read(&root.join("memory.max")), "max");
}

#[test]
fn test_empty_node_funds_harness_pool_bookkeeping() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let nodes = [json!({"id":0,"cpus":[0,1,2,3,4,5,6,7]})];
    let profile = model::derived_contract(vec![(0, (0..8).collect())], 0, &[]).unwrap();
    let (vm, harness) = (root.join("vm"), root.join("harness"));
    let host = Host { cg: vm.clone(), harness_cg: harness.clone(), ..node(root) };
    for path in [&vm, &harness] {
        fs::create_dir(path).unwrap();
        put(&path.join("memory.current"), "0");
        put(&path.join("cgroup.procs"), "");
    }
    let m = Manager::new(json!({"hostRoot":root.join("host"),"capacity":{"memoryMiB":4096},"resourceContract":{"version":1,"workerCpus":profile.worker_cpus,
        "harnessCpus":profile.harness_cpus,"controlCpus":profile.control_cpus}}), host).unwrap();
    m.apply_roots(&vm, &harness, &nodes).unwrap();
    let overhead = m.profile.pool_overhead_mib;
    assert_eq!(
        json!([overhead]),
        vector("test_empty_node_funds_harness_pool_bookkeeping")
    );
    assert_eq!(
        read(&vm.join("memory.max")),
        ((4096 - overhead) * MIB).to_string()
    );
    assert_eq!(
        read(&harness.join("memory.max")),
        (overhead * MIB).to_string()
    );
    // A failed root transfer publishes demand. A later successful apply clears it.
    put(&vm.join("memory.current"), (4096 * MIB).to_string());
    assert_eq!(
        m.apply_roots(&vm, &harness, &nodes).unwrap_err().kind,
        Kind::ReclaimNeeded
    );
    assert!(m.ledger.demanded(Some("grants"), &[]).unwrap() as f64 > 0.);
    put(&vm.join("memory.current"), "0");
    m.apply_roots(&vm, &harness, &nodes).unwrap();
    assert_eq!(m.ledger.demanded(Some("grants"), &[]).unwrap() as f64, 0.);
}

#[test]
fn test_open_transitions_are_found_by_index() {
    let d = tempfile::tempdir().unwrap();
    let book = Ledger::new(d.path()).unwrap();
    for (id, uid, intent) in [("op-1", "uid", "x"), ("op-2", "uid", "y")] {
        book.begin_retirement(id, uid, &[intent.into()], 0, 0.0, 64).unwrap();
    }
    book.complete("uid", Some("op-2")).unwrap();
    let first = book.pending(None).unwrap();
    book.begin_retirement("op-3", "uid2", &["z".into()], 0, 0.0, 64)
        .unwrap();
    let later: Vec<_> = book
        .pending(None)
        .unwrap()
        .iter()
        .map(|r| r["id"].clone())
        .collect();
    let db = rusqlite::Connection::open(&book.path).unwrap();
    let plan: String = db.query_row("EXPLAIN QUERY PLAN SELECT id,uid,phase,data FROM transitions WHERE phase NOT IN ('applied','superseded')",[],|r|r.get(3)).unwrap();
    let v = vector("test_open_transitions_are_found_by_index");
    assert_eq!(json!(first), v[0]);
    assert_eq!(json!(later), v[1]);
    assert!(plan.contains(v[2].as_str().unwrap()));
}

#[test]
fn test_capacity_health_reads_the_slice_budget() {
    let d = tempfile::tempdir().unwrap();
    let slice = d.path().join("multiplet.slice");
    let pool = slice.join("multiplet-host.service/vm-pool");
    fs::create_dir_all(pool.parent().unwrap()).unwrap();
    let m = manager(d.path(), node(d.path()));
    put(
        &slice.join("memory.max"),
        ((65536 + 8192) * MIB).to_string(),
    );
    let initial = m.capacity_health(&pool).unwrap();
    put(
        &slice.join("memory.max"),
        ((65536 + 4095) * MIB).to_string(),
    );
    assert_eq!(
        json!([initial["state"], m.capacity_health(&pool).unwrap()]),
        vector("test_capacity_health_reads_the_slice_budget")
    );
}

#[test]
fn test_a_released_group_goes_and_its_slot_stays_for_the_next_fleet() {
    let d = tempfile::tempdir().unwrap();
    let root = d
        .path()
        .join("cgroup/multiplet.slice/multiplet-host.service/harness");
    fs::create_dir_all(&root).unwrap();
    let (a, slot) = enforce::harness_place(&root, "a").unwrap();
    put(&slot.join("memory.reclaim"), "");
    for (key, value) in [
        ("memory.min", (512 * MIB).to_string()),
        ("cpuset.cpus", "4-9".into()),
        ("memory.current", (7i64 << 30).to_string()),
        (
            "memory.stat",
            format!("anon {}\nfile {}\n", 64 * MIB, (7i64 << 30) - 64 * MIB),
        ),
    ] {
        put(&slot.join(key), value);
    }
    let release = || enforce::release_harness(&root, "a").unwrap();
    put(&a.join("cgroup.procs"), "4242");
    let busy = release();
    fs::remove_file(a.join("cgroup.procs")).unwrap();
    let empty = release();
    let v = json!([
        busy,
        empty,
        a.exists(),
        slot.is_dir(),
        [
            read(&slot.join("memory.min")),
            read(&slot.join("cpuset.cpus"))
        ],
        // What the kernel was asked to reclaim from the slot.
        read(&slot.join("memory.reclaim")),
    ]);
    put(&slot.join("memory.reclaim"), "");
    let after = release();
    let new = enforce::harness_place(&root, "c").unwrap().0;
    let mut expected = vector("test_a_released_group_goes_and_its_slot_stays_for_the_next_fleet");
    assert_eq!(
        &v.as_array().unwrap()[..],
        &expected.as_array().unwrap()[..6]
    );
    assert_eq!(
        json!([
            after,
            read(&slot.join("memory.reclaim")).is_empty(), // nothing more asked
            new.to_string_lossy()
                .replace(d.path().to_str().unwrap(), "@ROOT@")
        ]),
        Value::Array(expected.as_array_mut().unwrap().split_off(6))
    );
}

#[test]
fn test_idle_slots_are_the_pools_and_their_percpu_is_funded() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let elsewhere = tempfile::tempdir().unwrap();
    let host = node(elsewhere.path());
    let (a, slot) = enforce::harness_place(root, "a").unwrap();
    for group in [
        &a,
        &slot,
        &root.join("idle-1"),
        &root.join("idle-2"),
        &root.join("idle-3"),
    ] {
        fs::create_dir_all(group).unwrap();
        put(&group.join("cgroup.procs"), "");
        put(&group.join("cgroup.events"), "populated 0\n");
        put(&group.join("memory.current"), MIB.to_string());
    }
    put(&root.join("cgroup.procs"), "");
    put(
        &root.join("memory.stat"),
        format!("anon 0\npercpu {}\n", 4 * 8 * MIB),
    );
    let records = json!({"a":{"harnessMemoryMiB":512,"vms":[]}});
    let orphan = observe::unowned_groups(records.as_object().unwrap(), &host.cg(), root).unwrap();
    let idle = observe::idle_slots_mib(root).unwrap();
    put(&a.join("cgroup.events"), "populated 1\n");
    assert_eq!(
        json!([
            orphan,
            idle,
            observe::unowned_groups(&Map::new(), &host.cg(), root).unwrap()
        ]),
        vector("test_idle_slots_are_the_pools_and_their_percpu_is_funded")
    );
}

#[test]
fn test_a_writer_holding_longer_than_the_old_two_second_timeout_does_not_fail_others() {
    use std::{process::Command, thread};
    const NAME: &str =
        "test_a_writer_holding_longer_than_the_old_two_second_timeout_does_not_fail_others";
    if std::env::var_os("RESOURCES_CONTENTION_CHILD").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env("RESOURCES_CONTENTION_CHILD", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        let line = stderr
            .lines()
            .find(|line| line.starts_with("resources.sqlite: MainThread (pid "))
            .unwrap();
        let (pid, duration) = line
            .trim_start_matches("resources.sqlite: MainThread (pid ")
            .split_once(") took ")
            .unwrap();
        assert!(pid.parse::<u32>().is_ok());
        // It waited out the other writer (more than the old two seconds), and said so.
        let took: f64 = duration.split('s').next().unwrap().parse().unwrap();
        assert!(took >= 2.0, "{line}");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let book = Ledger::new(d.path()).unwrap();
    let writer = rusqlite::Connection::open(&book.path).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO demands VALUES('other',1,0)")
        .unwrap();
    let path = book.path.clone();
    let join = thread::Builder::new()
        .name("MainThread".into())
        .spawn(move || {
            book.put_grant("uid", "vm-1", 256, "granted", None, None)
                .unwrap()
        })
        .unwrap();
    thread::sleep(Duration::from_millis(100)); // the production writer is waiting
    // SQLite itself expires the old deadline while the production writer contends.
    let probe = rusqlite::Connection::open(path).unwrap();
    probe.busy_timeout(Duration::from_millis(2100)).unwrap();
    let failed = probe.execute_batch("BEGIN IMMEDIATE").unwrap_err();
    assert_eq!(
        failed.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    writer.execute_batch("COMMIT").unwrap();
    assert_eq!(json!(join.join().unwrap()),vector(NAME)[0]);
    assert_eq!(json!(multiplet_config::get().resources.ledger_busy_timeout_s),vector(NAME)[2]);
    assert!(multiplet_config::get().resources.ledger_busy_timeout_s >= 30);
}
