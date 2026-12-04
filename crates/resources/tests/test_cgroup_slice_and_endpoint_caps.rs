//! Cgroup slice protection, legacy harness groups, multi-endpoint caps, and authority fencing.

#[path = "support/host.rs"]
mod host;
use host::{put, read, MIB};
use resources::{admission, enforce, host::Host, model::Profile, observe, Kind};
use serde_json::{json, Value};
use std::{fs, path::PathBuf};

const HOST_MEMORY_MIB: i64 = 72 * 1024;

fn setup_layout(unchanged: bool, outside: bool) -> (tempfile::TempDir, Host, PathBuf, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let slice = tmp.path().join("cgroup/multiplet.slice");
    let service = slice.join("multiplet-host.service");
    fs::create_dir_all(&service).unwrap();
    for dir in [&slice, &service] {
        put(&dir.join("memory.current"), "0");
    }
    put(&slice.join("memory.max"), (HOST_MEMORY_MIB * MIB).to_string());
    put(&service.join("memory.max"), "max");
    put(&slice.join("memory.min"), "0");
    if unchanged {
        for dir in [&slice, &service] {
            put(&dir.join("memory.min"), ((2 * 1088 + 512) * MIB).to_string());
            // Read-only: the hierarchy fails if it writes the floor again.
            let mut readonly = fs::metadata(dir.join("memory.min")).unwrap().permissions();
            readonly.set_readonly(true);
            fs::set_permissions(dir.join("memory.min"), readonly).unwrap();
        }
    }
    if outside {
        fs::create_dir(tmp.path().join("elsewhere")).unwrap();
    }
    let meminfo = tmp.path().join("meminfo");
    put(&meminfo, format!("MemTotal: {} kB\n", HOST_MEMORY_MIB * 1024));
    let host = Host::under(&tmp.path().join("cgroup"), &meminfo);
    let vm = if outside { tmp.path().join("elsewhere/vms") } else { service.join("vm-pool") };
    let harness = vm.with_file_name("harness");
    let profile = Profile::from_config(&json!({
        "capacity": {"cpu": 4, "memoryMiB": 65536, "vms": 100},
        "resourceContract": {"version": 1, "workerCpus": [0, 1, 2, 3], "harnessCpus": [4], "controlCpus": [5], "domainSize": 4},
        "hostReserveMiB": 8192,
        "vmOverheadMiB": 64
    }))
    .unwrap();
    let machines: Vec<_> = ["0", "1"]
        .into_iter()
        .map(|id| {
            json!({
                "id": id, "resourceContract": 1, "cpuDomain": "0-0", "cpuQuota": 1, "vcpu": 2, "cpuLimit": 2,
                "cpus": [0, 1, 2, 3], "memoryNodes": [0], "memoryMiB": 1024, "hostMemoryMiB": 1088,
                "vmmOverheadMiB": 64, "pageCacheMiB": 64, "cgroup": vm.join("domain-0-0/a").join(id)
            })
        })
        .collect();
    if !unchanged && !outside {
        for d in [&vm, &harness] {
            fs::create_dir(d).unwrap();
            put(&d.join("memory.current"), "0");
        }
        enforce::root_budgets(&vm, &harness, 65536, 512).unwrap();
    }
    // What the kernel shows of each group the hierarchy caps: nothing held yet.
    for group in [vm.join("domain-0-0"), vm.join("domain-0-0/a"), harness.join("slot-0"), harness.join("slot-0/a")] {
        fs::create_dir_all(&group).unwrap();
        put(&group.join("memory.current"), "0");
    }
    enforce::hierarchy(
        &host,
        &vm,
        &harness,
        json!({"a": {"vms": machines, "harnessMemoryMiB": 512}}).as_object().unwrap(),
        &profile,
        None,
    )
    .unwrap();
    (tmp, host, slice, vm, harness)
}

#[test]
fn test_pools_are_capped_below_the_slice_and_the_slice_protects_the_guarantees() {
    let (_tmp, host, slice, vm, harness) = setup_layout(false, false);
    // The slice and the service protect the guarantees and the harness reservation.
    let expected_min = ((2 * 1088 + 512) * MIB).to_string();
    assert_eq!(read(&slice.join("memory.min")), expected_min);
    assert_eq!(read(&slice.join("multiplet-host.service/memory.min")), expected_min);
    let number = |p: PathBuf| read(&p).parse::<i64>().unwrap();
    let slot = harness.join("slot-0");
    let a = slot.join("a");
    assert_eq!(number(vm.join("memory.min")), 2 * 1088 * MIB);
    assert_eq!(number(harness.join("memory.min")), 512 * MIB);
    assert!(a.is_dir());
    assert_eq!(number(slot.join("memory.min")), 512 * MIB);
    assert_eq!(number(slot.join("memory.max")), 2048 * MIB);
    assert_eq!(observe::effective_memory_mib(&host, &a).unwrap(), 512.0);
    assert_eq!(observe::effective_memory_mib(&host, &vm).unwrap(), 65024.0);
    put(&slice.join("memory.max"), (1024 * MIB).to_string());
    assert_eq!(observe::effective_memory_mib(&host, &vm.join("domain-0-0")).unwrap(), 1024.0);
}

#[test]
fn test_unchanged_guarantees_leave_the_slice_alone() {
    let (_tmp, _, slice, _, _) = setup_layout(true, false); // no write to the read-only floors
    assert_eq!(read(&slice.join("memory.min")), ((2 * 1088 + 512) * MIB).to_string());
}

#[test]
fn test_a_tree_outside_the_root_never_touches_the_slice() {
    let (_tmp, _, slice, _, _) = setup_layout(false, true);
    assert_eq!(read(&slice.join("memory.min")), "0");
}

#[test]
fn test_a_group_from_before_the_pool_is_used_in_place_and_kept_never_another_fleets() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cgroup/multiplet.slice/multiplet-host.service/harness");
    let old = root.join("old");
    fs::create_dir_all(&old).unwrap();
    put(&old.join("cgroup.procs"), "4242");
    put(&old.join("memory.min"), (512 * MIB).to_string());

    let (found, owner) = observe::harness(&root, "old");
    assert_eq!((found.as_deref(), owner.as_deref()), (Some(old.as_path()), Some(old.as_path())));
    assert_eq!(observe::harness_slot(&root, &old), old);

    let new = enforce::harness_place(&root, "new").unwrap().0;
    assert_eq!(new, root.join("slot-0/new"));

    put(&old.join("cgroup.procs"), "");
    assert!(enforce::release_harness(&root, "old").unwrap());
    assert!(old.is_dir());
    assert_eq!(read(&old.join("memory.min")), "0");
    assert_eq!(enforce::harness_place(&root, "third").unwrap().0, root.join("slot-1/third"));
    assert_eq!(enforce::harness_place(&root, "old").unwrap().0, old);
}

#[test]
fn test_only_managed_sglang_has_an_admission_endpoint() {
    let cfg = json!({"hostRoot": "/tmp/does-not-matter"});
    let a = admission::endpoint_root(&cfg, &json!({"kind": "sglang", "url": "http://192.0.2.10:30000"})).unwrap();
    let b = admission::endpoint_root(&cfg, &json!({"kind": "sglang", "url": "http://r:1"})).unwrap();
    let c = admission::endpoint_root(&cfg, &json!({"kind": "mock"})).unwrap();
    assert!(a.is_some() && b.is_some() && a != b);
    assert!(c.is_none());
}

#[test]
fn test_side_by_side_profiles_get_separate_admission_endpoints_and_caps() {
    let cfg = json!({
        "hostRoot": "/tmp/host",
        "harnessAdmission": 1280,
        "models": {
            "default": {"kind": "sglang", "url": "http://192.0.2.10:30000", "ranks": 8},
            "deepseek": {"kind": "sglang", "url": "http://127.0.0.1:30001", "ranks": 4, "admission": 256},
        }
    });
    let m1 = json!({"kind": "sglang", "url": "http://192.0.2.10:30000", "ranks": 8});
    let m2 = json!({"kind": "sglang", "url": "http://127.0.0.1:30001", "ranks": 4});
    let r1 = admission::endpoint_root(&cfg, &m1).unwrap().unwrap();
    let r2 = admission::endpoint_root(&cfg, &m2).unwrap().unwrap();
    assert_ne!(r1, r2);
    assert_eq!(admission::cap(&cfg, Some(&m1)).unwrap(), 1280);
    assert_eq!(admission::cap(&cfg, Some(&m2)).unwrap(), 256);
    assert_eq!(admission::cap(&cfg, Some(&json!("http://127.0.0.1:30001/"))).unwrap(), 256);
    assert_eq!(admission::cap(&cfg, None).unwrap(), 1280);
}

#[test]
fn test_profiles_sharing_an_endpoint_must_share_a_cap() {
    let conflicting = json!({
        "hostRoot": "/tmp/host",
        "harnessAdmission": 1280,
        "models": {
            "a": {"kind": "sglang", "url": "http://127.0.0.1:30001", "admission": 300},
            "b": {"kind": "sglang", "url": "http://127.0.0.1:30001", "admission": 400},
        }
    });
    let err = admission::cap(&conflicting, Some(&json!("http://127.0.0.1:30001"))).unwrap_err();
    assert!(err.is(Kind::Control));
    assert!(err.message.contains("one admission cap"));

    let matching = json!({
        "hostRoot": "/tmp/host",
        "models": {
            "a": {"kind": "sglang", "url": "http://127.0.0.1:30001", "admission": 400},
            "b": {"kind": "sglang", "url": "http://127.0.0.1:30001", "admission": 400},
        }
    });
    assert_eq!(admission::cap(&matching, Some(&json!("http://127.0.0.1:30001"))).unwrap(), 400);

    let bogus = json!({
        "hostRoot": "/tmp/host",
        "models": {"x": {"kind": "sglang", "url": "http://127.0.0.1:30001", "admission": {"bogus": 1}}}
    });
    let err = admission::cap(&bogus, Some(&json!("http://127.0.0.1:30001"))).unwrap_err();
    assert!(err.is(Kind::Control));
    assert!(err.message.contains("positive integer"));
}

#[test]
fn test_admission_permission_stays_host_owned_and_fences_revoked_shares() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("projects/tiny");
    let home = temp.path().join("fleet-control/tiny");
    fs::create_dir_all(work.join("runtime")).unwrap();
    fs::create_dir_all(&home).unwrap();

    let publish = |requested: &str, epoch: i64, sequence: i64| -> Value {
        let snapshot = json!({
            "mode": "managed", "version": 1, "sequence": sequence,
            "requested": requested, "effective": requested, "epoch": epoch, "generation": 1,
            "constraints": [], "bindings": {"agent-0": "vm-0"}, "vms": ["vm-0"],
            "layout_digest": "a".repeat(64),
            "budget": {"ceiling_seconds": 3600, "deadline": multiplet_kernel::clock::wall_time() + 3600.0, "remaining_seconds": 3600.0},
            "uid": "f", "workspace": work
        });
        put(&home.join("execution-authority.json"), snapshot.to_string());
        snapshot
    };
    let snapshot = publish("running", 1, 2);
    let token = json!({
        "version": snapshot["version"], "epoch": snapshot["epoch"], "uid": snapshot["uid"],
        "workspace": snapshot["workspace"], "generation": snapshot["generation"], "layout_digest": snapshot["layout_digest"]
    });
    let applied = json!({"model": {"kind": "sglang", "url": "http://127.0.0.1:1", "ranks": 1}, "instances": [{}], "model_threads": 1});
    let settings = work.join("runtime/affordance.json");
    put(&settings, applied.to_string());
    let config = json!({"hostRoot": temp.path().join("host")});

    let prepare = || admission::prepare("f", &work, &config, &applied, None, Some(&token));
    prepare().unwrap();
    let root = admission::endpoint_root(&config, &applied["model"]).unwrap().unwrap();
    let registry: Value = serde_json::from_str(&read(&root.join("registry.json"))).unwrap();
    assert_eq!(registry["members"]["f"]["permission"], token);
    let cap = work.join("agents/model_inflight");
    assert_eq!(read(&cap).trim(), "1");
    assert!(serde_json::from_str::<Value>(&read(&settings)).unwrap().get("control_permission").is_none());

    publish("stopped", 2, 3);
    assert!(prepare().unwrap_err().is(Kind::StopPreempted));
    admission::write_caps(registry["members"].as_object().unwrap(), &[("f".into(), 1)], None).unwrap();
    assert_eq!(read(&cap).trim(), "0");
}
