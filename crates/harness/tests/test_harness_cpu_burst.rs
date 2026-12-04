//! A harness start may use the worker CPUs until its agents are restored, then returns to
//! the harness CPUs. Inference CPUs are never part of the burst. The resource tree runs
//! for real through tests/common/sibling.rs.
mod common;

use common::sibling::{self, ResHost};
use harness::host::Host;
use harness::doc::{Affordance, Fleet, NodeConfig, ProcessId};
use resources::harness_record;
use harness::errors::{Error, Result};
use harness::harness::{cpu_burst, settle_burst, start_cpus};
use harness::system::{cpus, read_json};
use resources::enforce;
use resources::model::Profile;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

fn contract() -> Value {
    json!({
        "version": 1,
        "inferenceCpus": (0..32).collect::<Vec<i64>>(),
        "controlCpus": (32..34).collect::<Vec<i64>>(),
        "harnessCpus": (34..44).collect::<Vec<i64>>(),
        "workerCpus": (44..192).collect::<Vec<i64>>(),
    })
}
fn harness_set() -> BTreeSet<i64> { (34..44).collect() }
fn wide_set() -> BTreeSet<i64> { (34..192).collect() }
fn inference(cpu: i64) -> bool { (0..32).contains(&cpu) }

fn cpu_list(value: &str) -> BTreeSet<i64> { cpus(value).unwrap().into_iter().collect() }

const FAKE_HARNESS: &str = r#"#!/bin/sh
# Records the CPUs its group may use while it restores, then reports every agent restored.
w=$(dirname "$(dirname "$1")")
cat "$FAKE_GROUP/cpuset.cpus" > "$w/cpus-while-restoring"
cat "$FAKE_ROOT/cpu.weight" > "$w/root-weight-while-restoring"
printf '{"agents":[{"id":"a","last_activity_ms":1}]}' > "$w/agents/observed.json.tmp"
mv "$w/agents/observed.json.tmp" "$w/agents/observed.json"
exec sleep 30
"#;

static PROCESSES: Mutex<()> = Mutex::new(());
fn one_at_a_time() -> MutexGuard<'static, ()> { PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) }

struct Cgroups {
    tmp: tempfile::TempDir,
    root: PathBuf,
    config: NodeConfig,
    profile: Profile,
    host: Host,
    res: Arc<ResHost>,
    _alone: MutexGuard<'static, ()>,
}

impl Cgroups {
    fn new() -> Cgroups {
        let alone = one_at_a_time();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("harness");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("cpuset.cpus"), "34-43").unwrap();
        std::fs::write(root.join("cpu.weight"), "100").unwrap();
        let config = NodeConfig {
            host_root: Some(tmp.path().join("host").to_string_lossy().into_owned()),
            resource_contract: Some(contract()),
            ..NodeConfig::default()
        };
        let profile = sibling::profile(&config).unwrap();
        let (mut host, _) = common::host(tmp.path());
        host.harness_cg = root.clone();
        let res = Arc::new(sibling::res_host(tmp.path(), &root));
        Cgroups { tmp, root, config, profile, host, res, _alone: alone }
    }

    fn written(&self) -> Vec<(PathBuf, String)> { self.res.written() }

    fn group(&self, uid: &str) -> PathBuf { self.group_with(uid, "34-43") }

    fn group_with(&self, uid: &str, cpu_list: &str) -> PathBuf {
        let group = self.root.join(uid);
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("cpuset.cpus"), cpu_list).unwrap();
        self.res.settled();
        group
    }

    fn cpus(&self, path: &Path) -> BTreeSet<i64> {
        cpu_list(&std::fs::read_to_string(path.join("cpuset.cpus")).unwrap())
    }

    fn weight(&self) -> i64 { std::fs::read_to_string(self.root.join("cpu.weight")).unwrap().trim().parse().unwrap() }

    fn work(&self, uid: &str) -> PathBuf {
        let work = self.tmp.path().join("projects").join(uid);
        std::fs::create_dir_all(work.join("runtime")).unwrap();
        work
    }

    fn assert_steady(&self, groups: &[&Path]) {
        assert_eq!(self.cpus(&self.root), harness_set());
        assert_eq!(self.weight(), enforce::HARNESS_ROOT_WEIGHT);
        for group in groups { assert_eq!(self.cpus(group), harness_set()); }
    }

    fn assert_no_inference(&self) {
        for (path, value) in self.written() {
            if path.file_name().is_some_and(|name| name == "cpuset.cpus") {
                assert!(!cpu_list(&value).into_iter().any(inference), "{}: {value}", path.display());
            }
        }
    }
}

mod burst {
    use super::*;

    #[test]
    fn test_burst_widens_then_reverts() {
        let t = Cgroups::new();
        let (group, work) = (t.group("f1"), t.work("f1"));
        cpu_burst(&t.host, "f1", &work, &t.config, Some(1), || {
            assert_eq!(t.cpus(&group), wide_set());
            assert_eq!(t.cpus(&t.root), wide_set());
            assert_eq!(t.weight(), enforce::HARNESS_BURST_WEIGHT);
            assert!(enforce::HARNESS_BURST_WEIGHT < enforce::HARNESS_ROOT_WEIGHT);
            assert!(sibling::bursting(&t.res, &work));
            Ok(())
        }).unwrap();
        t.assert_steady(&[&group]);
        assert_eq!(harness_record::read(&work).unwrap().burst, None);
        t.assert_no_inference();
    }

    #[test]
    fn test_failure_reverts() {
        let t = Cgroups::new();
        let (group, work) = (t.group("f1"), t.work("f1"));
        let outcome: Result<()> = cpu_burst(&t.host, "f1", &work, &t.config, Some(1), || {
            assert_eq!(t.cpus(&group), wide_set());
            Err(Error::control("harness exited during start"))
        });
        let raised = outcome.unwrap_err();
        assert!(raised.is_control(), "{raised}");
        assert_eq!(raised.message, "harness exited during start");
        t.assert_steady(&[&group]);
        assert_eq!(harness_record::read(&work).unwrap().burst, None);
    }

    #[test]
    fn test_root_stays_wide_while_another_fleet_bursts() {
        let t = Cgroups::new();
        let (first, second) = (t.group("f1"), t.group("f2"));
        let (work1, work2) = (t.work("f1"), t.work("f2"));
        cpu_burst(&t.host, "f1", &work1, &t.config, Some(1), || {
            cpu_burst(&t.host, "f2", &work2, &t.config, Some(1), || Ok(()))?;
            assert_eq!(t.cpus(&second), harness_set());
            assert_eq!(t.cpus(&first), wide_set());
            assert_eq!(t.cpus(&t.root), wide_set());
            Ok(())
        }).unwrap();
        t.assert_steady(&[&first, &second]);
    }

    #[test]
    fn test_sibling_without_a_cpuset_is_pinned_before_the_root_widens() {
        let t = Cgroups::new();
        t.group("f1");
        let bare = t.root.join("other");
        std::fs::create_dir(&bare).unwrap();
        std::fs::write(bare.join("cpuset.cpus"), "").unwrap();
        cpu_burst(&t.host, "f1", &t.work("f1"), &t.config, Some(1), || {
            assert_eq!(t.cpus(&bare), harness_set());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn test_a_harness_in_the_pool_bursts_on_its_slot() {
        let t = Cgroups::new();
        let slot = t.group("slot-0");
        std::fs::create_dir(slot.join("f1")).unwrap();
        let idle = t.group_with("slot-1", "");
        let work = t.work("f1");
        cpu_burst(&t.host, "f1", &work, &t.config, Some(1), || {
            assert_eq!(t.cpus(&slot), wide_set());
            assert_eq!(t.cpus(&idle), harness_set());
            assert!(!slot.join("f1/cpuset.cpus").exists());
            Ok(())
        }).unwrap();
        t.assert_steady(&[&slot]);
    }

    #[test]
    fn test_no_contract_no_burst() {
        let t = Cgroups::new();
        let (group, work) = (t.group("f1"), t.work("f1"));
        let bare = NodeConfig { host_root: t.config.host_root.clone(), ..NodeConfig::default() };
        cpu_burst(&t.host, "f1", &work, &bare, None, || {
            assert_eq!(t.cpus(&group), harness_set());
            Ok(())
        }).unwrap();
        assert_eq!(t.written(), vec![]);
    }

    #[test]
    fn test_inference_cpus_are_never_included() {
        let t = Cgroups::new();
        let ids = |values: Vec<i64>| values.into_iter().map(|n| i32::try_from(n).unwrap()).collect::<Vec<_>>();
        let profile = Profile { enabled: true, worker_cpus: ids((8..16).collect()), harness_cpus: ids(vec![4, 5]), control_cpus: ids(vec![6]),
                                inference_cpus: ids((0..4).chain([8, 9]).collect()), ..Profile::default() };
        let mut expected = vec![4, 5];
        expected.extend(10..16);
        assert_eq!(enforce::burst_cpus(&profile), ids(expected));
        assert_eq!(enforce::burst_cpus(&t.profile), ids(wide_set().into_iter().map(|cpu|i64::try_from(cpu).unwrap()).collect()));
        let start = start_cpus(&t.config, Some(1)).unwrap().expect("a contract host bursts");
        assert!(start.iter().all(|cpu| !inference(*cpu)));
    }
}

mod crash_recovery {
    use super::*;

    /// The start `process` widened the fleet's harness group (none: no burst).
    fn burst(work: &Path, process: Option<ProcessId>) {
        let burst = process.map(|process| harness_record::Burst { process: Some(process), at: 0.0 });
        harness_record::update(work, |held| held.burst = burst).unwrap();
    }

    fn dead_marker(work: &Path) {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let process = ProcessId { pid: child.id() as i64, start_ticks: "1".into(), boot_id: None };
        burst(work, Some(process));
    }

    #[test]
    fn test_observation_reapplies_the_steady_cpuset() {
        let t = Cgroups::new();
        let (group, work) = (t.group_with("f1", "34-191"), t.work("f1"));
        std::fs::write(t.root.join("cpuset.cpus"), "34-191").unwrap();
        std::fs::write(t.root.join("cpu.weight"), enforce::HARNESS_BURST_WEIGHT.to_string()).unwrap();
        dead_marker(&work);
        assert!(!sibling::bursting(&t.res, &work));
        assert!(settle_burst(&t.host, "f1", &work, &t.config).unwrap());
        t.assert_steady(&[&group]);
        assert_eq!(harness_record::read(&work).unwrap().burst, None);
        assert!(!settle_burst(&t.host, "f1", &work, &t.config).unwrap());
    }

    #[test]
    fn test_observation_leaves_a_live_burst() {
        let t = Cgroups::new();
        let (group, work) = (t.group("f1"), t.work("f1"));
        cpu_burst(&t.host, "f1", &work, &t.config, Some(1), || {
            assert!(!settle_burst(&t.host, "f1", &work, &t.config)?);
            assert_eq!(t.cpus(&group), wide_set());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn test_observation_narrows_a_root_left_wide() {
        let t = Cgroups::new();
        let (group, work) = (t.group("f1"), t.work("f1"));
        std::fs::write(t.root.join("cpuset.cpus"), "34-191").unwrap();
        assert!(settle_burst(&t.host, "f1", &work, &t.config).unwrap());
        t.assert_steady(&[&group]);
    }

    #[test]
    fn test_hierarchy_keeps_a_live_burst_and_reverts_a_dead_one() {
        let t = Cgroups::new();
        let (live, dead) = (t.work("live"), t.work("dead"));
        dead_marker(&dead);
        burst(&live, ProcessId::of(std::process::id() as i64));
        let records = json!({
            "live": {"harnessMemoryMiB": 64, "work": live.to_string_lossy()},
            "dead": {"harnessMemoryMiB": 64, "work": dead.to_string_lossy()},
        });
        let vm_root = t.tmp.path().join("vms");
        std::fs::create_dir(&vm_root).unwrap();
        for uid in ["live", "dead"] { t.group_with(uid, "34-191"); }
        sibling::hierarchy(&t.res, &vm_root, &t.root, &records, &t.profile, &[0]).unwrap();
        assert_eq!(t.cpus(&t.root.join("live")), wide_set());
        assert_eq!(t.cpus(&t.root.join("dead")), harness_set());
        assert_eq!(t.cpus(&t.root), wide_set());
        burst(&live, None);
        sibling::hierarchy(&t.res, &vm_root, &t.root, &records, &t.profile, &[0]).unwrap();
        t.assert_steady(&[&t.root.join("live"), &t.root.join("dead")]);
    }
}

/// harness.start bursts while the agents restore and reverts on each exit.
mod start_burst {
    use super::*;
    use harness::errors::is_not_resumable;
    use harness::harness::{check_current, runtime_identity, start};
    use std::os::unix::fs::PermissionsExt;

    struct Started {
        work: PathBuf,
        group: PathBuf,
        config: NodeConfig,
        permission: Value,
        t: Cgroups,
    }

    impl Drop for Started {
        fn drop(&mut self) { kill(&self.work); }
    }

    fn kill(work: &Path) {
        let identity = harness_record::read(work).ok().and_then(|held| held.process);
        if let Some(pid) = identity.map(|process| process.pid) {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let parent = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1).map(str::to_string));
            if parent != Some(std::process::id().to_string()) { return; }
            unsafe {
                if libc::kill(pid as libc::pid_t, libc::SIGKILL) == 0 {
                    let mut status = 0;
                    libc::waitpid(pid as libc::pid_t, &mut status, 0);
                }
            }
        }
    }

    fn spec() -> Fleet { serde_json::from_value(json!({"command": "test", "model": {"profile": "default"}, "agents": [{"id": "a"}]})).unwrap() }

    fn binary(t: &Cgroups, text: &str) -> PathBuf {
        let path = t.tmp.path().join("fake-harness");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn with_binary(config: &NodeConfig, binary: &Path) -> NodeConfig {
        let mut config = config.clone();
        config.harness_binary = Some(binary.to_string_lossy().into_owned());
        config
    }

    fn started(mut t: Cgroups, binary: &Path) -> Started {
        let work = t.work("f1");
        std::fs::create_dir(work.join("agents")).unwrap();
        let plan = serde_json::from_value(json!({"resourceContract": 1, "harnessCpu": 0.25, "cpuByNode": {}, "memoryByNode": {}, "vms": [], "harnessMemoryMiB": 64})).unwrap();
        kernel::fleet_record::update::<resources::placement::Placement, _>(&work, |held| Ok(held.plan = Some(plan))).unwrap();
        let group = t.group("f1");
        std::fs::write(group.join("memory.current"), "0").unwrap();
        // The runtime's inputs, and a mock model.
        let (view, tokenizer) = (t.tmp.path().join("app/views/multiplet/session.tsx"), t.tmp.path().join("glm.json"));
        std::fs::create_dir_all(view.parent().unwrap()).unwrap();
        std::fs::write(&view, "export function Main() {}").unwrap();
        std::fs::write(&tokenizer, "{}").unwrap();
        let mut config = serde_json::to_value(with_binary(&t.config, binary)).unwrap();
        config["appView"] = json!(view);
        config["tokenizer"] = json!(tokenizer);
        config["models"] = json!({"default": {"mode": "mock", "name": "m"}});
        let config: NodeConfig = serde_json::from_value(config).unwrap();
        let permission = common::authorize(&work, "f1");
        t.host.programs.launcher = env!("CARGO_BIN_EXE_harness_launcher").into();
        t.host.programs.image_worker = "/bin/true".into();
        // What the fake harness reports on (these tests run one at a time).
        std::env::set_var("FAKE_GROUP", &group);
        std::env::set_var("FAKE_ROOT", &t.root);
        Started { work, group, config, permission, t }
    }

    fn run(s: &Started, config: &NodeConfig, abandon: Option<&dyn Fn() -> bool>) -> Result<ProcessId> {
        start(&s.t.host, "f1", &s.work, &spec(), &json!({}), config, true, None, Some(&s.permission), abandon, None)
    }

    fn set() -> bool { true }

    fn control(outcome: Result<ProcessId>, text: &str) -> Error {
        let raised = outcome.expect_err("a control error was expected");
        assert!(raised.is_control(), "{raised}");
        assert!(raised.message.contains(text), "{:?} does not contain {text:?}", raised.message);
        raised
    }

    #[test]
    fn test_restore_runs_on_the_burst_and_returns() {
        let t = Cgroups::new();
        let fake = binary(&t, FAKE_HARNESS);
        let s = started(t, &fake);
        run(&s, &s.config, None).unwrap();
        let restoring = cpu_list(&std::fs::read_to_string(s.work.join("cpus-while-restoring")).unwrap());
        assert_eq!(restoring, wide_set());
        let weight: i64 = std::fs::read_to_string(s.work.join("root-weight-while-restoring")).unwrap().trim().parse().unwrap();
        assert_eq!(weight, enforce::HARNESS_BURST_WEIGHT);
        s.t.assert_steady(&[&s.group]);
        assert_eq!(harness_record::read(&s.work).unwrap().burst, None);
        s.t.assert_no_inference();
    }

    #[test]
    fn test_a_harness_that_exits_during_start_reverts() {
        let t = Cgroups::new();
        let fake = binary(&t, "#!/bin/sh\nexit 3\n");
        let s = started(t, &fake);
        control(run(&s, &s.config, None), "agent runtime exited with status 3 during its start");
        s.t.assert_steady(&[&s.group]);
        assert_eq!(harness_record::read(&s.work).unwrap().burst, None);
    }

    #[test]
    fn test_an_abandoned_start_reverts() {
        let t = Cgroups::new();
        let fake = binary(&t, "#!/bin/sh\nexec sleep 30\n");
        let s = started(t, &fake);
        control(run(&s, &s.config, Some(&set)), "abandoned");
        s.t.assert_steady(&[&s.group]);
        assert_eq!(harness_record::read(&s.work).unwrap().burst, None);
    }

    #[test]
    fn test_a_start_that_never_settles_has_pinned_its_runtime() {
        let t = Cgroups::new();
        let fake = binary(&t, "#!/bin/sh\nexec sleep 30\n");
        let s = started(t, &fake);
        control(run(&s, &s.config, Some(&set)), "abandoned");
        let applied: Affordance = read_json(&s.work.join("runtime/affordance.json")).unwrap().unwrap(); // what the start configured
        // The config the start ran: its app views installed under the host root.
        let installed = harness::runtime_inputs::installed_views(&s.config, s.config.host_root.as_deref().map(Path::new)).unwrap();
        let pins = runtime_identity(&installed, &applied).unwrap();
        let stored = harness_record::read(&s.work).unwrap().pins.unwrap();
        assert_eq!(stored.identity, pins);
        std::fs::create_dir(s.work.join("agents/a")).unwrap();
        std::fs::write(s.work.join("agents/a/agent.json"), "{}").unwrap();
        check_current(&s.work, &pins, true).unwrap();
    }

    #[test]
    fn test_a_harness_that_dies_during_a_resume_is_retried_never_retired() {
        // A signal 9 during resume, and a status 3, are retried. Neither retires the fleet.
        let t = Cgroups::new();
        let mode = t.tmp.path().join("mode");
        std::fs::write(&mode, "sleep").unwrap();
        let fake = binary(&t, &format!(
            "#!/bin/sh\nm=$(cat {})\n[ \"$m\" = kill ] && kill -9 $$\n[ \"$m\" = exit ] && exit 3\nexec sleep 30\n", mode.display()));
        let s = started(t, &fake);
        control(run(&s, &s.config, Some(&set)), "abandoned");
        kill(&s.work);
        std::fs::write(s.work.join("agents/run.json"), "{}").unwrap(); // a restorable run (contract 9)
        std::fs::write(&mode, "kill").unwrap();
        let killed = control(run(&s, &s.config, None), "");
        assert!(!is_not_resumable(&killed), "{killed}");
        assert!(killed.message.contains("signal 9"), "{}", killed.message);
        std::fs::write(&mode, "exit").unwrap();
        let exited = control(run(&s, &s.config, None), "");
        assert!(!is_not_resumable(&exited), "{exited}");
        assert!(exited.message.contains("exited with status 3"), "{}", exited.message);
        s.t.assert_steady(&[&s.group]);
    }

}
