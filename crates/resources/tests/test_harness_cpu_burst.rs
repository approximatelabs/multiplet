//! A harness start may use the worker CPUs until
//! its agents are restored, then returns to the harness CPUs on every exit; inference
//! CPUs are never part of it.

#[path = "support/host.rs"]
mod host;

use host::{mkdirs, node, put, read};
use resources::host::Host;
use resources::model::Profile;
use resources::{enforce, harness_record, system};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// A host's contract: inference 0-31, control 32-33, harness 34-43, workers 44-191.
fn contract() -> Value {
    json!({"version": 1, "inferenceCpus": (0..32).collect::<Vec<i64>>(), "controlCpus": [32, 33],
           "harnessCpus": (34..44).collect::<Vec<i64>>(), "workerCpus": (44..192).collect::<Vec<i64>>()})
}
fn harness_set() -> BTreeSet<i64> { (34..44).collect() }
fn wide_set() -> BTreeSet<i64> { (34..192).collect() }

/// A fake harness root (plain files): writes and readbacks behave as in cgroupfs.
struct Cgroups {
    tmp: tempfile::TempDir,
    root: PathBuf,
    profile: Profile,
    host: Host,
}

impl Cgroups {
    fn new() -> Cgroups {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("harness");
        mkdirs(&root);
        put(&root.join("cpuset.cpus"), "34-43");
        put(&root.join("cpu.weight"), "100");
        let config = json!({"hostRoot": tmp.path().join("host").to_string_lossy(), "resourceContract": contract()});
        let profile = Profile::from_config(&config).unwrap();
        let host = Host { harness_cg: root.clone(), ..node(tmp.path()) };
        Cgroups { tmp, root, profile, host }
    }
    fn group(&self, uid: &str, cpu_list: &str) -> PathBuf {
        let group = self.root.join(uid);
        mkdirs(&group);
        put(&group.join("cpuset.cpus"), cpu_list);
        group
    }
    fn cpus(&self, path: &Path) -> BTreeSet<i64> { system::cpus(&read(&path.join("cpuset.cpus"))).unwrap().into_iter().map(i64::from).collect() }
    fn weight(&self) -> i64 { read(&self.root.join("cpu.weight")).trim().parse().unwrap() }
    fn work(&self, uid: &str) -> PathBuf {
        let work = self.tmp.path().join("projects").join(uid);
        mkdirs(&work.join("runtime"));
        work
    }
    fn assert_steady(&self, groups: &[&Path]) {
        assert_eq!(self.cpus(&self.root), harness_set());
        assert_eq!(self.weight(), enforce::HARNESS_ROOT_WEIGHT);
        for group in groups { assert_eq!(self.cpus(group), harness_set()); }
    }
}

// ---- CrashRecovery -------------------------------------------------------------------

/// The start `process` widened the fleet's harness group (none: no burst).
fn burst(work: &Path, process: Option<multiplet_kernel::process::Identity>) {
    let burst = process.map(|process| harness_record::Burst { process: Some(process), at: 0.0 });
    harness_record::update(work, |held| held.burst = burst).unwrap();
}

/// A burst whose process is gone.
fn dead_marker(work: &Path) {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    burst(work, Some(multiplet_kernel::process::Identity { pid: child.id() as i64, start_ticks: "1".into(), boot_id: None }));
}

#[test]
fn test_hierarchy_keeps_a_live_burst_and_reverts_a_dead_one() {
    let t = Cgroups::new();
    let (live, dead) = (t.work("live"), t.work("dead"));
    dead_marker(&dead);
    assert!(!enforce::bursting(dead.to_str()));
    burst(&live, multiplet_kernel::process::Identity::of(std::process::id() as i64));
    let records = json!({"live": {"harnessMemoryMiB": 64, "work": live.to_string_lossy()},
                         "dead": {"harnessMemoryMiB": 64, "work": dead.to_string_lossy()}});
    let records = records.as_object().unwrap();
    let vm_root = t.tmp.path().join("vms");
    mkdirs(&vm_root);
    for uid in records.keys() { t.group(uid, "34-191"); }
    enforce::hierarchy(&t.host, &vm_root, &t.root, records, &t.profile, Some(&[0.into()])).unwrap();
    assert_eq!(t.cpus(&t.root.join("live")), wide_set());
    assert_eq!(t.cpus(&t.root.join("dead")), harness_set());
    assert_eq!(t.cpus(&t.root), wide_set());
    burst(&live, None);
    enforce::hierarchy(&t.host, &vm_root, &t.root, records, &t.profile, Some(&[0.into()])).unwrap();
    t.assert_steady(&[&t.root.join("live"), &t.root.join("dead")]);
}

// ---- StartBurst: harness.start ---------------------------------------------------------
