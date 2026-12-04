//! The harness start waits for every agent to be restored or terminally stopped.
mod common;

use serde_json::{json, Value};

fn agent(id: &str, state: &str, activity: i64) -> Value {
    json!({"id": id, "state": state, "last_activity_ms": activity})
}

fn samples(value: &Value) -> Vec<nodecore::agent_stops::ObservedAgent> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("observed.json");
    std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    harness::harness::read_observation(&path).unwrap()
}

fn observed(agents: Vec<Value>) -> Vec<nodecore::agent_stops::ObservedAgent> { samples(&json!({"agents": agents})) }

fn ids(names: &[&str]) -> Vec<String> { names.iter().map(|id| (*id).to_string()).collect() }

mod restore_settled {
    use super::*;
    use harness::harness::restore_settled;

    fn names() -> Vec<String> { ids(&["a", "b", "c"]) }

    #[test]
    fn test_waits_while_an_agent_is_still_restoring() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "starting", 0), agent("c", "tool", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &[]), None);
    }

    #[test]
    fn test_waits_for_an_observation_of_every_agent() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "model", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &[]), None);
        assert_eq!(restore_settled(&samples(&json!({})), &names(), &[]), None);
    }

    #[test]
    fn test_settles_once_every_agent_reported() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "idle", 5), agent("c", "tool", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &[]), Some(vec![]));
    }

    #[test]
    fn test_an_agent_stopped_before_the_pause_need_not_report() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "starting", 0), agent("c", "tool", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &ids(&["b"])), Some(vec![]));
    }

    #[test]
    fn test_an_agent_reported_stopped_needs_no_activity() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "stopped", 0), agent("c", "tool", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &[]), Some(vec![]));
    }

    #[test]
    fn test_an_agent_that_fails_to_restore_is_reported() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "failed", 5), agent("c", "tool", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &[]), Some(ids(&["b"])));
    }

    #[test]
    fn test_an_agent_failed_before_the_pause_is_not_a_restore_failure() {
        let observed = observed(vec![agent("a", "model", 5), agent("b", "failed", 5), agent("c", "tool", 5)]);
        assert_eq!(restore_settled(&observed, &names(), &ids(&["b"])), Some(vec![]));
    }

    #[test]
    fn test_extra_instances_in_the_observation_do_not_hold_the_start() {
        let observed = observed(vec![
            agent("a", "model", 5), agent("b", "idle", 5), agent("c", "tool", 5), agent("c/child", "starting", 0),
        ]);
        assert_eq!(restore_settled(&observed, &names(), &[]), Some(vec![]));
    }
}

mod terminal_before {
    use super::*;
    use harness::harness::terminal_agents;

    fn set(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    #[test]
    fn test_the_previous_observation_names_the_terminally_stopped_agents() {
        let previous = observed(vec![
            agent("a", "model", 5), agent("b", "stopped", 5), agent("c", "failed", 5), agent("d", "starting", 0),
        ]);
        let found = terminal_agents(&previous);
        assert_eq!(found.len(), 2);
        assert_eq!(set(found), vec!["b".to_string(), "c".to_string()]);
        assert_eq!(terminal_agents(&samples(&json!({}))), Vec::<String>::new());
        assert_eq!(terminal_agents(&[]), Vec::<String>::new());
        assert_eq!(terminal_agents(&samples(&Value::Null)), Vec::<String>::new());
    }
}

/// The holder of the exclusive lock on <run dir>/agents/runtime.lock, when it is in this
/// fleet's harness group, is the runtime that runs the fleet.
mod running_runtime {
    use harness::harness::{running_runtime, RUN_LOCK};
    use std::io::{BufRead, BufReader};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    struct Holder(std::process::Child);
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn test_the_lock_holder_in_the_fleets_harness_group_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path();
        std::fs::create_dir(work.join("agents")).unwrap();
        let lock = std::ffi::CString::new(work.join(RUN_LOCK).as_os_str().as_bytes()).unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo locked; exec sleep 30"]).stdin(Stdio::null()).stdout(Stdio::piped());
        unsafe {
            command.pre_exec(move || {
                let fd = libc::open(lock.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o666);
                if fd < 0 || libc::flock(fd, libc::LOCK_EX) != 0 { return Err(std::io::Error::last_os_error()); }
                Ok(())
            });
        }
        let mut holder = Holder(command.spawn().unwrap());
        let pid = holder.0.id() as i64;
        let mut line = String::new();
        BufReader::new(holder.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "locked");
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let group = PathBuf::from(format!("/sys/fs/cgroup{}", cgroup.split_once("::").unwrap().1.trim()));
        let name = group.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (mut host, _) = super::common::host(tmp.path());
        host.harness_cg = group.parent().unwrap_or(Path::new("/")).to_path_buf();
        let found = running_runtime(&host, work, &name).unwrap().expect("the lock holder");
        assert_eq!(found.pid, pid);
        assert_eq!(running_runtime(&host, work, "another-fleet").unwrap(), None);
        holder.0.kill().unwrap();
        holder.0.wait().unwrap();
        assert_eq!(running_runtime(&host, work, &name).unwrap(), None);
    }
}

#[test]
fn malformed_observations_are_treated_as_missing_samples() {
    use harness::harness::{restore_settled, terminal_agents};
    for sample in [json!(123), json!([null, [{"id":"a","state":"failed"}]])] {
        assert!(terminal_agents(&samples(&sample)).is_empty());
        assert_eq!(restore_settled(&samples(&sample), &["a".into()], &[]), None);
    }
}

#[test]
fn harness_reads_report_an_invalid_bound_config_log() {
    let key = "MULTIPLET_TEST_CONFIG_DIAGNOSTIC_DIR";
    if let Some(dir) = std::env::var_os(key) {
        let dir = std::path::Path::new(&dir);
        multiplet_config::bind(dir, None);
        let path = multiplet_config::store::Store::open(dir).log_path();
        std::fs::write(path, b"invalid log entry\n").unwrap();
        let _ = harness::model_cache::server_timeout_s();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "harness_reads_report_an_invalid_bound_config_log", "--nocapture"])
        .env(key, dir.path()).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("config store"), "{stderr}");
}
