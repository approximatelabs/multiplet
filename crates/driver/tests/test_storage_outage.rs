//! Storage loss leaves control responsive and operations retryable: dispatch starts no
//! worker while storage is down, still answers a completed job, and answers a short job
//! in the call that started it.

mod common;

use common::group_d::*;
use driver::doc::DocExt as _;
use common::*;
use driver::dispatch::{dispatch, dispatch_with};
use driver::doc::Value;
use std::path::Path;
use driver::system::{self, RealKernel};
use std::sync::Arc;

#[test]
fn test_outage_blocks_new_worker_but_not_completed_receipt() {
    let world = World::new();
    let root = world.root();
    let config = platform(&root, &root.join("control"));
    let request = sample_request(vec![("operation", serde_json::json!("start")), ("payload", Value::dict())]);
    let operation_id = request.item("operation_id").unwrap().str();
    world.rec.returns("storage_health.status", json(r#"{"ready": false, "detail": "NFS down"}"#));
    world.rec.returns("process.spawn", Value::int(4242));
    let result = dispatch(&request, &config, Path::new("/launcher"), &world.deps()).unwrap();
    assert_eq!(result.item("code").unwrap(), &serde_json::json!("unavailable"));
    assert_eq!(world.rec.count("process.spawn"), 0);
    let receipt = dict(vec![("status", serde_json::json!("running")), ("operation_id", Value::String(operation_id.clone()))]);
    put_json(&root.join("host/jobs").join(&operation_id).join("result.json"), &receipt);
    assert_eq!(dispatch(&request, &config, Path::new("/launcher"), &world.deps()).unwrap(), receipt);
    assert_eq!(world.rec.count("process.spawn"), 0);
}

#[test]
fn test_a_short_job_is_answered_by_the_dispatch_that_launched_it() {
    let world = World::new();
    let root = world.root();
    let config = platform(&root, &root.join("control"));
    let launcher = root.join("worker.sh");
    let gate = root.join("gate");
    let raw = std::ffi::CString::new(gate.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe {libc::mkfifo(raw.as_ptr(), 0o600)}, 0);
    write(&launcher, r#"#!/bin/bash
case "${3##*/}" in
    b*) read -u 8 -t 3 line 8<> "${1%/*}/gate" ;;
esac
exec jq '{status:"running", operation_id}' "$3/request.json" > "$3/result.json"
"#);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    world.rec.returns("storage_health.status", json(r#"{"ready":true}"#));
    let mut deps = world.deps();
    deps.os = Arc::new(driver::driver::RealOs::default());
    let mut host = driver::host::Host::new(read_json(&config), deps).unwrap();
    host.tunables.quick_result_poll_s = 0.;
    let req = sample_request(vec![("operation", serde_json::json!("start")), ("payload", Value::dict())]);
    let quick = dispatch_with(&host, &req, &config, &launcher).unwrap();
    assert_eq!(read_json(&root.join("host/jobs").join("a".repeat(32)).join("request.json")), req);
    host.tunables.quick_result_s = 0.1;
    let req = with(&req, vec![("operation_id",serde_json::json!("b".repeat(32)))]);
    let start = std::time::Instant::now();
    let slow = dispatch_with(&host, &req, &config, &launcher).unwrap();
    let fast = start.elapsed().as_secs_f64() < 1.5;
    let job = root.join("host/jobs").join("b".repeat(32));
    let identity = read_json(&job.join("process.json"));
    let pid = identity.item("pid").unwrap().as_i64().unwrap() as i32;
    let alive = system::alive(&RealKernel, &identity);
    let session = unsafe {libc::getsid(pid)} == pid;
    let fd = std::path::PathBuf::from(format!("/proc/{pid}/fd"));
    let log = job.join("worker.log");
    let io = ["0","1","2"].map(|i| std::fs::read_link(fd.join(i)).unwrap()) == ["/dev/null".into(), log.clone(), log];
    let closed = fd.read_dir().unwrap().filter_map(|p| std::fs::read_link(p.ok()?.path()).ok()).all(|p| p != job.join("launch.lock"));
    assert!(system::signal_owned(&RealKernel, &identity, libc::SIGKILL).unwrap());
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    assert_eq!(quick, json(r#"{"status":"running","operation_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#));
    assert_eq!(slow, json(r#"{"status":"pending","operation_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","detail":"start in progress"}"#));
    assert!(fast);
    assert!(alive);
    assert!(session);
    assert!(io);
    assert!(closed);
}

#[test]
fn test_await_lists_the_jobs_that_ended_after_an_offset() {
    let world = World::new();
    let root = world.root();
    let config = platform(&root, &root.join("control"));
    let mut deps = world.deps();
    deps.os = Arc::new(driver::driver::RealOs::default());
    let host = driver::host::Host::new(read_json(&config), deps).unwrap();
    let log = root.join("host/jobs/ended.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let ask = |after: i64, wait: f64| {
        let request = json(&format!(r#"{{"protocol":{},"operation":"await","after":{after},"wait_s":{wait}}}"#, driver::doc::dumps(&serde_json::json!(driver::driver::PROTOCOL))));
        let answer = dispatch_with(&host, &request, &config, Path::new("/launcher")).unwrap();
        (answer.item("ended").unwrap().clone(), answer.item("next").unwrap().as_i64().unwrap())
    };
    write(&log, "a\n");
    assert_eq!(ask(-1, 5.0), (Value::list(), 2), "from now: nothing, at once");
    let started = std::time::Instant::now();
    assert_eq!(ask(2, 0.2).0, Value::list(), "nothing ended: after wait_s");
    assert!(started.elapsed().as_secs_f64() >= 0.2);
    write(&log, "a\nb\nc\nd"); // d is still being written
    assert_eq!(ask(2, 5.0), (json(r#"["b","c"]"#), 6));
    assert_eq!(ask(9, 0.0).0, json(r#"["a","b","c"]"#), "a log rotated under the offset is read from its start");
}
