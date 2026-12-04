//! Memory admission against real use, one burst
//! state, and OOM kills as visible failures. The tests of the reclaimer loop, the OOM
//! observation, images and the VM layer are kept by name and ignored with the module they
//! need.

#[path = "support/host.rs"]
mod host;

use host::{assert_raises, mkdirs, node, put, read, MIB};
use resources::host::Host;
use resources::manager::{Manager, VmView};
use resources::memory::{self, VmUse};
use resources::model::Profile;
use resources::{enforce, system, Kind};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const GPU_NODE_POOL: i64 = 1944576; // capacity.memoryMiB on one node

fn config(root: &Path, pool: i64) -> Value {
    json!({"hostRoot": root.to_string_lossy(), "capacity": {"cpu": 4, "memoryMiB": pool, "vms": 100},
           "hostReserveMiB": 8192, "vmOverheadMiB": 64, "memoryReclaim": {"enabled": true},
           "resourceContract": {"version": 1, "workerCpus": [0, 1, 2, 3], "harnessCpus": [4], "controlCpus": [5], "domainSize": 4}})
}

fn running(n: usize, guarantee: i64, limit: i64, working_set: Option<f64>) -> Vec<VmUse> {
    (0..n).map(|_| VmUse::new(guarantee, limit, 64, Some(guarantee), working_set)).collect()
}


fn close(a: f64, b: f64) { assert!((a - b).abs() < 1e-7, "{a} != {b}"); }

// ---- Plan ---------------------------------------------------------------------------

#[test]
fn test_overnight_admission_queues_instead_of_overcommitting() {
    // the GPU node at ~09:30: ~3,100 VMs of 256 MiB guarantee (2 GiB limit) holding ~560
    // MiB each, 156 GiB of harnesses. combi-frontier512 was admitted on its guarantees
    // (the ledger said 1.42 of 1.94 TB), never ran, and its reclaim demand held the
    // node. Admission against real use queues it with the numbers.
    let headroom = memory::burst_headroom_mib(GPU_NODE_POOL).unwrap();
    let existing = running(3100, 256, 2048, Some(560.0));
    let guarantees_only = existing.iter().map(|v| v.floor_mib()).sum::<i64>() + 156 * 1024 + 512 * 320;
    assert!(guarantees_only < GPU_NODE_POOL); // what admitted it
    let plan = memory::plan(&existing, 156 * 1024, &running(512, 256, 2048, None), 4096, GPU_NODE_POOL, headroom, 64,
                            Some((1800 * 1024) as f64)).unwrap();
    assert!(!plan.fits);
    let reason = plan.reason().unwrap();
    assert!(reason.starts_with("memory_queue: the fleet needs "), "{reason}");
    assert!(reason.contains(" GiB (guarantees plus 13% of burst, as measured on 3100 VMs); running fleets use "), "{reason}");
    assert!(reason.contains(" short"), "{reason}");
    // The measured burst (560 - 320 over 1792) prices each new VM, not the guarantee.
    close(plan.burst_fraction, 240.0 / 1792.0);
    close(plan.need_mib, (512 * (320 + 240) + 4096) as f64);
}

#[test]
fn test_a_quiet_node_admits_on_guarantees_plus_the_default_burst() {
    let headroom = memory::burst_headroom_mib(65536).unwrap();
    let plan = memory::plan(&running(4, 256, 2048, Some(0.0)), 0, &running(8, 256, 2048, None), 1024, 65536, headroom, 0, None).unwrap();
    assert!(plan.fits);
    assert_eq!(plan.measured_vms, 0);
    assert_eq!(plan.need_mib, 8.0 * (320.0 + 0.25 * 1792.0) + 1024.0);
}

#[test]
fn test_headroom_is_kept_and_unreadable_vms_cost_their_grant() {
    let headroom = memory::burst_headroom_mib(100000).unwrap();
    assert_eq!(headroom, 2000);
    let unknown = VmUse::new(256, 2048, 64, Some(2048), None);
    assert_eq!(unknown.charge_mib(), 2112.0);
    let one = running(1, 256, 256, None);
    let fits = memory::plan(&[unknown.clone()], 0, &one, 0, 2112 + 320 + 2000, headroom, 0, None).unwrap();
    assert!(fits.fits);
    assert!(!memory::plan(&[unknown], 0, &one, 0, 2112 + 320 + 1999, headroom, 0, None).unwrap().fits);
}

#[test]
fn test_unfilled_guarantees_and_unowned_residue_both_count() {
    let headroom = memory::burst_headroom_mib(10000).unwrap();
    // Two VMs measured at 100 of their 320 floor; the pool root holds 3000 (residue).
    let plan = memory::plan(&running(2, 256, 2048, Some(100.0)), 0, &[], 0, 10000, headroom, 0, Some(3000.0)).unwrap();
    assert_eq!(plan.used_mib, (3000 + 2 * 220) as f64);
}

#[test]
fn test_total_burst_is_capped_however_idle_the_measured_vms_are() {
    // A stress test's node (pool 36,129 MiB): 16 idle bursting VMs measured a burst
    // fraction of 0, so every further ceiling was admitted on its guarantee; ceilings
    // spread over fleets reached 4.3x the host's RAM. The node's total burst stays
    // within MAX_BURST_POOLS x the pool, whatever is measured.
    let pool = 36129;
    let headroom = memory::burst_headroom_mib(pool).unwrap();
    let mut idle = running(8, 1024, 16384, Some(1088.0));
    idle.extend(running(8, 1024, 2048, Some(1088.0)));
    assert_eq!(memory::MAX_BURST_POOLS, 4);
    let plan = memory::plan(&idle, 0, &running(4, 1024, 16384, None), 1024, pool, headroom, 0, None).unwrap();
    assert_eq!((plan.burst_fraction, plan.measured_vms), (0.0, 16));
    assert!(plan.used_mib + plan.need_mib < plan.limit_mib() as f64); // the pool alone would admit it
    assert!(!plan.fits);
    assert_eq!(plan.burst_mib, 12 * 15360 + 8 * 1024);
    assert_eq!(plan.reason().unwrap(), "memory_queue: the node's VMs would burst 188.0 GiB above their guarantees with this fleet, past 141.1 GiB (4x the 35.3 GiB pool, the most burst a node admits)");
    assert!(memory::plan(&idle, 0, &running(1, 1024, 8192, None), 0, pool, headroom, 0, None).unwrap().fits); // 135 GiB
    // A plan that adds no burst is never held by the cap: VMs without a ceiling, and
    // a resize whose bursting VMs already run.
    let mut over = idle.clone();
    over.extend(running(4, 1024, 16384, Some(1088.0)));
    assert!(memory::plan(&over, 0, &running(2, 1024, 1024, None), 0, pool, headroom, 0, None).unwrap().fits);
    assert!(memory::plan(&idle, 0, &running(4, 1024, 16384, Some(1088.0)), 0, pool, headroom, 0, None).unwrap().fits);
}

#[test]
fn test_compile_queues_without_fencing_running_bursts() {
    let d = tempfile::tempdir().unwrap();
    let c = config(d.path(), 65536);
    let host = Host { cg: d.path().join("pool"), harness_cg: d.path().join("harness"), ..node(d.path()) };
    // What each running VM of fleet "old" holds, as its cgroup reports it.
    let hold = |mib: i64| for i in 0..40 {
        let group = d.path().join("pool/old").join(format!("vm-{i}"));
        mkdirs(&group);
        put(&group.join("memory.stat"), format!("anon {}\n", mib * MIB));
    };
    hold(1400);
    let manager = Manager::new(c, host).unwrap();
    let old_vms: Vec<Value> = (0..40).map(|i| json!({"id": format!("vm-{i}"), "cpuDomain": "0-0", "cpuQuota": 0.01, "vcpu": 1, "memoryMiB": 512,
                                                      "memoryLimitMiB": 2048, "memoryGrantMiB": 1024, "vmmOverheadMiB": 64})).collect();
    let prior = json!({"resourceContract": 1, "harnessMemoryMiB": 0, "domainCpu": {"0-0": 0.4},
                       "resources": {"cpu": 0.4, "memoryMiB": 40 * 576, "vms": 40}, "vms": old_vms});
    let all: Map<String, Value> = [("old".to_string(), prior)].into_iter().collect();
    manager.replace(&all).unwrap();
    let new_vms: Vec<Value> = (0..8).map(|i| json!({"id": format!("n-{i}"), "vcpu": 1, "cpuQuota": 0.01, "cpuNode": 0, "memoryMiB": 512,
                                                     "memoryLimitMiB": 2048})).collect();
    let plan = json!({"vms": new_vms, "resources": {"cpu": 0.08, "memoryMiB": 8 * 576, "vms": 8}});
    let nodes = [json!({"id": 0, "cpus": [0, 1, 2, 3]})];
    assert_raises(manager.compile("new", &mut plan.clone(), &all, &nodes), Kind::Capacity, "^memory_queue: ");
    assert_eq!(manager.ledger.demanded(None, &[]).unwrap() as f64, 0.0); // no fence, no squeeze
    // Once the running VMs shrink, the same fleet is admitted.
    hold(600);
    let mut compiled = plan.clone();
    manager.compile("new", &mut compiled, &all, &nodes).unwrap();
    assert_eq!(compiled["vms"].as_array().unwrap().len(), 8);
}

// ---- Burst pool ---------------------------------------------------------------------

struct BurstPool { _tmp: tempfile::TempDir, manager: Manager, view: VmView }

fn burst_pool() -> BurstPool {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let work = root.join("projects/work");
    mkdirs(&work.join("vms/v"));
    mkdirs(&work.join("runtime"));
    let identity = system::identity_value(std::process::id() as i64);
    resources::vms::record::update(&work, "v", |held| Ok(held.process = serde_json::from_value(identity.clone()).unwrap())).unwrap();
    let manager = Manager::new(config(&root.join("host"), 4096), node(&root)).unwrap();
    let vm = json!({"id": "v", "resourceContract": 1, "cpuQuota": 0.5, "vcpu": 1, "cpuLimit": 1, "memoryMiB": 512, "memoryLimitMiB": 2048,
                    "memoryGrantMiB": 512, "hostMemoryMiB": 576, "vmmOverheadMiB": 64, "pageCacheMiB": 64,
                    "cgroup": root.join("cg").to_string_lossy(), "cpus": [0, 1, 2, 3], "memoryNodes": [0]});
    let all: Map<String, Value> = [("f".to_string(), json!({"resourceContract": 1, "work": work.to_string_lossy(), "vms": [vm],
                                                            "resources": {"cpu": 0.5, "memoryMiB": 3000, "vms": 1}}))].into_iter().collect();
    manager.replace(&all).unwrap();
    let mut view = VmView::new("f", "v", 512, 2048, &work);
    view.process_identity = Some(identity);
    view.balloon_actual_mib = Some(1536.into());
    BurstPool { _tmp: tmp, manager, view }
}

#[test]
fn test_the_burst_pool_keeps_the_admission_headroom() {
    // Pool 4096, headroom 2% (81), used 3000 + 64: at most 951 MiB more may be lent.
    let t = burst_pool();
    let outcome = t.manager.burst(&t.view, 2048 - 512 - 952, &mut || panic!("lent past the headroom"));
    assert_raises(outcome, Kind::BurstHeld, "burst pool is fully allocated");
}

#[test]
fn test_burst_is_lent_only_through_a_working_balloon() {
    let t = burst_pool();
    let mut no_balloon = t.view.clone();
    no_balloon.balloon_actual_mib = None;
    let mut failed = t.view.clone();
    failed.stats_failed = true;
    for view in [no_balloon, failed] {
        let outcome = t.manager.burst(&view, 1024, &mut || panic!("lent without a way back"));
        assert_raises(outcome, Kind::BurstHeld, "balloon");
    }
}

// ---- VM group limit -----------------------------------------------------------------

#[test]
fn test_the_group_holds_grant_vmm_and_a_dirty_limit_of_cache_before_the_kernel_acts() {
    let cache = Profile::from_config(&config(Path::new("/x"), 65536)).unwrap().cache_mib;
    assert_eq!(cache, 256);
    let vm = json!({"memoryMiB": 256, "memoryLimitMiB": 2048, "memoryGrantMiB": 256, "hostMemoryMiB": 320, "vmmOverheadMiB": 64,
                    "pageCacheMiB": cache});
    let (minimum, high, maximum) = enforce::vm_limits(&vm).unwrap();
    assert_eq!((minimum, high, maximum), (320, 544, 576));
    // The guest can touch at most its grant (the balloon holds the rest), so the
    // host limit is reached only with more than 256 MiB of VMM and disk cache.
    assert!(maximum - 256 - 64 >= 256);
    let d = tempfile::tempdir().unwrap();
    let group = d.path().join("vm");
    mkdirs(&group);
    put(&group.join("memory.current"), "0");
    put(&group.join("cpuset.cpus.effective"), "0");
    let mut full = vm.clone();
    for (key, value) in [("cpus", json!([0])), ("memoryNodes", json!([0])), ("cpuQuota", json!(0.5)), ("vcpu", json!(1)),
                         ("cpuLimit", json!(1)), ("cgroup", json!(group.to_string_lossy()))] {
        full[key] = value;
    }
    enforce::guest(&group, &full, false).unwrap();
    assert_eq!(read(&group.join("memory.high")).parse::<i64>().unwrap(), 544 * MIB);
    assert_eq!(read(&group.join("memory.max")).parse::<i64>().unwrap(), 576 * MIB);
    assert_eq!(read(&group.join("memory.oom.group")), "1");
    enforce::verify_guest(&full).unwrap();
}

// ---- Cache owner, dying group, and reserve total ------------------------------------

#[test]
#[ignore = "requires a delegated cgroup v2 subtree in MULTIPLET_TEST_CGROUP with the memory controller enabled"]
fn test_removed_groups_do_not_keep_their_cache_after_a_drain() {
    struct Group(PathBuf);

    impl Group {
        fn create(path: PathBuf) -> Self {
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn memory_current(&self) -> u64 {
            read(&self.0.join("memory.current")).trim().parse().unwrap()
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            let result = fs::remove_dir(&self.0);
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }

    let root = PathBuf::from(std::env::var_os("MULTIPLET_TEST_CGROUP").expect("set MULTIPLET_TEST_CGROUP"));
    let parent = Group::create(root.join(format!("drain-{}", std::process::id())));
    fs::write(parent.0.join("cgroup.subtree_control"), "+memory").unwrap();
    let data = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    for cycle in 0..3 {
        let mut drain = Command::new(env!("CARGO_BIN_EXE_resource-io"));
        drain.args(["retire", "--drain"]);
        let mut cached = 0;
        for i in 0..10 {
            let name = format!("{cycle}-{i}");
            let group = Group::create(parent.0.join(format!("vm-{name}")));
            let status = Command::new("sh")
                .args(["-ec", "printf '%s\\n' \"$$\" > \"$1/cgroup.procs\"; exec dd if=/dev/urandom of=\"$2\" bs=1M count=8 conv=fsync status=none", "sh"])
                .arg(&group.0)
                .arg(data.path().join(name))
                .status().unwrap();
            assert!(status.success());
            let charge = group.memory_current();
            cached += charge;
            drain.arg(&parent.0).arg(charge.to_string());
        }
        assert!(cached > 60 << 20, "only {cached} bytes charged before drain");
        assert!(drain.status().unwrap().success());
        let remaining = parent.memory_current();
        assert!(remaining < cached / 4, "{remaining} of {cached} bytes remained after drain");
    }
    assert!(parent.memory_current() < 30 << 20);
    let stat = read(&parent.0.join("cgroup.stat"));
    let dying: u64 = stat.lines().find_map(|line| line.strip_prefix("nr_dying_descendants "))
        .unwrap().parse().unwrap();
    assert!(dying <= 30);
}

// Reclaimer loop, cap headroom, and out-of-memory tests live in `driver` and `nodecore`.
