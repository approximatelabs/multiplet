//! Bursting VMs (memoryMiB guarantee, memoryLimitMiB limit) across the spec, the node API,
//! placement and Firecracker, and the reclaimer's restarts, wording and records.

mod memreclaim_common;

use memreclaim_common::*;
use driver::memreclaim::*;

fn s() -> Settings {
    crate::memreclaim_common::platform_settings(&dict(r#"{"memoryReclaim": {"enabled": true, "floorMiB": 10000, "hysteresisMiB": 1000}}"#)).unwrap()
}

fn view(vm_id: &str, resident: f64) -> VMView {
    let mut v = VMView::new("u1", vm_id, 256, 1024);
    v.overhead_mib = 64.0;
    v.resident_mib = Some(resident);
    v.agents = vec![format!("agent-{vm_id}")];
    v.balloon_target_mib = Some(0);
    v.balloon_actual_mib = Some(0);
    v.guest_available_mib = Some(50.0);
    v.guest_oom_kills = Some(0);
    v
}

fn pressed() -> HostView {
    HostView::new(5000.0) // headroom 5000 < floor 10000
}


#[path = "memreclaim_consumers/spec.rs"]
mod native_spec;

fn fleet_doc(vms: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "fleet/v1alpha1",
        "kind": "Fleet",
        "metadata": {"name": "burst-test"},
        "spec": {
            "command": "test",
            "images": {"worker": {"base": "golden"}},
            "vms": vms,
            "agents": [{"id": "a", "vm": "vm-0"}]
        }
    })
}

fn normalize_vm(vm: serde_json::Value) -> serde_json::Value {
    let call = serde_json::json!({"fn": "normalize", "args": [fleet_doc(serde_json::json!([vm]))]});
    native_spec::replay(&call)
}

#[test]
fn test_limit_is_optional_and_defaults_to_the_guarantee() {
    let out = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 512}));
    let spec_vm = &out["result"]["spec"]["vms"][0];
    assert!(spec_vm.get("memoryLimitMiB").is_none());
    let record = spec_vm.clone();
    let limit = spec::fleet::memory_limit_of(&record).as_i64().unwrap();
    assert_eq!(limit, 512);
    assert!(!spec::fleet::preemptible(&record));
    let view = VMView::new("u1", "vm-0", 512, limit);
    assert_eq!(view.burst_mib(), 0);
}

#[test]
fn test_limit_above_guarantee_is_preemptible() {
    let out = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 1024, "memoryLimitMiB": 2048}));
    let spec_vm = &out["result"]["spec"]["vms"][0];
    assert_eq!(spec_vm["memoryLimitMiB"], 2048);
    let record = spec_vm.clone();
    assert!(spec::fleet::preemptible(&record));
    let view = VMView::new("u1", "vm-0", 1024, 2048);
    assert_eq!(view.burst_mib(), 1024);
}

#[test]
fn test_limit_equal_to_guarantee_is_normalized_away() {
    let with_eq = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 512, "memoryLimitMiB": 512}));
    let without = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 512}));
    assert_eq!(with_eq["result"], without["result"]);
    assert!(with_eq["result"]["spec"]["vms"][0].get("memoryLimitMiB").is_none());
}

#[test]
fn test_limit_below_guarantee_or_malformed_is_rejected() {
    for bad in [
        serde_json::json!(128),
        serde_json::json!(255.5),
        serde_json::json!("1024"),
        serde_json::json!(true),
        serde_json::json!(64),
    ] {
        let out = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 512, "memoryLimitMiB": bad}));
        assert_eq!(out["error"][0], "ControlError", "{bad}");
    }
}

#[test]
fn test_vm_group_template_carries_the_limit() {
    let doc = serde_json::json!({
        "apiVersion": "fleet/v1alpha1",
        "kind": "Fleet",
        "metadata": {"name": "burst-test"},
        "spec": {
            "command": "test",
            "images": {"worker": {"base": "golden"}},
            "vms": [],
            "agents": [{"id": "a", "vm": "w-0000"}],
            "vmGroups": [{"name": "w", "count": 2, "template": {"image": "worker", "memoryMiB": 1024, "memoryLimitMiB": 2048}}]
        }
    });
    let out = native_spec::replay(&serde_json::json!({"fn": "normalize", "args": [doc]}));
    let vms = out["result"]["spec"]["vms"].as_array().unwrap();
    assert_eq!(vms.len(), 2);
    for vm in vms {
        assert_eq!(vm["memoryMiB"], 1024);
        assert_eq!(vm["memoryLimitMiB"], 2048);
    }
}

#[test]
fn test_resources_count_only_the_guarantee() {
    let norm = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 1024, "memoryLimitMiB": 4096}));
    let res = native_spec::replay(&serde_json::json!({"fn": "resources", "args": [norm["result"]]}));
    assert_eq!(res["result"]["memoryMiB"], 1024);
    assert_eq!(res["result"]["vms"], 1);
}

#[test]
fn test_node_api_caps_the_limit_like_the_guest_size() {
    let ok = native_spec::replay(&serde_json::json!({"fn": "_check_vm", "args": [{"id": "v", "memoryMiB": 4096, "memoryLimitMiB": 32768}]}));
    assert_eq!(ok["result"], serde_json::Value::Null);
    let err = native_spec::replay(&serde_json::json!({"fn": "_check_vm", "args": [{"id": "v", "memoryMiB": 4096, "memoryLimitMiB": 32769}]}));
    assert_eq!(err["error"][0], "ApiError");
}

#[test]
fn test_node_api_vm_memory_view() {
    let fixed = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 512}))["result"]["spec"]["vms"][0].clone();
    let v1 = native_spec::replay(&serde_json::json!({"fn": "_vm_memory", "args": [fixed, 200.0, {}]}))["result"].clone();
    assert_eq!((v1["guarantee_mib"].as_i64(), v1["limit_mib"].as_i64(), v1["preemptible"].as_bool()), (Some(512), Some(512), Some(false)));

    let burst = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 1024, "memoryLimitMiB": 2048}))["result"]["spec"]["vms"][0].clone();
    let v2 = native_spec::replay(&serde_json::json!({"fn": "_vm_memory", "args": [burst, 300.0, {"balloon_actual_mib": 768, "preemptions": 1, "reclaims": 2}]}))["result"].clone();
    assert_eq!((v2["guarantee_mib"].as_i64(), v2["limit_mib"].as_i64(), v2["preemptible"].as_bool(), v2["ballooned_mib"].as_i64()), (Some(1024), Some(2048), Some(true), Some(768)));
}

#[test]
fn test_burst_needs_a_node_with_the_reclaimer() {
    let fixed = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 512}))["result"].clone();
    let burst = normalize_vm(serde_json::json!({"id": "vm-0", "image": "worker", "memoryMiB": 1024, "memoryLimitMiB": 2048}))["result"].clone();
    let base_caps = serde_json::json!(["cold_stop", "connection_logging", "network_isolation"]);
    let burst_caps = serde_json::json!(["cold_stop", "connection_logging", "memory_burst", "network_isolation"]);
    assert_eq!(native_spec::replay(&serde_json::json!({"fn": "validate_capabilities", "args": [fixed, base_caps]}))["result"], serde_json::Value::Null);
    assert_eq!(native_spec::replay(&serde_json::json!({"fn": "validate_capabilities", "args": [burst, base_caps]}))["error"][0], "Unsupported");
    assert_eq!(native_spec::replay(&serde_json::json!({"fn": "validate_capabilities", "args": [burst, burst_caps]}))["result"], serde_json::Value::Null);
}

// --- Placement ---
fn four_vms(limit: Option<i64>) -> serde_json::Value {
    let vms: Vec<_> = (0..4)
        .map(|i| {
            let mut v = serde_json::json!({"id": format!("vm-{i}"), "vcpu": 1, "cpuQuota": 0.25, "memoryMiB": 512});
            if let Some(lim) = limit {
                v["memoryLimitMiB"] = serde_json::json!(lim);
            }
            v
        })
        .collect();
    serde_json::json!({"vms": vms, "agents": [{"id": "a"}]})
}

fn placement_config(capacity_mib: i64, reclaim_enabled: Option<bool>) -> serde_json::Value {
    let mut cfg = serde_json::json!({
        "capacity": {"cpu": 8, "memoryMiB": capacity_mib, "vms": 100},
        "vmOverheadMiB": 64,
        "agentOverheadMiB": 16,
        "hostReserveMiB": 1024,
        "harnessBaseMiB": 0,
        "toolTransportMiB": 0
    });
    if let Some(enabled) = reclaim_enabled {
        cfg["memoryReclaim"] = if enabled {
            serde_json::json!({"enabled": true, "floorMiB": 1024})
        } else {
            serde_json::json!({"floorMiB": 1024})
        };
    }
    // Its knobs are config store keys now: this thread reads them, with the reclaimer on only
    // where the case says so.
    let mut config = (*multiplet_config::from_platform(&cfg).0).clone();
    config.reclaim.enabled = reclaim_enabled == Some(true);
    multiplet_config::set_thread(std::sync::Arc::new(config));
    cfg
}

fn two_numa_nodes() -> (Vec<serde_json::Value>, serde_json::Value) {
    (
        vec![serde_json::json!({"id": 0, "available_mib": 8192}), serde_json::json!({"id": 1, "available_mib": 8192})],
        serde_json::json!({"workers": [0, 1, 2, 3, 4, 5, 6, 7], "inference": [8, 9], "nodes": {"\u{0001}0": [0, 1, 2, 3], "\u{0001}1": [4, 5, 6, 7]}}),
    )
}

#[test]
fn test_demand_and_reservation_charge_only_the_guarantee() {
    use resources::placement;
    let (numa, cpus) = two_numa_nodes();
    let cfg = placement_config(8192, None);
    let fixed_spec = four_vms(None);
    let burst_spec = four_vms(Some(4096));
    let d_fixed = placement::demand(&fixed_spec, &cfg).unwrap();
    let d_burst = placement::demand(&burst_spec, &cfg).unwrap();
    assert_eq!(d_fixed["memoryMiB"], 2816);
    assert_eq!(d_burst["memoryMiB"], 2816);
    let p_fixed = placement::plan(&fixed_spec, &cfg, &numa, &cpus, &[], None, Some(8192.0), 0).unwrap();
    let p_burst = placement::plan(&burst_spec, &cfg, &numa, &cpus, &[], None, Some(8192.0), 0).unwrap();
    assert_eq!(p_fixed["resources"]["memoryMiB"], 2816);
    assert_eq!(p_burst["resources"]["memoryMiB"], 2816);
}

#[test]
fn test_a_limit_above_capacity_still_places_on_its_guarantee() {
    use resources::placement;
    let (numa, cpus) = two_numa_nodes();
    let p = placement::plan(&four_vms(Some(65536)), &placement_config(8192, None), &numa, &cpus, &[], None, Some(8192.0), 0).unwrap();
    assert_eq!(p["resources"]["memoryMiB"], 2816);
    assert_eq!(p["vms"][0]["hostMemoryMiB"], 65600);
}

#[test]
fn test_burst_residency_counts_as_free_only_with_the_reclaimer() {
    use resources::placement;
    let (numa, cpus) = two_numa_nodes();
    let mut existing = placement::plan(&four_vms(Some(4096)), &placement_config(8192, None), &numa, &cpus, &[], None, Some(8192.0), 0).unwrap();
    existing["vmResidentByNode"] = serde_json::json!({"vm-0": {"\u{0001}0": 3576}, "vm-1": {"1": 3576}});
    existing["residentByNode"] = serde_json::json!({"\u{0001}0": 3576, "\u{0001}1": 3576});
    let credit = placement::burst_credit(std::slice::from_ref(&existing), &numa).unwrap();
    assert_eq!(credit.get(0), Some(&3000.0));
    assert_eq!(credit.get(1), Some(&3000.0));

    // Without reclaimer enabled, headroom shortage is Capacity; with reclaimer enabled, AwaitingReclaim.
    let err_off = placement::plan(&four_vms(None), &placement_config(65536, Some(false)), &numa, &cpus, std::slice::from_ref(&existing), None, Some(3000.0), 0).unwrap_err();
    assert_eq!(err_off.kind, resources::Kind::Capacity);
    let err_on = placement::plan(&four_vms(None), &placement_config(65536, Some(true)), &numa, &cpus, std::slice::from_ref(&existing), None, Some(3000.0), 0).unwrap_err();
    assert_eq!(err_on.kind, resources::Kind::AwaitingReclaim);
}

// --- Firecracker configuration ---
#[test]
fn test_limit_sizes_the_guest_and_attaches_the_balloon() {
    use serde_json::json;
    use std::path::Path;
    let vm = json!({"id": "vm-0", "image": "worker", "memoryMiB": 1024, "memoryLimitMiB": 2048, "vcpu": 1, "network": {"internet": false, "capture": "connections", "captureContent": false}});
    let addr = json!({"ip": "10.128.1.2", "gateway": "10.128.1.1", "mac": "02:ac:80:01:02:01", "tap": "mtabc0000"});
    let vm: resources::vms::VmSpec = serde_json::from_value(vm).unwrap();
    let addr: resources::vms::Address = serde_json::from_value(addr).unwrap();
    let platform = resources::vms::Platform::parse(&json!({"kernel": "/k/vmlinux"})).unwrap();
    let cfg0 = resources::vms::config::firecracker_config("test-fleet", &vm, &addr, &platform, Path::new("/d/root.ext4"), Some(0), None, None, &[], &Default::default()).unwrap();
    assert_eq!(cfg0.machine_config.mem_size_mib, 2048);
    assert_eq!(cfg0.balloon.as_ref().unwrap().amount_mib, 0);
    assert!(!cfg0.balloon.as_ref().unwrap().deflate_on_oom);
    assert!(cfg0.boot_source.boot_args.contains("mem_guarantee_mib=1024"));

    // Balloon target is clamped to limit - guarantee (1024 MiB), never cutting into guarantee.
    let cfg_clamped = resources::vms::config::firecracker_config("test-fleet", &vm, &addr, &platform, Path::new("/d/root.ext4"), Some(5000), None, None, &[], &Default::default()).unwrap();
    assert_eq!(cfg_clamped.balloon.as_ref().unwrap().amount_mib, 1024);
}

// --- Reclaimer ---
fn reclaimer_rig() -> Rig {
    rig(&s(), pressed())
}

/// Asked back to its guarantee 30 s ago (past the deadline), still holding its burst.
fn overdue(vm_id: &str) -> VMView {
    view(vm_id, 1000.0).with(|v| {
        v.balloon_target_mib = Some(768);
        v.balloon_actual_mib = Some(90);
        v.state = state(r#"{"pending": {"at": 970, "target": 768}}"#);
    })
}

#[test]
fn test_preemption_notifies_bound_agents_and_restarts_at_the_guarantee() {
    let mut r = reclaimer_rig();
    let vm = ViewRef::new(overdue("vm-2").with(|v| v.agents = vec!["agent-d".to_string()]));
    r.set_views(&[vm]);
    r.pass();
    let notice = format!("{} {}", preempt_notice("vm-2", 256, 1024), held_notice("vm-2", 256));
    assert_eq!(r.messages(), [("agent-d".to_string(), notice)]);
    let records = r.records("vm.preempted");
    let record = records.last().unwrap();
    assert_eq!((text(record, "kind").as_str(), num(record, "preemptions")), ("vm.preempted", 1.0));
    assert_eq!(record["burst_held"], serde_json::json!(true)); // reclaim.restart_limit is 1
    assert_eq!(num(record, "restarted_balloon_mib"), 768.0);
    assert_eq!(r.saved("vm-2").preemptions, 1);
    assert!(r.saved("vm-2").pending.is_none());
}

#[test]
fn test_failed_preemption_is_recorded_not_raised() {
    let mut r = reclaimer_rig();
    let vm = ViewRef::new(overdue("vm-2").with(|v| {
        v.balloon_target_mib = None;
        v.balloon_actual_mib = None;
        v.guest_available_mib = None;
    }));
    r.set_views(&[vm]);
    // A stop, start or restore holds the fleet's lifecycle lock.
    let held = std::fs::File::create(r.work().join("runtime/lifecycle.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&held), libc::LOCK_EX) }, 0);
    r.pass();
    let failed = r.records("vm.preempt_failed");
    assert_eq!(failed.len(), 1);
    assert!(text(&failed[0], "error").contains("lifecycle operation in progress"));
    assert!(r.messages().is_empty()); // a deferred preemption does not notify
    assert!(r.records("vm.preempted").is_empty());
}

// --- Wording ---
#[test]
fn test_preempt_notice_is_the_agreed_message() {
    let text = preempt_notice("vm-0003", 256, 1024);
    assert_eq!(
        text,
        "Your VM vm-0003 was reaped: it was using more than its guaranteed 256 MiB of RAM \
         (limit 1024 MiB) and the host needed the memory back. It is restarting from its \
         disk and will be back in a moment, at its 256 MiB guarantee; memory above that \
         returns when the host has room. Files on its disk and in its volumes are kept, but \
         processes that were running on it were stopped. Sorry for the pre-empted work."
    );
}

// --- Ledger and observation ---
#[test]
fn test_ledger_is_dense_and_tail_readable() {
    let work = Tmp::new();
    for kind in ["vm.memory_reclaimed", "vm.preempted"] {
        ledger_append(work.path(), crate::memreclaim_common::rec(serde_json::json!({"kind": kind, "vm": "v"}))).unwrap();
    }
    let got: Vec<(f64, String)> =
        ledger_tail(work.path(), LEDGER_TAIL).unwrap().iter().map(|r| (r["seq"].as_f64().unwrap(), r["kind"].as_str().unwrap().to_string())).collect();
    assert_eq!(got, [(1.0, "vm.memory_reclaimed".to_string()), (2.0, "vm.preempted".to_string())]);
}


#[path = "memreclaim_consumers/controller.rs"]
mod controller_ledger;

// --- Controller events ---
#[test]
fn test_ledger_entries_become_fleet_events_exactly_once() {
    let tmp = Tmp::new();
    for kind in ["vm.memory_reclaimed", "vm.preempted", "vm.memory_returned"] {
        ledger_append(tmp.path(), crate::memreclaim_common::rec(serde_json::json!({"kind": kind}))).unwrap();
    }
    let got = controller_ledger::replay(tmp.path());
    let parts = got.as_array().unwrap();
    assert_eq!(parts[0], serde_json::json!(3));
    let events: Vec<(String, i64)> = parts[1]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row[0].as_str().unwrap().to_string(), row[1].as_i64().unwrap()))
        .collect();
    assert_eq!(
        events,
        vec![
            ("vm.memory_reclaimed".to_string(), 1),
            ("vm.preempted".to_string(), 2),
            ("incident.memory_reclaim".to_string(), 2),
            ("vm.memory_returned".to_string(), 3),
        ]
    );
}

// --- Cap headroom: reclaim pressure is judged against the parent cgroup cap too ---
fn write_cap(d: &std::path::Path, max_value: &str, anon_mib: i64, kernel_mib: i64) {
    let mib = 1024 * 1024;
    write(&d.join("memory.max"), max_value);
    write(
        &d.join("memory.stat"),
        &format!("anon {}\nfile {}\nkernel {}\nshmem 0\n", anon_mib * mib, 999 * mib, kernel_mib * mib),
    );
}

#[test]
fn test_headroom_is_cap_minus_unreclaimable() {
    let d = Tmp::new();
    write_cap(d.path(), &(1184i64 * 1024 * 1024 * 1024).to_string(), 934 * 1024, 111 * 1024);
    let headroom = fleet_cap_headroom_mib(d.path()).unwrap().unwrap();
    assert!((headroom - 142336.0).abs() < 1e-6, "got {headroom}");
}

#[test]
fn test_uncapped_parent_has_no_cap_headroom() {
    let d = Tmp::new();
    write_cap(d.path(), "max", 10, 0);
    assert_eq!(fleet_cap_headroom_mib(d.path()).unwrap(), None);
}
