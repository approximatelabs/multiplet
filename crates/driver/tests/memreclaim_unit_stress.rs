//! The reclaimer under pressure: guarantees hold, a VM that will not give memory back
//! in time is killed once and then stays at its guarantee, burst is lent only from what
//! the node has, and every OOM is reported with its cause. Passes on a temporary node,
//! and two loops that simulate guests filling memory on a host that runs short.

mod memreclaim_common;

use std::sync::Arc;

use memreclaim_common::*;
use serde_json::{Map, Value};
use driver::memreclaim::system::{oom_score_vm, OOM_SCORE_HARNESS, OOM_SCORE_VM};
use driver::memreclaim::*;

const MIB: i64 = 1024 * 1024;

fn s() -> Settings {
    crate::memreclaim_common::platform_settings(&dict(r#"{"memoryReclaim": {"enabled": true, "floorMiB": 10000, "hysteresisMiB": 1000}}"#)).unwrap()
}

fn pressed() -> HostView {
    HostView::new(5000.0) // short 10000 + 1000 - 5000 = 6000 MiB
}

fn calm() -> HostView {
    HostView::new(50000.0)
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

fn pid(n: i64) -> Option<kernel::process::Identity> {
    Some(kernel::process::Identity { pid: n, start_ticks: "1".into(), boot_id: None })
}

/// A VM (guarantee ``guarantee``, limit ``limit``) whose guest holds ``used`` MiB of a
/// ``grant`` MiB grant, its balloon where it was asked to be.
fn burster(vm_id: &str, used: f64, grant: i64, guarantee: i64, limit: i64) -> VMView {
    let mut v = view(vm_id, used + 64.0);
    v.guarantee_mib = guarantee;
    v.limit_mib = limit;
    v.balloon_target_mib = Some(limit - grant);
    v.balloon_actual_mib = Some(limit - grant);
    v.process_identity = pid(1);
    v
}

/// A reclaimer on a temporary node, the host calm, ``now`` 1000.
fn looped() -> Rig {
    rig(&s(), calm())
}

fn targets(actions: &[Action]) -> Vec<(String, String, i64)> {
    kind_vm_targets(actions)
}

// --------------------------------------------------------------------------- //
// One reclaim action: balloons back toward the guarantee, most burst first
// --------------------------------------------------------------------------- //
/// The shortfall is larger than all burst together: every bursting VM goes back to
/// its guarantee and no further; a VM without burst is never touched.
#[test]
fn test_no_vm_goes_below_its_guarantee_however_short_the_host_is() {
    let mut r = rig(&s(), HostView::new(100.0));
    let fixed = ViewRef::new(view("fixed", 600.0).with(|v| v.limit_mib = 256));
    let a = ViewRef::new(burster("a", 3000.0, 4096, 512, 4096));
    let b = ViewRef::new(burster("b", 1500.0, 2048, 1024, 2048));
    r.set_views(&[fixed, a, b]);
    let actions = r.pass();
    assert_eq!(targets(&actions), [("inflate".into(), "a".into(), 4096 - 512), ("inflate".into(), "b".into(), 2048 - 1024)]);
    // The balloons are set side by side: the order they finish in is not the property.
    let applied = r.balloons();
    assert_eq!(applied, [balloon("a", 3584), balloon("b", 1024)]);
}

/// A 1 GiB shortfall takes it from the VM with the most burst in use, not a share of every VM.
#[test]
fn test_the_vm_with_the_most_burst_gives_first_and_only_what_is_short() {
    let mut r = rig(&s(), HostView::new(9000.0)); // 2000 MiB short
    let big = ViewRef::new(burster("big", 3000.0, 4096, 512, 4096));
    let small = ViewRef::new(burster("small", 900.0, 1024, 512, 4096));
    r.set_views(&[small, big]);
    let actions = r.pass();
    assert_eq!(targets(&actions), [("inflate".into(), "big".into(), 4096 - 1000)]); // keeps 3000 - 2000
}

/// A reclaim that landed is reported once; its agents are told only when it took
/// memory the guest was using.
#[test]
fn test_a_reclaim_that_landed_is_recorded_and_told() {
    let mut r = rig(&s(), HostView::new(9000.0));
    let vm = ViewRef::new(burster("vm-0", 3000.0, 4096, 512, 4096));
    r.set_views(&[vm.clone()]);
    r.pass();
    assert_eq!(vm.get().state.pending.as_ref().unwrap().target, 3096);
    {
        let mut v = vm.get();
        v.balloon_actual_mib = Some(3096);
        v.balloon_target_mib = Some(3096);
        v.resident_mib = Some(1000.0 + 64.0);
    }
    r.set_host(calm());
    r.advance(2.0);
    r.pass();
    let records = r.records("vm.memory_reclaimed");
    assert_eq!(records.len(), 1);
    assert_eq!(num(&records[0], "reclaimed_mib"), 2000.0);
    let told: Vec<String> = r.messages().into_iter().map(|(target, _)| target).collect();
    assert_eq!(told, ["agent-vm-0"]);
    assert_eq!(records[0]["message"], r.messages()[0].1);
    assert!(vm.get().state.pending.is_none());
    assert_eq!(vm.get().state.reclaims, 1);
}

// --------------------------------------------------------------------------- //
// The deadline: kill and restart at the guarantee, once
// --------------------------------------------------------------------------- //
fn stubborn() -> ViewRef {
    // Asked back to its guarantee at 990; its balloon has not moved.
    ViewRef::new(burster("vm-0", 3000.0, 512, 512, 4096).with(|v| {
        v.balloon_actual_mib = Some(200);
        v.state = state(r#"{"pending": {"at": 990, "target": 3584}}"#);
    }))
}

#[test]
fn test_a_vm_that_does_not_give_memory_back_in_time_is_killed_while_the_host_is_short() {
    let mut r = rig(&s(), pressed());
    let vm = stubborn();
    r.set_views(&[vm.clone()]);
    assert!(r.pass().is_empty()); // 10 s in: within reclaim.deadline_s (20)
    r.advance(10.0);
    assert_eq!(kinds(&r.pass()), ["preempt"]);
    let killed = r.records("vm.preempted");
    assert_eq!(killed.len(), 1);
    assert_eq!(killed[0]["restarted_balloon_mib"], 3584);
    assert!(r.balloons().is_empty());
    assert_eq!(vm.get().state.preemptions, 1);
}

#[test]
fn test_past_the_deadline_with_the_shortfall_gone_the_balloon_is_held_not_the_vm_killed() {
    let mut r = rig(&s(), calm());
    let vm = stubborn();
    r.set_views(&[vm.clone()]);
    r.advance(30.0);
    let actions = r.pass();
    // Held where the balloon got (actual 200): the grant it kept.
    assert_eq!(targets(&actions), [("hold".into(), "vm-0".into(), 200)]);
    assert!(r.records("vm.preempted").is_empty());
    assert_eq!(r.balloons(), [balloon("vm-0", 200)]);
    assert!(vm.get().state.pending.is_none());
}

/// SR-06: no VM is killed twice for the same cause. Killed once (reclaim.restart_limit
/// 1), it is lent nothing more however idle the host; with a higher limit it is.
#[test]
fn test_a_vm_killed_restart_limit_times_stays_at_its_guarantee() {
    let killed = |preemptions: i64| {
        ViewRef::new(burster("vm-0", 512.0, 512, 512, 4096).with(|v| {
            v.state = VmState { preemptions, ..VmState::default() };
        }))
    };
    let mut r = looped();
    r.set_views(&[killed(1)]);
    assert!(r.pass().is_empty());
    let mut r = looped();
    let mut raised = (*multiplet_config::get()).clone();
    raised.reclaim.restart_limit = 2;
    multiplet_config::set_thread(Arc::new(raised));
    r.set_views(&[killed(1)]);
    assert_eq!(targets(&r.pass()), [("deflate".into(), "vm-0".into(), 0)]);
}

// --------------------------------------------------------------------------- //
// Lending: only from what the node has, never while something waits
// --------------------------------------------------------------------------- //
#[test]
fn test_a_vm_using_its_grant_is_lent_up_to_its_limit_and_an_idle_one_is_not() {
    let mut r = looped();
    let full = ViewRef::new(burster("full", 500.0, 512, 512, 4096));
    let idle = ViewRef::new(burster("idle", 100.0, 512, 512, 4096));
    r.set_views(&[full, idle]);
    assert_eq!(targets(&r.pass()), [("deflate".into(), "full".into(), 0)]);
    assert_eq!(r.records("vm.memory_returned").len(), 1);
}

#[test]
fn test_nothing_is_lent_while_a_start_waits_or_free_memory_is_low() {
    let full = || ViewRef::new(burster("full", 500.0, 512, 512, 4096));
    let mut r = looped();
    demand(r.tmp.path(), 1024);
    r.set_views(&[full()]);
    assert!(r.pass().is_empty());
    // Above the floor, but within the hysteresis band.
    let mut r = rig(&s(), HostView::new(10500.0));
    r.set_views(&[full()]);
    assert!(r.pass().is_empty());
}

/// Where grants are kept, lending stays within the pool's room, and a waiting fleet's
/// shortfall is first taken from grant VMs are not using (silently).
#[test]
fn test_the_pool_bounds_lending_and_a_waiting_fleet_takes_unused_grant_first() {
    use driver::memreclaim::decide::{decide, Node, Step, Why};
    let s = s();
    let full = burster("full", 500.0, 512, 512, 4096);
    let node = Node { pool_room_mib: 1000.0, host_spare_mib: f64::INFINITY, now: 1000.0, deadline_s: s.deadline_s, ..Node::default() };
    assert_eq!(decide(&node, &[decision_vm(&full, &s)]), [Step::Grant { vm: 0, grant_mib: 1512, why: Why::Lend }]);

    let idle = burster("idle", 600.0, 4096, 512, 4096); // 3496 unused
    let busy = burster("busy", 4000.0, 4096, 512, 4096);
    let owed = Node { owed_mib: 1500.0, now: 1000.0, deadline_s: s.deadline_s, ..Node::default() };
    let vms = [decision_vm(&idle, &s), decision_vm(&busy, &s)];
    assert_eq!(decide(&owed, &vms), [Step::Grant { vm: 0, grant_mib: 4096 - 1500, why: Why::Reclaim }]);
}

// --------------------------------------------------------------------------- //
// Pressure regressions: guests filling memory on a host that runs short
// --------------------------------------------------------------------------- //
/// Host of ``total`` MiB; each guest wants ``want`` MiB and grows toward it by 400 MiB
/// a pass within its grant; balloons land at once unless ``stuck`` names the VM.
struct Sim {
    total: f64,
    want: Vec<f64>,
    used: Vec<f64>,
    stuck: Option<usize>,
}

impl Sim {
    fn run(&mut self, r: &mut Rig, vms: &[ViewRef], passes: usize, check: &mut dyn FnMut(usize, &[ViewRef], f64)) {
        for pass in 0..passes {
            for (i, vm) in vms.iter().enumerate() {
                let mut v = vm.get();
                if v.state.preemptions > 0 && self.used[i] > v.guarantee_mib as f64 && Some(i) == self.stuck {
                    self.used[i] = v.guarantee_mib as f64; // restarted at its guarantee
                    v.balloon_target_mib = Some(v.burst_mib());
                    v.balloon_actual_mib = Some(v.burst_mib());
                }
                let grant = v.grant_mib() as f64;
                if Some(i) != self.stuck || v.state.preemptions > 0 {
                    self.used[i] = (self.used[i] + 400.0).min(self.want[i]).min(grant);
                    v.balloon_actual_mib = v.balloon_target_mib;
                } else {
                    self.used[i] = (self.used[i] + 400.0).min(self.want[i]);
                    v.balloon_actual_mib = Some(0); // its balloon gives nothing back
                }
                v.resident_mib = Some(self.used[i] + 64.0);
            }
            let resident: f64 = vms.iter().map(|vm| vm.get().resident_mib.unwrap()).sum();
            let available = self.total - resident;
            r.set_host(HostView::new(available));
            check(pass, vms, available);
            r.step(2.0);
        }
    }
}

/// Twelve 1/4 GiB VMs on a 24 GiB host each want 4 GiB: lending stops at what the host
/// has, the host comes back above its floor whenever it dips, and no guest is ever held
/// below its guarantee.
#[test]
fn test_guests_filling_their_limits_never_lose_their_guarantee_and_the_floor_holds() {
    let s = crate::memreclaim_common::platform_settings(&dict(r#"{"memoryReclaim": {"floorMiB": 4096, "hysteresisMiB": 1024}}"#)).unwrap();
    let mut r = rig(&s, calm());
    let vms: Vec<ViewRef> = (0..12).map(|i| ViewRef::new(burster(&format!("vm-{i}"), 200.0, 1024, 1024, 4096))).collect();
    r.set_views(&vms);
    let mut sim = Sim { total: 24576.0, want: vec![4096.0; 12], used: vec![200.0; 12], stuck: None };
    let mut lows = Vec::new();
    sim.run(&mut r, &vms, 60, &mut |pass, vms, available| {
        for vm in vms {
            let v = vm.get();
            assert!(v.grant_mib() >= v.guarantee_mib, "pass {pass}: {} granted {}", v.vm_id, v.grant_mib());
        }
        if pass >= 30 {
            lows.push(available);
        }
    });
    // Settled: the host never stays under its floor, and nobody was killed.
    assert!(lows.iter().all(|a| *a >= 4096.0 - 400.0 * 12.0), "{lows:?}");
    assert!(lows.iter().rev().take(5).any(|a| *a >= 4096.0), "{lows:?}");
    assert!(r.records("vm.preempted").is_empty());
    let granted: i64 = vms.iter().map(|vm| vm.get().grant_mib()).sum();
    assert!(granted as f64 <= 24576.0 - 4096.0 + 1024.0, "granted {granted}");
}

/// One guest's balloon never moves: it is killed once, restarted at its guarantee, and
/// never lent or killed again; every other guest keeps its guarantee throughout.
#[test]
fn test_a_stuck_guest_is_killed_once_and_the_others_keep_their_guarantees() {
    let s = crate::memreclaim_common::platform_settings(&dict(r#"{"memoryReclaim": {"floorMiB": 4096, "hysteresisMiB": 1024}}"#)).unwrap();
    let mut r = rig(&s, calm());
    let vms: Vec<ViewRef> = (0..6).map(|i| ViewRef::new(burster(&format!("vm-{i}"), 200.0, 1024, 1024, 4096))).collect();
    r.set_views(&vms);
    let mut sim = Sim { total: 12000.0, want: vec![4096.0; 6], used: vec![200.0; 6], stuck: Some(0) };
    sim.run(&mut r, &vms, 80, &mut |pass, vms, _| {
        for vm in vms.iter().skip(1) {
            let v = vm.get();
            assert!(v.grant_mib() >= v.guarantee_mib, "pass {pass}: {} granted {}", v.vm_id, v.grant_mib());
        }
    });
    let kills = r.records("vm.preempted");
    assert_eq!(kills.len(), 1, "{kills:?}");
    assert_eq!(text(&kills[0], "vm"), "vm-0");
    let v = vms[0].get();
    assert_eq!((v.state.preemptions, v.grant_mib()), (1, 1024)); // held at its guarantee
}

#[test]
fn test_grants_never_exceed_the_vm_pools_memory_max() {
    use resources::{host::Host, manager::{Manager, VmView}, system};
    use serde_json::json;

    let tmp = Tmp::new();
    let root = tmp.path();
    let work = root.join("projects/work");
    let identity = system::identity_value(std::process::id().into());
    memreclaim_common::vm_record(&work, "v", Some(identity.clone()), None);
    std::fs::create_dir_all(work.join("runtime")).unwrap();
    write(&root.join("vm-pool/memory.max"), &(1024 * MIB).to_string());
    let config = json!({
        "hostRoot": root.join("host"),
        "capacity": {"cpu": 4, "memoryMiB": 65536, "vms": 100},
        "hostReserveMiB": 8192,
        "vmOverheadMiB": 64,
        "memoryReclaim": {"enabled": true},
        "resourceContract": {"version": 1, "workerCpus": [0, 1, 2, 3], "harnessCpus": [4], "controlCpus": [5], "domainSize": 4}
    });
    // The node: its CPUs and RAM, and the service holding the pools in this directory.
    write(&root.join("sysfs-cgroup/cpuset.cpus.effective"), "0-255");
    write(&root.join("meminfo"), &format!("MemTotal: {} kB\n", 4u64 << 30));
    let layout = Host { vms_root: root.to_path_buf(), cg: root.join("vm-pool"), harness_cg: root.join("harness"),
        ..Host::under(&root.join("sysfs-cgroup"), &root.join("meminfo")) };
    for pool in [root.join("vm-pool"), root.join("harness")] { write(&pool.join("cgroup.procs"), ""); }
    let manager = Manager::new(config, layout).unwrap();
    let vm = json!({
        "id": "v", "resourceContract": 1, "cpuQuota": 0.5, "vcpu": 1, "cpuLimit": 1,
        "memoryMiB": 512, "memoryLimitMiB": 2048, "memoryGrantMiB": 512, "hostMemoryMiB": 576,
        "vmmOverheadMiB": 64, "pageCacheMiB": 64, "cgroup": root.join("cg"),
        "cpus": [0, 1, 2, 3], "memoryNodes": [0]
    });
    manager.replace(json!({"f": {"resourceContract": 1, "work": work, "vms": [vm],
        "resources": {"cpu": 0.5, "memoryMiB": 576, "vms": 1}}}).as_object().unwrap()).unwrap();
    let mut view = VmView::new("f", "v", 512, 2048, &work);
    view.process_identity = Some(identity);
    view.balloon_actual_mib = Some(1536);
    let error = manager.burst(&view, 1024, &mut || panic!("lent past the pool's cap")).unwrap_err();
    assert_eq!(error.kind, resources::Kind::BurstHeld);
}

/// The host OOM killer fired at 6.4 GiB MemAvailable, above the 6.0 GiB floor:
/// 6.2 GiB of it was page cache under multiplet.slice's memory.min.
#[test]
fn test_cache_protected_by_memory_min_is_not_available() {
    let root = Tmp::new();
    let meminfo = root.path().join("meminfo");
    write(&meminfo, &format!("MemTotal: 49000000 kB\nMemAvailable: {} kB\n", (6.4 * 1024.0 * 1024.0) as i64));
    let cgroups = root.path().join("cgroup");
    let slice = cgroups.join("multiplet.slice");
    write(&cgroups.join("user.slice/memory.min"), "0");
    write(&slice.join("memory.min"), &(29 * 1024 * MIB).to_string());
    write(&slice.join("memory.current"), &(30 * 1024 * MIB).to_string());
    write(
        &slice.join("memory.stat"),
        &format!("anon {}\nfile {}\n", (23.8 * 1024.0) as i64 * MIB, (6.2 * 1024.0) as i64 * MIB),
    );
    let (available, protected) = host_available_mib(&meminfo, &cgroups).unwrap();
    // 6.2 GiB of cache, of which 1 GiB (use above memory.min) can be reclaimed.
    assert!((available - (6.4 - 5.2) * 1024.0).abs() <= 1.0);
    assert!((protected - 5.2 * 1024.0).abs() <= 1.0);
    assert!(available < 6.0 * 1024.0);
    assert!(HostView::new(available).shortfall(&s().with_key("floorMiB", 6 * 1024)).1 > 0.0);
}

#[test]
fn test_the_score_follows_how_far_a_vm_is_over_its_guarantee() {
    assert_eq!(oom_score_vm(0.0, 0), OOM_SCORE_VM);
    assert_eq!(oom_score_vm(10.0, 768), OOM_SCORE_VM);
    assert_eq!(oom_score_vm(96.0, 768), 650);
    assert_eq!(oom_score_vm(768.0, 768), 1000);
    assert!(oom_score_vm(16.0, 768) - OOM_SCORE_VM > 400);
    assert!(OOM_SCORE_VM > OOM_SCORE_HARNESS);
}

/// Every VM had oom_score_adj 300: the kernel killed a well-behaved VM within
/// its guarantee while the bursting VMs ran on.
#[test]
fn test_the_reclaimer_sets_each_vms_score_when_it_changes() {
    let vmm = |_: &str| std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let score = |child: &std::process::Child| -> i64 {
        std::fs::read_to_string(format!("/proc/{}/oom_score_adj", child.id())).unwrap().trim().parse().unwrap()
    };
    let (mut a, mut b) = (vmm("within"), vmm("bursting"));
    let identity = |child: &std::process::Child| kernel::process::Identity::of(child.id().into());
    let mut r = looped();
    let within = ViewRef::new(view("within", 4000.0).with(|v| {
        v.guarantee_mib = 4096;
        v.limit_mib = 4096;
        v.process_identity = identity(&a);
    }));
    let bursting = ViewRef::new(view("bursting", 820.0).with(|v| v.process_identity = identity(&b)));
    r.set_views(&[within, bursting.clone()]);
    r.step(2.0);
    assert_eq!((score(&a), score(&b)), (100, 850));
    bursting.get().resident_mib = Some(320.0);
    r.step(2.0);
    assert_eq!(score(&b), 100);
    let _ = (a.kill(), b.kill(), a.wait(), b.wait());
}

fn guest_oom(r: &mut Rig, vm: VMView) -> Vec<Map<String, Value>> {
    let vm = ViewRef::new(vm);
    r.set_views(&[vm.clone()]);
    r.step(2.0);
    {
        let mut v = vm.get();
        v.guest_oom_kills = v.guest_oom_kills.map(|kills| kills + 1);
    }
    r.step(2.0);
    r.records("vm.guest_out_of_memory")
}

/// A guest killed its 30 GiB allocation at 2.9 GiB: no event, ledger entry or notice.
#[test]
fn test_a_guest_oom_at_the_ceiling_is_reported_and_told() {
    let mut r = looped();
    let vm = view("vm-0", 1100.0).with(|v| {
        v.guest_available_mib = Some(900.0);
        v.guest_total_mib = Some(1000.0);
    });
    let records = guest_oom(&mut r, vm);
    let got: Vec<(String, Value)> = records.iter().map(|rec| (text(rec, "cause"), rec["oom_kills"].clone())).collect();
    assert_eq!(got, [("ceiling".to_string(), serde_json::json!(1))]);
    let (target, text) = r.messages().last().cloned().unwrap();
    assert_eq!(target, "agent-vm-0");
    assert!(text.contains("1024 MiB limit"));
}

#[test]
fn test_balloon_statistics_carry_the_guests_total() {
    let tmp = Tmp::new();
    let socket = tmp.path().join("vm-0.sock");
    let vmm = guest(&socket);
    *lock(&vmm.stats) = (200, serde_json::json!({
        "target_mib": 0, "actual_mib": 0, "available_memory": 120 * MIB, "total_memory": 913 * MIB,
    }));
    let v = ViewRef::new(view("vm-0", 600.0).with(|v| v.socket = Some(socket)));
    read_balloon(&env(tmp.path(), Arc::default()), &v).unwrap();
    let v = v.get();
    assert_eq!((v.guest_total_mib, v.guest_available_mib), (Some(913.0), Some(120.0)));
}

#[test]
fn test_a_guest_oom_of_a_vm_held_at_its_guarantee_says_so() {
    let mut r = looped();
    let vm = burster("vm-0", 1000.0, 1024, 1024, 4096).with(|v| v.state = VmState { preemptions: 1, ..Default::default() });
    let causes: Vec<String> = guest_oom(&mut r, vm).iter().map(|rec| text(rec, "cause")).collect();
    assert_eq!(causes, ["held"]);
}

#[test]
fn test_a_guest_oom_while_a_reclaim_is_under_way_is_the_reclaims() {
    let mut r = looped();
    let vm = burster("vm-0", 3000.0, 1024, 1024, 4096).with(|v| {
        v.balloon_actual_mib = Some(300);
        v.state = state(r#"{"pending": {"at": 999, "target": 3072}}"#);
    });
    let causes: Vec<String> = guest_oom(&mut r, vm).iter().map(|rec| text(rec, "cause")).collect();
    assert_eq!(causes, ["reclaim"]);
}

