//! The launcher program on a scratch cgroup directory, with real parents, a published
//! execution authority, and its parent-death fence failed through a preloaded library.

mod common;

use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::*;
use hostmisc::launcher::{self, HANDOFF_ENV as ENV};
use multiplet_kernel::process::Identity;
use serde_json::{json, Value};

const SHOW: &str = "echo $$; grep Cpus_allowed_list /proc/self/status; echo \"$1\"; echo \"${MULTIPLET_OWNED_LAUNCH-unset}\"";

fn group(temp: &Temp, effective: Option<&str>) -> PathBuf {
    let group = tempfile::Builder::new().prefix("group-").tempdir_in(&temp.1).unwrap().keep();
    if let Some(effective) = effective {
        fs::write(group.join("cpuset.cpus.effective"), effective).unwrap();
    }
    group
}

fn launcher() -> Command {
    Command::new(env!("CARGO_BIN_EXE_launcher"))
}

fn ours(group: &Path, args: &[&str]) -> Output {
    launcher().arg(group).args(args).env_remove(ENV).output().unwrap()
}

/// stdout with the PID line checked against `cgroup.procs` and taken out.
fn checked(done: &Output, group: &Path) -> String {
    let stdout = String::from_utf8_lossy(&done.stdout).into_owned();
    let (pid, rest) = stdout.split_once('\n').unwrap_or((stdout.as_str(), ""));
    assert_eq!(fs::read_to_string(group.join("cgroup.procs")).unwrap(), pid, "{}", String::from_utf8_lossy(&done.stderr));
    rest.to_string()
}

/// A fleet workspace whose execution authority admits effects, and its permission.
fn admitted(temp: &Temp) -> (PathBuf, Value) {
    let work = temp.join("projects/f");
    fs::create_dir_all(&work).unwrap();
    let permission = json!({"version": 1, "uid": "f", "generation": 1, "epoch": 1, "workspace": work});
    let mut snapshot = permission.clone();
    for (key, value) in [("mode", json!("managed")), ("sequence", json!(1)), ("requested", json!("running")), ("effective", json!("running")), ("constraints", json!([]))] {
        snapshot[key] = value;
    }
    multiplet_kernel::fs::atomic_json(&temp.join("fleet-control/f/execution-authority.json"), &snapshot).unwrap();
    (work, permission)
}

/// The handoff of an owned launch whose parent is this test process.
fn handoff(permission: &Value, action: &str) -> String {
    let parent = Identity::of(i64::from(std::process::id())).unwrap();
    json!({"parent": parent, "permission": permission, "action": action, "vm": null}).to_string()
}

/// The process the workspace's record names as its harness.
fn recorded(work: &Path) -> Option<Identity> {
    resources::harness_record::read(work).unwrap().process
}

fn faults(temp: &Temp) -> PathBuf {
    let library = temp.join("faults.so");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/launcher_faults.c");
    assert!(Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(&library).arg(source).arg("-ldl").status().unwrap().success());
    library
}

fn stderr(done: &Output) -> String {
    String::from_utf8_lossy(&done.stderr).into_owned()
}

#[test]
fn launcher_enters_the_group_takes_its_cpus_and_execs() {
    let temp = Temp::new();
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let allowed = status.lines().find_map(|line| line.strip_prefix("Cpus_allowed_list:")).unwrap().trim();
    let first_cpu = launcher::cpu_ids(allowed).unwrap()[0].to_string();
    for (effective, expected) in [(None, allowed), (Some(first_cpu.as_str()), first_cpu.as_str())] {
        let group = group(&temp, effective);
        let child = ours(&group, &["sh", "-c", SHOW, "sh", "an argument"]);
        assert!(child.status.success(), "{}", stderr(&child));
        let record = checked(&child, &group);
        let mut lines = record.lines();
        assert_eq!(lines.next().unwrap().split_once(':').unwrap().1.trim(), expected);
        assert_eq!(lines.collect::<Vec<_>>(), ["an argument", "unset"]);
    }
}

#[test]
fn launcher_rejects_bad_cpu_lists_and_missing_paths() {
    let temp = Temp::new();
    for effective in ["x\n", "3-x\n"] {
        let child = ours(&group(&temp, Some(effective)), &["true"]);
        assert_eq!(child.status.code(), Some(1));
        assert!(stderr(&child).contains("invalid CPU index"), "{}", stderr(&child));
    }
    for (group, program) in [(temp.join("no-group"), "true"), (group(&temp, None), "/nonexistent/program")] {
        let child = ours(&group, &[program]);
        assert_eq!(child.status.code(), Some(1));
        assert!(stderr(&child).contains("No such file or directory"), "{}", stderr(&child));
    }
    assert_eq!(launcher::cpu_ids("0-2,8,1").unwrap(), [0, 1, 2, 8]);
    assert!(launcher::cpu_ids("5-3").unwrap().is_empty());
}

#[test]
fn owned_launch_refuses_a_parent_that_is_not_its_own_or_is_gone() {
    let temp = Temp::new();
    let (work, permission) = admitted(&temp);
    let mut me = Identity::of(i64::from(std::process::id())).unwrap();
    let init = Identity { pid: 1, ..me.clone() };
    me.start_ticks.push('0'); // this pid, another incarnation
    for parent in [init, me] {
        let handoff = json!({"parent": parent, "permission": permission, "action": "vm.launch"});
        let g = group(&temp, None);
        let done = launcher().args([g.as_os_str(), "true".as_ref()]).env(ENV, handoff.to_string()).output().unwrap();
        assert_eq!(done.status.code(), Some(125), "{}", stderr(&done));
        assert!(!g.join("cgroup.procs").exists(), "nothing is entered");
        assert_eq!(recorded(&work), None);
    }
}

#[test]
fn owned_launch_records_its_identity_under_the_node_authority_gate() {
    let temp = Temp::new();
    let (work, permission) = admitted(&temp);
    let g = group(&temp, None);
    let result = launcher().arg(&g).args(["/bin/sh", "-c", "echo $$"]).env(ENV, handoff(&permission, "start")).output().unwrap();
    assert!(result.status.success(), "{}", stderr(&result));
    let identity = recorded(&work).unwrap();
    assert_eq!(identity.pid.to_string(), String::from_utf8(result.stdout).unwrap().trim());
    assert_eq!(fs::read_to_string(g.join("cgroup.procs")).unwrap(), identity.pid.to_string());
    assert!(temp.join("fleet-control/f/execution-authority.lock").is_file());
}

/// Whether another open file can take the fleet's authority lock now. Tried by a child
/// (`flock -n`): a lock this process took would also be held, until its exec, by a child that
/// another test thread forks meanwhile, and the gate would then look taken to the next look.
fn gate_free(temp: &Temp) -> bool {
    let lock = temp.join("fleet-control/f/execution-authority.lock");
    assert!(lock.is_file(), "{}", lock.display());
    let tried = Command::new("flock").args(["-n", "-E", "75"]).arg(&lock).arg("true").status().unwrap();
    assert!(matches!(tried.code(), Some(0 | 75)), "flock: {tried}");
    tried.success()
}

#[test]
fn launcher_holds_authority_through_the_cgroup_write_and_exec() {
    use std::io::{Read, Write};
    use std::os::unix::{net::UnixStream, process::CommandExt};
    use std::time::Duration;

    let temp = Temp::new();
    let faults = faults(&temp);
    let (_, permission) = admitted(&temp);
    let (mut probe, child_probe) = UnixStream::pair().unwrap();
    probe.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let fd = child_probe.as_raw_fd();
    let group = group(&temp, None);
    let mut command = launcher();
    command.arg(&group).arg("/bin/true").env(ENV, handoff(&permission, "start"))
        .env("LD_PRELOAD", &faults)
        .env("HOSTMISC_GATE_IN", fd.to_string())
        .env("HOSTMISC_GATE_OUT", fd.to_string())
        .env("HOSTMISC_CGROUP_WRITE", group.join("cgroup.procs"));
    // The launcher and its preload hook need the probe descriptor after exec.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(child_probe);
    let observed = (|| {
        let mut observed = Vec::new();
        let mut stage = [0];
        while probe.read(&mut stage)? != 0 {
            observed.push((stage[0], !gate_free(&temp)));
            probe.write_all(b"!")?;
        }
        Ok::<_, std::io::Error>(observed)
    })();
    if observed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert_eq!(observed.unwrap(), [(b'g', true), (b'e', true)]);
    assert!(status.success());
}

#[test]
fn owned_launch_fence_and_receipt_failures() {
    let temp = Temp::new();
    let faults = faults(&temp);
    for (fault, expect_cgroup, expect_receipt) in [("arm", false, false), ("clear", true, true), ("receipt", true, false)] {
        let root = Temp::new();
        let (work, permission) = admitted(&root);
        let group = group(&root, None);
        if fault == "receipt" {
            fs::create_dir(root.join("fleet-control/f/fleet.json")).unwrap(); // the record cannot be written
        }
        let done = launcher().arg(&group).arg("true").env(ENV, handoff(&permission, "stop"))
            .env("LD_PRELOAD", &faults).env("HOSTMISC_PRCTL_FAIL", fault).output().unwrap();
        assert_eq!(done.status.code(), Some(1), "{fault}: {}", stderr(&done));
        assert_eq!(group.join("cgroup.procs").exists(), expect_cgroup, "{fault}");
        assert_eq!(fault != "receipt" && recorded(&work).is_some(), expect_receipt, "{fault}");
    }
}

/// A harness with a control socket runs as the launcher's child, and the authority gate is
/// free while it runs: the launcher once held it for the whole run, so the fleet's VM launch
/// (the next effect) waited forever.
#[test]
fn a_supervised_harness_runs_with_the_authority_gate_released() {
    let temp = Temp::new();
    let (work, permission) = admitted(&temp);
    let group = group(&temp, None);
    let socket = work.join("runtime/affordance.sock");
    // The harness runs for as long as its launcher lives and ends with it: one left running
    // would hold this test program's output open long after its tests are done.
    let harness = "while kill -0 $PPID 2>/dev/null; do sleep 0.1; done";
    let mut launched = launcher().arg(&group).args(["sh", "-c", harness, "--control"]).arg(&socket)
        .env(ENV, handoff(&permission, "harness")).spawn().unwrap();
    // Waits until the launcher has entered its group and recorded itself and the gate is free;
    // the minute is only a hang guard (the harness runs until the launcher is killed below).
    let (mut entered, mut free) = (false, false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !(entered && free) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
        entered = recorded(&work).is_some() && fs::read_to_string(group.join("cgroup.procs")).is_ok_and(|pid| !pid.is_empty());
        free = entered && gate_free(&temp);
    }
    assert!(entered, "the launcher entered its group and recorded itself");
    assert!(free, "the gate is released while the harness runs");
    assert!(launched.try_wait().unwrap().is_none(), "the launcher supervises the running harness");
    launched.kill().unwrap();
    launched.wait().unwrap();
}
