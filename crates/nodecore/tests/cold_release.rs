//! A cold release of real run folders saved to real archive versions; only
//! the host service's part (the fleet's images) is stood in for.

use nodecore::{coldstore as c, run_storage, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// The host service's part: it records what it was asked, and may call a folder unavailable.
struct Images {
    work: PathBuf,
    unavailable: Option<&'static str>,
    asked: Mutex<Vec<String>>,
}
impl Images {
    fn new(work: &Path) -> Self {
        Images { work: work.to_owned(), unavailable: None, asked: Mutex::default() }
    }
    fn ask(&self, what: &str, path: &Path) {
        let rel = path.strip_prefix(&self.work).unwrap_or(path).display().to_string();
        self.asked.lock().unwrap().push(format!("{what} {rel}"));
    }
}
impl c::VolumeImages for Images {
    fn mount_workspace(&self, work: &Path) -> Result<()> {
        self.ask("mount", work);
        Ok(())
    }
    fn unavailable(&self, path: &Path) -> Result<Option<String>> {
        self.ask("check", path);
        Ok(self.unavailable.map(String::from))
    }
    fn release_image(&self, path: &Path) -> Result<()> {
        self.ask("release", path);
        Ok(())
    }
}

fn release_attempt(saved: run_storage::Saved, checkpoint: Option<u64>) -> run_storage::Attempt {
    run_storage::Attempt { kind: run_storage::Kind::Release, id: 1, attempt: 1, revision: saved.revision, checkpoint, saved: Some(saved) }
}

#[test]
fn a_release_that_committed_finishes_on_replay_without_checking_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let work = root.join("control/projects/f");
    let archives = tmp.path().join("archives");
    let log = work.join("network/connections.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::create_dir_all(work.join("runtime")).unwrap();
    fs::write(&log, "previous connections").unwrap();
    fs::write(work.join(c::COMMITTED), r#"{"tops":{"network/connections.log":[0,0]},"records":["network/connections.log"]}"#).unwrap();
    let fleet = run_storage::Fleet::new(&root, &work, "f");
    let saved = run_storage::Saved { revision: 1, archive: 7, verified_remote: true };
    // The fleet is not stopped (it has no authority): a committed release does not look again.
    assert_eq!(c::release(&Images::new(&work), &fleet, &release_attempt(saved, Some(7)), &archives, true), run_storage::Outcome::Done);
    assert!(!log.exists());
}

// ---------------------------------------------------------------------------------------
// A release and a restore of a real run folder saved to a real archive version.

/// A stopped fleet's run folder, saved as archive version 1.
struct Run {
    _tmp: tempfile::TempDir,
    work: PathBuf,
    archives: PathBuf,
    fleet: run_storage::Fleet,
}

const FILES: &[(&str, &str)] = &[
    ("agents/a/journal.jsonl", "{\"line\":1}\n"),
    ("requests/r1.json", "{\"request\":1}"),
    ("telemetry/t.log", "telemetry"),
    ("executions/e1.json", "{\"execution\":1}"),
    ("volumes/data", "sample"),
    ("volumes/sub/deep.txt", "deep"),
    ("network/connections.log", "connections"),
    ("network/connections.log.1", "older connections"),
    ("vms/v/upper.ext4", "disk-data"),
    ("vms/v/vm.json", "{}"),
    ("history/h.json", "{}"),
    ("keys/k", "key"),
];


impl Run {
    fn new() -> Self {
        Self::with_disks(true)
    }

    fn with_disks(disks: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let control = state.join("control");
        let work = control.join("projects/f");
        let archives = tmp.path().join("archives");
        for (path, text) in FILES {
            fs::create_dir_all(work.join(path).parent().unwrap()).unwrap();
            fs::write(work.join(path), text).unwrap();
        }
        // A record the pack rewrites: it names a path of this node outside the run folder, as
        // an agent started from the node's own programs does.
        fs::write(work.join("agents/a/agent.json"), format!(r#"{{"program":"{}/app/bin/agent"}}"#, state.display())).unwrap();
        fs::create_dir_all(work.join("volumes/empty")).unwrap();
        fs::create_dir_all(work.join("runtime")).unwrap();
        fs::write(control.join("control.sqlite"), b"").unwrap();
        let out = c::archive_path(&archives, &work, 1);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        // The pack job names the node (the control root's parent), so its paths are stored as tokens.
        let options = multiplet_archive::runpack::Options { disks, node_root: Some(&state), ..Default::default() };
        multiplet_archive::runpack::pack(&work, &out, &options, &|| {}, |w, root, agents, run, totals| {
            multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])
        })
        .unwrap();
        let fleet = run_storage::Fleet::new(&state, &work, "f");
        Run { _tmp: tmp, work, archives, fleet }
    }

    /// The fleet ran and stopped: its authority asks it stopped and its meter closed it.
    fn stop(&self) {
        use meter::execution_meter::{FleetShape, Meter, Update};
        let permission = meter::authority::Permission { uid: "uid-f".into(), workspace: self.work.clone(), ..Default::default() };
        let spec: FleetShape = serde_json::from_str(r#"{"vms":[{"id":"v","cpuQuota":1,"memoryMiB":512}],"agents":[{"id":"a","vm":"v"}]}"#).unwrap();
        let meter = Meter::new();
        meter.update(&self.work, Update { spec: Some(spec), running: Some(true), permission: Some(permission.clone()), ready: true, ..Default::default() }).unwrap();
        meter.update(&self.work, Update { running: Some(false), permission: Some(permission), ..Default::default() }).unwrap();
        let snapshot = serde_json::json!({"version":1,"mode":"managed","uid":"uid-f","workspace":self.work,"generation":1,"epoch":1,
            "sequence":2,"requested":"stopped","effective":"stopped","constraints":[],"stopped_at":5.0});
        let path = meter::authority::path(&self.work).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        kernel::fs::atomic_json(&path, &snapshot).unwrap();
        assert_eq!(meter::authority::stopped_since(&self.work).unwrap(), Some(5.0));
    }

    /// Every path under the run folder (its lock and record aside), with what it holds.
    fn listing(&self) -> Vec<String> {
        let mut found = vec![];
        let mut stack = vec![self.work.clone()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(&self.work).unwrap().display().to_string();
                if path.is_dir() {
                    found.push(format!("{rel}/"));
                    stack.push(path);
                } else if !rel.starts_with("holds/") && !["runtime/lifecycle.lock", "runtime/run-storage.json", "runtime/run-storage.lock", "runtime/execution-usage.lock", c::COMMITTED].contains(&rel.as_str()) {
                    found.push(format!("{rel} {}", fs::read_to_string(&path).unwrap_or_else(|_| "<binary>".into())));
                }
            }
        }
        found.sort();
        found
    }

    /// The record as stored, its times and attempt ids as they are.
    fn record(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.work.join(run_storage::RECORD)).unwrap()).unwrap()
    }
}

#[test]
fn a_release_removes_the_saved_bulk_and_records_what_it_committed_to() {
    let run = Run::new();
    run.stop();
    let fleet = &run.fleet;
    fleet.update(|r| r.stopped(5.0)).unwrap();
    let pack = fleet.update(|r| r.begin(run_storage::Kind::Archive, 6.0, false)).unwrap().unwrap();
    fleet.update(|r| r.finish(&pack, run_storage::Outcome::Saved { archive: 1, verified: true, release_at: 7.0, unsaved: vec![] }, 7.0)).unwrap();
    let release = fleet.update(|r| r.begin(run_storage::Kind::Release, 8.0, false)).unwrap().unwrap();
    let begun = run.record();

    let real = Images::new(&run.work);
    assert_eq!(c::release(&real, fleet, &release, &run.archives, false), run_storage::Outcome::Done);
    let checkpointed = run.record();
    fleet.update(|r| r.finish(&release, run_storage::Outcome::Done, 9.0)).unwrap();

    // What it committed to removing besides the fixed paths: the capture records the save covers.
    let committed: serde_json::Value = serde_json::from_slice(&fs::read(run.work.join(c::COMMITTED)).unwrap()).unwrap();
    assert_eq!(committed, serde_json::json!({"records": ["network/connections.log", "network/connections.log.1"]}));
    for folder in ["agents", "agents/a", "executions", "requests", "telemetry", "volumes", "volumes/empty", "volumes/sub"] {
        assert!(fs::symlink_metadata(run.work.join(folder)).is_err(), "{folder} was not released");
    }
    // The record: the job checkpointed (committed) before anything went, then released.
    assert_eq!(checkpointed["job"]["checkpoint"], 1);
    let mut uncheckpointed = checkpointed.clone();
    uncheckpointed["job"].as_object_mut().unwrap().remove("checkpoint");
    assert_eq!(uncheckpointed, begun);
    assert_eq!(run.record(), serde_json::json!({"local":{"state":"released","revision":1},
        "saved":{"revision":1,"archive":1,"verified_remote":true},"jobs":2,"stopped_at":5.0}));
    // The bulk, the capture records and the disks went; the rest stayed.
    assert_eq!(run.listing(), [
        "history/", "history/h.json {}", "holds/", "keys/", "keys/k key", "network/", "runtime/",
        "vms/", "vms/v/", "vms/v/vm.json {}",
    ]);
    // Each released image was let go before its folder went; nothing else was asked.
    assert_eq!(*real.asked.lock().unwrap(), [
        "mount ", "check volumes/empty", "check volumes/sub",
        "release agents", "release requests", "release telemetry", "release executions", "release volumes",
    ]);
    // Not kept on the node: the local version went (the verified copy elsewhere holds it).
    assert_eq!(fs::read_dir(run.archives.join("f")).unwrap().count(), 0);

    // A released fleet does not start again: its saved run is a dataset a new fleet mounts.
    assert!(matches!(fleet.update(|r| r.start_wanted()).unwrap(), run_storage::Wait::Failed(_)));
}

#[test]
fn a_release_removes_nothing_the_save_does_not_cover() {
    let run = Run::new();
    let saved = run_storage::Saved { revision: 1, archive: 1, verified_remote: true };
    let failed = |o: run_storage::Outcome, what: &str| matches!(&o, run_storage::Outcome::Failed { reason, .. } if reason.contains(what)) || panic!("{o:?}");
    let release = |real: &Images, saved| c::release(real, &run.fleet, &release_attempt(saved, None), &run.archives, true);
    let real = Images::new(&run.work);
    let before = run.listing();
    // A fleet that is not stopped keeps its folder.
    assert!(failed(release(&real, saved), "not stopped"));
    run.stop();
    // Without a verified copy nothing goes.
    assert!(failed(release(&real, run_storage::Saved { verified_remote: false, ..saved }), "no verified save"));
    // An image the host cannot vouch for holds it up.
    let unmounted = Images { unavailable: Some("missing"), ..Images::new(&run.work) };
    assert!(failed(release(&unmounted, saved), "not released: missing"));
    // What cannot be read is kept here: no save would cover it.
    use std::os::unix::fs::PermissionsExt;
    let locked = run.work.join("volumes/sub");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let kept = release(&real, saved);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(&kept, run_storage::Outcome::Unreadable(why) if why.contains("volumes/sub")), "{kept:?}");
    // A file or a disk changed since the save: saved again.
    fs::write(run.work.join("volumes/data"), "changed since").unwrap();
    fs::write(run.work.join("vms/v/upper.ext4"), "disk-data grew").unwrap();
    let changed = release(&real, saved);
    assert!(matches!(&changed, run_storage::Outcome::Changed(why) if why.contains("vms/v/upper.ext4") && why.contains("volumes/data")), "{changed:?}");
    let now = run.listing();
    assert_eq!(now.len(), before.len() + 1, "{now:?}");
    assert!(!run.work.join(c::COMMITTED).exists());
}

#[test]
fn a_release_succeeds_without_archived_vm_disks_and_removes_local_disks() {
    let run = Run::with_disks(false);
    run.stop();
    let fleet = &run.fleet;
    fleet.update(|r| r.stopped(5.0)).unwrap();
    let pack = fleet.update(|r| r.begin(run_storage::Kind::Archive, 6.0, false)).unwrap().unwrap();
    fleet.update(|r| r.finish(&pack, run_storage::Outcome::Saved { archive: 1, verified: true, release_at: 7.0, unsaved: vec![] }, 7.0)).unwrap();
    let release = fleet.update(|r| r.begin(run_storage::Kind::Release, 8.0, false)).unwrap().unwrap();
    let real = Images::new(&run.work);
    assert_eq!(c::release(&real, fleet, &release, &run.archives, false), run_storage::Outcome::Done);
    assert!(!run.work.join("vms/v/upper.ext4").exists());
    assert!(!run.work.join("volumes").exists());
}
