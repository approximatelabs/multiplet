//! Native Rust guards for memory admission, observation, enforcement, and SQLite ledger invariants.

#[path = "support/host.rs"]
mod host;

use host::{mkdirs, put, MIB};
use resources::{
    enforce,
    ledger::Ledger,
    memory::{self, VmUse},
    model::Profile,
    observe,
    Kind,
};
use serde_json::{json, Map};

#[test]
fn memory_plan_admits_within_pool_and_reports_shortfall_when_exceeded() {
    let headroom = memory::burst_headroom_mib(0).unwrap();
    let existing = vec![VmUse::new(512, 2048, 64, Some(512), Some(512.0))];
    let new_small = vec![VmUse::new(512, 2048, 64, None, None)];
    let fit = memory::plan(&existing, 128, &new_small, 128, 4096, headroom, 64, None).unwrap();
    assert!(fit.fits);

    let new_huge = vec![VmUse::new(4096, 8192, 64, None, None)];
    let miss = memory::plan(&existing, 128, &new_huge, 128, 4096, headroom, 64, None).unwrap();
    assert!(!miss.fits);
    assert!(miss.shortfall_mib() > 0.0);
    assert!(miss.reason().unwrap().contains("memory_queue"));
}

#[test]
fn enforce_guest_writes_expected_limits_and_passes_verify() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let cg = root.join("vms/domain-0-0/u/vm-0");
    mkdirs(cg.parent().unwrap());
    let vm = json!({
        "id": "vm-0", "resourceContract": 1, "cpuDomain": "0-0", "cpuQuota": 0.5, "vcpu": 2,
        "cpuLimit": 2, "cpus": [0, 1, 2, 3], "memoryNodes": [0], "memoryMiB": 1024,
        "memoryGrantMiB": 1024, "hostMemoryMiB": 1088, "vmmOverheadMiB": 64, "pageCacheMiB": 64,
        "cgroup": cg.to_string_lossy()
    });
    // The group as the kernel shows it: nothing held, its CPUs.
    mkdirs(&cg);
    put(&cg.join("memory.current"), "0");
    put(&cg.join("cpuset.cpus.effective"), "0-3");
    enforce::guest(&cg, &vm, false).unwrap();
    enforce::verify_guest(&vm).unwrap();

    assert_eq!(host::read(&cg.join("memory.min")), (1088 * MIB).to_string());
    assert_eq!(host::read(&cg.join("memory.max")), ((1088 + 64) * MIB).to_string());
    assert_eq!(host::read(&cg.join("memory.swap.max")), "0");
    assert_eq!(host::read(&cg.join("memory.oom.group")), "1");
    assert_eq!(host::read(&cg.join("cpu.weight")), "50");
}

#[test]
fn enforce_root_budgets_refuses_harness_exceeding_total_budget() {
    let d = tempfile::tempdir().unwrap();
    let (vm, harness) = (d.path().join("vms"), d.path().join("harness"));
    mkdirs(&vm);
    put(&vm.join("memory.current"), (8 * MIB).to_string());
    let err = enforce::root_budgets(&vm, &harness, 16, 32).unwrap_err();
    assert!(err.is(Kind::Capacity));
}

#[test]
fn observe_reads_cgroup_usage_and_ancestor_limits() {
    let d = tempfile::tempdir().unwrap();
    let parent = d.path().join("parent");
    let child = parent.join("child");
    mkdirs(&child);
    put(&parent.join("cpu.max"), "400000 100000");
    put(&child.join("cpu.max"), "max 100000");
    put(&child.join("memory.current"), (256 * MIB).to_string());

    assert_eq!(observe::current_mib(&child).unwrap(), Some(256.0));
    assert_eq!(observe::ancestor_cpu_capacity(&child).unwrap(), Some(4.0));
}

#[test]
fn ledger_persists_allocations_demands_grants_and_transitions() {
    let d = tempfile::tempdir().unwrap();
    let book = Ledger::new(d.path()).unwrap();

    book.begin_retirement("op-1", "f1", &["b".into()], 0, 0.0, 64).unwrap();
    assert_eq!(book.pending(None).unwrap().len(), 1);
    let mut allocs = Map::new();
    allocs.insert("f1".into(), json!({"resources": {"cpu": 2, "memoryMiB": 1024}}));
    book.replace(&allocs).unwrap();
    book.complete("f1", Some("op-1")).unwrap();
    assert!(book.pending(None).unwrap().is_empty());
    assert_eq!(book.snapshot().unwrap()["f1"]["resources"]["cpu"], json!(2));

    book.demand("grants:w1", 512, 0.2, Some(1024)).unwrap();
    assert_eq!(book.demanded(Some("grants"), &[]).unwrap(), 512);
    std::thread::sleep(std::time::Duration::from_millis(300)); // past its time to live
    assert_eq!(book.demanded(Some("grants"), &[]).unwrap(), 0);

    let gen1 = book.put_grant("f1", "vm-0", 1024, "granted", None, None).unwrap();
    let gen2 = book.put_grant("f1", "vm-0", 512, "revoking", Some(512), None).unwrap();
    assert!(gen2 > gen1);
    book.drop_grants("f1", Some(&["vm-0".into()])).unwrap();
    assert!(book.grants().unwrap().is_empty());
}

#[test]
fn profile_burst_cpus_includes_worker_and_harness_only() {
    let profile = Profile::from_config(&json!({
        "resourceContract": {
            "version": 1,
            "inferenceCpus": [0, 1],
            "controlCpus": [2, 3],
            "harnessCpus": [4, 5],
            "workerCpus": [6, 7, 8, 9],
            "domainSize": 4
        }
    }))
    .unwrap();
    assert_eq!(enforce::burst_cpus(&profile), vec![4, 5, 6, 7, 8, 9]);
}
