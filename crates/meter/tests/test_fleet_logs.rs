//! Per-fleet effects logs (docs/deletion.md): records are routed to their fleet's log, a
//! shared log of an earlier release is split once into folds that agree with it, and
//! erasing a fleet removes its directory after keeping its content-free totals.

use multiplet_meter::effects::{
    capture, fleets, fold, ingest,
    log::{self, EffectsLog},
    schema::{AgentRef, Effect, ModelCall, Reserved, VmResourceSample, VmUnit},
};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

const GONE: &str = "01900000-0000-7000-8000-00000000aa01";
const KEPT: &str = "01900000-0000-7000-8000-00000000aa02";
const MARKER: &str = "private-marker-5c1e";

fn key(id: &str) -> String {
    format!("projects/{id}")
}

fn started(id: &str, uid: &str) -> Vec<Effect> {
    let vm = VmUnit { id: "box".into(), cpu_units: 100.into(), memory_mib: 512.into() };
    vec![
        Effect::VmStarted { fleet: key(id), counter: format!("u:{uid}"), vms: vec![vm], uid: Some(uid.into()) },
        Effect::HarnessStarted { fleet: key(id), counter: format!("u:{uid}"), agents: vec![AgentRef::new(&format!("agent-{MARKER}"), "box")], uid: Some(uid.into()) },
        Effect::Ready { fleet: key(id), counter: format!("u:{uid}"), ready: true },
    ]
}

fn call(id: &str, n: u64) -> Effect {
    Effect::ModelCall(ModelCall {
        fleet: key(id), agent: format!("agent-{MARKER}"), request_id: format!("r{n}"), mark_ns: n, model: "m".into(),
        usage: true, input_tokens: 10, output_tokens: 3, latency_ns: 1_000_000, error: Some(format!("echo {MARKER}")),
        ..ModelCall::default()
    })
}

fn reserved(root: &Path, id: &str, uid: &str) -> Effect {
    Effect::Reserved(Reserved {
        uid: uid.into(), generation: 1.into(), slot: None, cpu: 1.0, memory_mib: 64.into(), vms: 1.into(),
        work: Some(root.join("projects").join(id).display().to_string()),
    })
}

fn samples(ids: &[&str]) -> Effect {
    Effect::ResourceSampleBatch {
        samples: ids.iter().map(|id| VmResourceSample { cpu_usage_ns: Some(5_000_000), memory_rss_bytes: Some(64 << 20), ..VmResourceSample::new(&key(id), "box") }).collect(),
        ticks: vec![],
    }
}

/// A node at `root` on a clock the test moves: (boot, monotonic ns).
fn clock(root: &Path, boot: &str, ns: &Arc<AtomicI64>) {
    let ns = ns.clone();
    log::use_clock(&capture::log_path(root), boot, Arc::new(move || ns.load(Ordering::SeqCst) as i128));
}

/// Every file under `dir` holding `needle`.
fn holding(dir: &Path, needle: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if std::fs::read(&path).unwrap().windows(needle.len()).any(|w| w == needle.as_bytes()) {
            out.push(path.display().to_string());
        }
    }
    out
}

/// The same counters, workspaces and reservations (offsets into a log differ by log).
fn same(a: &fold::Projection, b: &fold::Projection) {
    let maps = |p: &fold::Projection| {
        let mut works = p.works.clone();
        works.values_mut().for_each(|w| w.calls_from = None);
        serde_json::to_string(&(&p.fleets, &works, &p.reservations, &p.last_reservations)).unwrap()
    };
    assert_eq!(maps(a), maps(b));
}

#[test]
fn records_go_to_their_fleets_log() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut effects = started(GONE, "ugone");
    effects.extend(started(KEPT, "ukept"));
    effects.extend([samples(&[GONE, KEPT]), call(GONE, 1), reserved(root, KEPT, "ukept")]);
    ingest::append(root, &effects).unwrap();
    let gone = std::fs::read_to_string(fleets::log_of(root, GONE)).unwrap();
    let kept = std::fs::read_to_string(fleets::log_of(root, KEPT)).unwrap();
    assert!(gone.contains(GONE) && !gone.contains(KEPT) && gone.contains(MARKER));
    assert!(kept.contains(KEPT) && !kept.contains(GONE) && kept.contains("\"reserved\""));
    assert!(!std::fs::read_to_string(capture::log_path(root)).unwrap_or_default().contains("projects/"), "the node log names no fleet");
    let p = multiplet_meter::execution_meter::projection(root).unwrap().snapshot();
    assert!(p.fleets.contains_key(&fold::key(&key(GONE), "u:ugone")) && p.fleets.contains_key(&fold::key(&key(KEPT), "u:ukept")));
    assert!(p.reservations.contains_key("ukept"));
}

/// A shared log of an earlier release, with two fleets across a reboot, is split once:
/// each fleet's log folds from zero to its saved fold, the union equals the shared fold,
/// and the node log keeps no fleet's record.
#[test]
fn a_shared_log_is_split_into_folds_that_agree_with_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ns = Arc::new(AtomicI64::new(1_000_000_000));
    clock(root, "boot-a", &ns);
    let shared = capture::log_path(root);
    let writer = EffectsLog::for_path(&shared, false);
    let tick = |n: i64| ns.fetch_add(n, Ordering::SeqCst);
    let mut both = started(GONE, "ugone");
    both.extend(started(KEPT, "ukept"));
    writer.append(&both).unwrap();
    writer.append(&[reserved(root, GONE, "ugone"), reserved(root, KEPT, "ukept")]).unwrap();
    for n in 0..20 {
        tick(1_000_000_000);
        writer.append(&[call(GONE, n), samples(&[GONE, KEPT]), Effect::Heartbeat]).unwrap();
    }
    writer.append(&[Effect::Released { uid: "ugone".into() }]).unwrap();
    // The node restarts: both incarnations close at the last instant of boot-a.
    tick(5_000_000_000);
    clock(root, "boot-b", &Arc::new(AtomicI64::new(10)));
    writer.append(&started(KEPT, "ukept")).unwrap();
    let mut saved = fold::Folder::new(&shared, Some(&root.join(fleets::NODE_FOLD))).unwrap();
    let whole = saved.catch_up().unwrap().snapshot();
    saved.save().unwrap();

    assert!(fleets::needs_split(root));
    assert!(fleets::split(root).unwrap());
    assert!(!fleets::needs_split(root));
    assert!(!fleets::split(root).unwrap(), "once");
    let node_log = std::fs::read_to_string(&shared).unwrap();
    assert!(!node_log.contains("projects/") && !node_log.contains(MARKER), "the node log keeps no fleet's record");
    for id in [GONE, KEPT] {
        let saved = fold::decode(&std::fs::read(fleets::dir(root, id).join("fold.json")).unwrap()).unwrap();
        let mut scratch = fold::replay(&fleets::log_of(root, id)).unwrap();
        scratch.ignored = 0.into();
        assert_eq!(fold::encode(&saved), fold::encode(&scratch), "{id}: the cut fold is its log's fold");
    }
    multiplet_meter::execution_meter::clear_cache(root);
    let union = multiplet_meter::execution_meter::projection(root).unwrap().snapshot();
    same(&union, &whole);
    let gone = fold::usage(&union, &fold::key(&key(GONE), "u:ugone"), "boot-b", 0).unwrap();
    assert!(!gone.running && gone.active_ns == 20_000_000_000i64.into(), "closed at the last frame of boot-a: {gone:?}");
}

/// Erasing a fleet removes its directory and nothing else; its content-free totals stay.
#[test]
fn erasing_a_fleet_removes_its_directory_and_keeps_its_totals() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ns = Arc::new(AtomicI64::new(1_000_000_000));
    clock(root, "boot-a", &ns);
    let mut both = started(GONE, "ugone");
    both.extend(started(KEPT, "ukept"));
    ingest::append(root, &both).unwrap();
    for n in 0..5 {
        ns.fetch_add(1_000_000_000, Ordering::SeqCst);
        ingest::append(root, &[call(GONE, n), call(KEPT, n), samples(&[GONE, KEPT])]).unwrap();
    }
    let stop = |id: &str, uid: &str| vec![
        Effect::HarnessExited { fleet: key(id), counter: format!("u:{uid}"), cause: "stopped".into() },
        Effect::VmExited { fleet: key(id), counter: format!("u:{uid}"), vms: vec!["box".into()], cause: "stopped".into() },
    ];
    ingest::append(root, &stop(GONE, "ugone")).unwrap();
    let before = multiplet_meter::execution_meter::projection(root).unwrap().snapshot();
    let billed = fold::usage(&before, &fold::key(&key(GONE), "u:ugone"), "boot-a", 0).unwrap();
    let kept_before = before.works.get(&key(KEPT)).cloned();

    let (records, bytes) = fleets::erase(root, GONE, true).unwrap();
    assert!(records > 0 && bytes > 0 && fleets::dir(root, GONE).exists(), "a preview removes nothing");
    assert_eq!(fleets::erase(root, GONE, false).unwrap(), (records, bytes));
    assert!(!fleets::dir(root, GONE).exists());
    assert_eq!(fleets::erase(root, GONE, false).unwrap(), (0, 0), "a retry finds nothing");

    let retained = fleets::retained(root).unwrap();
    assert_eq!(retained.len(), 1);
    let totals = &retained[0];
    assert_eq!((totals.fleet.as_str(), totals.model_calls, totals.input_tokens, totals.output_tokens), (GONE, 5, 50, 15));
    assert_eq!((&totals.active_ns, &totals.billable_agent_ns), (&billed.active_ns, &billed.billable_agent_ns));
    assert!(totals.cpu_ns > 0 && totals.erased > 0.0);
    // Nothing private of it is left: its agent name and error text were only in its log.
    ingest::append(root, &[call(KEPT, 9)]).unwrap();
    let after = multiplet_meter::execution_meter::projection(root).unwrap().snapshot();
    assert!(after.fleets.keys().all(|k| !k.contains(GONE)) && !after.works.contains_key(&key(GONE)));
    assert_eq!(after.works.get(&key(KEPT)).map(|w| w.agents.len()), kept_before.map(|w| w.agents.len()));
    let effects = root.join("effects");
    assert_eq!(holding(&effects, "ugone"), Vec::<String>::new());
    assert!(holding(&effects, MARKER).iter().all(|path| path.contains(KEPT)), "{:?}", holding(&effects, MARKER));
}

/// A process that meters one fleet folds only that fleet's log beside the node's: its view
/// of that fleet is the whole fold's, and no other fleet's fold is loaded.
#[test]
fn a_fold_scoped_to_one_fleet_reads_that_fleet_as_the_whole_fold_does() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("control.sqlite"), b"").unwrap();
    std::fs::create_dir_all(root.join("projects").join(KEPT)).unwrap();
    let ns = Arc::new(AtomicI64::new(1_000_000_000));
    clock(root, "boot-a", &ns);
    let mut effects = started(GONE, "ugone");
    effects.extend(started(KEPT, "ukept"));
    effects.extend([reserved(root, GONE, "ugone"), reserved(root, KEPT, "ukept")]);
    ingest::append(root, &effects).unwrap();
    for n in 0..5 {
        ns.fetch_add(1_000_000_000, Ordering::SeqCst);
        ingest::append(root, &[call(GONE, n), samples(&[GONE, KEPT]), Effect::Heartbeat]).unwrap();
    }
    let whole = fleets::NodeFold::new(root).unwrap().catch_up().unwrap().snapshot();
    let scoped = fleets::NodeFold::scoped(root, KEPT).unwrap().catch_up().unwrap().snapshot();
    let kept = fold::key(&key(KEPT), "u:ukept");
    assert_eq!(serde_json::to_string(&scoped.fleets[&kept]).unwrap(), serde_json::to_string(&whole.fleets[&kept]).unwrap());
    assert!(whole.fleets.contains_key(&fold::key(&key(GONE), "u:ugone")));
    assert!(scoped.fleets.keys().all(|k| k.contains(KEPT)), "no other fleet is folded: {:?}", scoped.fleets.keys().collect::<Vec<_>>());

    use multiplet_meter::execution_meter::{clear_cache, scope_process_to, Meter, View};
    let work = root.join("projects").join(KEPT);
    let view = |meter: &Meter| serde_json::to_value(meter.view(&work, View { live: false, ..Default::default() }).unwrap().unwrap()).unwrap();
    clear_cache(root);
    let unscoped = view(&Meter::new());
    scope_process_to(&work).unwrap();
    assert_eq!(view(&Meter::new()), unscoped);
    assert!(multiplet_meter::execution_meter::projection(root).unwrap().snapshot().fleets.keys().all(|k| k.contains(KEPT)));
}

/// A fold reads what another process wrote at its next read, from the list of moved logs
/// (its sweep of every fleet's log is minutes away).
#[test]
fn a_fold_reads_another_writers_moves_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("control.sqlite"), b"").unwrap();
    let ns = Arc::new(AtomicI64::new(1_000_000_000));
    clock(root, "boot-a", &ns);
    let mut effects = started(GONE, "ugone");
    effects.extend(started(KEPT, "ukept"));
    ingest::append(root, &effects).unwrap();
    let mut other = fleets::NodeFold::new(root).unwrap();
    let calls = |fold: &mut fleets::NodeFold| fold.catch_up().unwrap().snapshot().works[&key(KEPT)].agents.values().map(|a| a.calls.calls).sum::<u64>();
    // The other fold takes this process's record of the first writes; the reader then
    // reads every log once, as new (not lately active).
    calls(&mut other);
    let mut reader = fleets::NodeFold::new(root).unwrap();
    assert_eq!(calls(&mut reader), 0);
    // The other fold takes this process's record of the write: the reader has only the list.
    ingest::append(root, &[call(KEPT, 1)]).unwrap();
    assert_eq!(calls(&mut other), 1);
    assert_eq!(calls(&mut reader), 1);
}

// ---- a fleet's folder after its erasure: no writer brings it back ----

/// What the node's deletion does before the erasure: seal the fleet's deletion fence.
fn seal_fence(root: &Path, id: &str) {
    use sha2::{Digest, Sha256};
    let locks = root.join("project-locks");
    std::fs::create_dir_all(&locks).unwrap();
    std::fs::write(locks.join(format!("{:x}.writers", Sha256::digest(id.as_bytes()))), b"F").unwrap();
}

/// A node on which GONE ran and stopped and KEPT runs.
fn ran(root: &Path) {
    let ns = Arc::new(AtomicI64::new(1_000_000_000));
    clock(root, "boot-a", &ns);
    let mut both = started(GONE, "ugone");
    both.extend(started(KEPT, "ukept"));
    ingest::append(root, &both).unwrap();
    ingest::append(root, &[samples(&[GONE, KEPT])]).unwrap();
    ingest::append(root, &[
        Effect::HarnessExited { fleet: key(GONE), counter: "u:ugone".into(), cause: "stopped".into() },
        Effect::VmExited { fleet: key(GONE), counter: "u:ugone".into(), vms: vec!["box".into()], cause: "stopped".into() },
    ]).unwrap();
}

/// A node on which GONE ran, stopped, was fenced and erased.
fn erased() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    ran(tmp.path());
    seal_fence(tmp.path(), GONE);
    fleets::erase(tmp.path(), GONE, false).unwrap();
    assert!(!fleets::dir(tmp.path(), GONE).exists());
    tmp
}

/// The heartbeat read the fold before the erasure (GONE open in it) and appends after it:
/// the append is refused and the folder stays removed.
#[test]
fn the_heartbeats_late_append_for_an_erased_fleet_does_not_bring_its_folder_back() {
    let tmp = erased();
    let root = tmp.path();
    let appended = EffectsLog::for_path(&fleets::log_for(root, Some(GONE)).unwrap(), false).append(&[Effect::Heartbeat]);
    assert!(!fleets::dir(root, GONE).exists(), "the folder came back: {appended:?}");
}

/// The node's sample window comes due after the erasure with readings taken while GONE
/// ran: its part is dropped (erased with it), KEPT's is written.
#[test]
fn a_late_sample_window_drops_an_erased_fleets_readings_and_keeps_the_others() {
    let tmp = erased();
    let root = tmp.path();
    let before = std::fs::metadata(fleets::log_of(root, KEPT)).unwrap().len();
    ingest::append(root, &[samples(&[GONE, KEPT])]).unwrap();
    assert!(!fleets::dir(root, GONE).exists(), "the folder came back");
    assert!(std::fs::metadata(fleets::log_of(root, KEPT)).unwrap().len() > before);
}

/// Whether a thread of this process waits for a flock on `path` (/proc/locks).
fn waits_for(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let ino = format!(":{}", std::fs::metadata(path).unwrap().ino());
    let pid = std::process::id().to_string();
    std::fs::read_to_string("/proc/locks").unwrap().lines().any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        f.get(1) == Some(&"->") && f.get(5) == Some(&pid.as_str()) && f.get(6).is_some_and(|i| i.ends_with(&ino))
    })
}

/// A fold saved while the erasure holds the fleet's log (removing its folder) writes nothing
/// into the folder (an entry made then fails the removal: ENOTEMPTY) and, once the folder
/// is gone, makes nothing.
#[test]
fn a_fold_saved_while_the_erasure_holds_the_log_writes_nothing_into_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    ran(&root);
    let dir = fleets::dir(&root, GONE);
    let mut folder = fold::Folder::new(&fleets::log_of(&root, GONE), Some(&dir.join("fold.json"))).unwrap();
    folder.make_cache_dir = false;
    folder.catch_up().unwrap();
    let names = || -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        names.sort();
        names
    };
    // The erasure: the log's lock held while it removes the folder.
    let lock_path = multiplet_kernel::fs::sibling(&fleets::log_of(&root, GONE), ".lock");
    let held = multiplet_kernel::fs::flocked(std::fs::File::open(&lock_path).unwrap(), libc::LOCK_EX).unwrap();
    let before = names();
    let saving = std::thread::spawn(move || folder.save());
    while !saving.is_finished() && !waits_for(&lock_path) {
        std::thread::yield_now();
    }
    assert_eq!(names(), before, "the save wrote into the folder while the erasure held its log");
    std::fs::remove_dir_all(&dir).unwrap();
    drop(held);
    let _ = saving.join().unwrap();
    assert!(!dir.exists(), "the save made the folder again");
}
