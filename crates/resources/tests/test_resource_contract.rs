//! Resource contract guarantee invariants and failure modes. Tests requiring
//! modules outside this crate (driver, controller, node API, harness) are ignored
//! with the reason noted.

#[path = "support/host.rs"]
mod host;

use host::{assert_raises, config, mkdirs, node, put, read, MIB};
use resources::host::Host;
use resources::ledger::{Ledger, GRANT_DEMAND};
use resources::manager::{Manager, VmView};
use resources::model::{cpu_total, cpu_units, cpu_weight, vm_limit, Profile};
use resources::policy::decide;
use resources::{enforce, observe, placement, system, writes, Error, Kind};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

fn records(value: Value) -> Map<String, Value> { value.as_object().cloned().unwrap() }
/// A group holding ``(node, MiB)`` of anonymous memory per NUMA node.
fn numa(group: &Path, held: &[(i64, f64)]) {
    mkdirs(group);
    let anon: Vec<String> = held.iter().map(|(node, mib)| format!("N{node}={}", (mib * MIB as f64) as i64)).collect();
    put(&group.join("memory.numa_stat"), format!("anon {}\nfile N0=0\n", anon.join(" ")));
}
/// Groups as the kernel makes them: each shows what it holds (nothing).
fn groups<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) {
    for path in paths {
        mkdirs(path.as_ref());
        put(&path.as_ref().join("memory.current"), "0");
    }
}
fn identity() -> Value { system::identity_value(std::process::id() as i64) }

// ---- CPU and profile ----------------------------------------------------------------

#[test]
fn test_finer_minimums_are_backed_upward_without_equal_weights() {
    assert_eq!((cpu_units("0.015").unwrap(), cpu_units("0.025").unwrap()), (2.into(), 3.into()));
    assert_eq!((cpu_weight(&json!(0.015)).unwrap(), cpu_weight(&json!(0.025)).unwrap()), (2, 3));
    assert_eq!(cpu_weight(&json!(0.025)).unwrap() as f64 / 100.0, 0.03);
    assert!(vm_limit(cpu_weight(&json!(0.015)).unwrap(), 0.015).unwrap_err().is(Kind::Control));
    assert!(cpu_weight(&json!(101)).unwrap_err().is(Kind::Control));
}

#[test]
fn test_rounding_is_conservative_for_many_supported_inputs() {
    for value in [0.0101, 0.015, 0.025, 0.249999, 0.5, 1.0, 16.0, 99.999] {
        let reserved = cpu_weight(&json!(value)).unwrap() as f64 / 100.0;
        assert!(reserved + 1e-12 >= value);
        assert!(reserved - value < 0.01000001);
    }
    assert!(cpu_weight(&json!(true)).unwrap_err().is(Kind::Control));
    // Non-finite values have no JSON number representation; verify string forms are rejected.
    for invalid in [json!("nan"), json!("inf"), json!(0), json!(-1)] {
        assert!(cpu_weight(&invalid).unwrap_err().is(Kind::Control), "{invalid}");
    }
}

#[test]
fn test_disjoint_and_effective_cpu_capacity_are_required() {
    let mut c = config(Path::new("/unused"));
    c["resourceContract"]["controlCpus"] = json!([0]);
    assert!(Profile::from_config(&c).unwrap_err().is(Kind::Control));
    let c = config(Path::new("/unused"));
    let pools = Profile::from_config(&c).unwrap().pools(&[json!({"id": 0, "cpus": [0, 1, 2, 3]})]);
    assert!(pools.unwrap_err().is(Kind::Control));
}

#[test]
fn test_pool_overhead_is_charged_once_in_controller_and_host_admission() {
    let c = config(Path::new("/unused/host"));
    let capacity = placement::admission_capacity(&c["capacity"], &c).unwrap();
    assert_eq!(capacity, json!({"cpu": 4, "memoryMiB": 65472, "vms": 100}));
    let fleet = json!({"vms": [{"id": "v", "vcpu": 1, "memoryMiB": 512}], "agents": []});
    assert_eq!(placement::demand(&fleet, &c).unwrap()["memoryMiB"], json!(576)); // guest + VMM overhead; page cache is a ceiling, not charged
}

#[test]
fn test_many_small_reservations_do_not_accumulate_an_extra_weight() {
    let total = cpu_total((0..100).map(|_| cpu_units("0.01"))).unwrap();
    assert_eq!(total, 100);
    assert_eq!(cpu_weight(&json!(total as f64 / 100.0)).unwrap(), 100);
    let vms: Vec<_> = (0..100).map(|i| json!({"id":i.to_string(),"cpu":0.01,"vcpu":1,"memoryMiB":1})).collect();
    let result = decide(&vms, 0.0, &[json!({"id":0,"cpu":1,"memoryMiB":100,"vms":100})]).unwrap();
    assert!(result.fits);
    assert_eq!(result.headroom["0"]["cpu"], 0);
}

// ---- Ledger -------------------------------------------------------------------------

#[test]
fn test_reclaim_deadline_does_not_release_a_grant() {
    let d = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(d.path()).unwrap();
    ledger.put_grant("a", "vm", 1024, "revoking", Some(512), None).unwrap();
    rusqlite::Connection::open(&ledger.path).unwrap().execute("UPDATE grants SET data=json_set(data, '$.deadline', 0)", []).unwrap();
    assert_eq!(ledger.grants().unwrap()[0]["amount"], 1024);
    assert_eq!(ledger.grants().unwrap()[0]["target"], 512);
    assert_eq!(Ledger::new(d.path()).unwrap().grants().unwrap()[0]["state"], "revoking");
}

#[test]
fn test_operation_identity_cannot_change_its_intent() {
    let d = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(d.path()).unwrap();
    ledger.begin_retirement("op", "a", &["a".into()], 0, 0.0, 64).unwrap();
    ledger.begin_retirement("op", "a", &["a".into()], 0, 0.0, 64).unwrap();
    assert_eq!(ledger.pending(None).unwrap()[0]["phase"], "reserved");
    assert!(ledger.begin_retirement("op", "a", &["b".into()], 0, 0.0, 64).unwrap_err().is(Kind::Control));
}

#[test]
fn test_verified_retry_supersedes_older_partial_intents() {
    let d = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(d.path()).unwrap();
    for op in ["old", "new"] { ledger.begin_retirement(op, "a", &["a".into()], 0, 0.0, 64).unwrap(); }
    ledger.begin_retirement("other", "b", &["a".into()], 0, 0.0, 64).unwrap();
    ledger.complete("a", Some("new")).unwrap();
    let ids: Vec<Value> = ledger.pending(None).unwrap().iter().map(|p| p["id"].clone()).collect();
    assert_eq!(ids, vec![json!("other")]);
}

// ---- Enforcement --------------------------------------------------------------------

#[test]
fn test_orphaned_process_or_cache_cannot_be_adopted_as_free_capacity() {
    let d = tempfile::tempdir().unwrap();
    let (vm, harness) = (d.path().join("vms"), d.path().join("harness"));
    mkdirs(&vm);
    put(&vm.join("cgroup.procs"), "");
    let orphan = vm.join("orphan");
    mkdirs(&orphan);
    put(&orphan.join("memory.current"), MIB.to_string());
    put(&orphan.join("cgroup.events"), "populated 0\n");
    assert!(observe::unowned_groups(&Map::new(), &vm, &harness).unwrap());
    put(&orphan.join("memory.current"), "0");
    assert!(!observe::unowned_groups(&Map::new(), &vm, &harness).unwrap());
    put(&orphan.join("cgroup.events"), "populated 1\n");
    assert!(observe::unowned_groups(&Map::new(), &vm, &harness).unwrap());
}

#[test]
fn test_a_new_empty_group_is_limited_in_process() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let limit = root.join("memory.max");
    put(&limit, "max");
    put(&root.join("memory.current"), "4096");
    put(&root.join("cgroup.events"), "populated 0\nfrozen 0\n");
    let writers = root.join("writers");
    let folder = writers.join(system::sha256_hex(limit.to_str().unwrap()));
    writes::bounded_write(&limit, "8192", Some(&writers), multiplet_config::get().resources.limit_write_timeout_s).unwrap();
    assert_eq!(read(&limit), "8192");
    assert!(!folder.join("process.json").exists()); // written here, no writer started
    // A running group, or one above its new limit, still gets a fenced writer.
    for (events, current, value) in [("populated 1\n", "4096", "4096"), ("populated 0\n", "16384", "2048")] {
        put(&root.join("cgroup.events"), events);
        put(&root.join("memory.current"), current);
        let _ = std::fs::remove_file(folder.join("process.json"));
        writes::bounded_write(&limit, value, Some(&writers), 5.0).unwrap();
        assert_eq!(read(&limit), value);
        assert!(folder.join("process.json").exists()); // the writer it started
    }
}

/// A process forked anywhere in this one while a fence was open shares that fence's flock
/// until it execs. The next write waits that moment out instead of failing (this test
/// failed under a parallel run when another test spawned a process at the wrong time).
#[test]
fn test_a_fence_held_for_a_moment_by_a_fork_is_waited_for() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let limit = root.join("memory.max");
    put(&limit, "max");
    put(&root.join("memory.current"), "4096");
    put(&root.join("cgroup.events"), "populated 0\n");
    let writers = root.join("writers");
    std::fs::create_dir(&writers).unwrap();
    std::fs::set_permissions(&writers, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let folder = writers.join(system::sha256_hex(limit.to_str().unwrap()));
    std::fs::create_dir(&folder).unwrap();
    // The inherited copy: another open file description holding the flock.
    let held = multiplet_kernel::fs::locked(&folder.join("launch.lock")).unwrap();
    let release = std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_millis(30)); drop(held); });
    writes::bounded_write(&limit, "8192", Some(&writers), multiplet_config::get().resources.limit_write_timeout_s).unwrap();
    release.join().unwrap();
    assert_eq!(read(&limit), "8192");
}

#[test]
fn test_donor_memory_is_verified_before_the_recipient_cap_is_raised() {
    let d = tempfile::tempdir().unwrap();
    let (vm, harness) = (d.path().join("vms"), d.path().join("harness"));
    for (group, cap, used) in [(&vm, 128, 120), (&harness, 16, 8)] {
        mkdirs(group);
        put(&group.join("memory.max"), (cap * MIB).to_string());
        put(&group.join("memory.current"), (used * MIB).to_string());
    }
    let held = enforce::root_budgets(&vm, &harness, 144, 32);
    assert_eq!(held.unwrap_err().kind, Kind::ReclaimNeeded);
    assert_eq!(read(&harness.join("memory.max")).parse::<i64>().unwrap(), 16 * MIB);
    put(&vm.join("memory.current"), (100 * MIB).to_string());
    enforce::root_budgets(&vm, &harness, 144, 32).unwrap();
    assert_eq!(read(&vm.join("memory.max")).parse::<i64>().unwrap(), (144 - 32) * MIB);
    assert_eq!(read(&harness.join("memory.max")).parse::<i64>().unwrap(), 32 * MIB);
}

#[test]
fn test_unequal_fleet_weights_and_leaf_memory_grants_compose() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let profile = Profile::from_config(&config(root)).unwrap();
    let machine = |uid: &str, i: &str, q: f64| json!({
        "id": i, "resourceContract": 1, "cpuDomain": "0-0", "cpuQuota": q, "vcpu": 2, "cpuLimit": 2, "cpus": [0, 1, 2, 3],
        "memoryNodes": [0], "memoryMiB": 128, "hostMemoryMiB": 192, "vmmOverheadMiB": 64, "pageCacheMiB": 64,
        "cgroup": root.join("vms/domain-0-0").join(uid).join(i).to_string_lossy()});
    let a: Vec<Value> = (0..6).map(|i| machine("a", &i.to_string(), 0.5)).collect();
    let b = vec![machine("b", "one", 1.0)];
    let all = records(json!({"a": {"vms": a}, "b": {"vms": b}}));
    let host = node(root);
    let domain = root.join("vms/domain-0-0");
    groups([domain.clone(), domain.join("a"), domain.join("b"), root.join("harness")]);
    groups(a.iter().chain(&b).map(|m| PathBuf::from(m["cgroup"].as_str().unwrap())));
    enforce::hierarchy(&host, &root.join("vms"), &root.join("harness"), &all, &profile, None).unwrap();
    assert_eq!(read(&root.join("vms/domain-0-0/a/cpu.weight")), "300");
    assert_eq!(read(&root.join("vms/domain-0-0/b/cpu.weight")), "100");
    for m in a.iter().chain(&b) {
        let group = PathBuf::from(m["cgroup"].as_str().unwrap());
        enforce::guest(&group, m, false).unwrap();
        assert_eq!(read(&group.join("memory.max")).parse::<i64>().unwrap(), 256 * MIB);
    }
}

#[test]
fn test_a_booting_vm_gets_its_full_vcpus_until_ready() {
    // Booting VMs temporarily lift both cpu.weight and cpu.max to full vCPU capacity so
    // early kernel init and systemd generators do not stall under a low cpuQuota/cpuLimit.
    for (vcpu, limit, boot_max, ready_max) in [(2, json!(2), "200000", "200000"), (1, json!(0.25), "100000", "25000")] {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let group = root.join("vms/domain-0-0/u/a");
        let vm = json!({"id": "a", "resourceContract": 1, "cpuQuota": 0.1, "vcpu": vcpu, "cpuLimit": limit, "cpus": [0, 1],
                        "memoryNodes": [0], "memoryMiB": 256, "hostMemoryMiB": 2048, "cgroup": group.to_string_lossy()});
        groups([&group]);
        put(&group.join("cpuset.cpus.effective"), "0-1"); // the kernel's view of the VM's CPUs
        enforce::guest(&group, &vm, true).unwrap();
        assert_eq!((read(&group.join("cpu.max")), read(&group.join("cpu.weight"))), (format!("{boot_max} 100000"), (vcpu * 100).to_string()));
        assert_raises(enforce::verify_guest(&vm), Kind::Control, "cpu");
        // vms.settle_cpu("u", vm): enforce.cpu on the VM's group with the default writer.
        enforce::cpu(&group, &vm, false).unwrap();
        assert_eq!((read(&group.join("cpu.max")), read(&group.join("cpu.weight"))), (format!("{ready_max} 100000"), "10".to_string()));
        enforce::verify_guest(&vm).unwrap();
    }
}

#[test]
fn test_resident_harness_is_counted_with_the_same_owner() {
    let d = tempfile::tempdir().unwrap();
    let (vms, harness) = (d.path().join("vms"), d.path().join("harness"));
    for group in [&vms, &harness] { numa(group, &[(0, 16384.0)]); }
    let combined = observe::composite_residency([vms.as_path(), harness.as_path()]).unwrap().object();
    assert_eq!(serde_json::to_string(&combined).unwrap(), r#"{"0":32768}"#);
}

/// Residency is bytes / MiB, so a running group's is almost never whole MiB. Summing it
/// must accept fractional values rather than demanding integers.
#[test]
fn test_fractional_residency_is_summed_not_refused() {
    let d = tempfile::tempdir().unwrap();
    let (vms, harness) = (d.path().join("vms"), d.path().join("harness"));
    numa(&vms, &[(0, 12.25)]);
    numa(&harness, &[(0, 0.5), (1, 3.125)]);
    let combined = observe::composite_residency([vms.as_path(), harness.as_path()]).unwrap().object();
    assert_eq!(Value::Object(combined), json!({"0": 12.75, "1": 3.125}));

    // A real numa_stat: 1.5 MiB anon on node 0.
    let tmp = tempfile::tempdir().unwrap();
    put(&tmp.path().join("memory.numa_stat"), format!("anon N0={}\nfile N0=4096\n", 3 * MIB / 2));
    assert_eq!(Value::Object(placement::resident_by_node(tmp.path()).unwrap().object()), json!({"0": 1.5}));

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // The fleet's harness slot, then the VM's group.
    mkdirs(&root.join("harness/slot-0/other"));
    numa(&root.join("harness/slot-0"), &[(0, 40.75)]);
    numa(&root.join("cg/a"), &[(0, 1023.5)]);
    let manager = Manager::new(config(&root.join("host")), node(root)).unwrap();
    let mut records = Map::new();
    records.insert("other".into(), json!({"resourceContract": 1, "harnessMemoryMiB": 448,
        "vms": [{"id": "a", "memoryMiB": 1024, "cgroup": root.join("cg/a").to_string_lossy()}],
        "resources": {"cpu": 1, "memoryMiB": 1536, "vms": 1}}));
    manager.measure(&mut records, &root.join("cg"), &root.join("harness")).unwrap();
    assert_eq!(records["other"]["residentByNode"], json!({"0": 1064.25}));
}

/// An allocation record that passes through serde's buffered content (a `#[serde(flatten)]`
/// rest, an untagged enum) must keep its numbers numbers. With serde_json's
/// `arbitrary_precision` (switched on for every crate in the single workspace)
/// they came back as `{"$serde_json::private::Number": "448"}` objects, and every integer
/// read of the record failed with "expected an integer".
#[test]
fn test_allocation_numbers_survive_flattened_and_untagged_records() {
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Record {
        #[serde(rename = "resourceContract")]
        contract: i64,
        #[serde(flatten)]
        rest: Map<String, Value>,
    }
    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(untagged)]
    enum Either {
        Record(Record),
        Other(Value),
    }
    let text = r#"{"resourceContract": 1, "harnessMemoryMiB": 448, "resources": {"cpu": 1, "memoryMiB": 1536.0, "vms": 1},
                   "vms": [{"id": "a", "memoryMiB": 1024, "vmmOverheadMiB": 64}], "residentByNode": {"0": 1064.25}}"#;
    let record: Record = serde_json::from_str(text).unwrap();
    let Either::Record(untagged) = serde_json::from_str::<Either>(text).unwrap() else { panic!("not a record") };
    for record in [record, untagged] {
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(record.contract, 1);
        assert_eq!(resources::edge::whole(&value["harnessMemoryMiB"]).unwrap(), 448);
        assert_eq!(resources::edge::whole(&value["resources"]["memoryMiB"]).unwrap(), 1536);
        assert_eq!(resources::edge::whole(&value["vms"][0]["vmmOverheadMiB"]).unwrap(), 64);
        assert_eq!(resources::manager::backing_mib(&value).unwrap(), 1536);
        assert_eq!(value["residentByNode"]["0"], json!(1064.25));
    }
}

// ---- Grants -------------------------------------------------------------------------

struct Grant {
    _tmp: tempfile::TempDir,
    work: PathBuf,
    cg: PathBuf,
    vm: Value,
    manager: Manager,
    view: VmView,
}

fn grant_vm(cg: &Path) -> Value {
    json!({"id": "v", "resourceContract": 1, "cpuQuota": 0.5, "vcpu": 1, "cpuLimit": 1, "memoryMiB": 512, "memoryLimitMiB": 2048,
           "memoryGrantMiB": 1024, "hostMemoryMiB": 1088, "vmmOverheadMiB": 64, "pageCacheMiB": 64,
           "cgroup": cg.to_string_lossy(), "cpus": [0, 1, 2, 3], "memoryNodes": [0]})
}

impl Grant {
    fn new() -> Grant {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let work = root.join("projects/work");
        mkdirs(&work.join("runtime"));
        let cg = root.join("pool/domain-0-0/f/v");
        groups([root.join("pool/domain-0-0"), root.join("pool/domain-0-0/f")]);
        mkdirs(&cg);
        put(&cg.join("memory.current"), (512 * MIB).to_string());
        mkdirs(&work.join("vms/v"));
        resources::vms::record::update(&work, "v", |held| Ok(held.process = serde_json::from_value(identity()).unwrap())).unwrap();
        authorize(&work, &["v"]);
        let manager = Manager::new(config(&root.join("host")), pools(&root)).unwrap();
        let vm = grant_vm(&cg);
        manager.replace(&records(json!({"f": {"resourceContract": 1, "work": work.to_string_lossy(), "vms": [vm],
                                               "resources": {"cpu": 0.5, "memoryMiB": 640, "vms": 1}}}))).unwrap();
        let mut view = VmView::new("f", "v", 512, 2048, &work);
        view.process_identity = Some(identity());
        view.balloon_actual_mib = Some(1024.into());
        Grant { _tmp: tmp, work, cg, vm, manager, view }
    }
    fn grant(&self) -> Value { self.manager.allocations().unwrap()["f"]["vms"][0]["memoryGrantMiB"].clone() }
    fn burst(&self, view: &VmView, target: i64) -> resources::Result<()> { self.manager.burst(view, target, &mut || Ok(())) }
}

/// The fleet at `work` (uid "f") runs these VMs under a published execution authority,
/// and each VM holds the permission it was started under.
fn authorize(work: &Path, vms: &[&str]) {
    let digest = "a".repeat(64);
    let home = work.parent().unwrap().parent().unwrap().join("fleet-control").join(work.file_name().unwrap());
    mkdirs(&home);
    put(&home.join("execution-authority.json"), json!({
        "version": 1, "mode": "managed", "uid": "f", "workspace": work, "generation": 1, "epoch": 1, "sequence": 1,
        "requested": "running", "effective": "running", "constraints": [], "layout_digest": digest, "vms": vms, "bindings": {},
    }).to_string());
    let permission = json!({"version": 1, "epoch": 1, "generation": 1, "uid": "f", "workspace": work, "layout_digest": digest});
    for vm in vms {
        let incarnation = serde_json::from_value(json!({"permission": permission})).unwrap();
        resources::vms::record::update(work, vm, |held| Ok(held.incarnation = Some(incarnation))).unwrap();
    }
}

/// A node below `root` with its two pools, and the groups above a VM's that the kernel
/// shows empty.
fn pools(root: &Path) -> Host {
    let host = Host { cg: root.join("pool"), harness_cg: root.join("harness"), ..node(root) };
    groups([root.to_path_buf(), host.cg.clone(), host.harness_cg.clone()]);
    for pool in [&host.cg, &host.harness_cg] { put(&pool.join("cgroup.procs"), ""); }
    host
}

#[test]
fn test_balloon_success_does_not_release_memory_before_observation() {
    let mut t = Grant::new();
    t.burst(&t.view, 1536).unwrap();
    assert_eq!(t.grant(), json!(1024));
    t.manager.settle_grants(&[t.view.clone()]).unwrap();
    assert_eq!(t.grant(), json!(1024));
    t.view.balloon_actual_mib = Some(1536.into());
    t.manager.settle_grants(&[t.view.clone()]).unwrap();
    assert_eq!(t.grant(), json!(512));
}

#[test]
fn test_a_memory_grant_keeps_a_running_vm_at_its_reservation_weight() {
    // Three 256-agent fleets: grants re-boosted ready VMs, so each recovery after a
    // guest reboot failed acknowledgment on cpu.weight three times.
    let t = Grant::new();
    put(&t.cg.join("cpu.weight"), "50");
    put(&t.cg.join("cpuset.cpus.effective"), "0-3");
    t.burst(&t.view, 768).unwrap();
    assert_eq!(read(&t.cg.join("cpu.weight")), "50");
    enforce::verify_guest(&t.manager.allocations().unwrap()["f"]["vms"][0]).unwrap();
}

#[test]
fn test_a_vm_held_by_its_recovery_gate_is_not_verified() {
    // A start whose VM could not boot in its memory was retried for ever: that VM's
    // group kept its boot cpu.weight, and acknowledging each retry verified it.
    let t = Grant::new();
    enforce::guest(&t.cg, &t.vm, true).unwrap();
    assert_raises(t.manager.mark_applied("f"), Kind::Control, "cpu.weight");
    // The recovery gates the controller mirrors for the host.
    mkdirs(&t._tmp.path().join("fleet-control/work"));
    put(&t._tmp.path().join("fleet-control/work/recovery-gates.json"), r#"{"blocked_vms": ["v"]}"#);
    t.manager.mark_applied("f").unwrap();
    assert_eq!(t.manager.allocations().unwrap()["f"]["enforcementState"], json!("applied"));
}

#[test]
fn test_failed_enforcement_keeps_a_revocation_charged() {
    let mut t = Grant::new();
    t.burst(&t.view, 1536).unwrap();
    t.view.balloon_actual_mib = Some(1536.into());
    mkdirs(&t.cg.join("memory.max")); // the cap cannot be written
    assert!(t.manager.settle_grants(&[t.view.clone()]).unwrap_err().is(Kind::Unavailable));
    assert_eq!(t.grant(), json!(1024));
}

#[test]
fn test_pending_minimum_blocks_renewed_borrowing() {
    let t = Grant::new();
    t.manager.demand_reclaim("waiting", (2048) as f64).unwrap();
    let mut called = Vec::new();
    let outcome = t.manager.burst(&t.view, 0, &mut || { called.push(true); Ok(()) });
    assert!(outcome.unwrap_err().is(Kind::Capacity));
    assert!(called.is_empty());
}

#[test]
fn test_a_waiting_fleet_is_owed_its_shortfall_and_a_headroom_demand_is_not() {
    // The reclaimer's one decision reads what the pool owes; it never reads guests.
    let t = Grant::new();
    let waiting = format!("{GRANT_DEMAND}waiting");
    t.manager.demand_reclaim(&waiting, 1024.0).unwrap();
    assert_eq!(t.manager.pool().unwrap().0, 1024);
    t.manager.ledger.clear_demand(&waiting).unwrap();
    t.manager.demand_reclaim("host-headroom", 4096.0).unwrap();
    assert_eq!(t.manager.pool().unwrap().0, 0);
}

#[test]
fn test_returns_under_way_count_toward_what_is_owed() {
    let t = Grant::new();
    t.manager.demand_reclaim(&format!("{GRANT_DEMAND}waiting"), 768.0).unwrap();
    t.burst(&t.view, 1536).unwrap(); // its grant goes from 1024 to 512: 512 on its way
    assert_eq!(t.manager.pool().unwrap().0, 256);
}

#[test]
fn test_the_lend_room_is_the_pool_less_its_headroom_and_what_is_committed() {
    let t = Grant::new();
    let room = t.manager.pool().unwrap().1;
    // 65536 pool, 2% headroom (1310), and the fleet's 640 plus its 512 lent.
    assert_eq!(room, 65536 - 1310 - 640 - 512 - t.manager.profile.pool_overhead_mib);
}

#[test]
fn test_fleet_status_does_not_disclose_other_fleets_or_private_paths() {
    let t = Grant::new();
    let mut all = t.manager.allocations().unwrap();
    let copy = all["f"].clone();
    all.insert("other".into(), copy);
    t.manager.replace(&all).unwrap();
    t.manager.ledger.begin_retirement("other-op", "other", &["private".into()], 0, 0.0, 64).unwrap();
    let status = t.manager.status(Some("f")).unwrap();
    let fleets: Vec<&String> = status["reservations"].as_object().unwrap().keys().collect();
    assert_eq!(fleets, vec!["f"]);
    assert_eq!(status["pending"], json!([]));
    assert!(!serde_json::to_string(&status).unwrap().contains(t.work.to_string_lossy().as_ref()));
    assert_eq!(status["reservations"]["f"]["vms"][0]["observedMemoryMiB"], json!(512.0));
    assert_eq!(status["qualified"], json!(false));
}

#[test]
fn test_changed_profile_does_not_silently_reinterpret_owned_resources() {
    let t = Grant::new();
    let mut all = t.manager.allocations().unwrap();
    all["f"]["profileFingerprint"] = json!("old-profile");
    assert!(t.manager.assert_profile(&all, None).unwrap_err().is(Kind::Capacity));
    let missing = records(json!({"missing-profile": {"resources": {"memoryMiB": 1024}}}));
    assert_raises(t.manager.assert_profile(&missing, None), Kind::Capacity, "resource profile");
}

#[test]
fn test_live_cgroup_cannot_be_retired_and_forgotten() {
    let t = Grant::new();
    put(&t.cg.join("cgroup.procs"), std::process::id().to_string());
    assert!(t.manager.retire("f", None).unwrap_err().is(Kind::Unavailable));
    assert!(t.manager.allocations().unwrap().contains_key("f"));
}

#[test]
fn test_capacity_loss_fences_growth_and_is_reported() {
    let t = Grant::new();
    put(&t._tmp.path().join("sysfs-cgroup/cpuset.cpus.effective"), "6"); // the profile's CPUs are gone
    assert_eq!(t.manager.capacity_health(&t.cg).unwrap()["state"], json!("degraded"));
    let outcome = t.manager.burst(&t.view, 0, &mut || panic!("unsafe growth"));
    assert_raises(outcome, Kind::Capacity, "degraded_capacity");
    assert_eq!(t.grant(), json!(1024));
}

#[test]
fn test_vm_at_its_minimum_cannot_be_selected_for_destructive_reclaim() {
    let t = Grant::new();
    let mut all = t.manager.allocations().unwrap();
    all["f"]["vms"][0]["memoryGrantMiB"] = json!(512);
    t.manager.replace(&all).unwrap();
    assert_raises(t.manager.verify_borrower(&t.view), Kind::Capacity, "at its minimum");
}

// ---- Waiting fleet reclaim ----------------------------------------------------------
// Idle VMs lending burst grants must release them concurrently for waiting fleets.

struct Waiting {
    _tmp: tempfile::TempDir,
    work: PathBuf,
    manager: Manager,
    views: Vec<VmView>,
}

impl Waiting {
    fn new() -> Waiting {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let work = root.join("projects/work");
        mkdirs(&work.join("runtime"));
        let mut c = config(&root.join("host"));
        let (mut vms, mut views) = (Vec::new(), Vec::new());
        for i in 0..4 {
            let cg = root.join(format!("pool/domain-0-0/f/v{i}"));
            mkdirs(&cg);
            put(&cg.join("memory.current"), (512 * MIB).to_string());
            mkdirs(&work.join(format!("vms/v{i}")));
            resources::vms::record::update(&work, &format!("v{i}"), |held| Ok(held.process = serde_json::from_value(identity()).unwrap())).unwrap();
            let mut vm = grant_vm(&cg);
            vm["id"] = json!(format!("v{i}"));
            vms.push(vm);
            let mut view = VmView::new("f", &format!("v{i}"), 512, 2048, &work);
            view.process_identity = Some(identity());
            view.balloon_target_mib = Some(1024.into());
            view.balloon_actual_mib = Some(1024.into());
            view.guest_available_mib = Some(900.0);
            views.push(view);
        }
        // Guarantees 4 x 576 MiB, 4 x 512 MiB lent above them, 64 MiB pool overhead:
        // 4416 MiB committed. Two fleets wait, each needing 640 MiB backed; the pool
        // is 1024 MiB short of both.
        c["capacity"]["memoryMiB"] = json!(4416 + 2 * 640 - 1024);
        groups([root.join("pool/domain-0-0"), root.join("pool/domain-0-0/f")]);
        let manager = Manager::new(c, pools(&root)).unwrap();
        manager.replace(&records(json!({"f": {"resourceContract": 1, "work": work.to_string_lossy(), "vms": vms,
                                               "resources": {"cpu": 2, "memoryMiB": 4 * 576, "vms": 4}}}))).unwrap();
        Waiting { _tmp: tmp, work, manager, views }
    }
    fn lent(&self) -> Vec<i64> {
        self.manager.allocations().unwrap()["f"]["vms"].as_array().unwrap().iter()
            .map(|v| v["memoryGrantMiB"].as_i64().unwrap() - v["memoryMiB"].as_i64().unwrap()).collect()
    }
    fn burst(&self, view: &VmView, target: i64) -> resources::Result<()> { self.manager.burst(view, target, &mut || Ok(())) }
}

#[test]
fn test_a_pass_revokes_from_several_vms_of_one_fleet() {
    // Each action opened the fleet's lifecycle lock itself, and a flock excludes
    // every other open in the same process: all but one were deferred.
    let t = Waiting::new();
    {
        let _held = t.manager.vm_guard(&t.views[1]).unwrap();
        t.burst(&t.views[0], 1536).unwrap();
        t.burst(&t.views[2], 1536).unwrap();
    }
    let mut revoking: Vec<String> = t.manager.ledger.grants().unwrap().iter().filter(|g| g["state"] == "revoking")
        .map(|g| g["vm"].as_str().unwrap().to_owned()).collect();
    revoking.sort();
    assert_eq!(revoking, vec!["v0", "v2"]);
    let other = std::fs::OpenOptions::new().append(true).open(t.work.join("runtime/lifecycle.lock")).unwrap(); // a start, stop or restore
    multiplet_kernel::fs::flock(&other, libc::LOCK_EX | libc::LOCK_NB).unwrap(); // the shared hold was released
    assert_eq!(t.burst(&t.views[3], 1536).unwrap_err().kind, Kind::Deferred);
}

#[test]
fn test_waiting_fleets_are_owed_together_from_the_live_ledger() {
    // Each asked its own shortfall (384 MiB); taken as the largest, one 512 MiB grant
    // came back and the second fleet waited for another round.
    let mut t = Waiting::new();
    for uid in ["a", "b"] {
        t.manager.ledger.demand(&format!("{GRANT_DEMAND}{uid}"), 384, 30.0, Some(640)).unwrap();
    }
    let owed = t.manager.pool().unwrap().0;
    assert!((513..=1024).contains(&owed), "{owed}");
    for index in [0, 1] {
        t.burst(&t.views[index], 1536).unwrap();
        t.views[index].balloon_target_mib = Some(1536);
        t.views[index].balloon_actual_mib = Some(1536);
    }
    assert_eq!(t.manager.pool().unwrap().0, 0); // on their way
    t.manager.settle_grants(&t.views).unwrap();
    let mut lent = t.lent();
    lent.sort();
    assert_eq!(lent, vec![0, 0, 512, 512]);
    // Their demands still say 384 MiB each, but the ledger has it back.
    assert_eq!(t.manager.pool().unwrap().0, 0);
}

#[test]
fn test_a_vm_whose_cap_cannot_be_lowered_keeps_its_grant_and_the_rest_settle() {
    let mut t = Waiting::new();
    mkdirs(&t._tmp.path().join("pool/domain-0-0/f/v0/memory.max")); // v0's cap cannot be written
    for index in 0..2 {
        t.burst(&t.views[index], 1536).unwrap();
        t.views[index].balloon_target_mib = Some(1536.into());
        t.views[index].balloon_actual_mib = Some(1536.into());
    }
    assert!(t.manager.settle_grants(&t.views).unwrap_err().is(Kind::Unavailable));
    assert_eq!(t.lent(), vec![512, 0, 512, 512]);
    let states: Vec<(String, String)> = t.manager.ledger.grants().unwrap().iter()
        .map(|g| (g["vm"].as_str().unwrap().to_owned(), g["state"].as_str().unwrap().to_string())).collect();
    assert_eq!(states, vec![("v0".to_string(), "revoking".to_string()), ("v1".to_string(), "returned".to_string())]);
}

// ---- Reclaim wait: driver.Host.reserve_waiting --------------------------------------

// ---- Placement transitions ----------------------------------------------------------

#[test]
fn test_unfaulted_grant_is_owned_and_blocks_a_new_minimum() {
    let d = tempfile::tempdir().unwrap();
    let mut c = config(d.path());
    c["capacity"]["memoryMiB"] = json!(2048);
    let host = Host { cg: d.path().join("pool"), harness_cg: d.path().join("harness"), ..node(d.path()) };
    let manager = Manager::new(c, host).unwrap();
    let prior = json!({"resourceContract": 1, "vms": [{"id": "old", "cpuDomain": "0-0", "cpuQuota": 1, "vcpu": 1, "memoryMiB": 512,
                                                         "memoryGrantMiB": 1536}],
                       "resources": {"cpu": 1, "memoryMiB": 640, "vms": 1}, "domainCpu": {"0-0": 1}});
    manager.replace(&records(json!({"old": prior}))).unwrap();
    let mut plan = json!({"vms": [{"id": "new", "vcpu": 1, "cpuQuota": 1, "cpuNode": 0, "memoryMiB": 512}],
                          "resources": {"cpu": 1, "memoryMiB": 640, "vms": 1}});
    // It fits what the old VM uses (nothing yet), so only the unused grant
    // is asked back, by exactly the shortfall, and as a grant demand.
    let outcome = manager.compile("new", &mut plan, &records(json!({"old": prior})), &[json!({"id": 0, "cpus": [0, 1, 2, 3]})]);
    let raised = assert_raises(outcome, Kind::AwaitingReclaim, "outstanding RAM permissions");
    let short = (640 + 1024 + 640 + 64 - 2048) as f64;
    assert_eq!(manager.ledger.demanded(Some("grants"), &[]).unwrap() as f64, short);
    assert_eq!(raised.mib, Some(short));
    assert_eq!(manager.ledger.waiters().unwrap().get(&format!("{GRANT_DEMAND}new")), Some(&640)); // what it needs backed
    assert_eq!(manager.ledger.demanded(Some("headroom"), &[]).unwrap() as f64, 0.0);
}

// ---- Physical admission -------------------------------------------------------------

#[test]
fn test_the_live_work_numbers_admit_the_waiting_fleet() {
    // Realistic single-NUMA-node snapshot: two active fleets reserving 316,416 MiB
    // (65,689 MiB resident) and 139,264 MiB (21,923 MiB resident) with 629,474 MiB
    // MemAvailable; a waiting 16 x 8 GiB fleet (139,264 MiB) must be admitted.
    let c = json!({"capacity": {"cpu": 126, "memoryMiB": 655360, "vms": 512}, "hostReserveMiB": 131072, "vmOverheadMiB": 64,
                   "memoryReclaim": {"enabled": true, "floorMiB": 65536}});
    multiplet_config::set_thread(multiplet_config::from_platform(&c).0); // its knobs are store keys
    let resident = |mib: i64| Value::Object([("0".to_string(), json!(mib))].into_iter().collect());
    let others = [json!({"resources": {"cpu": 32, "memoryMiB": 316416, "vms": 64}, "memoryByNode": {"0": 316416},
                         "residentByNode": resident(65689), "cpuByNode": {"0": 32}}),
                  json!({"resources": {"cpu": 8, "memoryMiB": 139264, "vms": 16}, "memoryByNode": {"0": 139264},
                         "residentByNode": resident(21923), "cpuByNode": {"0": 8}})];
    let vms: Vec<Value> = (0..16).map(|i| json!({"id": format!("vm-{i}"), "vcpu": 2, "cpuQuota": 0.5, "memoryMiB": 8192})).collect();
    let agents: Vec<Value> = (0..128).map(|i| json!({"id": format!("w-{i}")})).collect();
    let spec = json!({"vms": vms, "agents": agents});
    let nodes = [json!({"id": 0, "cpus": (0..192).collect::<Vec<i64>>(), "available_mib": 635277})];
    let workers: Vec<i64> = (66..192).collect();
    let pools = json!({"workers": workers, "inference": [], "nodes": Value::Object([("0".to_string(), json!(workers))].into_iter().collect())});
    let p = placement::plan(&spec, &c, &nodes, &pools, &others, None, Some(629474.0), 0).unwrap();
    assert_eq!(p["resources"]["memoryMiB"], json!(139264));
    // The same numbers with the whole host reserve kept free: the incident.
    let mut old = c.clone();
    old["memoryReclaim"] = json!({"enabled": true, "floorMiB": 131072});
    multiplet_config::set_thread(multiplet_config::from_platform(&old).0);
    assert_raises(placement::plan(&spec, &old, &nodes, &pools, &others, None, Some(629474.0), 0), Kind::Capacity, "headroom");
}

// ---- Transitions --------------------------------------------------------------------

// ---- Retirement pool ----------------------------------------------------------------

#[allow(dead_code)]
fn stat_map(pairs: &[(&str, i64)]) -> Map<String, Value> { pairs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect() }

#[test]
fn test_a_fleet_retires_its_harness_group_and_keeps_its_slot_with_its_cache() {
    // The harness cgroup is a slot of the harness pool and is never removed
    // (removing it would have the kernel move every inode the harness wrote, holding
    // every unmount meanwhile): the fleet's process group goes, the slot keeps the
    // cache and protects nothing; no reclaim is awaited and nothing is drained.
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let slot = root.join("harness/slot-0");
    let group = slot.join("f");
    mkdirs(&group);
    put(&group.join("cgroup.procs"), "4242\n");
    for (name, value) in [("cgroup.procs", String::new()), ("memory.current", (21i64 << 30).to_string()), ("memory.min", (512i64 << 20).to_string())] {
        put(&slot.join(name), value);
    }
    let host = Host { harness_cg: root.join("harness"), cg: root.join("vms"), ..node(root) };
    let manager = Manager::new(config(&root.join("host")), host).unwrap();
    manager.replace(&records(json!({"f": {"resourceContract": 1, "vms": [], "resources": {"cpu": 0, "memoryMiB": 0, "vms": 0}}}))).unwrap();
    assert_raises(manager.retire("f", None), Kind::Unavailable, "waiting_retirement: cgroup still contains processes");
    std::fs::remove_file(group.join("cgroup.procs")).unwrap(); // its processes are gone
    manager.retire("f", None).unwrap();
    assert!(!group.exists() && slot.is_dir());
    assert!(!slot.join("memory.reclaim").exists()); // nothing was reclaimed
    assert_eq!(read(&slot.join("memory.min")), "0");
    assert_eq!(read(&slot.join("memory.current")), (21i64 << 30).to_string());
}

#[allow(dead_code)]
fn retiring_vms(root: &Path, n: usize, current: i64) -> Vec<Value> {
    (0..n).map(|i| {
        let group = root.join("vms/f").join(format!("vm-{i}"));
        mkdirs(&group);
        put(&group.join("cgroup.procs"), "");
        put(&group.join("memory.current"), current.to_string());
        json!({"id": format!("vm-{i}"), "cgroup": group.to_string_lossy(), "cpuQuota": 1, "vcpu": 1, "memoryMiB": 512})
    }).collect()
}

// ---- Harness cap --------------------------------------------------------------------

/// Exercise the harness group memory cap calculation, reclaim, and write through `enforce`.
fn limit_group(group: &Path, reserved_mib: i64) {
    let cap = enforce::harness_max_mib(group, reserved_mib).unwrap();
    enforce::lower_cap(group, cap).unwrap();
    put(&group.join("memory.max"), (cap * MIB).to_string());
}

#[test]
fn test_a_smaller_reservation_never_caps_a_harness_under_what_it_holds() {
    // A resize to fewer agents lowers the reservation; the cap written then
    // (enforce.hierarchy, harness.limit_group) stays above the heap the harness holds,
    // or the kernel would kill it (memory.oom.group).
    let d = tempfile::tempdir().unwrap();
    let group = d.path();
    assert_eq!(enforce::harness_max_mib(group, 512).unwrap(), (4 * 512)); // nothing held yet: the cap
    put(&group.join("memory.current"), (1024 * MIB).to_string());
    assert_eq!(enforce::harness_max_mib(group, 512).unwrap(), (4 * 512)); // holds less: the cap
    put(&group.join("memory.current"), (3000 * MIB).to_string());
    assert_eq!(enforce::harness_max_mib(group, 512).unwrap(), (3000 + enforce::HARNESS_KEEP_MIB));
    limit_group(group, 512);
    assert_eq!(read(&group.join("memory.max")).parse::<i64>().unwrap(), (3000 + enforce::HARNESS_KEEP_MIB) * MIB);
}

#[test]
fn test_a_reused_slots_leftover_page_cache_never_raises_the_next_fleets_cap() {
    // A slot keeps the page cache of the fleets before it (enforce.harness_place): the
    // floor is the heap (anon), and what the slot holds above the cap is reclaimed
    // before the cap is written.
    let d = tempfile::tempdir().unwrap();
    let slot = d.path().to_path_buf();
    put(&slot.join("memory.current"), (20 * 1024 * MIB).to_string()); // 20 GiB, nearly all cache
    put(&slot.join("memory.stat"), format!("anon {}\nfile {}\n", 100 * MIB, 20380 * MIB));
    assert_eq!(enforce::harness_max_mib(&slot, 512).unwrap(), (4 * 512));
    put(&slot.join("memory.stat"), format!("anon {}\nfile {}\n", 3000 * MIB, 17480 * MIB));
    assert_eq!(enforce::harness_max_mib(&slot, 512).unwrap(), (3000 + enforce::HARNESS_KEEP_MIB)); // its heap counts
    put(&slot.join("memory.stat"), format!("anon {}\nfile {}\n", 100 * MIB, 20380 * MIB));
    put(&slot.join("memory.reclaim"), "");
    limit_group(&slot, 512);
    assert_eq!(read(&slot.join("memory.max")).parse::<i64>().unwrap(), 4 * 512 * MIB);
    // What the kernel was asked to reclaim from the slot before the cap.
    assert_eq!(read(&slot.join("memory.reclaim")), ((20 * 1024 - 4 * 512) * MIB).to_string());
}


#[test]
fn generation_change_while_settling() {
    use std::os::fd::FromRawFd;
    use std::io::Read;
    let mut t=Grant::new();
    t.burst(&t.view,1536).unwrap();
    t.view.balloon_actual_mib=Some(1536.into());
    let held=multiplet_kernel::fs::locked(&t.manager.root.join("allocation.lock")).unwrap();
    // The settler opens allocation.lock after collecting the ready generation.
    let fd=unsafe {libc::inotify_init1(libc::IN_CLOEXEC)};
    let path=std::ffi::CString::new(t.manager.root.join("allocation.lock").as_os_str().as_encoded_bytes()).unwrap();
    assert!(fd>=0 && unsafe {libc::inotify_add_watch(fd,path.as_ptr(),libc::IN_OPEN)}>=0);
    let mut watch=unsafe{std::fs::File::from_raw_fd(fd)};
    std::thread::scope(|scope|{
        let task=scope.spawn(||t.manager.settle_grants(std::slice::from_ref(&t.view)));
        let mut fds=[libc::pollfd{fd,events:libc::POLLIN,revents:0}];
        assert_eq!(unsafe{libc::poll(fds.as_mut_ptr(),1,2000)},1);
        watch.read(&mut [0;128]).unwrap();
        t.manager.ledger.put_grant("f","v",1024,"granted", None,None).unwrap();
        drop(held);
        task.join().unwrap().unwrap();
    });
    let row = &t.manager.ledger.grants().unwrap()[0];
    assert_eq!(t.grant(), json!(1024));
    assert_eq!(row["state"], "granted");
    assert_eq!(row["generation"], 2);
}

#[test]
fn balloon_failure_after_commit() {
    let t = Grant::new();
    let (_, room_before) = t.manager.pool().unwrap();
    let error = t
        .manager
        .burst(&t.view, 512, &mut || Err(Error::new(Kind::Other, "balloon failed")))
        .unwrap_err();
    let row = &t.manager.ledger.grants().unwrap()[0];
    assert!(error.message.contains("balloon failed"));
    // Failed set_balloon must roll back the inflated allocation and "granting" state
    // so shared RAM pool capacity is never leaked.
    assert_eq!(t.grant(), json!(1024));
    assert_eq!(row["state"], "granted");
    assert_eq!(row["amount"], json!(1024));
    let (_, room_after) = t.manager.pool().unwrap();
    assert_eq!(room_after, room_before);
}

#[test]
fn enforce_guest_failure_rolls_back_burst_grant_and_allocation() {
    use std::os::unix::fs::PermissionsExt;
    let t = Grant::new();
    let (_, room_before) = t.manager.pool().unwrap();
    // Make memory.max read-only so enforce::guest fails with EACCES while capacity_health passes.
    let max_file = t.cg.join("memory.max");
    put(&max_file, (1152 * MIB).to_string());
    std::fs::set_permissions(&max_file, std::fs::Permissions::from_mode(0o444)).unwrap();

    let err = t
        .manager
        .burst(&t.view, 512, &mut || panic!("set_balloon must not run after enforce::guest fails"))
        .unwrap_err();
    let _ = std::fs::set_permissions(&max_file, std::fs::Permissions::from_mode(0o644));
    assert_eq!(err.kind, Kind::Unavailable, "expected Unavailable error from enforce::guest, got: {err:?}");
    assert_eq!(t.grant(), json!(1024), "inflated memoryGrantMiB must be rolled back");
    let grants = t.manager.ledger.grants().unwrap();
    assert!(
        grants.iter().all(|g| g["state"] != "granting"),
        "stale granting row must not remain: {grants:?}"
    );
    let (_, room_after) = t.manager.pool().unwrap();
    assert_eq!(room_after, room_before);
}

#[test]
fn pool_reconciles_crash_orphaned_granting_row_and_restores_room() {
    let t = Grant::new();
    let (_, room_before) = t.manager.pool().unwrap();
    // Simulate a process crash right after persisting inflated allocation + "granting" row.
    let mut all = t.manager.allocations().unwrap();
    all["f"]["vms"][0]["memoryGrantMiB"] = json!(1536);
    all["f"]["vms"][0]["hostMemoryMiB"] = json!(1600);
    t.manager.replace(&all).unwrap();
    t.manager
        .ledger
        .put_grant("f", "v", 1536, "granting", Some(1024), None)
        .unwrap();

    // pool() must reconcile the orphaned "granting" row back to 1024 MiB.
    let (_, room_after) = t.manager.pool().unwrap();
    assert_eq!(room_after, room_before, "pool lend room must recover from stale granting row");
    assert_eq!(t.grant(), json!(1024));
    let row = &t.manager.ledger.grants().unwrap()[0];
    assert_eq!(row["state"], "granted");
    assert_eq!(row["amount"], json!(1024));
}

#[test]
fn settle_grants_promotes_granting_when_balloon_already_deflated() {
    let mut t = Grant::new();
    let mut all = t.manager.allocations().unwrap();
    all["f"]["vms"][0]["memoryGrantMiB"] = json!(1536);
    all["f"]["vms"][0]["hostMemoryMiB"] = json!(1600);
    t.manager.replace(&all).unwrap();
    t.manager
        .ledger
        .put_grant("f", "v", 1536, "granting", Some(1024), None)
        .unwrap();
    // Live view shows balloon target already moved to 512 (2048 - 512 = 1536).
    t.view.balloon_target_mib = Some(512);
    t.manager.settle_grants(std::slice::from_ref(&t.view)).unwrap();
    assert_eq!(t.grant(), json!(1536));
    let row = &t.manager.ledger.grants().unwrap()[0];
    assert_eq!(row["state"], "granted");
    assert_eq!(row["amount"], json!(1536));
}

#[test]
fn settle_grants_updates_allocations_and_returned_state_atomically() {
    let mut t = Grant::new();
    t.burst(&t.view, 1536).unwrap(); // revoke from 1024 -> 512
    t.view.balloon_actual_mib = Some(1536);
    t.manager.settle_grants(std::slice::from_ref(&t.view)).unwrap();
    assert_eq!(t.grant(), json!(512));
    let row = &t.manager.ledger.grants().unwrap()[0];
    assert_eq!(row["state"], "returned");
    assert_eq!(row["amount"], json!(512));
}

/// The VM pool gets the budget less the harness reservations; the harness pool its own
/// cap above them (every slot's cap), so a harness over its reservation meets its slot's
/// limit, not the pool's.
#[test]
fn test_the_harness_pool_cap_is_above_the_reservations_the_vm_pool_gives_up() {
    let d = tempfile::tempdir().unwrap();
    let (vm, harness) = (d.path().join("vms"), d.path().join("harness"));
    groups([&vm, &harness]);
    for group in [&vm, &harness] { put(&group.join("memory.max"), (64 * MIB).to_string()); }
    enforce::root_budgets_capped(&vm, &harness, 32768, 2113, 8257).unwrap();
    assert_eq!(read(&vm.join("memory.max")).parse::<i64>().unwrap(), (32768 - 2113) * MIB);
    assert_eq!(read(&harness.join("memory.max")).parse::<i64>().unwrap(), 8257 * MIB);
    // A cap under the reservations is raised to them.
    enforce::root_budgets_capped(&vm, &harness, 32768, 2113, 100).unwrap();
    assert_eq!(read(&harness.join("memory.max")).parse::<i64>().unwrap(), 2113 * MIB);
    let err = enforce::root_budgets_capped(&vm, &harness, 2000, 2113, 8257).unwrap_err();
    assert!(err.is(Kind::Capacity));
}

#[test]
fn grants_keep_stored_sql_types_extensions_and_status_order() {
    let t = Grant::new();
    let db = rusqlite::Connection::open(&t.manager.ledger.path).unwrap();
    db.execute("INSERT INTO grants VALUES (?1,?2,?3,?4,?5,?6)",
        rusqlite::params!["f","v","not measured","future",1,r#"{"target":512.0,"deadline":null,"note":3}"#]).unwrap();
    let row = &t.manager.ledger.grants().unwrap()[0];
    assert_eq!(row["note"], 3);
    let status = t.manager.status(Some("f")).unwrap();
    assert_eq!(status["grants"][0].to_string(), r#"{"uid":"f","vm":"v","amount":"not measured","state":"future","generation":1,"target":512.0,"deadline":null}"#);
    assert!(t.manager.pool().is_ok());
    db.execute("UPDATE grants SET data=?1", [r#"{"amount":32,"state":"revoking","target":16,"deadline":null}"#]).unwrap();
    let status = t.manager.status(Some("f")).unwrap();
    assert_eq!(status["grants"][0].to_string(),
               r#"{"uid":"f","vm":"v","amount":32,"state":"revoking","generation":1,"target":16,"deadline":null}"#);
    db.execute("UPDATE grants SET state='revoking',data='{}'", []).unwrap();
    assert!(t.manager.pool().is_ok());
    assert!(t.manager.settle_grants(&[]).is_ok());
}

#[test]
fn hierarchy_checks_all_memory_nodes_before_enforcement() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let profile = Profile::from_config(&config(root)).unwrap();
    let all = records(json!({"f":{"vms":[{},{"memoryNodes":"bad"}]}}));
    let err = enforce::hierarchy(&node(root), &root.join("vms"), &root.join("harness"), &all, &profile, None).unwrap_err();
    assert_eq!(err.message, "expected CPU ids");
}

#[test]
fn hierarchy_writes_root_limits_before_refusing_a_vm_contract() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let vm = root.join("vm-root");
    let harness = root.join("harness-root");
    let profile = Profile::from_config(&config(root)).unwrap();
    let all = records(json!({"f":{"vms":[{"memoryMiB":512,"resourceContract":0}]}}));
    let err = enforce::hierarchy(&node(root), &vm, &harness, &all, &profile, None).unwrap_err();
    assert_eq!(err.message, "allocation does not match the configured resource profile");
    assert_eq!(read(&vm.join("memory.min")), (576 * MIB).to_string());
    assert_eq!(read(&harness.join("memory.min")), "0");
}

#[test]
fn bursting_vm_receives_opportunistic_grant_up_to_ceiling_when_pool_has_headroom() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut cfg = config(root);
    cfg["capacity"]["memoryMiB"] = json!(65536);
    cfg["memoryReclaim"] = json!({"enabled": true});
    let host = pools(root);
    let manager = Manager::new(cfg, host).unwrap();
    let mut plan = json!({
        "vms": [{
            "id": "burst",
            "vcpu": 1,
            "cpuQuota": 0.5,
            "cpuLimit": 1,
            "cpuNode": 0,
            "memoryMiB": 640,
            "memoryLimitMiB": 1536,
            "memoryNodes": [0]
        }],
        "resources": {"cpu": 0.5, "memoryMiB": 640, "vms": 1}
    });
    let records = records(json!({}));
    let nodes = vec![json!({"id": 0, "cpus": [0, 1, 2, 3], "memoryMiB": 65536})];
    manager.compile("f-burst", &mut plan, &records, &nodes).unwrap();
    let vm = &plan["vms"][0];
    assert_eq!(vm["memoryGrantMiB"], json!(1536), "spacious pool should grant up to memoryLimitMiB at boot");
    assert_eq!(vm["hostMemoryMiB"], json!(1536 + 64));
}
