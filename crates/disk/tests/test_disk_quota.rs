//! Per-fleet XFS project quotas and the node free-space reserve.

mod common;

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use common::*;
use multiplet_disk::disk_quota::{self, Backend, Map, Settings};
use multiplet_disk::errors::Result;
use serde_json::{json, Value};

fn map(value: Value) -> Map {
    value.as_object().cloned().unwrap()
}

/// This thread reads `config` as the config store would import it (diskQuota is the store's);
/// what the import refuses is a control error naming it.
fn under(config: &Value) -> Result<()> {
    let (snapshot, refused) = multiplet_config::from_platform(config);
    if !refused.is_empty() {
        return Err(multiplet_disk::errors::Error::control(refused.join("; ")));
    }
    multiplet_config::set_thread(snapshot);
    Ok(())
}
fn settings_of(config: Value) -> Result<Settings> {
    under(&config).map(|()| disk_quota::settings())
}
fn limits_of(spec: &Value, config: Value) -> Result<Map> {
    under(&config)?;
    disk_quota::limits_of(spec, None).map(|limits| map(json!(limits)))
}
fn build_limits_of(disk_mib: i64, config: Value, allocated_mib: Option<i64>) -> Result<Map> {
    under(&config)?;
    disk_quota::build_limits(disk_mib, None, allocated_mib).map(|limits| map(json!(limits)))
}

// ---------------------------------------------------------------- Settings

#[test]
fn test_defaults_scale_with_vms_and_stop_at_the_maximum() {
    assert_eq!(limits_of(&spec(4, json!({})), json!({})).unwrap(), map(json!({"diskMiB": 16384 + 4 * 1024, "inodes": 1_040_000})));
    let capped = limits_of(&spec(10, json!({})), json!({"diskQuota": {"maxMiB": 20000, "maxInodes": 1_050_000}})).unwrap();
    assert_eq!(capped, map(json!({"diskMiB": 20000, "inodes": 1_050_000})));
    assert_eq!(limits_of(&spec(4, json!({"diskMiB": 2048})), json!({})).unwrap()["diskMiB"], 2048);
}

#[test]
fn test_an_explicit_quota_above_the_node_maximum_is_refused() {
    let error = limits_of(&spec(1, json!({"diskMiB": 9000})), json!({"diskQuota": {"maxMiB": 8192}}));
    assert_error(error, false, "storage.quota.diskMiB 9000 exceeds this node's maximum 8192");
    let error = limits_of(&spec(1, json!({"inodes": 5000})), json!({"diskQuota": {"maxInodes": 4000}}));
    assert_error(error, false, "storage.quota.inodes");
}

#[test]
fn test_settings_are_checked() {
    assert_error(settings_of(json!({"diskQuota": {"reserve": 1}})), false, "diskQuota.reserve is not a configuration key");
    assert_error(settings_of(json!({"diskQuota": {"vmMiB": -1}})), false, "limits.default_vm_disk_mib: invalid number");
    assert_eq!({ under(&json!({"diskQuota": {"maxMiB": 1 << 20, "vmMiB": 2048}})).unwrap(); disk_quota::published_limits(None).unwrap() },
               map(json!({"max_fleet_disk_mib": 1 << 20, "max_fleet_inodes": 67_108_864,
                          "default_fleet_disk_mib": 16384, "default_vm_disk_mib": 2048,
                          "default_fleet_inodes": 1_000_000, "default_vm_inodes": 10_000})));
}

#[test]
fn test_a_builds_bound_is_twice_its_disks_and_the_build_allowance() {
    // buildMiB and buildInodes are the node's fleetMiB and fleetInodes unless set.
    let s = settings_of(json!({})).unwrap();
    assert_eq!((s.build_mib, s.build_inodes), (16384, 1_000_000));
    let s = settings_of(json!({"diskQuota": {"fleetMiB": 4096, "fleetInodes": 5000}})).unwrap();
    assert_eq!((s.build_mib, s.build_inodes), (4096, 5000));
    let config = json!({"diskQuota": {"fleetMiB": 4096, "buildMiB": 2048, "buildInodes": 70_000}});
    assert_eq!(settings_of(config.clone()).unwrap().build_mib, 2048);
    // A 16 GiB golden disk: its base copy, the setup VM's disk, then the allowance.
    // Admission holds what a build is expected to write: the golden disk's 4.5 GiB
    // of allocated blocks twice, and the allowance (25 GiB, not the 48 of its limit).
    assert_eq!(build_limits_of(16384, json!({}), Some(4608)).unwrap(),
               map(json!({"diskMiB": 49152, "inodes": 1_000_000, "expectedMiB": 25600})));
    // An image grown with sizeMiB grows sparse: a larger limit, the same admission.
    assert_eq!(build_limits_of(131072, json!({}), Some(4608)).unwrap()["expectedMiB"], 25600);
    assert_eq!(build_limits_of(131072, config.clone(), Some(4608)).unwrap(),
               map(json!({"diskMiB": 2 * 131072 + 2048, "inodes": 70_000, "expectedMiB": 2 * 4608 + 2048})));
    // Never more than the limit; the limit when the allocation is not known.
    assert_eq!(build_limits_of(1024, config.clone(), Some(4608)).unwrap()["expectedMiB"], 2 * 1024 + 2048);
    assert_eq!(build_limits_of(16384, json!({}), None).unwrap()["expectedMiB"], 49152);
    assert_error(settings_of(json!({"diskQuota": {"buildMiB": "big"}})), false, "quota.build_mib: invalid type");
    // A fleet's quota does not move with the build settings.
    assert_eq!(limits_of(&spec(4, json!({})), config).unwrap(), map(json!({"diskMiB": 4096 + 4 * 1024, "inodes": 1_040_000})));
}

/// ``multiplet_spec.limits.published_disk_settings``: a node's quota settings from its
/// published ``limits`` (the spec package's; here for the test below).
fn published_disk_settings(limits: &Map) -> Settings {
    Settings {
        fleet_mib: limits["default_fleet_disk_mib"].as_u64().unwrap(),
        vm_mib: limits["default_vm_disk_mib"].as_u64().unwrap(),
        fleet_inodes: limits["default_fleet_inodes"].as_u64().unwrap(),
        vm_inodes: limits["default_vm_inodes"].as_u64().unwrap(),
        max_mib: limits["max_fleet_disk_mib"].as_u64().unwrap(),
        max_inodes: limits["max_fleet_inodes"].as_u64().unwrap(),
        ..disk_quota::settings()
    }
}

#[test]
fn test_the_control_plane_computes_the_quota_as_the_node_does() {
    // One formula (multiplet_spec.limits.disk_limits): the published settings give
    // the control plane the node's own limits_of for any spec.
    let config = json!({"diskQuota": {"fleetMiB": 2048, "vmMiB": 512, "maxMiB": 8192}});
    let published = published_disk_settings(&{ under(&config).unwrap(); disk_quota::published_limits(None).unwrap() });
    for body in [spec(1, json!({})), spec(3, json!({})), spec(40, json!({})), spec(1, json!({"diskMiB": 4096})), spec(1, json!({"inodes": 5000}))] {
        let vms = body["vms"].as_array().unwrap().len() as u64;
        let requested = &body["diskQuota"];
        let disk = requested["diskMiB"].as_u64().unwrap_or((published.fleet_mib + vms * published.vm_mib).min(published.max_mib));
        let inodes = requested["inodes"].as_u64().unwrap_or((published.fleet_inodes + vms * published.vm_inodes).min(published.max_inodes));
        assert_eq!(limits_of(&body, config.clone()).unwrap(), map(json!({"diskMiB":disk,"inodes":inodes})));
    }
}

// ---------------------------------------------------------------- Filesystem

#[test]
fn test_quota_problem_names_the_fix() {
    let node = Node::with(NodeOptions { options: "rw,attr2,noquota".into(), ..Default::default() });
    let problem = disk_quota::quota_problem(&node.root.join("control/projects"), &node.mountinfo).unwrap().unwrap();
    assert!(problem.contains("is mounted without prjquota"), "{problem}");
    assert!(problem.contains("Options=loop,discard,prjquota"), "{problem}");
    assert_error(node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &[]), false, "disk quotas unavailable");
    std::fs::write(&node.mountinfo, format!("2 1 8:17 / {} rw - ext4 /dev/sdb1 rw\n", node.root.display())).unwrap();
    assert!(disk_quota::quota_problem(&node.root, &node.mountinfo).unwrap().unwrap().contains("need XFS project quotas"));
}

#[test]
fn test_mount_of_picks_the_deepest_mount() {
    let node = Node::new();
    let mount = disk_quota::mount_of(&node.root.join("control/projects/x"), &node.mountinfo).unwrap();
    assert_eq!((mount.mount.clone(), mount.fstype.as_str(), mount.source.as_str()), (node.root.clone(), "xfs", "/dev/sdb1"));
    assert!(mount.options.contains("prjquota"));
}

#[test]
fn test_a_loop_file_is_bounded_by_its_backing_filesystem() {
    use std::os::unix::fs::MetadataExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let backing = root.join("data.img");
    std::fs::write(&backing, vec![0u8; 8192]).unwrap(); // allocated: reusable by the inner filesystem
    std::fs::create_dir_all(root.join("sys/loop3/loop")).unwrap();
    std::fs::write(root.join("sys/loop3/loop/backing_file"), format!("{}\n", backing.display())).unwrap();
    let info = root.join("mountinfo");
    std::fs::write(&info, format!("2 1 7:3 / {} rw - xfs /dev/loop3 rw,prjquota\n", root.display())).unwrap();
    let allocated = std::fs::metadata(&backing).unwrap().blocks() as i128 * 512;
    // The loop filesystem: 900 GiB free of 4 TiB; its backing one: 50 GiB free of 1 TiB.
    let statvfs = FakeXfs::default();
    statvfs.queue.lock().unwrap().extend([(900 * GIB, 4096 * GIB), (50 * GIB, 1024 * GIB)]);
    let (free, size) = disk_quota::space(&statvfs, &root, &info, &root.join("sys")).unwrap();
    assert_eq!(statvfs.asked.lock().unwrap()[1], backing.parent().unwrap());
    let used = 4096 * GIB - 900 * GIB;
    assert_eq!(free, 50 * GIB + (allocated - used).max(0));
    assert_eq!(size, 1024 * GIB);
}

// ---------------------------------------------------------------- Admission

#[test]
fn quota_status_wire_and_headroom_golden() {
    let node = Node::new();
    let work = node.work("golden");
    let spec = spec(1, json!({"diskMiB": 4096.0, "inodes": 50000}));
    let record = node.quotas.admit("golden", &work, &spec, &[]).unwrap();
    let tenant = id(&record, "project");
    let overhead = id(&record, "overhead");
    assert_eq!(json!(record)["applied"], json!([4294967296.0, 50000]));
    let mut status = map(node.fleet_status("golden"));
    assert!(status.remove("at").unwrap().is_number());
    assert_eq!(status, map(json!({
        "version": 1, "project": tenant, "state": "active", "accounting": "tenant",
        "limit_mib": 4096.0, "limit_inodes": 50000, "used_bytes": 0, "used_inodes": 0,
        "full": false, "overhead": {
            "project": overhead, "bytes": 0, "inodes": 0, "allowance_mib": 0,
            "images_bytes": 0, "growth": null
        }
    })));
    node.xfs.set_usage(tenant, 5120 * MIB, 50000);
    node.quotas.stopping("golden").unwrap();
    assert_eq!(node.xfs.limit_of(tenant).0, 6144 * MIB);
    node.quotas.stopped("golden").unwrap();
    let status = node.fleet_status("golden");
    assert_eq!((&status["state"], &status["full"]), (&json!("stopped"), &json!(true)));
}

#[test]
fn test_admit_splits_the_workspace_into_tenant_data_and_overhead() {
    let node = Node::new();
    let work = node.work("fleet-a");
    let quota = json!({"diskMiB": 4096, "inodes": 50000});
    let record = node.quotas.admit("a", &work, &spec(2, quota.clone()), &[]).unwrap();
    let (tenant, overhead) = (id(&record, "project"), id(&record, "overhead"));
    assert_eq!((overhead, tenant), (disk_quota::FIRST_PROJECT_ID, disk_quota::FIRST_PROJECT_ID + 1));
    // The workspace is the overhead project but for the TENANT directories, each the tenant one.
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    assert_eq!(node.xfs.assigned(), [(text(work.clone()), overhead), (text(work.join("volumes")), tenant), (text(work.join("vms")), tenant)]
        .into_iter().collect());
    assert_eq!(node.xfs.skipped(&work), disk_quota::TENANT);
    // The tenant project is held to its limit; the overhead is never limited.
    assert_eq!(node.xfs.limits(), [(tenant, (4096 * MIB, 50000))].into_iter().collect());
    let status = node.fleet_status("a");
    assert_eq!((&status["state"], &status["accounting"], &status["limit_mib"], &status["used_bytes"], &status["full"]),
               (&json!("active"), &json!("tenant"), &json!(4096), &json!(0), &json!(false)));
    assert_eq!(status["overhead"], json!({"project": overhead, "bytes": 0, "inodes": 0, "allowance_mib": 0,
                                          "images_bytes": 0, "growth": null}));
    let published = node.node_status();
    assert_eq!((&published["reserve_mib"], &published["fleets"]), (&json!(10240), &json!(1)));
    // Its limit with the stop headroom (no journal allowance here).
    assert_eq!(published["committed_mib"], 4096 + 1024);
    // Again (a retried start, or a resize while it runs): nothing is walked again.
    node.xfs.clear_walks();
    node.quotas.admit("a", &work, &spec(2, quota.clone()), &[]).unwrap();
    node.quotas.admit("a", &work, &spec(2, quota), &["a"]).unwrap();
    assert_eq!(node.xfs.walks(), Vec::<String>::new());
}

#[test]
fn test_multiplets_records_never_fill_the_tenant_limit() {
    // Combined usage exceeds the quota while tenant usage stays below it.
    let node = Node::new();
    let work = node.work("a");
    let record = node.quotas.admit("a", &work, &spec(8, json!({"diskMiB": 16384, "inodes": 500000})), &[]).unwrap();
    node.xfs.set_usage(id(&record, "project"), 9896 * MIB, 3000);
    node.xfs.set_usage(id(&record, "overhead"), 7487 * MIB, 40000);
    node.advance(multiplet_config::get().quota.usage_refresh_s as f64);
    let view = node.quotas.refresh("a").unwrap().unwrap();
    assert_eq!((&view["used_bytes"], &view["full"], &view["overhead"]["bytes"]),
               (&json!(9896 * MIB), &json!(false), &json!(7487 * MIB)));
    assert_eq!(disk_quota::footprint_bytes(Some(&view)).unwrap(), Some(json!((9896 + 7487) * MIB)));
    let node_view = node.node_status();
    assert_eq!((&node_view["tenant_mib"], &node_view["overhead_mib"], &node_view["used_mib"]),
               (&json!(9896), &json!(7487), &json!(9896 + 7487)));
    assert_eq!(node.xfs.limit_of(id(&record, "project")), (16384 * MIB, 500000));
    disk_quota::join_growth_pass();
}

#[test]
fn test_the_overhead_view_names_image_copies() {
    use std::os::unix::fs::MetadataExt;
    let node = Node::new();
    let work = node.work("a");
    let image = work.join("images/main/prepared.ext4");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, vec![b'x'; 8192]).unwrap();
    node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    let overhead = node.fleet_status("a")["overhead"].clone();
    assert_eq!(overhead["images_bytes"], std::fs::metadata(&image).unwrap().blocks() * 512);
}

#[test]
fn test_running_fleets_keep_their_remaining_limit() {
    let node = Node::sized(40 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({"diskMiB": 20 * 1024})), &[]).unwrap();
    // 40 free - 20 held by a - 10 reserve leaves 10: a 12 GiB fleet waits, a 10 GiB one fits.
    assert_error(node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 12 * 1024})), &["a"]), true,
                 "waiting_disk: needs 12288 MiB; 40960 MiB free, 20480 MiB held");
    let waiting = node.registry()["fleets"]["b"]["project"].clone();
    node.quotas.admit("c", &node.work("c"), &spec(1, json!({"diskMiB": 10 * 1024})), &["a"]).unwrap();
    // What a fleet has written is no longer held for it.
    node.xfs.set_usage(node.registry()["fleets"]["a"]["project"].as_i64().unwrap(), 15 * GIB, 10);
    node.set_free(30 * GIB);
    assert_error(node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 12 * 1024})), &["a", "c"]), true, "");
    node.quotas.stopped("c").unwrap(); // a stop holds nothing
    node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 12 * 1024})), &["a"]).unwrap();
    // The waiting fleet kept the id it was given first.
    assert_eq!(node.registry()["fleets"]["b"]["project"], waiting);
}

#[test]
fn test_a_quota_that_never_fits_is_an_error_not_a_wait() {
    let node = Node::sized(50 * GIB, 50 * GIB, json!({"stopHeadroomMiB": 0}));
    assert_error(node.quotas.admit("a", &node.work("a"), &spec(1, json!({"diskMiB": 45 * 1024})), &[]), false,
                 "can never fit on this node");
}

#[test]
fn test_a_running_fleet_is_checked_only_for_growth() {
    let node = Node::sized(40 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &[]).unwrap(); // 17 GiB
    node.set_free(13 * GIB); // others filled the disk since
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &["a"]).unwrap(); // recovery: no growth
    assert_error(node.quotas.admit("a", &node.work("a"), &spec(5, json!({})), &["a"]), true, "needs 4096 MiB"); // four more VMs
    node.set_free(40 * GIB);
    node.quotas.admit("a", &node.work("a"), &spec(5, json!({})), &["a"]).unwrap();
    assert_eq!(node.xfs.limit_of(node.registry()["fleets"]["a"]["project"].as_i64().unwrap()).0, (16384 + 5 * 1024) * MIB);
}

fn with_agents(mut spec: Value, agents: Value) -> Value {
    spec["agents"] = agents;
    spec
}

#[test]
fn test_admission_keeps_the_journal_allowance_of_running_fleets() {
    let node = Node::sized(40 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0, "journalMiB": 1024, "journalAgentMiB": 64}));
    let agents = json!((0..16).map(|i| json!({"id": format!("a{i}")})).collect::<Vec<_>>());
    let allowance = (1024 + 16 * 64) * MIB;
    let fleet = with_agents(spec(1, json!({"diskMiB": 16384})), agents.clone());
    let a = node.quotas.admit("a", &node.work("a"), &fleet, &[]).unwrap();
    assert_eq!(json!(a)["allowance"], json!(allowance));
    assert_eq!(node.fleet_status("a")["overhead"]["allowance_mib"], json!(allowance / MIB));
    // 40 free - (16 + 2 held by a) - 10 reserve leaves 12: b's 16 + 2 waits.
    assert_error(node.quotas.admit("b", &node.work("b"), &fleet, &["a"]), true, "needs 18432 MiB; 40960 MiB free, 18432 MiB held");
    // a's captures grew 6 GiB: its journals keep their whole allowance (the overhead
    // project cannot tell them apart), and the captures are simply gone from free.
    node.xfs.set_usage(id(&a, "overhead"), 6 * GIB, 10);
    node.set_free(34 * GIB);
    assert_error(node.quotas.admit("b", &node.work("b"), &fleet, &["a"]), true, "34816 MiB free, 18432 MiB held");
    node.set_free(46 * GIB);
    node.quotas.admit("b", &node.work("b"), &fleet, &["a"]).unwrap();
    // More agents while running: only the growth of the allowance is admitted.
    node.set_free(13 * GIB);
    let more = with_agents(spec(1, json!({"diskMiB": 16384})), json!((0..32).map(|i| json!({"id": i})).collect::<Vec<_>>()));
    assert_error(node.quotas.admit("a", &node.work("a"), &more, &["a", "b"]), true, "needs 1024 MiB");
}

#[test]
fn test_multiplets_records_are_never_limited_and_never_stop_a_fleet() {
    // Captures, egress logs and bodies, command records and
    // telemetry grow freely. The overhead project gets no limit at a start, a stop, a
    // resume or a build, whatever it holds; a journal write never meets a limit the
    // captures beside it reached first.
    let node = Node::sized(100 * GIB, 200 * GIB, json!({"journalMiB": 1024, "journalAgentMiB": 64}));
    let fleet = with_agents(spec(1, json!({"diskMiB": 4096})), json!((0..16).map(|i| json!({"id": format!("a{i}")})).collect::<Vec<_>>()));
    let work = node.work("a");
    let record = node.quotas.admit("a", &work, &fleet, &[]).unwrap();
    let overhead = id(&record, "overhead");
    node.xfs.set_usage(overhead, 900 * GIB, 5_000_000); // far past any former budget
    node.advance(multiplet_config::get().quota.usage_refresh_s as f64);
    let view = node.quotas.refresh("a").unwrap().unwrap();
    disk_quota::join_growth_pass();
    assert_eq!((&view["overhead"]["bytes"], &view["overhead"]["growth"]), (&json!(900 * GIB), &Value::Null));
    assert!(view["overhead"].get("full").is_none());
    node.quotas.stopping("a").unwrap();
    node.quotas.stopped("a").unwrap();
    node.quotas.admit("a", &work, &fleet, &[]).unwrap();
    node.quotas.stopping("a").unwrap();
    node.quotas.stopped("a").unwrap();
    node.release("a");
    assert!(!node.xfs.limits().contains_key(&overhead));
    // Admission held only its tenant limit with headroom and the journal allowance.
    assert_eq!(node.node_status()["committed_mib"], 0);
}

#[test]
fn test_a_fleet_passing_each_growth_step_has_its_records_walked_once() {
    // Each growthIncidentGB threshold triggers one walk and publishes usage by part.
    let node = Node::settings(json!({"growthIncidentGB": 1}));
    let work = node.work("a");
    let record = node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    for (rel, size) in [("requests/agent-0/r1.request.json", 64 * 1024), ("network/connections.log", 16 * 1024),
                        ("agents/agent-0/journal.jsonl", 8 * 1024), ("executions/x.json", 4096),
                        ("runtime/state.json", 4096), ("volumes/shared/tenant.bin", 128 * 1024)] {
        std::fs::create_dir_all(work.join(rel).parent().unwrap()).unwrap();
        std::fs::write(work.join(rel), vec![b'x'; size]).unwrap();
    }
    std::os::unix::fs::symlink("/", work.join("requests/elsewhere")).unwrap(); // never followed
    let overhead = id(&record, "overhead");
    node.xfs.set_usage(overhead, 2_500_000_000, 10);
    // A walk is recorded with the time it was made (the clock moves between passes).
    let at = || node.record("a")["growth"]["at"].clone();
    let registry = || node.quotas.registry().unwrap();
    node.quotas.measure_growth(&registry(), &node.xfs.report().unwrap()).unwrap();
    let growth = node.fleet_status("a")["overhead"]["growth"].clone();
    assert_eq!((&growth["steps"], &growth["step_bytes"], &growth["bytes"]), (&json!(2), &json!(1_000_000_000), &json!(2_500_000_000i64)));
    let parts = growth["parts"].as_object().unwrap();
    assert!(parts["captures"].as_i64().unwrap() >= 64 * 1024);
    assert!(parts["egress"].as_i64().unwrap() >= 16 * 1024);
    assert!(parts["journals"].as_i64().unwrap() >= 8 * 1024);
    assert!(parts.contains_key("commands"));
    assert!(parts.contains_key("other"));
    assert!(parts.values().map(|v| v.as_i64().unwrap()).sum::<i64>() < 128 * 1024 + 64 * 1024 + 64 * 1024); // not a volume, not /
    let first = at();
    node.advance(10.0);
    node.xfs.set_usage(overhead, 2_900_000_000, 10); // same step: not measured again
    node.quotas.measure_growth(&registry(), &node.xfs.report().unwrap()).unwrap();
    assert_eq!(at(), first);
    node.xfs.set_usage(overhead, 3_000_000_000, 10);
    node.quotas.measure_growth(&registry(), &node.xfs.report().unwrap()).unwrap();
    assert_eq!(&node.record("a")["growth"]["steps"], &json!(3));
    let second = at();
    assert_ne!(second, first);
    node.advance(10.0);
    node.quotas.stopped("a").unwrap();
    node.release("a"); // a released fleet is never measured
    node.xfs.set_usage(overhead, 9_000_000_000, 10);
    node.quotas.measure_growth(&registry(), &node.xfs.report().unwrap()).unwrap();
    assert_eq!(at(), second);
    let growth = decode(node.record("a")["growth"].clone());
    let incident = json!(disk_quota::growth_incident("big", &growth).unwrap());
    assert_eq!((&incident["severity"], &incident["fleet"], &incident["passed_bytes"]),
               (&json!("warning"), &json!("big"), &json!(3_000_000_000i64)));
    assert_eq!(incident["growing"].as_object().unwrap().keys().next().unwrap(), "captures");
    assert!(incident["summary"].as_str().unwrap().contains("big: Multiplet's records for it passed 0.003 TB (3.0 GB): captures"),
            "{}", incident["summary"]);
}

#[test]
fn test_a_first_start_makes_vms_a_tenant_directory_before_it_launches() {
    // Ensure vms/ exists before initial admission labels it; otherwise creating vms/
    // later at launch would inherit the overhead project and leave VM disks unlimited.
    let node = Node::new();
    let work = node.root.join("control/projects/fresh");
    for sub in ["runtime", "volumes/shared", "agents"] {
        std::fs::create_dir_all(work.join(sub)).unwrap();
    }
    let record = node.quotas.admit("a", &work, &spec(1, json!({"diskMiB": 4096})), &[]).unwrap();
    assert!(work.join("vms").is_dir());
    assert_eq!(node.xfs.label_of(&work.join("vms").join("vm-0")), Some((id(&record, "project").into(), true)));
}

#[test]
fn test_a_stale_admission_holds_nothing() {
    let node = Node::sized(40 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({"diskMiB": 25 * 1024})), &[]).unwrap();
    // a's start died before it placed anything: no allocation, no lifecycle lock.
    node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 25 * 1024})), &[]).unwrap();
    assert_eq!(node.registry()["fleets"]["a"]["state"], "stopped");
}

#[test]
fn test_a_start_in_progress_holds_its_admission() {
    let node = Node::sized(40 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    let work = node.work("a");
    node.quotas.admit("a", &work, &spec(1, json!({"diskMiB": 25 * 1024})), &[]).unwrap();
    let _lock = hold(&work.join("runtime/lifecycle.lock"));
    assert_error(node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 25 * 1024})), &[]), true, "");
}

#[test]
fn test_withdraw_drops_an_admission_that_placed_nothing() {
    let node = Node::sized(40 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({"diskMiB": 25 * 1024})), &[]).unwrap();
    node.quotas.withdraw("a").unwrap();
    node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 25 * 1024})), &["a"]).unwrap();
}

// ---------------------------------------------------------------- Lifecycle

fn quota_4g() -> Value {
    spec(1, json!({"diskMiB": 4096, "inodes": 20000}))
}

#[test]
fn test_a_stop_gets_headroom_and_a_release_lifts_the_project_until_its_restore() {
    let node = Node::new();
    let work = node.work("a");
    let project = id(&node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap(), "project");
    node.quotas.stopping("a").unwrap();
    assert_eq!(node.xfs.limit_of(project), (5120 * MIB, 30000));
    node.quotas.stopped("a").unwrap();
    assert_eq!(node.registry()["fleets"]["a"]["state"], "stopped");
    node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap();
    assert_eq!(node.xfs.limit_of(project), (4096 * MIB, 20000));
    node.xfs.set_usage(project, 3 * GIB, 900);
    node.xfs.set_usage(project - 1, GIB, 50); // its overhead
    node.quotas.stopping("a").unwrap();
    node.quotas.stopped("a").unwrap();
    node.release("a");
    assert_eq!(node.xfs.limit_of(project), (0, 0));
    let status = node.fleet_status("a");
    assert_eq!((&status["state"], &status["final"], &status["full"]),
               (&json!("released"), &json!({"bytes": json!(3 * GIB), "inodes": 900, "overhead_bytes": json!(GIB),
                                             "overhead_inodes": 50}), &json!(false)));
    // Its ids stay its own: the next fleet gets new ones.
    assert_eq!(id(&node.quotas.admit("b", &node.work("b"), &spec(1, json!({})), &[]).unwrap(), "overhead"), project + 1);
    // Restored, its next start holds it to its limits again, on the same projects.
    multiplet_disk::exports::system::atomic_json(&work.join("runtime/run-storage.json"), &json!({"local": {"state": "present", "revision": 1}})).unwrap();
    let record = node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap();
    assert_eq!((id(&record, "project"), &json!(record)["state"]), (project, &json!("active")));
    assert!(record.final_usage.is_none());
    assert_eq!(node.xfs.limit_of(project), (4096 * MIB, 20000));
}

#[test]
fn test_a_full_fleet_resumes_with_the_stop_headroom_free() {
    let node = Node::new();
    let work = node.work("a");
    let project = id(&node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap(), "project");
    node.xfs.set_usage(project, 5 * GIB, 19990); // filled itself, and its stop headroom
    node.quotas.stopped("a").unwrap();
    node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap();
    assert_eq!(node.xfs.limit_of(project), (5 * GIB, 29990)); // never above limit + headroom
    assert_eq!(node.fleet_status("a")["limit_mib"], 4096);
    node.xfs.set_usage(project, 3 * GIB + 512 * MIB, 100); // it cleaned up
    node.quotas.stopped("a").unwrap();
    node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap();
    assert_eq!(node.xfs.limit_of(project), (4 * GIB + 512 * MIB, 20000)); // the headroom is free again
}

#[test]
fn test_refilling_across_re_admissions_never_raises_the_limit_past_one_headroom() {
    // A guest that fills its disk before every recovery, resize or resume: each
    // re-admission used to grant another headroom above its usage.
    let node = Node::new();
    let work = node.work("a");
    let project = id(&node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap(), "project");
    let (top, stop_top) = ((5 * GIB, 30000), (6 * GIB, 40000)); // limit + one headroom running, + two at a stop
    let fill = || {
        let (bytes, inodes) = node.xfs.limit_of(project);
        node.xfs.set_usage(project, bytes, inodes);
    };
    for _ in 0..4 {
        fill(); // filled to its limit
        node.quotas.admit("a", &work, &quota_4g(), &["a"]).unwrap(); // a recovery while it runs
        assert!(node.xfs.limit_of(project) <= top);
        fill();
        node.quotas.stopping("a").unwrap();
        assert_eq!(node.xfs.limit_of(project), stop_top);
        fill(); // and filled its stop too
        node.quotas.stopped("a").unwrap();
        node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap();
        assert_eq!(node.xfs.limit_of(project), top);
        node.quotas.stopping("a").unwrap();
        assert_eq!(node.xfs.limit_of(project), stop_top); // never more, however often
    }
}

#[test]
fn test_a_fleet_full_into_its_headroom_still_has_room_to_stop() {
    // Its stop (the VMs' last flush, the checkpoint) gets a headroom above what it
    // holds; a stop limit of exactly the limit plus one headroom left none.
    let node = Node::new();
    let work = node.work("a");
    let project = id(&node.quotas.admit("a", &work, &quota_4g(), &[]).unwrap(), "project");
    node.xfs.set_usage(project, 5 * GIB, 29990); // its limit and all of its headroom
    node.quotas.stopping("a").unwrap();
    assert_eq!(node.xfs.limit_of(project), (6 * GIB, 39990));
    assert!(node.xfs.limit_of(project).0 - 5 * GIB > 512 * MIB);
}

#[test]
fn test_ids_are_never_reused_even_with_a_lost_registry() {
    let node = Node::new();
    node.xfs.set_usage(disk_quota::FIRST_PROJECT_ID + 7, GIB, 3);
    let record = node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &[]).unwrap();
    assert_eq!((id(&record, "overhead"), id(&record, "project")), (disk_quota::FIRST_PROJECT_ID + 8, disk_quota::FIRST_PROJECT_ID + 9));
    std::fs::remove_file(node.root.join("host/disk-quota/projects.json")).unwrap();
    // The workspace's own labels keep its projects.
    let again = node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &[]).unwrap();
    assert_eq!((id(&again, "overhead"), id(&again, "project")), (id(&record, "overhead"), id(&record, "project")));
}

#[test]
fn test_cleanup_forgets_removed_workspaces_and_releases_released_fleets() {
    let node = Node::new();
    let gone = id(&node.quotas.admit("gone", &node.work("gone"), &spec(1, json!({})), &[]).unwrap(), "project");
    node.quotas.stopped("gone").unwrap();
    let released = id(&node.quotas.admit("released", &node.work("released"), &spec(1, json!({})), &[]).unwrap(), "project");
    node.quotas.stopped("released").unwrap();
    multiplet_disk::exports::system::atomic_json(&node.work("released").join("runtime/run-storage.json"), &json!({"local": {"state": "released", "revision": 1}})).unwrap();
    std::fs::remove_dir_all(node.work("gone")).unwrap();
    node.quotas.admit("new", &node.work("new"), &spec(1, json!({})), &[]).unwrap();
    let registry = node.registry();
    let fleets = registry["fleets"].as_object().unwrap();
    assert!(!fleets.contains_key("gone"));
    assert_eq!(fleets["released"]["state"], "released");
    assert_eq!((node.xfs.limit_of(gone), node.xfs.limit_of(released)), ((0, 0), (0, 0)));
}

#[test]
fn test_refresh_republishes_usage_at_most_every_interval() {
    let node = Node::new();
    let work = node.work("a");
    let project = id(&node.quotas.admit("a", &work, &spec(1, json!({"diskMiB": 1024})), &[]).unwrap(), "project");
    node.xfs.set_usage(project, GIB, 5);
    assert_eq!(node.quotas.refresh("a").unwrap().unwrap()["used_bytes"], 0);
    node.advance(multiplet_config::get().quota.usage_refresh_s as f64);
    let view = node.quotas.refresh("a").unwrap().unwrap();
    assert_eq!((&view["used_bytes"], &view["used_inodes"], &view["full"]), (&json!(GIB), &json!(5), &json!(true)));
    assert!(node.quotas.refresh("unknown").unwrap().is_none());
    // Observation never waits on an admission or stop holding the lock.
    node.advance(multiplet_config::get().quota.usage_refresh_s as f64);
    node.xfs.set_usage(project, 2 * GIB, 5);
    {
        let _lock = hold(&node.root.join("host/disk-quota/lock"));
        assert_eq!(node.quotas.refresh("a").unwrap().unwrap()["used_bytes"], json!(GIB));
    }
    assert_eq!(node.quotas.refresh("a").unwrap().unwrap()["used_bytes"], json!(2 * GIB));
    disk_quota::join_growth_pass();
}

#[test]
fn test_report_reads_blocks_and_inodes_even_with_a_grace_period() {
    let report = disk_quota::parse_report(
        "#0  8192 0 0 00 [--------]\n#1000001 20480 10240 40960 01 [7 days]\n\n",
        "#0  5 0 0 00 [--------]\n#1000001 6 0 50 00 [--------]\n");
    assert_eq!(report, [(0.into(), disk_quota::Used { bytes: (8192 * 1024).into(), inodes: 5.into() }),
                        (1000001.into(), disk_quota::Used { bytes: (20480 * 1024).into(), inodes: 6.into() })].into_iter().collect::<disk_quota::Usage>());
    assert_eq!(disk_quota::limit_command(&1000001.into(), (4096 * MIB + 1).into(), &20.into()),
               "limit -p bhard=4194305k ihard=20 1000001");
}

// ---------------------------------------------------------------- Split projects
// Fleets from before the split, workspaces made again by a restore, and undoing it.

/// A fleet admitted by a release before the split: one project, the whole workspace.
fn legacy(node: &Node, uid: &str, state: &str) -> (PathBuf, i64) {
    let work = node.work(uid);
    let project = disk_quota::FIRST_PROJECT_ID + 3;
    node.xfs.assign(&work, project.into(), &[]).unwrap();
    node.write_registry(&json!({"next": project + 1, "fleets": {uid: {
        "project": project, "work": work.to_string_lossy(), "state": state, "assigned": true,
        "applied": [json!(16 * GIB), 1_010_000], "diskMiB": 16384, "inodes": 1_000_000, "at": 1.0}}}));
    node.xfs.set_usage(project, 17 * GIB, 50_000);
    node.xfs.state.lock().unwrap().limits.insert(project.to_string(), ((17 * GIB).into(), 1_010_000.into()));
    node.xfs.clear_walks();
    (work, project)
}

fn text(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn test_a_fleet_from_before_the_split_is_split_at_its_next_start() {
    let node = Node::new();
    let (work, project) = legacy(&node, "a", "stopped");
    let record = node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    // Its project becomes its overhead (its limit lifted); workspace and TENANT directories are walked.
    assert_eq!((id(&record, "overhead"), record.assigned), (project, true));
    let tenant = id(&record, "project");
    assert!(tenant > project);
    assert_eq!(node.xfs.walks(), vec![text(work.clone()), text(work.join("vms")), text(work.join("volumes"))]);
    assert_eq!(node.xfs.limit_of(project), (0, 0));
    assert_eq!(node.xfs.limit_of(tenant).0, (16384 + 1024) * MIB);
    assert_eq!(node.fleet_status("a")["accounting"], "tenant");
}

#[test]
fn test_a_running_fleet_from_before_the_split_is_never_relabelled() {
    let node = Node::new();
    let (work, project) = legacy(&node, "a", "active");
    node.quotas.admit("a", &work, &spec(2, json!({})), &["a"]).unwrap(); // a resize while it runs
    assert_eq!(node.xfs.walks(), Vec::<String>::new());
    let record = node.record("a");
    assert!(record.get("overhead").is_none());
    assert_eq!(json!(record)["project"], project);
    assert_eq!(node.xfs.limit_of(project).0, 18 * GIB); // its usage plus the stop headroom
    let view = node.fleet_status("a");
    assert_eq!((&view["accounting"], &view["overhead"], &view["used_bytes"]), (&json!("workspace"), &Value::Null, &json!(17 * GIB)));
    node.quotas.stopped("a").unwrap();
    node.quotas.admit("a", &work, &spec(2, json!({})), &[]).unwrap();
    assert_eq!(node.record("a")["overhead"], project);
}

#[test]
fn test_a_tenant_directory_made_again_is_labelled_at_the_next_start() {
    let node = Node::new();
    let work = node.work("a");
    let record = node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    node.quotas.stopped("a").unwrap();
    node.xfs.clear_walks();
    // A restore removed volumes/ and wrote it again under the workspace's label; a
    // reset VM's disk was preserved while it ran, and a VM directory lost its label.
    // A VM directory made under vms/ inherits: it is not walked.
    node.xfs.unassign(&work.join("volumes"));
    std::fs::create_dir(work.join("vms/vm-1")).unwrap();
    std::fs::create_dir(work.join("vms/vm-2")).unwrap();
    node.xfs.assign(&work.join("vms/vm-2"), id(&record, "overhead").into(), &[]).unwrap();
    std::fs::create_dir(work.join("crashed-unrecovered")).unwrap();
    node.xfs.assign(&work.join("crashed-unrecovered"), id(&record, "overhead").into(), &[]).unwrap();
    node.xfs.clear_walks();
    node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    assert_eq!(node.xfs.walks(), vec![text(work.join("vms/vm-2")), text(work.join("crashed-unrecovered")), text(work.join("volumes"))]);
    assert!(node.xfs.walks().iter().all(|walked| node.xfs.assigned()[walked] == id(&record, "project")));
    // A running fleet is not walked.
    node.xfs.clear_walks();
    node.xfs.unassign(&work.join("volumes"));
    node.quotas.admit("a", &work, &spec(1, json!({})), &["a"]).unwrap();
    assert_eq!(node.xfs.walks(), Vec::<String>::new());
}

#[test]
fn test_the_next_start_on_a_split_release_takes_the_pinned_directories_back() {
    let node = Node::new();
    let work = node.work("a");
    let previously_pinned = ["images", "jail-assets", "preparations"];
    for sub in previously_pinned {
        std::fs::create_dir(work.join(sub)).unwrap();
    }
    let record = node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    node.quotas.stopped("a").unwrap();
    let mut registry = node.registry();
    registry["fleets"]["a"]["rollback_pinned"] = json!(true);
    node.write_registry(&registry);
    for sub in previously_pinned {
        node.quotas.backend().unwrap().assign(&work.join(sub), id(&record, "project").into(), &[]).unwrap();
    }
    node.xfs.clear_walks();
    node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    let mut walked = node.xfs.walks();
    walked.sort();
    let mut expected: Vec<String> = previously_pinned.iter().map(|s| text(work.join(s))).collect();
    expected.sort();
    assert_eq!(walked, expected);
    for sub in previously_pinned {
        assert_eq!(node.xfs.label_of(&work.join(sub)), Some((id(&record, "overhead").into(), true)));
    }
    assert!(node.record("a").get("rollback_pinned").is_none());
    node.xfs.clear_walks();
    node.quotas.stopped("a").unwrap();
    node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    assert_eq!(node.xfs.walks(), Vec::<String>::new());
}

#[test]
fn test_a_rollback_pin_stored_as_a_timestamp_still_loads() {
    let node = Node::new();
    let work = node.work("a");
    std::fs::create_dir(work.join("images")).unwrap();
    let record = node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    node.quotas.stopped("a").unwrap();
    let mut registry = node.registry();
    registry["next"] = json!(registry["next"].as_i64().unwrap() as f64);
    registry["fleets"]["a"]["project"] = json!(id(&record, "project") as f64);
    registry["fleets"]["a"]["overhead"] = json!(id(&record, "overhead") as f64);
    registry["fleets"]["a"]["rollback_pinned"] = json!(1_710_000_000.5);
    node.write_registry(&registry);
    let loaded = node.quotas.registry().unwrap();
    assert_eq!(loaded.fleets["a"].rollback_pinned, Some(true));
    // A rollback left images on the tenant project. The timestamp still means pinned.
    node.quotas.backend().unwrap().assign(&work.join("images"), id(&record, "project").into(), &[]).unwrap();
    node.xfs.clear_walks();
    node.quotas.admit("a", &work, &spec(1, json!({})), &[]).unwrap();
    assert_eq!(node.xfs.walks(), vec![text(work.join("images"))]);
    assert!(node.record("a").get("rollback_pinned").is_none());
    let saved = node.registry();
    assert!(saved["fleets"]["a"].get("rollback_pinned").is_none());
    assert!(saved["next"].as_i64().is_some());
}

// ---------------------------------------------------------------- Labeling
// The walk that labels a tree (with a recording labeller: no XFS here).

fn fd_path(fd: RawFd) -> String {
    std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap().to_string_lossy().into_owned()
}

#[test]
fn test_the_walk_labels_files_and_directories_but_never_a_jail_a_link_or_a_device() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().canonicalize().unwrap();
    let work = base.join("projects/a");
    for sub in ["volumes/shared/deep/er", "vms/vm-0/jail/firecracker/x/root", "agents/w", "requests"] {
        std::fs::create_dir_all(work.join(sub)).unwrap();
    }
    for name in ["volumes/shared/deep/er/f", "vms/vm-0/upper.ext4", "vms/vm-0/jail/firecracker/x/root/upper.ext4",
                 "agents/w/journal.jsonl", "launch.json"] {
        std::fs::write(work.join(name), "x").unwrap();
    }
    let outside = base.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, work.join("volumes/shared/link")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret"), work.join("volumes/shared/file-link")).unwrap();
    let fifo = std::ffi::CString::new(work.join("volumes/shared/fifo").to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);

    let labelled = |start: &Path, project: u32, skip: &[&str]| -> (std::collections::BTreeSet<(String, bool)>, Vec<u32>) {
        let mut seen: Vec<(String, u32, bool)> = Vec::new();
        let mut labeller = |fd: RawFd, project: u32, inherit: bool| -> Result<bool> {
            seen.push((fd_path(fd), project, inherit));
            Ok(true)
        };
        let count = disk_quota::label_tree(start, project, skip, Some(&mut labeller)).unwrap();
        assert_eq!(count, seen.len());
        let root = work.to_string_lossy().into_owned();
        (seen.iter().map(|(path, _, inherit)| {
            (if *path == root { ".".to_string() } else { Path::new(path).strip_prefix(&work).unwrap().to_string_lossy().into_owned() }, *inherit)
        }).collect(), seen.iter().map(|(_, project, _)| *project).collect())
    };
    let set = |items: &[(&str, bool)]| items.iter().map(|(path, inherit)| (path.to_string(), *inherit)).collect::<std::collections::BTreeSet<_>>();

    assert_eq!(labelled(&work, 7, &disk_quota::TENANT).0, set(&[
        (".", true), ("agents", true), ("agents/w", true), ("agents/w/journal.jsonl", false),
        ("requests", true), ("launch.json", false)]));
    assert_eq!(labelled(&work.join("volumes"), 8, &[]).0, set(&[
        ("volumes", true), ("volumes/shared", true), ("volumes/shared/deep", true),
        ("volumes/shared/deep/er", true), ("volumes/shared/deep/er/f", false)]));
    let (paths, projects) = labelled(&work.join("vms"), 8, &[]);
    assert_eq!(paths, set(&[("vms", true), ("vms/vm-0", true), ("vms/vm-0/upper.ext4", false)]));
    assert!(projects.iter().all(|project| *project == 8));
}

#[test]
fn test_the_walk_stops_at_its_depth_bound() {
    // A guest's chain of directories is labelled down to the bound (one descriptor and
    // one name per level; a tuple of every ancestor per level was quadratic in the depth).
    // The directory at the bound is labelled, so what is made in it inherits, and not listed.
    let directory = tempfile::tempdir().unwrap();
    let top = directory.path().canonicalize().unwrap().join("shared");
    let nested = |levels: usize| (0..levels).fold(top.clone(), |path, _| path.join("d"));
    std::fs::create_dir_all(nested(9)).unwrap();
    let mut seen = Vec::new();
    let mut labeller = |fd: RawFd, _project: u32, _inherit: bool| -> Result<bool> {
        seen.push(fd_path(fd));
        Ok(true)
    };
    let mut log = Vec::new();
    assert_eq!(disk_quota::label_tree_bounded(&top, 8, &[], Some(&mut labeller), 4, &mut log).unwrap(), 5);
    assert_eq!(seen, (0..5).map(|level| text(nested(level))).collect::<Vec<_>>());
    assert!(String::from_utf8(log).unwrap().contains("1 directories"));
}

#[test]
fn test_off_xfs_the_helpers_change_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    std::fs::create_dir(work.join("vms")).unwrap();
    assert!(disk_quota::label_of(&work.join("missing")).is_none());
    assert!(!disk_quota::inherit_off(&work.join("vms")).unwrap());
    assert!(disk_quota::tenant_directory(work, "crashed-unrecovered").unwrap().is_dir());
}

// ---------------------------------------------------------------- Node API
// The controller refuses a quota above the node maximum and a change once prepared; the
// node API publishes the maxima, each fleet's usage and the node's. The controller and
// the node API are other modules: what these tests assert of disk_quota is asserted here.

#[test]
#[ignore = "controller submit and update routes are owned by the neighbouring crate"]
fn test_submit_checks_the_node_maximum_and_the_quota_is_fixed_once_prepared() {
    // The controller's submit check is limits_of on the node's settings.
    assert_error(limits_of(&json!({"vms": [], "diskQuota": {"diskMiB": 5_000_000}}), json!({})), false,
                 "storage.quota.diskMiB 5000000 exceeds this node's maximum");
    assert_eq!(limits_of(&json!({"vms": [], "diskQuota": {"diskMiB": 8192}}), json!({})).unwrap()["diskMiB"], 8192);
}

#[test]
#[ignore = "nodeapi info, summary and capacity routes are owned by the neighbouring crate"]
fn test_info_capacity_and_fleet_views_publish_disk() {
    // info["limits"]["max_fleet_disk_mib"] is published_limits' value: the node default maximum.
    let default = multiplet_config::spec("limits.max_fleet_disk_mib").unwrap().default();
    assert_eq!({ under(&json!({})).unwrap(); disk_quota::published_limits(None).unwrap() }["max_fleet_disk_mib"], default);
    // Without a host root (simulation) there is no disk view.
    assert!(disk_quota::node_status(Some(&json!({}))).unwrap().is_none());
    assert!(disk_quota::fleet_status(Some(&json!({})), "uid").unwrap().is_none());
}

#[test]
#[ignore = "nodecore fleet_blocks and controller start are owned by the neighbouring crate"]
fn test_the_packing_view_shows_each_fleets_footprint_and_its_split() {
    let split = json!({"used_bytes": json!(3 * GIB), "limit_mib": 8192, "overhead": {"bytes": json!(2 * GIB)}});
    let legacy = json!({"used_bytes": json!(3 * GIB), "limit_mib": 8192, "overhead": null});
    // health.fleet_blocks' disk_mib is footprint_bytes // MiB of each view.
    assert_eq!(disk_quota::footprint_bytes(Some(&split)).unwrap().map(|bytes| bytes.as_i64().unwrap() as i128 / MIB), Some(5120));
    assert_eq!(disk_quota::footprint_bytes(Some(&legacy)).unwrap().map(|bytes| bytes.as_i64().unwrap() as i128 / MIB), Some(3072));
    assert_eq!(disk_quota::footprint_bytes(None).unwrap(), None);
}

// ---------------------------------------------------------------- Builds
// A standalone image build's workspace is one project held to the build's bound
// so a setup script cannot fill the node.

/// A 16 GiB golden disk with 4.5 GiB allocated, the default allowance.
fn build_limits() -> disk_quota::Limits {
    decode(json!({"diskMiB": 48 * 1024, "inodes": 1_000_000, "expectedMiB": 25 * 1024}))
}

fn build(node: &Node, name: &str) -> PathBuf {
    let work = node.root.join("control/projects").join(name);
    for sub in ["runtime", "inputs/image", "preparations/image/vms/setup"] {
        std::fs::create_dir_all(work.join(sub)).unwrap();
    }
    work
}

#[test]
fn test_a_build_workspace_is_one_project_at_its_bound() {
    let node = Node::new();
    let work = build(&node, "_build-abc");
    let record = node.quotas.admit_build("build-abc", &work, &build_limits()).unwrap();
    let project = id(&record, "project");
    // One walk of the whole workspace, nothing left out: the base copy and
    // the preparation VM (its disk, its logs) all inherit the build's project.
    assert_eq!(node.xfs.assigned(), [(text(work.clone()), project)].into_iter().collect());
    assert_eq!(node.xfs.skipped(&work), Vec::<String>::new());
    assert_eq!(node.xfs.label_of(&work.join("preparations/image/vms/setup")), Some((project.into(), true)));
    assert_eq!(node.xfs.limits(), [(project, (48 * GIB, 1_000_000))].into_iter().collect());
    assert_eq!(node.registry()["builds"]["build-abc"]["state"], "active");
    assert_eq!(node.registry()["fleets"], json!({}));
    // The next attempt: the bound again, no second walk.
    node.xfs.clear_walks();
    node.quotas.build_stopped("build-abc").unwrap();
    assert_eq!(id(&node.quotas.admit_build("build-abc", &work, &build_limits()).unwrap(), "project"), project);
    assert_eq!(node.xfs.walks(), Vec::<String>::new());
}

#[test]
fn test_a_fleet_beside_a_build_is_admitted_as_before() {
    let node = Node::new();
    let built = node.quotas.admit_build("build-abc", &build(&node, "_build-abc"), &build_limits()).unwrap();
    let work = node.work("fleet-a");
    let record = node.quotas.admit("a", &work, &spec(2, json!({"diskMiB": 4096, "inodes": 50000})), &[]).unwrap();
    let ids: std::collections::HashSet<i64> = [id(&built, "project"), id(&record, "project"), id(&record, "overhead")].into_iter().collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(node.xfs.assigned()[&text(work.clone())], id(&record, "overhead"));
    assert_eq!(node.xfs.skipped(&work), disk_quota::TENANT);
    assert_eq!(node.xfs.limit_of(id(&record, "project")), (4096 * MIB, 50000));
    assert!(!node.xfs.limits().contains_key(&id(&record, "overhead")));
    let status = node.node_status();
    assert_eq!((&status["fleets"], &status["committed_mib"]), (&json!(1), &json!(4096 + 1024)));
}

#[test]
fn test_a_running_build_holds_what_it_is_expected_to_write_not_its_limit() {
    let node = Node::sized(57 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    let work = build(&node, "_build-abc");
    let record = node.quotas.admit_build("build-abc", &work, &build_limits()).unwrap();
    assert_eq!(node.xfs.limit_of(id(&record, "project")), (48 * GIB, 1_000_000)); // the limit is the ceiling
    node.xfs.set_usage(id(&record, "project"), 8 * GIB, 10);
    {
        let _lock = hold(&work.join("runtime/lifecycle.lock")); // the build op holds it while it runs
        // 57 free, 17 of the build's expected 25 still unwritten (40 of its limit),
        // a 10 GiB reserve: 30 left.
        assert_error(node.quotas.admit("a", &node.work("a"), &spec(1, json!({"diskMiB": 31 * 1024})), &[]), true, "waiting_disk");
        let mut larger = build_limits();
        larger.expected_mib = Some(decode(json!(31 * 1024)));
        assert_error(node.quotas.admit_build("build-def", &build(&node, "_build-def"), &larger), true,
                     "waiting_disk: the image build needs 31744 MiB");
        // A build that waits is bounded all the same, and holds nothing.
        let waiting = node.registry()["builds"]["build-def"].clone();
        assert_eq!((&waiting["state"], node.xfs.limit_of(waiting["project"].as_i64().unwrap())), (&json!("idle"), (48 * GIB, 1_000_000)));
        node.quotas.admit("b", &node.work("b"), &spec(1, json!({"diskMiB": 30 * 1024})), &[]).unwrap();
    }
    // Done (or its host died under it): no reservation.
    node.quotas.build_stopped("build-abc").unwrap();
    node.quotas.admit("c", &node.work("c"), &spec(1, json!({"diskMiB": 15 * 1024})), &["b"]).unwrap();
}

#[test]
fn test_a_build_that_died_holds_nothing() {
    let node = Node::sized(80 * GIB, 200 * GIB, json!({"stopHeadroomMiB": 0}));
    node.quotas.admit_build("build-abc", &build(&node, "_build-abc"), &build_limits()).unwrap();
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({"diskMiB": 60 * 1024})), &[]).unwrap(); // nothing holds its lifecycle lock
    assert_eq!(node.registry()["builds"]["build-abc"]["state"], "idle");
}

#[test]
fn test_a_small_node_builds_and_only_what_a_build_is_expected_to_write_can_never_fit() {
    // A single machine with 40 GiB of storage: the build's 48 GiB limit is larger
    // than the filesystem, and the build is admitted for the 25 GiB it is expected to
    // write (the limit still stops it at 48, the reserve and the watermarks before).
    let node = Node::sized(38 * GIB, 40 * GIB, json!({"stopHeadroomMiB": 0}));
    let record = node.quotas.admit_build("build-abc", &build(&node, "_build-abc"), &build_limits()).unwrap();
    assert_eq!((&json!(record)["state"], node.xfs.limit_of(id(&record, "project"))), (&json!("active"), (48 * GIB, 1_000_000)));
    let tiny = Node::sized(30 * GIB, 34 * GIB, json!({"stopHeadroomMiB": 0}));
    assert_error(tiny.quotas.admit_build("build-abc", &build(&tiny, "_build-abc"), &build_limits()), false,
                 "expected 25600 MiB of disk can never fit on this node (24576 MiB above the reserve)");
}

#[test]
fn test_a_build_at_its_bound_is_named_and_gets_headroom_to_clean_up() {
    let node = Node::new();
    let record = node.quotas.admit_build("build-abc", &build(&node, "_build-abc"), &build_limits()).unwrap();
    let project = id(&record, "project");
    node.xfs.set_usage(project, 20 * GIB, 500);
    assert!(node.quotas.build_full("build-abc").unwrap().is_none());
    // The write XFS refused was the one that would have crossed the limit.
    node.xfs.set_usage(project, 48 * GIB - 3 * MIB, 500);
    let full = node.quotas.build_full("build-abc").unwrap().unwrap();
    assert!(full.starts_with("storage: the image build exceeded its disk bound of 49,152 MiB ("), "{full}");
    assert!(full.contains("diskQuota.buildMiB"));
    node.quotas.build_stopping("build-abc").unwrap();
    assert_eq!(node.xfs.limit_of(project), (48 * GIB + 1024 * MIB, 1_010_000));
    node.quotas.build_stopped("build-abc").unwrap();
    // The same build again: refused at once, with the bound, at the bound.
    node.xfs.set_usage(project, 48 * GIB, 500);
    assert_error(node.quotas.admit_build("build-abc", &record.work, &build_limits()), false,
                 "exceeded its disk bound of 49,152 MiB");
    assert_eq!(node.xfs.limit_of(project), (48 * GIB, 1_000_000));
    node.xfs.set_usage(project, GIB, 1_000_000);
    assert!(node.quotas.build_full("build-abc").unwrap().unwrap().contains("disk bound of 1,000,000 files"));
    assert!(node.quotas.build_full("build-unknown").unwrap().is_none());
}

#[test]
fn test_a_removed_build_workspace_releases_its_bound() {
    let node = Node::new();
    let work = build(&node, "_build-abc");
    let project = id(&node.quotas.admit_build("build-abc", &work, &build_limits()).unwrap(), "project");
    node.quotas.build_stopped("build-abc").unwrap();
    std::fs::remove_dir_all(&work).unwrap();
    let fleet = node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &[]).unwrap(); // any admission sweeps
    assert_eq!(node.xfs.limit_of(project), (0, 0));
    assert_eq!(node.registry()["builds"], json!({}));
    // Its id is never given out again.
    assert!(id(&fleet, "project").min(id(&fleet, "overhead")) > project);
}

#[test]
fn test_a_registry_from_before_builds_had_projects_is_read() {
    let node = Node::new();
    node.quotas.admit("a", &node.work("a"), &spec(1, json!({})), &[]).unwrap();
    let mut registry = node.registry();
    registry.as_object_mut().unwrap().shift_remove("builds");
    node.write_registry(&registry);
    let record = node.quotas.admit_build("build-abc", &build(&node, "_build-abc"), &build_limits()).unwrap();
    assert!(![&registry["fleets"]["a"]["project"], &registry["fleets"]["a"]["overhead"]].contains(&&json!(record)["project"]));
}

#[test]
fn xfs_rejects_project_ids_outside_its_unsigned_field() {
    use multiplet_disk::errors::{Error, Fault};
    let dir = tempfile::tempdir().unwrap();
    let xfs = disk_quota::Xfs::new("/");
    for project in [-1, i64::from(u32::MAX) + 1] {
        let result = xfs.assign(dir.path(), project.into(), &[]);
        assert!(matches!(result, Err(Error::Fault(Fault::InvalidProject, _))));
    }
}

#[test]
fn root_only_labelling_counts_each_changed_label() {
    let dir = tempfile::tempdir().unwrap();
    for changed in [false, true] {
        let result = disk_quota::label_tree(dir.path(), 7, &[], Some(&mut |_, _, _| Ok(changed))).unwrap();
        assert_eq!(result, usize::from(changed));
    }
}

#[test]
fn unrepresentable_footprint_preserves_integer_error() {
    let status = serde_json::from_str(r#"{"used_bytes":1e400,"overhead":{"bytes":"bad"}}"#).unwrap();
    let error = disk_quota::footprint_bytes(Some(&status)).unwrap_err();
    assert!(error.to_string().contains("Expected an integer, got"), "{error}");
}
