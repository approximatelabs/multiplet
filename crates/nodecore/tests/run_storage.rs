//! The run storage record: its transitions, the due index, replay after a crash, the
//! retry rule and mount holds. Real temp dirs.
use nodecore::run_storage::{self, Fleet, Kind, Local, Outcome, Record, Saved, Wait};
use std::path::Path;

fn fleet(dir: &Path) -> Fleet {
    let work = dir.join("state/control/projects/one");
    std::fs::create_dir_all(work.join("runtime")).unwrap();
    Fleet::new(&dir.join("state"), &work, "f1")
}

fn begin(f: &Fleet, kind: Kind, now: f64) -> run_storage::Attempt {
    f.update(|r| r.begin(kind, now, false)).unwrap().expect("a due job")
}

fn saved(archive: u64, verified: bool) -> Outcome {
    Outcome::Saved { archive, verified, release_at: 500.0, unsaved: vec![] }
}

#[test]
fn every_stop_is_saved_even_two_in_quick_succession() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(10.0)).unwrap();
    assert_eq!(run_storage::due(&f.state, Kind::Archive, 10.0, false).unwrap().len(), 1);
    let first = begin(&f, Kind::Archive, 10.0);
    assert_eq!(first.revision, 1);
    // Resumed and stopped again while the first stop is packed.
    f.update(|r| r.stopped(20.0)).unwrap();
    assert!(f.update(|r| r.finish(&first, saved(1, true), 30.0)).unwrap());
    let record = f.read().unwrap();
    assert_eq!(record.saved, Some(Saved { revision: 1, archive: 1, verified_remote: true }));
    assert_eq!(record.job.as_ref().map(|j| j.kind), Some(Kind::Archive), "the second stop is saved next");
    let second = begin(&f, Kind::Archive, 30.0);
    assert_eq!(second.revision, 2);
    f.update(|r| r.finish(&second, saved(2, true), 40.0)).unwrap();
    let record = f.read().unwrap();
    assert_eq!(record.saved.map(|s| s.revision), Some(2));
    let job = record.job.unwrap();
    assert_eq!((job.kind, job.next_at), (Kind::Release, 500.0));
    assert!(run_storage::due(&f.state, Kind::Release, 100.0, false).unwrap().is_empty());
    assert_eq!(run_storage::due(&f.state, Kind::Release, 100.0, true).unwrap().len(), 1, "disk pressure releases early");
}

#[test]
fn a_hosted_save_waits_for_the_remote_verification_before_release() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(1.0)).unwrap();
    let a = begin(&f, Kind::Archive, 1.0);
    f.update(|r| r.finish(&a, saved(7, false), 2.0)).unwrap();
    assert_eq!(f.read().unwrap().job, None);
    assert!(!f.update(|r| r.verified(6, Some(9.0))).unwrap(), "not the saved version");
    assert!(f.update(|r| r.verified(7, Some(9.0))).unwrap());
    assert_eq!(f.read().unwrap().due(), Some((Kind::Release, 9.0)));
}

#[test]
fn a_save_verified_after_the_fleet_started_again_schedules_no_release() {
    // The verification of a save can arrive after a resume. A release scheduled then came due
    // on a running fleet and failed ("the fleet is not stopped").
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(1.0)).unwrap();
    let a = begin(&f, Kind::Archive, 1.0);
    f.update(|r| r.finish(&a, saved(7, false), 2.0)).unwrap();
    f.update(|r| r.start_wanted()).unwrap();
    assert!(f.update(|r| r.verified(7, None)).unwrap());
    let record = f.read().unwrap();
    assert!(record.saved.is_some_and(|s| s.verified_remote));
    assert_eq!(record.job, None);
}

#[test]
fn a_crash_mid_release_finishes_the_release_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(1.0)).unwrap();
    let a = begin(&f, Kind::Archive, 1.0);
    f.update(|r| r.finish(&a, saved(3, true), 2.0)).unwrap();
    let release = begin(&f, Kind::Release, 600.0);
    assert!(f.update(|r| r.checkpoint(&release, 3)).unwrap());
    // The service dies while unlinking. A start meanwhile is refused: the release committed.
    assert!(matches!(f.update(|r| r.start_wanted()).unwrap(), Wait::Failed(_)));
    let replay = run_storage::due(&f.state, Kind::Release, 700.0, false).unwrap();
    assert_eq!(replay.len(), 1);
    let again = begin(&replay[0], Kind::Release, 700.0);
    assert_eq!((again.attempt, again.checkpoint), (2, Some(3)));
    f.update(|r| r.finish(&again, Outcome::Done, 710.0)).unwrap();
    assert_eq!(f.read().unwrap().local, Local::Released { revision: 1 });
    // A released fleet does not start again, and nothing is scheduled for it.
    assert!(matches!(f.update(|r| r.start_wanted()).unwrap(), Wait::Failed(_)));
    assert_eq!(f.read().unwrap().due(), None);
}

#[test]
fn a_start_calls_off_a_release_that_has_not_committed() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(1.0)).unwrap();
    let a = begin(&f, Kind::Archive, 1.0);
    f.update(|r| r.finish(&a, saved(1, true), 2.0)).unwrap();
    let release = begin(&f, Kind::Release, 600.0);
    assert_eq!(f.update(|r| r.start_wanted()).unwrap(), Wait::Ready);
    assert!(!f.update(|r| r.checkpoint(&release, 1)).unwrap(), "the worker sees it was called off");
    assert_eq!(f.read().unwrap().local, Local::Present { revision: 1 });
    assert!(run_storage::due(&f.state, Kind::Release, 1e9, true).unwrap().is_empty());
}

#[test]
fn a_permanent_error_parks_after_one_retry_and_nothing_retries_forever() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(0.0)).unwrap();
    let failed = |reason: &str, permanent| Outcome::Failed { reason: reason.into(), permanent };
    let a = begin(&f, Kind::Archive, 0.0);
    f.update(|r| r.finish(&a, failed("corrupt input", true), 0.0)).unwrap();
    assert!(run_storage::due(&f.state, Kind::Archive, 59.0, false).unwrap().is_empty());
    let b = begin(&run_storage::due(&f.state, Kind::Archive, 60.0, false).unwrap()[0], Kind::Archive, 60.0);
    f.update(|r| r.finish(&b, failed("corrupt input", true), 60.0)).unwrap();
    let job = f.read().unwrap().job.unwrap();
    assert!(job.parked);
    assert_eq!(job.reason.as_deref(), Some("corrupt input"));
    assert!(run_storage::due(&f.state, Kind::Archive, 1e12, false).unwrap().is_empty());
    assert!(!f.state.join(run_storage::DUE).join("one").exists());

    // Transient failures retry with a bounded backoff, then park too.
    f.update(|r| r.stopped(100.0)).unwrap();
    let mut now = 100.0;
    for _ in 0..multiplet_config::get().storage.job_attempts as u32 {
        let attempt = begin(&f, Kind::Archive, now);
        f.update(|r| r.finish(&attempt, failed("disk busy", false), now)).unwrap();
        now += multiplet_config::get().storage.job_backoff_max_s;
    }
    assert!(f.read().unwrap().job.unwrap().parked);
}

#[test]
fn deleting_a_fleet_cancels_its_job() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(0.0)).unwrap();
    let a = begin(&f, Kind::Archive, 0.0);
    f.update(Record::deleted).unwrap();
    assert!(!f.update(|r| r.finish(&a, saved(1, true), 1.0)).unwrap());
    assert_eq!(f.read().unwrap().saved, None);
    assert!(run_storage::due(&f.state, Kind::Archive, 1.0, false).unwrap().is_empty());
}

#[test]
fn a_due_entry_without_its_workspace_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(0.0)).unwrap();
    std::fs::remove_dir_all(&f.work).unwrap();
    assert!(run_storage::due(&f.state, Kind::Archive, 1.0, false).unwrap().is_empty());
    assert!(!f.state.join(run_storage::DUE).join("one").exists());
}

#[test]
fn mounts_are_held_until_the_last_holder_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    assert!(run_storage::unheld(&f.work, None).unwrap());
    let job = f.hold("job").unwrap();
    let reader = f.hold("reader").unwrap();
    assert!(!run_storage::unheld(&f.work, Some(job.path())).unwrap(), "the reader still holds them");
    drop(reader);
    assert!(run_storage::unheld(&f.work, Some(job.path())).unwrap());
    drop(job);
    assert!(run_storage::unheld(&f.work, None).unwrap());
    assert_eq!(std::fs::read_dir(f.work.join(run_storage::HOLDS)).unwrap().count(), 0, "a dead holder's file is cleared");
}

#[test]
fn the_runner_works_only_on_due_jobs_and_settles_them() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    let idle = Fleet::new(&f.state, &dir.path().join("state/control/projects/two"), "f2");
    std::fs::create_dir_all(idle.work.join("runtime")).unwrap();
    idle.update(|_| ()).unwrap();
    f.update(|r| r.stopped(0.0)).unwrap();
    let mut seen = vec![];
    let ran = run_storage::run_due(&f.state, Kind::Archive, 1.0, false, &Default::default(), |fleet, attempt| {
        seen.push(fleet.key.clone());
        Outcome::Saved { archive: attempt.revision, verified: false, release_at: 0.0, unsaved: vec![] }
    }).unwrap();
    assert_eq!((ran, seen), (1, vec!["f1".to_string()]));
    assert_eq!(f.read().unwrap().saved.map(|s| s.archive), Some(1));
    assert_eq!(run_storage::run_due(&f.state, Kind::Archive, 2.0, false, &Default::default(), |_, _| unreachable!()).unwrap(), 0);
}

#[test]
fn a_stop_whose_notification_was_lost_is_still_archived_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    let projects = f.work.parent().unwrap().to_owned();
    // Stopped at 50 (the durable stop record); the controller's notification never came.
    let stopped_since = |_: &Path| Some(50.0);
    assert_eq!(run_storage::reconcile_all(&f.state, &projects, stopped_since).unwrap(), 1);
    let due = run_storage::due(&f.state, Kind::Archive, 50.0, false).unwrap();
    assert_eq!(due.len(), 1, "the runner finds it");
    // The notification arriving late, or another restart, changes nothing.
    f.update(|r| r.stopped(50.0)).unwrap();
    assert_eq!(run_storage::reconcile_all(&f.state, &projects, stopped_since).unwrap(), 0);
    assert_eq!(f.read().unwrap().local, Local::Present { revision: 1 });
    // A running fleet, or one whose stop was recorded, is left alone.
    assert_eq!(run_storage::reconcile_all(&f.state, &projects, |_| None).unwrap(), 0);
    // A second stop that was not told is found the same way.
    let a = begin(&due[0], Kind::Archive, 50.0);
    f.update(|r| r.finish(&a, saved(1, false), 51.0)).unwrap();
    f.reconcile(Some(90.0)).unwrap();
    assert_eq!(f.read().unwrap().due().map(|d| d.0), Some(Kind::Archive));
    assert_eq!(f.read().unwrap().local, Local::Present { revision: 2 });
}

/// The workspace's `runtime/` belongs to the root host service; the node's unprivileged
/// service (a live viewer, a reader of exports) must still take a hold.
#[test]
fn a_reader_holds_when_runtime_is_not_its_own() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return; // root writes anywhere: nothing to show
    }
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    std::fs::set_permissions(f.work.join("runtime"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let held = run_storage::hold(&f.work, "reader");
    std::fs::set_permissions(f.work.join("runtime"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let reader = held.expect("a reader holds without writing under runtime/");
    assert!(!run_storage::unheld(&f.work, None).unwrap(), "the reader holds them");
    drop(reader);
    assert!(run_storage::unheld(&f.work, None).unwrap());
}

/// A hold that cannot be taken says which folder and which service, not a bare errno.
#[test]
fn an_unwritable_holds_folder_is_named() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    std::fs::create_dir(f.work.join(run_storage::HOLDS)).unwrap();
    std::fs::set_permissions(f.work.join(run_storage::HOLDS), std::fs::Permissions::from_mode(0o555)).unwrap();
    let held = run_storage::hold(&f.work, "reader");
    std::fs::set_permissions(f.work.join(run_storage::HOLDS), std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = held.err().expect("no hold in a folder it cannot write");
    assert_eq!(e.errno, Some(libc::EACCES));
    assert!(e.message.contains("run folder one: its holds/ folder is not writable by this service"), "{}", e.message);
}

#[test]
fn a_long_job_does_not_hold_up_the_one_due_behind_it() {
    // One worker at a time meant a single long pack kept every other fleet's save waiting.
    let dir = tempfile::tempdir().unwrap();
    let first = fleet(dir.path());
    let second = Fleet::new(&first.state, &dir.path().join("state/control/projects/two"), "f2");
    std::fs::create_dir_all(second.work.join("runtime")).unwrap();
    first.update(|r| r.stopped(0.0)).unwrap();
    second.update(|r| r.stopped(0.0)).unwrap();
    let running = run_storage::Running::default();
    let (other_done, wait_for_other) = std::sync::mpsc::channel::<()>();
    let saved = |attempt: &run_storage::Attempt| Outcome::Saved { archive: attempt.revision, verified: false, release_at: 0.0, unsaved: vec![] };
    std::thread::scope(|scope| {
        // The long job: it ends only once the other fleet's job has run beside it.
        let (first, running) = (&first, &running);
        let long = scope.spawn(move || {
            run_storage::run_due(&first.state, Kind::Archive, 1.0, false, running, |_, attempt| {
                wait_for_other.recv_timeout(std::time::Duration::from_secs(10)).expect("the job behind it ran meanwhile");
                saved(attempt)
            })
        });
        while running.lock().unwrap().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let held = running.lock().unwrap().iter().next().cloned().unwrap();
        let mut ran_for = vec![];
        let ran = run_storage::run_due(&first.state, Kind::Archive, 1.0, false, running, |fleet, attempt| {
            ran_for.push(fleet.work.clone());
            saved(attempt)
        })
        .unwrap();
        assert_eq!(ran, 1, "the second worker runs the job the first does not have");
        assert!(!ran_for.contains(&held), "and never the one the first has begun");
        other_done.send(()).unwrap();
        assert_eq!(long.join().unwrap().unwrap(), 1);
    });
    assert!(first.read().unwrap().saved.is_some() && second.read().unwrap().saved.is_some());
    assert!(running.lock().unwrap().is_empty());
}

/// A fresh stop's save goes before a backlog of old ones, even one due since long ago: its
/// user is waiting for the saved run.
#[test]
fn the_most_recent_stop_is_saved_first() {
    let dir = tempfile::tempdir().unwrap();
    let old = fleet(dir.path());
    let fresh = Fleet::new(&old.state, &dir.path().join("state/control/projects/two"), "f2");
    std::fs::create_dir_all(fresh.work.join("runtime")).unwrap();
    old.update(|r| r.stopped(10.0)).unwrap();
    fresh.update(|r| r.stopped(1000.0)).unwrap();
    let order: Vec<_> = run_storage::due(&old.state, Kind::Archive, 2000.0, false).unwrap().into_iter().map(|f| f.key).collect();
    assert_eq!(order, ["f2", "f1"]);
}

#[test]
fn a_folder_still_changed_after_its_second_save_is_kept_and_not_saved_for_ever() {
    // On a node a stopped fleet was saved 68 times in a row: its folder held a name the
    // comparison could never match, so every release found it "changed" and asked for a save.
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    let unreadable = || Outcome::Changed("volumes/out/vms/a: cannot be listed to check it (Input/output error)".into());
    f.update(|r| r.stopped(10.0)).unwrap();
    let pack = begin(&f, Kind::Archive, 10.0);
    f.update(|r| r.finish(&pack, saved(1, true), 20.0)).unwrap();
    // The first release finds the folder changed: saved once more, as before.
    let release = begin(&f, Kind::Release, 500.0);
    f.update(|r| r.finish(&release, unreadable(), 500.0)).unwrap();
    let record = f.read().unwrap();
    assert_eq!((record.job.as_ref().map(|j| j.kind), record.local), (Some(Kind::Archive), Local::Present { revision: 2 }));
    let pack = begin(&f, Kind::Archive, 500.0);
    f.update(|r| r.finish(&pack, saved(2, true), 510.0)).unwrap();
    // The release after that second save finds it changed still: the folder stays, nothing is due.
    let release = begin(&f, Kind::Release, 1000.0);
    f.update(|r| r.finish(&release, unreadable(), 1000.0)).unwrap();
    let record = f.read().unwrap();
    let job = record.job.clone().unwrap();
    assert_eq!((job.kind, job.parked), (Kind::Release, true));
    assert!(job.reason.as_deref().unwrap().contains("cannot be listed"), "{:?}", job.reason);
    assert_eq!((record.local, record.saved.map(|s| s.archive)), (Local::Present { revision: 2 }, Some(2)));
    assert_eq!(record.due(), None);
    for kind in [Kind::Archive, Kind::Release] {
        assert!(run_storage::due(&f.state, kind, 1e9, true).unwrap().is_empty(), "{kind:?}");
    }
    assert_eq!(run_storage::pack_view(&record, Path::new("/a"))["state"], "saved");
    assert_eq!(run_storage::tier(&record), "hot");
    // A start is not held up by it, and the next stop is saved and compared afresh.
    assert!(matches!(f.update(|r| r.start_wanted()).unwrap(), Wait::Ready));
    f.update(|r| r.stopped(1200.0)).unwrap();
    let pack = begin(&f, Kind::Archive, 1200.0);
    f.update(|r| r.finish(&pack, saved(3, true), 1210.0)).unwrap();
    let release = begin(&f, Kind::Release, 2000.0);
    f.update(|r| r.finish(&release, unreadable(), 2000.0)).unwrap();
    assert_eq!(f.read().unwrap().job.map(|j| (j.kind, j.parked)), Some((Kind::Archive, false)), "once more after a new stop");
}

#[test]
fn a_save_names_what_it_could_not_read_and_its_release_keeps_the_folder_at_once() {
    // A fleet was saved 9 times, 14 minutes each: a directory in a volume could not be read
    // (EIO). The pack leaves it out and says so; the release keeps the folder, saves nothing.
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(10.0)).unwrap();
    let pack = begin(&f, Kind::Archive, 10.0);
    let unsaved = vec!["volumes/out/vms/rep-0006".to_string()];
    let outcome = Outcome::Saved { archive: 1, verified: true, release_at: 500.0, unsaved: unsaved.clone() };
    f.update(|r| r.finish(&pack, outcome, 20.0)).unwrap();
    let record = f.read().unwrap();
    assert_eq!(record.unsaved, unsaved);
    assert_eq!(run_storage::pack_view(&record, Path::new("/a"))["unsaved"], serde_json::json!(unsaved));
    let release = begin(&f, Kind::Release, 500.0);
    let reason = "volumes/out/vms/rep-0006: cannot be listed to check it (Input/output error)";
    f.update(|r| r.finish(&release, Outcome::Unreadable(reason.into()), 500.0)).unwrap();
    let record = f.read().unwrap();
    let job = record.job.clone().unwrap();
    assert_eq!((job.kind, job.parked), (Kind::Release, true), "kept after the first save, not saved again");
    assert!(job.reason.as_deref().unwrap().contains("rep-0006: cannot be listed"), "{:?}", job.reason);
    assert_eq!((record.local, record.saved.map(|s| s.archive)), (Local::Present { revision: 1 }, Some(1)));
    for kind in [Kind::Archive, Kind::Release] {
        assert!(run_storage::due(&f.state, kind, 1e9, true).unwrap().is_empty(), "{kind:?}");
    }
    // A later save that reads everything clears the list.
    f.update(|r| r.stopped(600.0)).unwrap();
    let pack = begin(&f, Kind::Archive, 600.0);
    f.update(|r| r.finish(&pack, saved(2, true), 610.0)).unwrap();
    let record = f.read().unwrap();
    assert!(record.unsaved.is_empty());
    assert!(run_storage::pack_view(&record, Path::new("/a")).get("unsaved").is_none());
}

#[test]
fn an_attempt_whose_packer_was_named_is_begun_again_as_the_same_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(10.0)).unwrap();
    let first = begin(&f, Kind::Archive, 10.0);
    let packer = kernel_identity();
    assert!(f.update(|r| r.packer_started(&first, packer.clone())).unwrap());
    // A service restarted meanwhile begins it again: the same attempt, to be adopted.
    let again = begin(&f, Kind::Archive, 10.0);
    assert_eq!((again.id, again.attempt), (first.id, first.attempt));
    // A failed attempt lets its packer go: the next one is counted.
    f.update(|r| r.finish(&again, Outcome::Failed { reason: "stalled".into(), permanent: false }, 11.0)).unwrap();
    assert_eq!(f.read().unwrap().job.unwrap().packer, None);
    let next = begin(&f, Kind::Archive, 1e9);
    assert_eq!(next.attempt, first.attempt + 1);
}

fn kernel_identity() -> kernel::process::Identity {
    kernel::process::Identity::of(i64::from(std::process::id())).unwrap()
}

/// A worker settles its job after the fleet's deletion removed the run folder (the host's
/// erasure waits for the mounts' holds, and a worker lets go of its hold before it settles;
/// a restore holds none): the settle finds no record and writes none. It used to create
/// `projects/<fleet>/runtime/run-storage.json` again, and the deletion's check then found
/// the run folder on every retry. Roots as on a node: the state root is the control root's
/// parent, the run folder `<state>/control/projects/<fleet>`.
#[test]
fn a_job_settled_after_its_fleet_was_erased_does_not_bring_its_run_folder_back() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("control/projects/one");
    std::fs::create_dir_all(&work).unwrap();
    let f = Fleet::new(dir.path(), &work, "one");
    f.update(|r| r.stopped(10.0)).unwrap();
    assert!(dir.path().join(run_storage::DUE).join("one").is_file());
    let attempt = begin(&f, Kind::Archive, 10.0);
    // The deletion (host_forget): the job cancelled, then the run folder removed.
    f.update(Record::deleted).unwrap();
    std::fs::remove_dir_all(&work).unwrap();
    let settled = f.update(|r| r.finish(&attempt, saved(1, true), 20.0)).unwrap();
    assert!(!settled, "a cancelled job settles nothing");
    assert!(!work.exists(), "the late settle made the run folder again");
    assert!(!dir.path().join(run_storage::DUE).join("one").exists());
    // Deleting it again (a deletion run a second time) writes nothing either.
    f.update(Record::deleted).unwrap();
    assert!(!work.exists());
}

/// A fleet's first save writes its due entry and then its record, under the fleet's lock. A
/// runner listing the due entries in between waits for that lock: it does not drop the
/// entry of a save that is being recorded.
#[test]
fn a_first_save_being_recorded_keeps_its_due_entry() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(0.0)).unwrap();
    let entries = || std::fs::read_dir(f.state.join(run_storage::DUE)).unwrap().count();
    assert_eq!(entries(), 1);
    // The moment between the two writes: the entry is there, the record is not, the lock held.
    let record = f.work.join(run_storage::RECORD);
    let bytes = std::fs::read(&record).unwrap();
    let lock = kernel::fs::locked(&f.work.join(run_storage::LOCK)).unwrap();
    std::fs::remove_file(&record).unwrap();
    let state = f.state.clone();
    let runner = std::thread::spawn(move || run_storage::due(&state, Kind::Archive, 1.0, false).unwrap().len());
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(entries(), 1, "the entry of a save being recorded was dropped");
    std::fs::write(&record, bytes).unwrap();
    drop(lock);
    runner.join().unwrap();
    assert_eq!(entries(), 1);
    assert_eq!(run_storage::due(&f.state, Kind::Archive, 1.0, false).unwrap().len(), 1, "the save is still due");
}

/// A runner passes over what is not its kind or not due yet by the due entry alone, and
/// knows when the next job of its kind falls due (how long it may sleep).
#[test]
fn a_job_not_due_yet_is_passed_over_and_tells_when_it_is_due() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(1.0)).unwrap();
    let a = begin(&f, Kind::Archive, 1.0);
    f.update(|r| r.finish(&a, saved(1, true), 2.0)).unwrap();
    // Its release is due at 500.
    assert_eq!(f.read().unwrap().due(), Some((Kind::Release, 500.0)));
    assert!(run_storage::due(&f.state, Kind::Release, 100.0, false).unwrap().is_empty());
    assert_eq!(run_storage::next_due(&f.state, Kind::Release), Some(500.0));
    assert_eq!(run_storage::next_due(&f.state, Kind::Archive), None);
    // At its time it is due; until a runner has begun it, its time stays the soonest (a
    // runner that could not begin it looks again shortly, not after a long sleep).
    assert_eq!(run_storage::due(&f.state, Kind::Release, 500.0, false).unwrap().len(), 1);
    assert_eq!(run_storage::next_due(&f.state, Kind::Release), Some(500.0));
    // Disk pressure: every release, whatever its time.
    assert_eq!(run_storage::due(&f.state, Kind::Release, 100.0, true).unwrap().len(), 1);
}

/// An entry its record contradicts (a crash between the two writes) is made to say what the
/// record says, so the record's job still runs.
#[test]
fn a_due_entry_its_record_contradicts_is_made_to_agree_with_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    f.update(|r| r.stopped(1.0)).unwrap();
    let a = begin(&f, Kind::Archive, 1.0);
    f.update(|r| r.finish(&a, saved(1, true), 2.0)).unwrap();
    // The record names a release due at 500; the entry is left saying an archive due now.
    let entry = std::fs::read_dir(f.state.join(run_storage::DUE)).unwrap().next().unwrap().unwrap().path();
    let mut said: serde_json::Value = serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
    assert_eq!((&said["kind"], &said["next_at"]), (&serde_json::json!("release"), &serde_json::json!(500.0)));
    said["kind"] = "archive".into();
    said["next_at"] = 0.0.into();
    std::fs::write(&entry, said.to_string()).unwrap();
    assert!(run_storage::due(&f.state, Kind::Archive, 600.0, false).unwrap().is_empty());
    let repaired: serde_json::Value = serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
    assert_eq!((&repaired["kind"], &repaired["next_at"]), (&serde_json::json!("release"), &serde_json::json!(500.0)));
    assert_eq!(run_storage::due(&f.state, Kind::Release, 600.0, false).unwrap().len(), 1);
}

/// A temporary file a service that died mid-write left in the due folder is not an entry:
/// no runner reads it as one (one kept a runner looking every second for a job that did not
/// exist), and the service's start removes it.
#[test]
fn a_temporary_file_left_in_the_due_folder_is_not_an_entry() {
    let dir = tempfile::tempdir().unwrap();
    let f = fleet(dir.path());
    let due = f.state.join(run_storage::DUE);
    std::fs::create_dir_all(&due).unwrap();
    let left = due.join("one.zgp9Rh.tmp");
    std::fs::write(&left, format!(r#"{{"work":"{}","key":"f1","kind":"release","next_at":0.0}}"#, f.work.display())).unwrap();
    assert!(run_storage::due(&f.state, Kind::Release, 100.0, false).unwrap().is_empty());
    assert_eq!(run_storage::next_due(&f.state, Kind::Release), None);
    assert!(left.exists(), "a listing removes nothing it does not own");
    assert_eq!(run_storage::remove_leftovers(&f.state), 1);
    assert!(!left.exists());
}
