//! The archive job against real temp directories and the real packer binary: each stop
//! is packed into its own sealed version through the run storage record, and a start
//! waits on what it must (a restore, a pack of the live folder).
mod common;

use common::Temp;
use hostmisc::archive_job::{self, Job};
use hostmisc::node::Node;
use nodecore::run_storage::{Fleet, Kind, Outcome};
use serde_json::{json, Value};
use std::fs;

fn node() -> Node {
    Node::new(env!("CARGO_BIN_EXE_archive_job"), env!("CARGO_BIN_EXE_launcher"))
}

struct Run {
    _tmp: Temp,
    fleet: Fleet,
    config: Value,
    archives: std::path::PathBuf,
}

fn run(snapshot: &str) -> Run {
    let tmp = Temp::new();
    let state = tmp.join("state");
    let work = state.join("control/projects/f");
    fs::create_dir_all(work.join("runtime")).unwrap();
    fs::create_dir_all(work.join("agents/agent-0000")).unwrap();
    fs::write(work.join("agents/agent-0000/notes.txt"), "first").unwrap();
    fs::create_dir_all(work.join("vms/worker")).unwrap();
    fs::write(work.join("vms/worker/upper.ext4"), b"guest disk").unwrap();
    let archives = tmp.join("archives");
    let config = json!({"controlRoot": state.join("control"), "archive": {"root": archives, "snapshot": snapshot}});
    let fleet = Fleet::new(&state, &work, "f");
    Run { _tmp: tmp, fleet, config, archives }
}

fn pack(r: &Run) -> Outcome {
    let attempt = r.fleet.update(|rec| rec.begin(Kind::Archive, 1e12, false)).unwrap().expect("an archive is due");
    let outcome = archive_job::archive(&node(), &r.fleet, &attempt, &r.config);
    r.fleet.update(|rec| rec.finish(&attempt, outcome.clone(), 1e12)).unwrap();
    outcome
}

#[test]
fn each_stop_is_packed_into_its_own_sealed_version() {
    let r = run("off");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    // A standalone node: its archive root is the verified destination.
    assert!(matches!(pack(&r), Outcome::Saved { archive: 1, verified: true, .. }));
    for name in ["f/1/manifest.json", "f/1.seal.json"] {
        assert!(r.archives.join(name).is_file(), "missing {name}");
    }
    fs::write(r.fleet.work.join("agents/agent-0000/notes.txt"), "second").unwrap();
    r.fleet.update(|rec| rec.stopped(1.0)).unwrap();
    assert!(matches!(pack(&r), Outcome::Saved { archive: 2, .. }));
    let saved = r.fleet.read().unwrap().saved.unwrap();
    assert_eq!((saved.revision, saved.archive), (2, 2));
    let archive = multiplet_archive::reader::Archive::open_local(&r.archives.join("f/2")).unwrap();
    assert!(archive.manifest().is_ok());
    // The packer's log and heartbeat stay in the run folder; nothing else of the pack does.
    assert!(r.fleet.work.join(archive_job::PROGRESS).is_file());
    assert!(!r.archives.join("f/2.result.json").exists());
}

#[test]
fn a_start_waits_for_a_restore_or_a_pack_of_the_live_folder() {
    let r = run("off");
    assert_eq!(archive_job::before_start(&node(), &r.fleet.work, &r.config).unwrap(), None);
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let why = archive_job::before_start(&node(), &r.fleet.work, &r.config).unwrap().unwrap();
    assert!(why.starts_with("waiting_archive"), "{why}");
    pack(&r);
    assert_eq!(archive_job::before_start(&node(), &r.fleet.work, &r.config).unwrap(), None);
    r.fleet.update(|rec| rec.verified(1, Some(0.0))).unwrap();
    let release = r.fleet.update(|rec| rec.begin(Kind::Release, 1.0, true)).unwrap().unwrap();
    r.fleet.update(|rec| rec.finish(&release, Outcome::Done, 1.0)).unwrap();
    let why = archive_job::before_start(&node(), &r.fleet.work, &r.config).unwrap().unwrap();
    assert!(why.starts_with("waiting_restore"), "{why}");
}

#[test]
fn a_start_snapshots_a_stop_still_to_be_packed_and_the_pack_reads_it() {
    let r = run("copy");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    assert_eq!(archive_job::before_start(&node(), &r.fleet.work, &r.config).unwrap(), None, "the start goes on");
    // The resumed fleet changes its folder; the pack still holds the stop.
    fs::write(r.fleet.work.join("agents/agent-0000/notes.txt"), "after the resume").unwrap();
    assert!(matches!(pack(&r), Outcome::Saved { archive: 1, .. }));
    assert!(!fs::read_dir(r.archives.join("f")).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("job-")), "the snapshot is gone");
    let archive = multiplet_archive::reader::Archive::open_local(&r.archives.join("f/1")).unwrap();
    assert!(archive.manifest().is_ok());
}

/// A start waits while the fleet's claim is held (a snapshot being taken, or a pack of the
/// live folder), from another thread of the same service as much as from another process.
#[test]
fn a_start_waits_on_the_claim_a_pack_holds_in_the_same_process() {
    let r = run("copy");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    r.fleet.update(|rec| rec.begin(Kind::Archive, 1e12, false)).unwrap().unwrap();
    let claim = r.fleet.work.join(archive_job::CLAIM);
    let held = multiplet_kernel::fs::locked(&claim).unwrap();
    let (work, config) = (r.fleet.work.clone(), r.config.clone());
    let start = std::thread::spawn(move || archive_job::before_start(&node(), &work, &config).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!start.is_finished(), "the start waits for the claim");
    held.run(|| Ok::<_, multiplet_kernel::Error>(())).unwrap();
    assert_eq!(start.join().unwrap(), None, "then takes the snapshot and goes on");
}

#[test]
fn archiving_off_parks_the_job_with_its_reason() {
    let mut r = run("off");
    r.config = json!({"archive": {"enabled": false}});
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    assert!(matches!(pack(&r), Outcome::Failed { permanent: true, .. }));
}

#[test]
fn a_packer_that_fails_on_the_data_parks_the_job_with_its_account() {
    let r = run("off");
    fs::remove_dir_all(r.fleet.work.join("agents")).unwrap();
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let Outcome::Failed { permanent, reason } = pack(&r) else { panic!("a run folder without agents is packed") };
    assert!(permanent, "{reason}");
    assert!(reason.starts_with("DataError: ") && reason.contains("is not a run folder"), "{reason}");
    assert!(!r.archives.join("f/1.failure.json").exists());

    let job = Job { work: r.fleet.work.clone(), out: r.archives.join("f/2"), project: None,
        disks: false, tokenizers: vec![], node_root: None, workers: 1, storage_job: None };
    assert_eq!(archive_job::main_os(&["pack".into(), serde_json::to_string(&job).unwrap().into()]), 1);
    let receipt: Value = serde_json::from_slice(&fs::read(r.archives.join("f/2.failure.json")).unwrap()).unwrap();
    assert_eq!(receipt["permanent"], true);
    assert_eq!(receipt["error"], reason);
}

#[test]
fn the_packer_packs_and_seals_a_stopped_fleet() {
    let tmp = Temp::new();
    fs::create_dir_all(tmp.join("work/runtime")).unwrap();
    fs::create_dir(tmp.join("work/agents")).unwrap();
    fs::create_dir_all(tmp.join("work/vms/worker")).unwrap();
    fs::write(tmp.join("work/vms/worker/upper.ext4"), b"guest disk").unwrap();
    let job = Job { work: tmp.join("work"), out: tmp.join("1"), project: None, disks: true, tokenizers: vec![], node_root: None, workers: 3, storage_job: None };
    archive_job::pack_and_seal(&job).unwrap();
    for name in ["1.result.json", "1.seal.json"] {
        assert!(tmp.join(name).is_file(), "missing {name}");
    }
    let archive = multiplet_archive::reader::Archive::open_local(&tmp.join("1")).unwrap();
    assert_eq!(archive.manifest().unwrap()["packing"]["workers"], 3);
    // The next stop reuses this one.
    assert_eq!(archive_job::previous(&tmp.join("2")), Some(tmp.join("1")));
    assert_eq!(archive_job::previous(&tmp.join("1")), None);
}

#[test]
fn a_directory_the_packer_cannot_read_is_left_out_and_named_in_the_save() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads mode 000
    }
    let r = run("off");
    let locked = r.fleet.work.join("volumes/out/vms/rep-0006");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("result.txt"), "inside").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let outcome = pack(&r);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let Outcome::Saved { archive: 1, unsaved, .. } = outcome else { panic!("not saved: {outcome:?}") };
    assert_eq!(unsaved, ["volumes/out/vms/rep-0006"]);
    let record = r.fleet.read().unwrap();
    assert_eq!(record.unsaved, unsaved);
    assert_eq!(nodecore::run_storage::pack_view(&record, std::path::Path::new(""))["unsaved"], json!(unsaved));
    let archive = multiplet_archive::reader::Archive::open_local(&r.archives.join("f/1")).unwrap();
    assert_eq!(archive.reader.entries("").filter_map(Result::ok).find(|e| e["path"].as_str().unwrap().contains("rep-0006")), None);
}

#[test]
fn a_linked_node_waits_for_the_control_planes_verified_copy() {
    let r = run("off");
    // Where the node service keeps it: its state folder, the control root.
    fs::write(r.fleet.state.join("control").join(nodecore::dialin::LINK_FILE), "{}").unwrap();
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    assert!(matches!(pack(&r), Outcome::Saved { archive: 1, verified: false, .. }));
    assert_eq!(r.fleet.read().unwrap().job, None, "no release before the copy verifies");
}

/// The order after a stop: while the previous mount of the fleet's image (the file
/// server's sealed namespace) has not let go, the storage runner does not begin the pack,
/// so nothing mounts and no attempt fails; once it has, the next pass packs. Without
/// root, a fake `/sys/block` stands in for the kernel's loop devices: `loop8` backing the
/// image with autoclear set is the still-living mount (the gate), its removal the let-go.
#[test]
fn a_pack_waits_for_the_file_servers_let_go_and_then_proceeds() {
    use nodecore::run_storage::{self, Running};
    let r = run("off");
    let image = r.fleet.work.join("fleet/export.img");
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(&image, b"image").unwrap();
    // Read as content without root (the pack's mount itself needs root).
    fs::write(r.fleet.work.join("fleet/registry.json"), "{}").unwrap();
    let sys = r.archives.with_file_name("sys-block");
    let gate = sys.join("loop8");
    fs::create_dir_all(gate.join("loop")).unwrap();
    fs::write(gate.join("loop/backing_file"), format!("{}\n", image.display())).unwrap();
    fs::write(gate.join("loop/autoclear"), "1\n").unwrap();
    // A device attached and never mounted (no autoclear) holds no filesystem.
    fs::create_dir_all(sys.join("loop3/loop")).unwrap();
    fs::write(sys.join("loop3/loop/backing_file"), format!("{}\n", image.display())).unwrap();
    fs::write(sys.join("loop3/loop/autoclear"), "0\n").unwrap();
    let mut node = node();
    node.exportfs.sys_block = sys.clone();
    let state = r.fleet.work.parent().unwrap().parent().unwrap().parent().unwrap().to_owned();
    let clock = std::time::Instant::now();
    let at = |what: &str| println!("{:>8.3} s  {what}", clock.elapsed().as_secs_f64());
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    at("stop requested (the archive job is due)");
    let running = Running::default();
    let mounted = std::cell::Cell::new(None::<f64>);
    let pass = |now: f64| {
        run_storage::run_due_when(&state, Kind::Archive, now, false, &running,
            |fleet| archive_job::let_go_pending(&node, &fleet.work),
            |fleet, attempt| {
                mounted.set(Some(clock.elapsed().as_secs_f64()));
                at("pack mounted (its mount step reached)");
                let outcome = archive_job::archive(&node, fleet, attempt, &r.config);
                at("packed");
                outcome
            }).unwrap()
    };
    // Held: the runner's passes begin nothing; no attempt is counted, nothing failed.
    let why = archive_job::let_go_pending(&node, &r.fleet.work).expect("the gate holds the image");
    assert!(why.contains("another mount") && why.contains("/dev/loop8") && !why.contains("loop3"), "{why}");
    for now in [1.0, 2.0, 30.0] {
        assert_eq!(pass(now), 0);
        at(&format!("runner pass at stop + {now} s: let-go not confirmed, nothing begun"));
    }
    assert_eq!(mounted.get(), None, "the pack mounted while the namespace still held the image");
    let job = r.fleet.read().unwrap().job.unwrap();
    assert_eq!((job.attempt, job.reason.as_deref()), (0, Some("stopped")));
    // Let go: the very next pass packs.
    fs::remove_dir_all(&gate).unwrap();
    let confirmed = clock.elapsed().as_secs_f64();
    at("let-go confirmed (no loop device holds the image)");
    assert_eq!(pass(31.0), 1);
    let record = r.fleet.read().unwrap();
    assert!(record.job.as_ref().is_none_or(|j| j.kind != Kind::Archive) && record.saved.is_some_and(|s| s.archive == 1), "{record:?}");
    at("saved");
    assert!(mounted.get().unwrap() >= confirmed);
}

/// A let-go that never comes is a stuck unmount (`volumes.unmount_stuck_s`): the pack
/// then begins and fails with that reason, under the one retry rule, not forever waiting.
#[test]
fn a_let_go_that_never_comes_fails_the_pack_with_its_reason_after_the_stuck_time() {
    use nodecore::run_storage::{self, Running};
    let r = run("off");
    let image = r.fleet.work.join("fleet/export.img");
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(&image, b"image").unwrap();
    let sys = r.archives.with_file_name("sys-block");
    fs::create_dir_all(sys.join("loop8/loop")).unwrap();
    fs::write(sys.join("loop8/loop/backing_file"), format!("{}\n", image.display())).unwrap();
    fs::write(sys.join("loop8/loop/autoclear"), "1\n").unwrap();
    let mut node = node();
    node.exportfs.sys_block = sys;
    let state = r.fleet.work.parent().unwrap().parent().unwrap().parent().unwrap().to_owned();
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let stuck = multiplet_config::get().volumes.unmount_stuck_s;
    let pass = |now: f64| run_storage::run_due_when(&state, Kind::Archive, now, false, &Running::default(),
        |fleet| archive_job::let_go_pending(&node, &fleet.work),
        |fleet, attempt| archive_job::archive(&node, fleet, attempt, &r.config)).unwrap();
    assert_eq!(pass(stuck - 1.0), 0);
    assert_eq!(pass(stuck), 1);
    let job = r.fleet.read().unwrap().job.unwrap();
    assert_eq!(job.attempt, 1);
    assert!(job.reason.as_deref().is_some_and(|w| w.contains("not packed")), "{job:?}");
}

/// Wait (bounded) for the packer `child` to end: its exit status.
fn ended(child: &mut std::process::Child, within_s: f64) -> Option<std::process::ExitStatus> {
    let begun = std::time::Instant::now();
    while begun.elapsed().as_secs_f64() < within_s {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    None
}

fn begin(r: &Run) -> nodecore::run_storage::Attempt {
    r.fleet.update(|rec| rec.begin(Kind::Archive, 1e12, false)).unwrap().expect("an archive is due")
}

/// Nine restarts of the host service in one night each began a 30-minute pack from zero.
#[test]
fn a_new_service_adopts_the_running_pack_instead_of_starting_it_again() {
    use std::io::Write;
    let r = run("off");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let first = begin(&r);
    let mut packer = archive_job::started_unwatched(&node(), &r.fleet, &first, &r.config).unwrap();
    let named = r.fleet.read().unwrap().job.unwrap().packer.expect("the packer is named in the record");
    assert_eq!(named.pid, i64::from(packer.id()));
    let log = r.fleet.work.join(archive_job::LOG);
    fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"before the restart\n").unwrap();
    // The service that started it is gone; the next one begins the job: the same attempt.
    let again = begin(&r);
    assert_eq!((again.id, again.attempt, again.checkpoint), (first.id, first.attempt, Some(1)));
    let (fleet, config) = (r.fleet.clone(), r.config.clone());
    let adopter = std::thread::spawn(move || archive_job::archive(&node(), &fleet, &again, &config));
    std::thread::sleep(std::time::Duration::from_millis(100));
    drop(packer.stdin.take()); // the packer begins
    let outcome = adopter.join().unwrap();
    assert!(ended(&mut packer, 5.0).is_some_and(|status| status.success()));
    assert!(matches!(outcome, Outcome::Saved { archive: 1, .. }), "{outcome:?}");
    r.fleet.update(|rec| rec.finish(&again, outcome, 1e12)).unwrap();
    assert!(fs::read_to_string(&log).unwrap().contains("before the restart"), "the log was started again");
    let versions: Vec<_> = fs::read_dir(r.archives.join("f")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(versions.len(), 2, "one version and its seal: {versions:?}");
    assert!(r.archives.join("f/1.seal.json").is_file());
    assert_eq!(r.fleet.read().unwrap().saved.map(|s| s.archive), Some(1));
}

#[test]
fn a_recorded_packer_that_is_another_process_is_not_adopted() {
    let r = run("off");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let attempt = begin(&r);
    // The same pid as a live process (this test), started at another time.
    let live = multiplet_kernel::process::Identity::of(i64::from(std::process::id())).unwrap();
    let other = multiplet_kernel::process::Identity { start_ticks: "1".into(), ..live };
    r.fleet.update(|rec| rec.job.as_mut().unwrap().packer = Some(other.clone())).unwrap();
    let outcome = archive_job::archive(&node(), &r.fleet, &attempt, &r.config);
    assert!(matches!(outcome, Outcome::Saved { archive: 1, .. }), "{outcome:?}");
    let packer = r.fleet.read().unwrap().job.unwrap().packer.unwrap();
    assert_ne!(packer, other, "a packer of its own was started and named");
}

#[test]
fn a_record_written_by_the_previous_release_starts_the_pack_afresh() {
    let r = run("off");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let text = fs::read_to_string(r.fleet.work.join(nodecore::run_storage::RECORD)).unwrap();
    assert!(text.contains("\"job\"") && !text.contains("packer"), "{text}");
    let attempt = begin(&r);
    assert_eq!(attempt.attempt, 1);
    assert!(matches!(pack_attempt(&r, &attempt), Outcome::Saved { archive: 1, .. }));
}

fn pack_attempt(r: &Run, attempt: &nodecore::run_storage::Attempt) -> Outcome {
    archive_job::archive(&node(), &r.fleet, attempt, &r.config)
}

/// An older service drops `packer` when it rewrites the record: the packer it does not know
/// ends itself, and writes nothing under the packer that service starts.
#[test]
fn a_packer_the_record_no_longer_names_ends_itself_without_a_seal() {
    let r = run("off");
    r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
    let attempt = begin(&r);
    let mut packer = archive_job::started_unwatched(&node(), &r.fleet, &attempt, &r.config).unwrap();
    r.fleet.update(|rec| rec.job.as_mut().unwrap().packer = None).unwrap();
    drop(packer.stdin.take());
    let status = ended(&mut packer, 2.0).expect("the packer ended within a heartbeat");
    assert_eq!(status.code(), Some(3));
    let left: Vec<_> = fs::read_dir(r.archives.join("f")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn adopted_failure_receipts_prefer_the_recorded_decision_and_read_older_receipts() {
    use std::os::unix::fs::PermissionsExt;
    for (text, field, expected) in [
        ("DataError: transient", Some(false), false),
        ("an invalid archive", Some(true), true),
        ("DataError: invalid", None, true),
        ("IoError: retry", None, false),
    ] {
        let r = run("off");
        let folder = r.archives.join("f");
        fs::create_dir_all(&folder).unwrap();
        let fake = folder.join("packer");
        fs::write(&fake, "#!/bin/sh\ncat >/dev/null\ncp \"$0.receipt\" \"${0%/*}/1.failure.json\"\nexit 1\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let mut receipt = json!({"error": text});
        if let Some(flag) = field { receipt["permanent"] = flag.into(); }
        fs::write(folder.join("packer.receipt"), serde_json::to_vec(&receipt).unwrap()).unwrap();
        r.fleet.update(|rec| rec.stopped(0.0)).unwrap();
        let attempt = r.fleet.update(|rec| rec.begin(Kind::Archive, 1e12, false)).unwrap().unwrap();
        let mut node = node();
        node.packer = fake;
        let outcome = archive_job::archive(&node, &r.fleet, &attempt, &r.config);
        assert!(matches!(outcome, Outcome::Failed { permanent, ref reason } if permanent == expected && reason == text), "{outcome:?}");
    }
}
