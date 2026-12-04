//! Reclaimer safety: a persisted ``preempting`` flag, the preemption in the VM's record,
//! per-fleet inventory isolation, the live config, the
//! ledger cursor read, and a fleet whose files reject writes.

mod memreclaim_common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use memreclaim_common::*;
use driver::memreclaim::errors::Error;
use driver::memreclaim::*;
use serde_json::{json, Value};

fn s() -> Settings {
    crate::memreclaim_common::platform_settings(&dict(r#"{"memoryReclaim": {"enabled": true, "floorMiB": 10000, "hysteresisMiB": 1000}}"#)).unwrap()
}

fn pressed() -> HostView {
    HostView::new(5000.0)
}

fn calm() -> HostView {
    HostView::new(50000.0)
}

fn view(vm_id: &str) -> VMView {
    let mut v = VMView::new("u1", vm_id, 256, 1024);
    v.overhead_mib = 64.0;
    v.resident_mib = Some(1000.0);
    v.agents = vec!["agent-a".to_string()];
    v.balloon_target_mib = Some(0);
    v.balloon_actual_mib = Some(0);
    v.guest_available_mib = Some(0.0);
    v.guest_oom_kills = Some(0);
    v
}

/// A reclaim asked 30 s ago (past the deadline).
fn overdue() -> driver::memreclaim::state::Pending {
    serde_json::from_str(r#"{"at": 970, "target": 768}"#).unwrap()
}

/// A persisted ``preempting`` flag no thread owns must not strand the VM.
#[test]
fn test_flag_left_by_a_dead_reclaimer_is_cleared_and_the_vm_handled() {
    let stranded = ViewRef::new(view("vm-0").with(|v| {
        v.balloon_target_mib = Some(768);
        v.balloon_actual_mib = Some(60);
        v.state = VmState { preempting: true, pending: Some(overdue()), ..Default::default() };
    }));
    let mut r = rig(&s(), pressed());
    r.set_views(&[stranded]);
    assert_eq!(kinds(&r.pass()), ["preempt"]);
    assert_eq!(r.records("vm.preempted").len(), 1);
    assert!(!r.saved("vm-0").preempting);
}

/// A VM whose restart is still running in this process is skipped by the next pass.
#[test]
fn test_only_a_live_thread_of_this_process_marks_a_vm_preempting() {
    let busy = ViewRef::new(view("vm-0").with(|v| {
        v.balloon_target_mib = Some(768);
        v.balloon_actual_mib = Some(60);
        v.state = VmState { pending: Some(overdue()), ..Default::default() };
    }));
    let mut r = rig(&s(), pressed());
    r.set_views(&[busy]);
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    *lock(&r.vmm.ready) = Some(Box::new(move || {
        let _ = lock(&wait).recv();
        Ok(())
    }));
    let views = r.views.clone();
    assert_eq!(kinds(&r.reclaimer.pass(r.now, r.host.clone(), views.clone()).unwrap()), ["preempt"]);
    // The restart waits for its VM to become ready: the VM is busy.
    assert!(r.reclaimer.pass(r.now + 2.0, r.host.clone(), views).unwrap().is_empty());
    release.send(()).unwrap();
    r.reclaimer.finish();
    assert_eq!(r.records("vm.preempted").len(), 1);
}

#[test]
fn test_saved_state_never_persists_the_flag() {
    let tmp = Tmp::new();
    let v = view("vm-0").with(|v| {
        v.work = Some(tmp.path().to_path_buf());
        v.state = VmState { preempting: true, preemptions: 2, ..Default::default() };
    });
    save_state(&v, true).unwrap();
    let saved = read_json(&tmp.path().join("vms/vm-0/memory.json"));
    assert_eq!(saved, json!({"preemptions": 2, "vmm": null}));
}

/// A preemption still recorded by a reclaimer that stopped mid-restart is over on the
/// first pass, so recovery boots the VM it left stopped; later passes leave the record
/// alone (a thread of this process owns a preemption then).
#[test]
fn test_first_pass_ends_preemptions_left_by_a_previous_process() {
    let mut r = rig(&s(), calm());
    let until = |r: &Rig| resources::vms::record::read(&r.work(), "vm-0").unwrap().preempting_until;
    let later = driver::memreclaim::system::now() + 600.0;
    resources::vms::record::update(&r.work(), "vm-0", |held| Ok(held.preempting_until = Some(later))).unwrap();
    let v = ViewRef::new(view("vm-0").with(|v| v.state = VmState { preempting: true, ..Default::default() }));
    r.set_views(&[v]);
    r.pass();
    assert_eq!(until(&r), None);
    resources::vms::record::update(&r.work(), "vm-0", |held| Ok(held.preempting_until = Some(later))).unwrap();
    r.pass();
    assert_eq!(until(&r), Some(later));
}

/// A restart under a fleet run: whether the VM's record said it was preempted, as the
/// start and then as ready saw it.
fn restart(r: &mut Rig) -> (Arc<Mutex<Vec<String>>>, std::path::PathBuf) {
    let work = r.work();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (at_start, started) = (work.clone(), seen.clone());
    *lock(&r.vmm.start) = Some(Box::new(move |balloon_mib| {
        let current = resources::vms::record::read(&at_start, "vm-0").unwrap().preempting(driver::memreclaim::system::now());
        lock(&started).push(format!("start current={current} boots={balloon_mib}"));
        Ok(())
    }));
    (seen, work)
}

fn preempting(work: &std::path::Path) -> Option<f64> {
    resources::vms::record::read(work, "vm-0").unwrap().preempting_until
}

fn overdue_vm() -> ViewRef {
    ViewRef::new(view("vm-0").with(|v| {
        v.balloon_target_mib = Some(768);
        v.balloon_actual_mib = Some(60);
        v.state = VmState { pending: Some(overdue()), ..Default::default() };
    }))
}

/// The VM is recorded as preempted until the restarted VM is ready.
#[test]
fn test_preemption_is_recorded_through_the_restart_and_ends_once_ready() {
    let mut r = rig(&s(), pressed());
    let (seen, work) = restart(&mut r);
    let (at_ready, readied) = (work.clone(), seen.clone());
    *lock(&r.vmm.ready) = Some(Box::new(move || {
        lock(&readied).push(format!("ready {}", preempting(&at_ready).is_some()));
        Ok(())
    }));
    r.set_views(&[overdue_vm()]);
    r.pass();
    assert_eq!(*lock(&seen), ["start current=true boots=768", "ready true"]);
    assert_eq!(preempting(&work), None);
    let restarted = &r.records("vm.preempted")[0];
    assert_eq!(restarted["restart"]["sync_confirmed"], json!(true));
}

/// A failed restart ends the preemption too: the exit is ordinary recovery's.
#[test]
fn test_failed_restart_ends_the_preemption() {
    let mut r = rig(&s(), pressed());
    let (_, work) = restart(&mut r);
    *lock(&r.vmm.ready) = Some(Box::new(|| Err(Error::control("VM vm-0 did not become ready"))));
    r.set_views(&[overdue_vm()]);
    r.pass();
    assert_eq!(preempting(&work), None);
    assert!(text(&r.records("vm.preempt_failed")[0], "error").contains("did not become ready"));
}

/// A preemption refused before it starts (the fleet stopped) records none.
#[test]
fn test_deferred_preemption_records_none() {
    let mut r = rig(&s(), pressed());
    let (seen, work) = restart(&mut r);
    let vm = overdue_vm();
    r.set_views(&[vm.clone()]);
    let stopped = r.tmp.path().join("projects/stopped"); // nothing of it runs
    std::fs::create_dir_all(stopped.join("runtime")).unwrap();
    vm.get().work = Some(stopped.clone());
    r.pass();
    let failed = ledger_tail(&stopped, 10).unwrap();
    assert!(text(&failed[0], "error").contains("no longer running"));
    assert!(preempting(&stopped).is_none() && preempting(&work).is_none());
    assert!(lock(&seen).is_empty());
}

// --- Inventory ---
/// A node with fleets placed in its resource ledger; each fleet's VM runs (this test's
/// process), holds what its cgroup says and answers on its VMM socket.
struct Node {
    tmp: Tmp,
    guests: Vec<Guest>,
}

impl Node {
    fn new() -> Node {
        Node { tmp: Tmp::new(), guests: Vec::new() }
    }

    /// A running fleet ``uid`` with one VM holding ``resident`` MiB.
    fn fleet(&mut self, uid: &str, resident: i64) -> Value {
        let root = self.tmp.path();
        let work = root.join("projects").join(uid);
        let socket = root.join("vmm").join(format!("{uid}.sock"));
        let group = root.join("cg").join(uid);
        write(&group.join("memory.stat"), &format!("anon {}\n", resident * 1024 * 1024));
        vm_record(&work, "vm-0", Some(serde_json::to_value(me()).unwrap()), Some(booted(&socket, &group)));
        running(&work, uid, "vm-0");
        self.guests.push(guest(&socket));
        json!({"work": work, "vms": [{"id": "vm-0", "memoryMiB": 256, "memoryLimitMiB": 1024}], "resources": {"memoryMiB": 2048}})
    }

    fn inventory(&self, allocations: Value) -> Vec<VMView> {
        let root = self.tmp.path();
        place(root, allocations);
        let config = rec(json!({"hostRoot": root}));
        inventory(&env(root, Arc::default()), &config, root).unwrap().iter().map(ViewRef::snapshot).collect()
    }
}

#[test]
fn test_failed_recovery_vm_remains_measured_but_is_not_a_reclaim_victim() {
    let mut node = Node::new();
    let good = node.fleet("good", 900);
    // The recovery gates the controller mirrors for the host.
    write(&node.tmp.path().join("fleet-control/good/recovery-gates.json"), r#"{"blocked_vms": ["vm-0"]}"#);
    let views = node.inventory(json!({"good": good}));
    assert_eq!(views.len(), 1);
    assert!(views[0].alive);
    assert_eq!(views[0].resident_mib, Some(900.0));
    assert!(!views[0].running);
}

/// The reclaimer read a missing vmmOverheadMiB as 0 where placement, enforcement
/// (the VM's memory.min) and the resource manager charge 64 MiB.
#[test]
fn test_a_record_without_its_own_overhead_is_charged_placements() {
    let mut node = Node::new();
    let good = node.fleet("good", 100);
    let views = node.inventory(json!({"good": good}));
    assert_eq!(views[0].overhead_mib, 64.0);
    assert!(views[0].running);
}

/// Read before the VMM statistics, a guest filling its guarantee meanwhile was counted
/// at its old size.
#[test]
fn test_what_a_vm_holds_is_read_after_its_vmm_answered() {
    let mut node = Node::new();
    let good = node.fleet("good", 100);
    let stat = node.tmp.path().join("cg/good/memory.stat");
    *lock(&node.guests[0].on_get) = Some(Box::new(move || write(&stat, &format!("anon {}\n", 250 * 1024 * 1024))));
    let views = node.inventory(json!({"good": good}));
    assert_eq!(views[0].resident_mib, Some(250.0));
}

#[test]
fn test_one_bad_allocation_skips_only_its_fleet() {
    let mut node = Node::new();
    let good = node.fleet("good", 900);
    let views = node.inventory(json!({
        "bad1": {"vms": [], "resources": {}},
        "bad2": {"work": "/nonexistent", "vms": [{"id": "x"}], "resources": {"memoryMiB": 1}},
        "good": good,
    }));
    let ids: Vec<(String, String)> = views.iter().map(|v| (v.uid.clone(), v.vm_id.clone())).collect();
    assert_eq!(ids, [("good".to_string(), "vm-0".to_string())]);
}

/// A stopped fleet keeps only its network lease (no VMs): not a bad record.
#[test]
fn test_a_network_lease_left_after_a_stop_is_not_a_bad_record() {
    let mut node = Node::new();
    let good = node.fleet("good", 900);
    let views = node.inventory(json!({
        "lease": {"vms": [], "resources": {"cpu": 0, "memoryMiB": 0, "vms": 0}, "slot": 3, "work": "/nonexistent", "networkPending": true},
        "good": good,
    }));
    let ids: Vec<(String, String)> = views.iter().map(|v| (v.uid.clone(), v.vm_id.clone())).collect();
    assert_eq!(ids, [("good".to_string(), "vm-0".to_string())]);
}

/// A failed statistics read is not a VM without a balloon: a refusal (4xx) is, an
/// unreachable VMM or a 5xx is unknown this pass.
#[test]
fn test_stats_read_failure_is_not_a_missing_balloon() {
    let stats_failed = |status: Option<u16>| {
        let mut node = Node::new();
        let good = node.fleet("good", 900);
        match status {
            Some(status) => *lock(&node.guests[0].stats) = (status, json!({})),
            None => std::fs::remove_file(node.tmp.path().join("vmm/good.sock")).unwrap(),
        }
        let views = node.inventory(json!({"good": good}));
        (views[0].stats_failed, views[0].balloon_actual_mib)
    };
    assert_eq!(stats_failed(None), (true, None));
    assert_eq!(stats_failed(Some(400)), (false, None));
    assert_eq!(stats_failed(Some(503)), (true, None));
}

/// run_forever swaps the reclaimer's config every pass.
#[test]
fn test_the_reclaimer_follows_its_live_config() {
    let tmp = Tmp::new();
    let r = Reclaimer::new(rec(json!({"hostRoot": tmp.str(), "kernel": "/old"})), env(tmp.path(), Arc::default())).unwrap();
    r.set_config(rec(json!({"hostRoot": tmp.str(), "kernel": "/new"})));
    assert_eq!(r.config()["kernel"], json!("/new"));
}

/// A null or torn node state (written without fsync) does not stop the reclaimer at start.
#[test]
fn a_null_or_torn_state_file_does_not_stop_the_reclaimer() {
    let tmp = Tmp::new();
    let state = tmp.path().join("memreclaim/state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    for text in ["null", "{\"pressure\": tr", "{\"pressure\": true, \"since\": 5"] {
        std::fs::write(&state, text).unwrap();
        Reclaimer::new(rec(json!({"hostRoot": tmp.str()})), env(tmp.path(), Arc::default())).expect(text);
    }
}

/// A ledger of ``count`` records as ledger_append writes them (without its
/// per-record fsyncs, which make long ledgers slow to build).
fn write_ledger(work: &Path, count: i64) {
    let folder = work.join("runtime/memory");
    let mut lines = String::new();
    for seq in 1..=count {
        lines += &format!("{{\"seq\": {seq}, \"kind\": \"vm.memory_reclaimed\"}}\n");
    }
    write(&folder.join("ledger.jsonl"), &lines);
    write(&folder.join("seq.json"), &format!("{{\"seq\": {count}}}"));
}

fn seqs(records: &[driver::memreclaim::ledger::Record]) -> Vec<i64> {
    records.iter().map(|r| r["seq"].as_i64().unwrap()).collect()
}

// --- Ledger ---
/// Verifies that sequence numbers continue monotonically past the highest record
/// in `ledger.jsonl` even if `seq.json` lags behind or is missing after a crash.
#[test]
fn test_seq_is_not_reused_after_a_crash_between_ledger_and_counter() {
    let work = Tmp::new();
    for _ in 0..3 {
        ledger_append(work.path(), rec(json!({"kind": "vm.memory_reclaimed"}))).unwrap();
    }
    // Crash after the ledger line, before seq.json: the counter lags.
    write(&work.path().join("runtime/memory/seq.json"), r#"{"seq": 2}"#);
    assert_eq!(ledger_append(work.path(), rec(json!({"kind": "vm.preempted"}))).unwrap()["seq"], json!(4));
    // Counter lost entirely.
    std::fs::remove_file(work.path().join("runtime/memory/seq.json")).unwrap();
    assert_eq!(ledger_append(work.path(), rec(json!({"kind": "vm.preempted"}))).unwrap()["seq"], json!(5));
    assert_eq!(seqs(&ledger_tail(work.path(), LEDGER_TAIL).unwrap()), [1, 2, 3, 4, 5]);
}

#[test]
fn test_a_torn_last_line_is_not_extended() {
    let work = Tmp::new();
    ledger_append(work.path(), rec(json!({"kind": "a"}))).unwrap();
    let path = work.path().join("runtime/memory/ledger.jsonl");
    let torn = std::fs::read_to_string(&path).unwrap() + "{\"seq\": 2, \"kind\": \"to";
    std::fs::write(&path, torn).unwrap();
    let record = ledger_append(work.path(), rec(json!({"kind": "b"}))).unwrap();
    assert_eq!(record["seq"], json!(2));
    let got: Vec<(i64, String)> =
        ledger_tail(work.path(), LEDGER_TAIL).unwrap().iter().map(|r| (r["seq"].as_i64().unwrap(), r["kind"].as_str().unwrap().to_string())).collect();
    assert_eq!(got, [(1, "a".to_string()), (2, "b".to_string())]);
}

/// Regression: more than 200 records between two observations.
#[test]
fn test_cursor_read_loses_nothing_beyond_the_tail() {
    let work = Tmp::new();
    write_ledger(work.path(), 649);
    assert_eq!(ledger_append(work.path(), rec(json!({"kind": "vm.preempted"}))).unwrap()["seq"], json!(650));
    assert_eq!(ledger_tail(work.path(), LEDGER_TAIL).unwrap().len(), 200);
    let first = ledger_since(work.path(), 0, LEDGER_PAGE).unwrap();
    assert_eq!(seqs(&first), (1..=500).collect::<Vec<_>>());
    let rest = ledger_since(work.path(), *seqs(&first).last().unwrap(), LEDGER_PAGE).unwrap();
    assert_eq!(seqs(&rest), (501..=650).collect::<Vec<_>>());
    assert!(ledger_since(work.path(), 650, LEDGER_PAGE).unwrap().is_empty());
    assert!(ledger_since(&work.path().join("missing"), 0, LEDGER_PAGE).unwrap().is_empty());
}


// --- Full-quota fleets ---
/// When one fleet's disk quota fills and rejects writes with ENOSPC, reclaim passes
/// on other fleets must keep running. One fleet's files must cost only that fleet.
#[test]
fn test_a_fleet_whose_files_reject_writes_does_not_stop_the_pass() {
    let mut r = rig(&s(), calm());
    let pending = || state(r#"{"pending": {"target": 512, "at": 0.0, "resident_before": 900}}"#);
    let held = |vm_id: &str| {
        view(vm_id).with(|v| {
            v.balloon_target_mib = Some(512);
            v.balloon_actual_mib = Some(512);
            v.state = pending();
        })
    };
    // The full fleet's directory takes no new files.
    let full = r.tmp.path().join("projects/full");
    let broken = ViewRef::new(held("vm-full").with(|v| {
        v.uid = "full".to_string();
        v.work = Some(full.clone());
    }));
    let healthy = ViewRef::new(held("vm-ok"));
    r.set_views(&[broken, healthy.clone()]);
    write(&full.join("vms/vm-full/memory.json"), "{}");
    write(&full.join("runtime/memory/ledger.jsonl"), "");
    std::fs::create_dir_all(full.join("vms/vm-full/memory.json.tmp")).unwrap(); // the staging file cannot be written
    let ledger = full.join("runtime/memory/ledger.jsonl");
    let mut readonly = std::fs::metadata(&ledger).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut readonly, 0o444);
    std::fs::set_permissions(&ledger, readonly).unwrap();
    r.pass(); // must not raise: the full fleet costs only its own VM
    assert!(r.saved("vm-ok").pending.is_none());
    assert_eq!(r.records("vm.memory_reclaimed").iter().map(|rec| text(rec, "vm")).collect::<Vec<_>>(), ["vm-ok"]);
}

/// Reclaim state is about one VMM. A reclaim asked of the previous VMM is not this
/// one's: its deadline would kill the new one at once.
#[test]
fn test_in_flight_state_of_another_vmm_is_dropped() {
    let tmp = Tmp::new();
    let work = tmp.path().join("projects/f");
    let root = work.join("vms/vm-0");
    let old = r#"{"pid": 11, "start_ticks": "100"}"#;
    let new = r#"{"pid": 12, "start_ticks": "200"}"#;
    write(&root.join("memory.json"), &format!(r#"{{"pending": {{"at": 1.0, "target": 768}}, "preemptions": 2, "vmm": {old}}}"#));
    let allocation: Allocation = serde_json::from_value(json!({
        "work": work, "vms": [{"id": "vm-0", "memoryMiB": 256, "memoryLimitMiB": 1024}],
    }))
    .unwrap();
    let mut views = Vec::new();
    for (identity, kept) in [(old, true), (new, false)] {
        vm_record(&work, "vm-0", Some(serde_json::from_str(identity).unwrap()), None);
        views = fleet_inventory("u1", allocation.clone(), tmp.path(), 64.0).unwrap();
        let v = views[0].get();
        assert_eq!(v.state.pending.is_some(), kept);
        assert_eq!(v.state.preemptions, 2);
    }
    save_state(&views[0].get(), true).unwrap();
    assert_eq!(read_json(&root.join("memory.json")), json!({"preemptions": 2, "vmm": json(new)}));
}
