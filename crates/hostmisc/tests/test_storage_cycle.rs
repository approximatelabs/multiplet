//! A stopped fleet's run folder through its whole storage cycle as the host service runs it:
//! the stop told to its record, the archive job (the real packer program, from a snapshot,
//! the node named as the platform config names it), the release with the real export
//! images, the restore for a start, and a second stop that changed nothing. Every step goes
//! through the runner the host service uses (`run_storage::run_due_when`) with the same
//! arguments (`node/src/host_coldstore.rs`), on a run folder laid out as on a node:
//! `<state>/control/projects/<fleet>`.
//!
//! Stood in for: the fleet's stop itself. The meter's record is written through the meter
//! (`Meter::update`) and the published authority snapshot as the controller publishes it;
//! both are only read by `stopped_since`, which says when the fleet stopped, not where
//! anything is, so they cannot hide a path the cycle gets wrong. The images adapter below
//! is host_coldstore's `HostColdStore`, which lives in the node crate (that crate cannot
//! run this crate's packer program): it hands each call to the real `Exportfs`.
mod common;

use common::Temp;
use hostmisc::archive_job;
use hostmisc::node::Node;
use multiplet_meter as meter;
use nodecore::coldstore::{self, VolumeImages};
use nodecore::run_storage::{self, Fleet, Kind, Local, Outcome, Wait};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const FLEET: &str = "0f8e3c2a-5b1d-4e6f-9a7b-2c3d4e5f6a7b";

/// host_coldstore's `HostColdStore`: each call handed to the node's export images.
struct Images<'a>(&'a multiplet_disk::exports::exportfs::Exportfs);

fn exported(e: multiplet_disk::exports::Error) -> nodecore::Error {
    nodecore::Error::from_rendered(e.class(), e.to_string())
}

impl VolumeImages for Images<'_> {
    fn mount_workspace(&self, work: &Path) -> nodecore::Result<()> {
        self.0.mount_workspace(work).map(drop).map_err(exported)
    }
    fn unavailable(&self, path: &Path) -> nodecore::Result<Option<String>> {
        self.0.unavailable(path).map_err(exported)
    }
    fn release_image(&self, path: &Path) -> nodecore::Result<()> {
        self.0.release(path).map(drop).map_err(exported)
    }
}

/// One entry of the tree: its kind, mode, modification time (ns) and bytes (a link's target).
type Tree = BTreeMap<Vec<u8>, (char, u32, i128, Vec<u8>)>;

/// Every entry under `top` (not following links), by its path relative to `top`.
fn tree(top: &Path) -> Tree {
    let mut found = Tree::new();
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let info = fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(top).unwrap().as_os_str().as_bytes().to_vec();
            let mtime = i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec());
            let (kind, bytes) = if info.is_symlink() {
                ('l', fs::read_link(&path).unwrap().into_os_string().into_vec())
            } else if info.is_dir() {
                stack.push(path.clone());
                ('d', Vec::new())
            } else {
                ('f', fs::read(&path).unwrap())
            };
            found.insert(rel, (kind, info.mode(), mtime, bytes));
        }
    }
    found
}

use std::os::unix::ffi::OsStringExt;

/// What differs between two trees, by path (at most a few, shown briefly).
fn differences(before: &Tree, after: &Tree) -> Vec<String> {
    let mut out = Vec::new();
    for (path, was) in before {
        let shown = String::from_utf8_lossy(path);
        match after.get(path) {
            None => out.push(format!("{shown}: gone")),
            Some(now) if now != was => out.push(format!(
                "{shown}: kind {}->{} mode {:o}->{:o} mtime {}->{} bytes {}->{}{}",
                was.0, now.0, was.1, now.1, was.2, now.2, was.3.len(), now.3.len(),
                if was.3 == now.3 { "" } else { " (bytes differ)" }
            )),
            _ => (),
        }
    }
    for path in after.keys().filter(|p| !before.contains_key(*p)) {
        out.push(format!("{}: new", String::from_utf8_lossy(path)));
    }
    out
}

/// What the storage machinery itself keeps in the run folder: not the fleet's data.
fn machinery(path: &[u8]) -> bool {
    let path = String::from_utf8_lossy(path);
    path == "holds" || path.starts_with("holds/") || [
        run_storage::RECORD, run_storage::LOCK, coldstore::LOCK, coldstore::COMMITTED,
        archive_job::PROGRESS, archive_job::LOG, archive_job::CLAIM,
    ].contains(&path.as_ref())
}

/// The fleet's data: the tree without the machinery, and without the times of the two
/// folders the machinery writes into (the run folder's own entry is not in the tree).
fn data(top: &Path) -> Tree {
    let mut found: Tree = tree(top).into_iter().filter(|(path, _)| !machinery(path)).collect();
    if let Some(runtime) = found.get_mut(b"runtime".as_slice()) {
        runtime.2 = 0;
    }
    found
}

fn put(path: &Path, bytes: &[u8], mode: u32, seconds: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    times(path, seconds);
}

/// A time with nanoseconds, as a guest's clock leaves them.
fn times(path: &Path, seconds: u64) {
    let at = UNIX_EPOCH + Duration::new(seconds, 123_456_789);
    let file = fs::File::open(path).unwrap();
    file.set_times(fs::FileTimes::new().set_accessed(at).set_modified(at)).unwrap();
}

/// A stopped fleet's run folder as a node holds it, under `<state>/control/projects/<fleet>`.
fn lay_out(state: &Path, work: &Path) {
    let (node, run) = (state.display().to_string(), work.display().to_string());
    // Contract 9 instances, each record naming paths of the node and of the run folder.
    for (id, name) in [("i-1", "root/alice"), ("i-2", "root/bob")] {
        let dir = work.join("agents/instances").join(id);
        let record = json!({"id": name, "program": format!("{node}/app/bin/agent"), "cwd": format!("{run}/volumes/data"),
                            "models": format!("{node}/control/models"), "socket": format!("{run}/runtime/{id}.sock")});
        put(&dir.join("instance.json"), format!("{record}\n").as_bytes(), 0o644, 1_700_000_100);
        let journal: String = (0..50).map(|n| format!("{{\"n\":{n},\"read\":\"{run}/volumes/data/nested/deep/file.txt\"}}\n")).collect();
        put(&dir.join("journal.jsonl"), journal.as_bytes(), 0o600, 1_700_000_101);
        put(&dir.join("trace.jsonl"), b"{\"span\":1}\n", 0o644, 1_700_000_102);
    }
    // A record over the chunk size, naming the node on every line.
    let long: String = (0..30_000).map(|n| format!("{{\"step\":{n},\"tool\":\"{node}/app/bin/tool\",\"in\":\"{run}/volumes\"}}\n")).collect();
    assert!(long.len() > 2 << 20);
    let mut big_record = format!("{{\"id\":\"root/carol\",\"program\":\"{node}/app/bin/agent\"}}\n");
    big_record.push_str(&long);
    put(&work.join("agents/instances/i-3/instance.json"), big_record.as_bytes(), 0o644, 1_700_000_103);
    // An instance of an earlier contract: `agents/<name>/agent.json`.
    put(&work.join("agents/dave/agent.json"), format!("{{\"program\":\"{node}/app/bin/agent\",\"cwd\":\"{run}\"}}").as_bytes(), 0o644, 1_700_000_104);
    std::os::unix::fs::symlink("agent.json", work.join("agents/dave/latest")).unwrap();
    // Captures, telemetry, executions.
    put(&work.join("requests/i-root%2Falice/0001.json"), b"{\"model\":\"m\",\"prompt\":\"hello\"}", 0o644, 1_700_000_110);
    put(&work.join("telemetry/usage.jsonl"), b"{\"tokens\":3}\n", 0o644, 1_700_000_111);
    put(&work.join("executions/e-1.json"), b"{\"exit\":0}", 0o644, 1_700_000_112);
    // What stays on the node through a release, the pack rewriting some of it.
    put(&work.join("current.json"), format!("{{\"work\":\"{run}\",\"node\":\"{node}\"}}").as_bytes(), 0o644, 1_700_000_120);
    put(&work.join("runtime/models.json"), format!("{{\"m\":{{\"weights\":\"{node}/models/m\"}}}}").as_bytes(), 0o644, 1_700_000_121);
    put(&work.join("history/0001.json"), format!("{{\"cwd\":\"{run}\"}}").as_bytes(), 0o644, 1_700_000_122);
    // A VM: its console log, its record and its disk (a hole, then data).
    put(&work.join("vms/worker/console.log"), format!("booted from {node}/images/base\nmounted {run}/volumes/data\n").as_bytes(), 0o640, 1_700_000_130);
    put(&work.join("vms/worker/vm.json"), b"{\"id\":\"worker\"}", 0o644, 1_700_000_131);
    let disk = work.join("vms/worker/upper.ext4");
    let file = fs::File::create(&disk).unwrap();
    file.set_len(3 << 20).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, b"ext4 superblock and some guest data", 2 << 20).unwrap();
    drop(file);
    times(&disk, 1_700_000_132);
    // A volume: nested folders, an empty one, a link, a name that is not UTF-8, a file over
    // the chunk size, an executable.
    put(&work.join("volumes/data/nested/deep/file.txt"), b"deep", 0o640, 1_700_000_140);
    put(&work.join("volumes/data/run.sh"), b"#!/bin/sh\n", 0o755, 1_700_000_141);
    let big: Vec<u8> = (0..(5u32 << 19)).map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    put(&work.join("volumes/data/big.bin"), &big, 0o644, 1_700_000_142);
    put(&work.join("volumes/data").join(OsStr::from_bytes(b"caf\xe9-\xff.bin")), b"latin-1 name", 0o644, 1_700_000_143);
    std::os::unix::fs::symlink("nested/deep/file.txt", work.join("volumes/data/link")).unwrap();
    fs::create_dir_all(work.join("volumes/data/empty")).unwrap();
    fs::create_dir_all(work.join("volumes/scratch/a/b")).unwrap();
    fs::set_permissions(work.join("volumes/data/nested"), fs::Permissions::from_mode(0o750)).unwrap();
    // Folders whose modes are not the default: private, group-only, setgid (shared group
    // ownership for what is made in it), sticky (anyone writes, only owners remove).
    for (dir, mode) in [("volumes/data/private", 0o700), ("volumes/data/group", 0o750), ("volumes/data/shared", 0o2775), ("volumes/scratch/drop", 0o1777)] {
        put(&work.join(dir).join("note.txt"), dir.as_bytes(), 0o644, 1_700_000_170);
        fs::set_permissions(work.join(dir), fs::Permissions::from_mode(mode)).unwrap();
    }
    // Connection logs, the current and a rotated one.
    put(&work.join("network/connections.log"), b"10.0.0.2 -> 1.1.1.1:443\n", 0o644, 1_700_000_150);
    put(&work.join("network/connections.log.1"), b"10.0.0.2 -> 8.8.8.8:53\n", 0o644, 1_700_000_151);
    // Folder times last: writing into them moved theirs.
    for (n, dir) in ["volumes/data/nested/deep", "volumes/data/nested", "volumes/data/empty", "volumes/scratch/a/b", "volumes/scratch/a",
                     "volumes/scratch", "volumes/data", "volumes", "agents/dave", "agents/instances/i-1", "agents/instances/i-2",
                     "agents/instances/i-3", "agents/instances", "agents", "requests/i-root%2Falice", "requests", "telemetry",
                     "executions", "history", "vms/worker", "vms", "network", "volumes/data/private", "volumes/data/group",
                     "volumes/data/shared", "volumes/scratch/drop"].iter().enumerate() {
        times(&work.join(dir), 1_700_000_200 + n as u64);
    }
}

/// The node: its state root, the fleet's run folder, the platform config the host reads.
struct Cycle {
    _tmp: Temp,
    control: PathBuf,
    work: PathBuf,
    config: Value,
    node: Node,
    running: run_storage::Running,
}

impl Cycle {
    /// `linked`: the platform config names the node's state root through a link, as a node
    /// whose data disk is mounted elsewhere and linked into place may.
    fn new(linked: bool) -> Self {
        let tmp = Temp::new();
        let real = tmp.join("state");
        let state = if linked {
            std::os::unix::fs::symlink(&real, tmp.join("node")).unwrap();
            tmp.join("node")
        } else {
            real.clone()
        };
        let control = state.join("control");
        // The host service is told of a fleet by its resolved run folder (driver dispatch `resolved`).
        let work = real.join("control/projects").join(FLEET);
        fs::create_dir_all(&work).unwrap();
        // The records name paths as a program that asks the kernel where it is (`getcwd`): resolved.
        lay_out(&real, &work);
        // The platform config: the archive settings left to their defaults (under the
        // control root), but a snapshot that copies where the filesystem has no reflinks.
        let config = json!({"controlRoot": control, "archive": {"snapshot": "copy"}});
        let node = Node::new(env!("CARGO_BIN_EXE_archive_job"), env!("CARGO_BIN_EXE_launcher"));
        Cycle { _tmp: tmp, control, work, config, node, running: Default::default() }
    }

    /// The fleet ran and stopped at `at`: its meter closed it and its authority published the stop.
    fn stop(&self, at: f64, sequence: u64) {
        use meter::execution_meter::{FleetShape, Meter, Update};
        let permission = meter::authority::Permission { uid: FLEET.into(), workspace: self.work.clone(), ..Default::default() };
        let spec: FleetShape = serde_json::from_str(r#"{"vms":[{"id":"worker","cpuQuota":1,"memoryMiB":512}],"agents":[{"id":"root/alice","vm":"worker"}]}"#).unwrap();
        let meter = Meter::new();
        meter.update(&self.work, Update { spec: Some(spec), running: Some(true), permission: Some(permission.clone()), ready: true, ..Default::default() }).unwrap();
        meter.update(&self.work, Update { running: Some(false), permission: Some(permission), ..Default::default() }).unwrap();
        let snapshot = json!({"version":1,"mode":"managed","uid":FLEET,"workspace":self.work,"generation":1,"epoch":1,
            "sequence":sequence,"requested":"stopped","effective":"stopped","constraints":[],"stopped_at":at});
        let path = meter::authority::path(&self.work).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        multiplet_kernel::fs::atomic_json(&path, &snapshot).unwrap();
        assert_eq!(meter::authority::stopped_since(&self.work).unwrap(), Some(at));
    }

    /// The host service's `storage` call for `action`, as host_coldstore makes it.
    fn told(&self, action: &str, _now: f64) -> Option<Wait> {
        let node = multiplet_kernel::paths::NodePaths::of_work(&self.work).unwrap();
        let record = Fleet::new(node.state(), &self.work, FLEET);
        record.reconcile(meter::authority::stopped_since(&self.work).unwrap()).unwrap();
        match action {
            "stopped" => None,
            "start" => Some(record.update(run_storage::Record::start_wanted).unwrap()),
            // The control plane verified its copy of the saved version (node API `mark_stored`).
            "verified" => {
                let archive = record.read().unwrap().saved.unwrap().archive;
                let at = meter::authority::stopped_since(&self.work).unwrap().map(run_storage::release_at);
                assert!(record.update(|r| r.verified(archive, at)).unwrap());
                None
            }
            // The fleet is deleted (node API `delete`, before its erasure).
            "delete" => {
                archive_job::deleted(&self.node, &record, &self.config).unwrap();
                None
            }
            _ => unreachable!(),
        }
    }

    /// One pass of the host service's runner for `kind` at `now`, as host_coldstore's `run_once`.
    fn run(&self, kind: Kind, now: f64) -> Vec<Outcome> {
        let state = multiplet_kernel::paths::NodePaths::of_control(&self.control).unwrap().state().to_owned();
        let settings = archive_job::settings(&self.config).unwrap();
        let root = settings.root.clone().unwrap();
        let policy = coldstore::settings();
        assert!(policy.enabled);
        let images = Images(&self.node.exportfs);
        let mut seen = Vec::new();
        let ready = |fleet: &Fleet| archive_job::let_go_pending(&self.node, &fleet.work);
        let ran = run_storage::run_due_when(&state, kind, now, false, &self.running, ready, |fleet, attempt| {
            let outcome = match kind {
                Kind::Archive => archive_job::archive(&self.node, fleet, attempt, &self.config),
                Kind::Release => coldstore::release(&images, fleet, attempt, &root,
                    policy.keep_local_archive || !coldstore::linked(&fleet.work)),
            };
            seen.push(outcome.clone());
            outcome
        }).unwrap();
        assert_eq!(ran, seen.len());
        seen
    }

    fn record(&self) -> run_storage::Record {
        run_storage::read(&self.work).unwrap()
    }

    /// The fleet as the runner names it.
    fn fleet(&self) -> Fleet {
        Fleet::new(multiplet_kernel::paths::NodePaths::of_control(&self.control).unwrap().state(), &self.work, FLEET)
    }

    /// Change the record as a service writes it.
    fn record_update(&self, change: impl FnOnce(&mut run_storage::Record)) {
        self.fleet().update(change).unwrap();
    }
}

fn kind_of(record: &run_storage::Record) -> Option<Kind> {
    record.due().map(|(kind, _)| kind)
}

#[test]
fn a_stopped_fleet_is_saved_released_and_restored_as_it_was_and_an_unchanged_stop_releases_again() {
    cycle(false);
}

#[test]
fn the_cycle_holds_when_the_node_is_named_through_a_link_and_its_records_name_it_resolved() {
    cycle(true);
}

fn cycle(linked: bool) {
    let c = Cycle::new(linked);
    let stopped_at = 5.0;
    let release_at = run_storage::release_at(stopped_at);

    // The stop, told to the record: an archive is due.
    c.stop(stopped_at, 2);
    // The fleet as it stopped (its meter wrote its last records).
    let before = data(&c.work);
    assert_eq!(c.told("stopped", stopped_at), None);
    assert_eq!((c.record().local, kind_of(&c.record())), (Local::Present { revision: 1 }, Some(Kind::Archive)));

    // The archive job: the packer program from a snapshot, into version 1 under the control root.
    let saved = c.run(Kind::Archive, stopped_at);
    assert!(matches!(saved.as_slice(), [Outcome::Saved { archive: 1, verified: true, unsaved, .. }] if unsaved.is_empty()), "{saved:?}");
    let record = c.record();
    assert_eq!(record.saved, Some(run_storage::Saved { revision: 1, archive: 1, verified_remote: true }));
    assert_eq!(kind_of(&record), Some(Kind::Release));
    assert_eq!(differences(&before, &data(&c.work)), Vec::<String>::new(), "the pack changed nothing of the fleet's");
    let versions = c.control.join("run-archives").join(FLEET);
    assert!(versions.join("1/manifest.json").is_file() && versions.join("1.seal.json").is_file());
    assert!(!versions.join("job-1.snapshot").exists(), "the snapshot went once the version was saved");

    // Not due before its time; at its time the release finds nothing changed and frees the bulk.
    assert_eq!(c.run(Kind::Release, release_at - 1.0), []);
    assert_eq!(c.run(Kind::Release, release_at), [Outcome::Done]);
    let record = c.record();
    assert_eq!((record.local, record.job.is_none()), (Local::Released { revision: 1 }, true));
    for gone in ["agents", "requests", "telemetry", "executions", "volumes", "network/connections.log",
                 "network/connections.log.1", "vms/worker/upper.ext4"] {
        assert!(fs::symlink_metadata(c.work.join(gone)).is_err(), "{gone} was not released");
    }
    for kept in ["current.json", "runtime/models.json", "history/0001.json", "vms/worker/console.log"] {
        assert!(c.work.join(kept).is_file(), "{kept} went");
    }
    // A standalone node keeps its saved versions: they are where its saved runs live.
    assert!(versions.join("1/manifest.json").is_file());

    // The run has left the node: the fleet does not start again, and nothing is scheduled.
    assert!(matches!(c.told("start", release_at + 1.0), Some(Wait::Failed(_))));
    assert!(c.record().job.is_none());
}

/// Past every due time this test sets (all are near the epoch) and past the wall clock,
/// which is when a job the record schedules itself falls due.
const LATER: f64 = 1e12;

#[test]
fn a_linked_node_releases_once_the_control_plane_verified_its_copy() {
    let c = Cycle::new(false);
    // Linked: the node service keeps its link where it keeps its own files, in the control
    // root (its state folder: `multiplet-node --state <controlRoot>`).
    fs::write(c.control.join(nodecore::dialin::LINK_FILE), r#"{"control_url":"https://control.invalid"}"#).unwrap();
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    let saved = c.run(Kind::Archive, 5.0);
    assert!(matches!(saved.as_slice(), [Outcome::Saved { archive: 1, verified: false, .. }]), "{saved:?}");
    assert_eq!(c.record().saved, Some(run_storage::Saved { revision: 1, archive: 1, verified_remote: false }));
    assert_eq!(kind_of(&c.record()), None, "no release before the control plane's copy is verified");
    assert_eq!(c.run(Kind::Release, LATER), []);
    let versions = c.control.join("run-archives").join(FLEET);
    assert!(versions.join("1/manifest.json").is_file());
    // The control plane verified its copy: released after the retention, the local version dropped.
    c.told("verified", LATER);
    assert_eq!(kind_of(&c.record()), Some(Kind::Release));
    assert_eq!(c.run(Kind::Release, LATER), [Outcome::Done]);
    assert_eq!(c.record().local, Local::Released { revision: 1 });
    assert!(!versions.join("1").exists(), "a linked node keeps no version the control plane holds");
    // The run has left the node: the fleet does not start again, and nothing is scheduled.
    assert!(matches!(c.told("start", LATER), Some(Wait::Failed(_))));
    assert!(c.record().job.is_none());
}

#[test]
fn with_local_versions_kept_a_linked_node_releases_a_verified_fleet_keeping_every_version() {
    // `storage.keep_local_archive` set (on this thread, where the runner's release runs).
    multiplet_config::set_thread(multiplet_config::config_with(json!({"storage.keep_local_archive": true})));
    assert!(coldstore::settings().keep_local_archive);
    let c = Cycle::new(false);
    fs::write(c.control.join(nodecore::dialin::LINK_FILE), r#"{"control_url":"https://control.invalid"}"#).unwrap();
    // Two stops, each saved; neither verified by the control plane yet.
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(matches!(c.run(Kind::Archive, 5.0).as_slice(), [Outcome::Saved { archive: 1, verified: false, .. }]));
    c.stop(6.0, 4);
    c.told("stopped", 6.0);
    assert!(matches!(c.run(Kind::Archive, 6.0).as_slice(), [Outcome::Saved { archive: 2, verified: false, .. }]));
    // The record says verified: the bulk goes, every local version stays.
    c.told("verified", LATER);
    assert_eq!(c.run(Kind::Release, LATER), [Outcome::Done]);
    assert_eq!(c.record().local, Local::Released { revision: 2 });
    assert!(fs::symlink_metadata(c.work.join("volumes")).is_err(), "the bulk was not released");
    let versions = c.control.join("run-archives").join(FLEET);
    for number in ["1", "2"] {
        assert!(versions.join(number).join("manifest.json").is_file(), "version {number} went");
    }
    // The run has left the node: the fleet does not start again, and nothing is scheduled.
    assert!(matches!(c.told("start", LATER), Some(Wait::Failed(_))));
    assert!(c.record().job.is_none());
}


/// The cycle up to its first save: stopped at 5 s, saved as version 1.
fn saved_once(linked: bool) -> Cycle {
    let c = Cycle::new(linked);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(matches!(c.run(Kind::Archive, 5.0).as_slice(), [Outcome::Saved { archive: 1, .. }]));
    c
}

fn changed(outcome: &[Outcome], what: &str) -> bool {
    matches!(outcome, [Outcome::Changed(why)] if why.contains(what))
}

#[test]
fn a_folder_changed_after_its_save_is_saved_again_and_then_released() {
    let c = saved_once(false);
    put(&c.work.join("volumes/data/run.sh"), b"#!/bin/sh\nexit 1\n", 0o755, 1_700_000_300);
    let found = c.run(Kind::Release, LATER);
    assert!(changed(&found, "volumes/data/run.sh: changed since the archive"), "{found:?}");
    let record = c.record();
    assert_eq!((record.local, record.saved_again, kind_of(&record)), (Local::Present { revision: 2 }, true, Some(Kind::Archive)));
    assert!(matches!(c.run(Kind::Archive, LATER).as_slice(), [Outcome::Saved { archive: 2, .. }]));
    assert_eq!(c.run(Kind::Release, LATER), [Outcome::Done]);
    assert_eq!(c.record().local, Local::Released { revision: 2 });
}

#[test]
fn a_folder_changed_again_after_its_second_save_is_kept_and_nothing_more_is_due() {
    let c = saved_once(false);
    put(&c.work.join("volumes/data/run.sh"), b"#!/bin/sh\nexit 1\n", 0o755, 1_700_000_300);
    assert!(changed(&c.run(Kind::Release, LATER), "run.sh"));
    assert!(matches!(c.run(Kind::Archive, LATER).as_slice(), [Outcome::Saved { archive: 2, .. }]));
    put(&c.work.join("volumes/data/run.sh"), b"#!/bin/sh\nexit 2\n", 0o755, 1_700_000_400);
    assert!(changed(&c.run(Kind::Release, LATER), "run.sh"));
    let record = c.record();
    let job = record.job.clone().unwrap();
    assert_eq!((job.kind, job.parked, record.local), (Kind::Release, true, Local::Present { revision: 2 }));
    assert!(job.reason.unwrap().starts_with("kept here, saved twice and still changed since its save: "));
    for kind in [Kind::Archive, Kind::Release] {
        assert_eq!(c.run(kind, LATER), [], "{kind:?}");
    }
    assert!(c.work.join("volumes/data/run.sh").is_file());
}

#[test]
fn a_folder_the_pack_cannot_read_is_named_in_the_save_and_kept_without_a_second_save() {
    let c = Cycle::new(false);
    let locked = c.work.join("volumes/scratch/a");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    let saved = c.run(Kind::Archive, 5.0);
    let release = c.run(Kind::Release, LATER);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(saved.as_slice(), [Outcome::Saved { archive: 1, unsaved, .. }] if unsaved == &["volumes/scratch/a"]), "{saved:?}");
    assert!(matches!(release.as_slice(), [Outcome::Unreadable(why)] if why.contains("volumes/scratch/a: cannot be listed")), "{release:?}");
    let record = c.record();
    let job = record.job.clone().unwrap();
    assert_eq!((job.kind, job.parked, record.local, record.jobs), (Kind::Release, true, Local::Present { revision: 1 }, 2));
    assert!(c.work.join("volumes/data/run.sh").is_file());
}

// ------------------------------------------------------------- the pack's snapshot ---
//
// A pack's snapshot (`<archive root>/<fleet>/job-<id>.snapshot/<fleet>`, its marker
// `job-<id>.snapshot.json`) belongs to the one archive job `<id>`: it is kept only while that
// job runs again, and goes however the job ends.

/// The fleet's snapshots and their markers under the archive root, by name.
fn snapshots(c: &Cycle) -> Vec<String> {
    let folder = c.control.join("run-archives").join(FLEET);
    let mut found: Vec<String> = fs::read_dir(folder).unwrap().flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".snapshot")).collect();
    found.sort();
    found
}

/// Every attempt at version 1 fails before its packer starts, its snapshot taken: a folder
/// where its seal goes cannot be cleared (an attempt clears what an earlier one left there).
fn block_version_1(c: &Cycle) -> PathBuf {
    let blocked = c.control.join("run-archives").join(FLEET).join("1.seal.json");
    fs::create_dir_all(blocked.join("held")).unwrap();
    blocked
}

fn failed(outcome: &[Outcome]) -> bool {
    matches!(outcome, [Outcome::Failed { permanent: false, .. }])
}

/// The snapshot `job-<id>` as taken: its marker's bytes and its folder's inode.
fn taken(c: &Cycle, id: u64) -> (Vec<u8>, u64) {
    let folder = c.control.join("run-archives").join(FLEET);
    let marker = fs::read(folder.join(format!("job-{id}.snapshot.json"))).unwrap();
    (marker, fs::metadata(folder.join(format!("job-{id}.snapshot")).join(FLEET)).unwrap().ino())
}

#[test]
fn a_failed_pack_that_is_retried_reads_the_snapshot_its_first_attempt_took() {
    let c = Cycle::new(false);
    let blocked = block_version_1(&c);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(failed(&c.run(Kind::Archive, 5.0)));
    assert_eq!(snapshots(&c), ["job-1.snapshot", "job-1.snapshot.json"], "kept for the retry");
    let first = taken(&c, 1);
    // The second attempt clones nothing: the same snapshot, the same marker.
    let job = c.record().job.unwrap();
    assert!(failed(&c.run(Kind::Archive, job.next_at)));
    assert_eq!(c.record().job.unwrap().attempt, 2);
    assert_eq!(taken(&c, 1), first, "the retry took a snapshot of its own");
    // The third saves from it, and it goes.
    fs::remove_dir_all(&blocked).unwrap();
    let job = c.record().job.unwrap();
    assert!(matches!(c.run(Kind::Archive, job.next_at).as_slice(), [Outcome::Saved { archive: 1, .. }]));
    assert_eq!(snapshots(&c), Vec::<String>::new());
}

#[test]
fn a_pack_that_fails_until_it_is_parked_leaves_no_snapshot() {
    multiplet_config::set_thread(multiplet_config::config_with(json!({"storage.job_attempts": 2})));
    let c = Cycle::new(false);
    block_version_1(&c);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(failed(&c.run(Kind::Archive, 5.0)));
    assert_eq!(snapshots(&c), ["job-1.snapshot", "job-1.snapshot.json"]);
    let job = c.record().job.unwrap();
    assert!(failed(&c.run(Kind::Archive, job.next_at)));
    let job = c.record().job.unwrap();
    assert_eq!((job.id, job.attempt, job.parked), (1, 2, true));
    assert_eq!(snapshots(&c), Vec::<String>::new(), "the parked job's snapshot stayed");
}

/// Job 1's pack failed, its snapshot kept for the retry; then the previous release parked
/// it, keeping the snapshot (it removed one only after a save); the fleet stopped again: job 2.
fn parked_by_the_previous_release_then_stopped_again() -> Cycle {
    let c = Cycle::new(false);
    block_version_1(&c);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(failed(&c.run(Kind::Archive, 5.0)));
    c.record_update(|r| r.job.as_mut().unwrap().parked = true);
    assert_eq!(snapshots(&c), ["job-1.snapshot", "job-1.snapshot.json"]);
    c.stop(6.0, 4);
    c.told("stopped", 6.0);
    assert_eq!(c.record().job.map(|j| (j.id, j.parked)), Some((2, false)));
    c
}

#[test]
fn a_newer_archive_job_takes_its_snapshot_and_every_other_snapshot_of_the_fleet_goes() {
    let c = parked_by_the_previous_release_then_stopped_again();
    // Job 2's pack fails too: its own snapshot is kept for its retry, job 1's is gone.
    assert!(failed(&c.run(Kind::Archive, 6.0)));
    assert_eq!(snapshots(&c), ["job-2.snapshot", "job-2.snapshot.json"]);
}

#[test]
fn a_start_that_takes_the_snapshot_for_a_newer_job_removes_every_other() {
    let c = parked_by_the_previous_release_then_stopped_again();
    // A start before job 2's pack takes job 2's snapshot (`before_start`).
    assert_eq!(archive_job::before_start(&c.node, &c.work, &c.config).unwrap(), None);
    assert_eq!(snapshots(&c), ["job-2.snapshot", "job-2.snapshot.json"]);
}

#[test]
fn a_deleted_fleet_keeps_no_snapshot() {
    let c = Cycle::new(false);
    block_version_1(&c);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(failed(&c.run(Kind::Archive, 5.0)));
    assert_eq!(snapshots(&c).len(), 2);
    c.told("delete", 6.0);
    assert_eq!(c.record().job, None);
    assert_eq!(snapshots(&c), Vec::<String>::new());
}

#[test]
fn a_delete_ends_the_packer_a_previous_service_started_and_then_its_snapshot_goes() {
    let c = Cycle::new(false);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    let fleet = c.fleet();
    let attempt = fleet.update(|r| r.begin(Kind::Archive, 5.0, false)).unwrap().unwrap();
    // The previous service started the packer (held before it begins) and is gone.
    let mut packer = archive_job::started_unwatched(&c.node, &fleet, &attempt, &c.config).unwrap();
    assert_eq!(snapshots(&c), ["job-1.snapshot", "job-1.snapshot.json"]);
    // A start finds the snapshot taken. A delete ends the packer (nothing of it may write
    // once the fleet's archive folder is erased), then cancels the job and its snapshot goes.
    assert_eq!(archive_job::before_start(&c.node, &c.work, &c.config).unwrap(), None);
    c.told("delete", 6.0);
    let ended = packer.try_wait().unwrap();
    drop(packer.stdin.take());
    let _ = packer.wait();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(ended.and_then(|status| status.signal()), Some(libc::SIGKILL), "the packer outlived the delete");
    assert_eq!(c.record().job, None);
    assert_eq!(snapshots(&c), Vec::<String>::new());
}

#[test]
fn a_pack_this_service_adopts_reads_the_snapshot_to_its_save_and_then_it_goes() {
    let c = Cycle::new(false);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    let fleet = c.fleet();
    let attempt = fleet.update(|r| r.begin(Kind::Archive, 5.0, false)).unwrap().unwrap();
    let mut packer = archive_job::started_unwatched(&c.node, &fleet, &attempt, &c.config).unwrap();
    assert_eq!(snapshots(&c), ["job-1.snapshot", "job-1.snapshot.json"]);
    // This service's runner adopts it (the same attempt) while it lives or once it sealed.
    drop(packer.stdin.take());
    let saved = c.run(Kind::Archive, 5.0);
    assert!(packer.wait().unwrap().success());
    assert!(matches!(saved.as_slice(), [Outcome::Saved { archive: 1, .. }]), "{saved:?}");
    assert_eq!(snapshots(&c), Vec::<String>::new());
}
// --------------------------------------------------- what a restore gives back ---

/// A VM disk written after its save keeps its size (when `archive.disks` is explicitly enabled):
/// the release check sees its time, as the pack does when it reuses a disk (`archive::previous`),
/// and saves it again.
#[test]
fn a_vm_disk_written_after_its_save_without_changing_size_is_saved_again_before_its_release() {
    let mut c = Cycle::new(false);
    c.config["archive"]["disks"] = json!(true);
    c.stop(5.0, 2);
    c.told("stopped", 5.0);
    assert!(matches!(c.run(Kind::Archive, 5.0).as_slice(), [Outcome::Saved { archive: 1, .. }]));
    let disk = c.work.join("vms/worker/upper.ext4");
    let size = fs::metadata(&disk).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&disk).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, b"written after the save", 2 << 20).unwrap();
    drop(file);
    times(&disk, 1_700_000_500);
    assert_eq!(fs::metadata(&disk).unwrap().len(), size);
    let found = c.run(Kind::Release, LATER);
    assert!(changed(&found, "vms/worker/upper.ext4: written since the archive"), "{found:?}");
    assert!(matches!(c.run(Kind::Archive, LATER).as_slice(), [Outcome::Saved { archive: 2, .. }]));
    assert_eq!(c.run(Kind::Release, LATER), [Outcome::Done]);
}

