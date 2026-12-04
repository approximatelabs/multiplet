mod common;

use driver::{doc::{loads, Value}, system};
use driver::doc::{DocMapExt as _, DocExt as _};
use std::os::unix::fs::symlink;

#[test]
fn workspace_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("target")).unwrap();
    symlink("target", root.join("link")).unwrap();
    for i in 0..41 {
        symlink(if i == 40 { "target".into() } else { (i + 1).to_string() }, root.join(i.to_string())).unwrap();
    }
    symlink("loop", root.join("loop")).unwrap();
    assert_eq!(system::resolve(&root.join("missing/../link")).unwrap().strip_prefix(root).unwrap(), std::path::Path::new("target"));
    assert_eq!(system::resolve(&root.join("0")).unwrap().strip_prefix(root).unwrap(), std::path::Path::new("target"));
    assert_eq!(system::resolve(&root.join("loop")).unwrap().strip_prefix(root).unwrap(), std::path::Path::new("loop"));
    assert!(system::resolve(&root.join("bad\0path")).is_err());
}

#[test]
fn worker_reaping() {
    use driver::{driver::RealOs, seam::Os};
    // Alone in a process of its own: any spawn reaps the process's abandoned children, so
    // another test's spawn on another thread could reap the worker before `waitid` sees it.
    if std::env::var_os("DRIVER_TEST_REAPING_ALONE").is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "worker_reaping", "--test-threads=1"])
            .env("DRIVER_TEST_REAPING_ALONE", "1")
            .status()
            .unwrap()
            .success());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let c = std::ffi::CString::new(gate.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let os = RealOs::default();
    let log = tempfile::tempfile().unwrap();
    let worker = os.popen(&["cat".into(), gate.as_os_str().into()], None, &log).unwrap();
    let pid = worker.pid() as i32;
    drop(worker);
    std::fs::write(&gate, []).unwrap();
    let mut info = std::mem::MaybeUninit::uninit();
    assert_eq!(unsafe { libc::waitid(libc::P_PID, pid as u32, info.as_mut_ptr(), libc::WEXITED | libc::WNOWAIT) }, 0);
    let mut other = os.popen(&["false".into()], None, &log).unwrap();
    let reaped = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
    unsafe { libc::waitpid(other.pid() as i32, std::ptr::null_mut(), 0) };
    assert!(reaped);
    assert_eq!(other.poll(), Some(0));
}

#[test]
fn a_guest_cannot_expand_tool_capture_beyond_the_limit() {
    use system::RunOptions;
    let options = RunOptions { limit: Some(64), ..RunOptions::default() };
    let argv = |script: &str| ["sh", "-c", script].map(str::to_owned);
    let output = system::run(
        &argv("yes output | head -c 200000; yes diagnostic | head -c 200000 >&2"),
        &options,
    ).unwrap();
    assert_eq!(output.len(), 64);
    let failed = system::run(
        &argv("yes diagnostic | head -c 200000 >&2; exit 3"),
        &options,
    ).unwrap_err();
    assert_eq!(failed.kind, kernel::Kind::Control);
    assert_eq!(failed.to_string().matches("diagnostic").count(), 5);
}

#[test]
fn pid_and_cgroup_errors() {
    use driver::errors::{Error, Result};
    struct BadCgroup(bool);
    impl system::Kernel for BadCgroup {
        fn proc_cgroup(&self, _: i64) -> Result<String> { driver::doc::decode_utf8(&[255]) }
        fn pidfd_open(&self, _: i64) -> Result<i32> { Ok(42) }
        fn close(&self, _: i32) -> Result<()> {
            if self.0 { Err(Error::os(libc::EBADF, None)) } else { Ok(()) }
        }
    }
    let pid = Value::int(1 << 31);
    let group = std::path::Path::new("/group");
    assert_eq!(system::signal_member(&system::RealKernel, &pid, group, 0).unwrap_err().errno, Some(libc::EINVAL));
    assert!(system::signal_child_group(&system::RealKernel, &pid, None, 0).is_err());
    assert!(system::signal_member(&BadCgroup(false), &Value::int(123), group, 0).is_err());
    assert_eq!(system::signal_member(&BadCgroup(true), &Value::int(123), group, 0).unwrap_err().errno, Some(libc::EBADF));
}

#[test]
fn durable_write() {
    if std::env::var_os("DRIVER_TEST_RELATIVE_WRITE").is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "durable_write"])
            .env("DRIVER_TEST_RELATIVE_WRITE", "1")
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success());
        return;
    }
    let path = std::path::Path::new("record.json");
    system::atomic_json(path, &Value::int(42)).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "42\n");
    let full = system::write(std::path::Path::new("/dev/full"), 42).unwrap_err();
    assert_eq!(full.errno, Some(libc::ENOSPC));
}

#[test]
fn private_seed_filename() {
    use driver::{driver::{make_private, RealOs}, seam::{Deps, Recorder}};
    use std::os::unix::ffi::OsStrExt;
    let mut deps = Deps::recorded(&std::sync::Arc::new(Recorder::default()));
    deps.os = std::sync::Arc::new(RealOs::default());
    let root = tempfile::tempdir().unwrap();
    let volume = root.path().join("volumes/seed");
    std::fs::create_dir_all(&volume).unwrap();
    let name = std::ffi::OsStr::from_bytes(&[255]);
    std::fs::write(volume.join(name), b"copied").unwrap();
    let spec = loads(r#"{"volumes":{"seed":{"scope":"vm"}},"vms":[{"id":"a"}]}"#).unwrap();
    let created = make_private(&deps, root.path(), &driver::driver::Layout::of(&spec).unwrap()).unwrap();
    assert_eq!(created, std::collections::BTreeMap::from([("seed".to_owned(), vec!["a".to_owned()])]));
    assert_eq!(std::fs::read_to_string(volume.join("vms/a").join(name)).unwrap(), "copied");
}

#[test]
fn lexical_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("target")).unwrap();
    symlink("target", dir.path().join("link")).unwrap();
    let err = system::open_beneath(&dir.path().join("link/."), &[], false).unwrap_err();
    assert_eq!(err.errno, Some(libc::ENOTDIR));
    assert_eq!(driver::driver::path_of(&serde_json::json!("")).unwrap(), std::path::Path::new("."));
    assert_eq!(driver::driver::path_of(&serde_json::json!("projects/./fleet/.")).unwrap(), std::path::Path::new("projects/fleet"));
}

#[test]
fn partial_stop_accounting() {
    use driver::{host::Host, seam::{Deps, Recorder}, Error};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let work = root.join("projects/fleet");
    std::fs::create_dir_all(work.join("runtime")).unwrap();
    let rows = serde_json::json!({"a-0000": {"ip": "10.130.0.2", "tap": "mt0"}, "b-0000": {"ip": "10.130.0.3", "tap": "mt1"}});
    network::record::hold(&work, "fleet", 131, serde_json::from_value(rows).unwrap()).unwrap();
    for vm in ["a-0000", "b-0000"] {
        std::fs::create_dir_all(work.join("vms").join(vm)).unwrap();
        resources::vms::record::update(&work, vm, |held| Ok(held.process = Some(serde_json::from_str(r#"{"pid": 7, "start_ticks": "1"}"#).unwrap()))).unwrap();
    }
    let plan = serde_json::json!({"cpuByNode": {}, "memoryByNode": {}, "vms": [{"id": "a-0000"}, {"id": "b-0000"}], "harnessMemoryMiB": 0});
    kernel::fleet_record::update::<resources::placement::Placement, _>(&work, |held| Ok(held.plan = Some(serde_json::from_value(plan).unwrap()))).unwrap();
    let rec = Recorder::new();
    rec.returns("monotonic_clock", Value::float(50.0));
    rec.returns("wall_clock", Value::float(1000.0));
    rec.returns("vms.harness_found", Value::str_list(&["/cg/harness/slot-1", "/cg/harness/slot-1"]));
    rec.returns("harness.record_memory", Value::Null);
    rec.returns("harness.pause", serde_json::json!({"checkpoint" : true}));
    common::metered_start(&work, "uid-1", &["a-0000", "b-0000"]);
    rec.on("vms.stop", |call| {
        if call.get("vm_id").as_str() == Some("a-0000") {
            Ok(common::stop_record("a-0000", true))
        } else {
            Err(Error::new("Cancelled", ""))
        }
    });
    let host = Host::new(
        serde_json::json!({
            "hostRoot" : root.join("host"),
            "controlRoot" : root,
            "capacity" : serde_json::json!({"memoryMiB" : 65536}),
            "hostReserveMiB" : 8192,
            "goldenImage" : root.join("golden.ext4"),
        }),
        Deps::recorded(&rec),
    )
    .unwrap();
    let request = serde_json::json!({
        "protocol" : driver::driver::PROTOCOL,
        "operation_id" : "0123456789abcdef0123456789abcdef",
        "operation" : "stop",
        "workspace" : &work,
        "fleet_uid" : "uid-1",
        "spec" : loads(r#"{"spec":{"vms":[{"id":"a-0000","image":"worker","memoryMiB":1536,"vcpu":2},{"id":"b-0000","image":"worker","memoryMiB":4096,"vcpu":2}],"agents":[{"id":"a0","vm":"a-0000"},{"id":"a2","vm":"b-0000"}]}}"#).unwrap(),
        "payload" : Value::dict(),
    });
    let err = host.stop(&common::operation(&request)).unwrap_err();
    assert_eq!(err.class, "Cancelled");
    // The VM that stopped is no longer counted; the fleet still runs (b-0000 did not stop).
    assert_eq!(common::metered(&work, "uid-1").0, ["b-0000"]);
    assert_eq!(meter::execution_meter::running(&work).unwrap(), Some(true));
}

#[test]
fn tool_discovery() {
    use driver::{driver::RealOs, seam::Os};
    use std::os::unix::fs::PermissionsExt;
    if let Ok(index) = std::env::var("DRIVER_TEST_WHICH") {
        let i = index.parse::<usize>().unwrap();
        let found = RealOs::default().which(["sh", "nft", "./nft"][i]);
        let expected = [Some("/bin/sh"), None, Some("./nft")][i].map(str::to_string);
        assert_eq!(found, expected);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let tool = dir.path().join("nft");
    std::fs::write(&tool, []).unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    for i in 0..3 {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "tool_discovery"]).env("DRIVER_TEST_WHICH", i.to_string()).current_dir(dir.path());
        if i == 0 { child.env_remove("PATH"); } else { child.env("PATH", ""); }
        assert!(child.status().unwrap().success());
    }
}

#[test]
fn recovery_fifo() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("disk-preparation.json");
    let dest = dir.path().join("archive");
    let c = std::ffi::CString::new(source.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| while !finished.load(Ordering::Acquire) {
            if std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&source).is_ok() { break; }
            std::thread::yield_now();
        });
        let result = driver::host::copyfile(&source, &dest);
        finished.store(true, Ordering::Release);
        result
    });
    let e = result.unwrap_err();
    assert_eq!(e.class, "SpecialFile");
    assert!(e.to_string().contains("named pipe"));
    assert!(!dest.exists());
}

#[test]
fn ownership_ids() {
    use driver::{host::Host, seam::{Deps, Recorder}};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let volume = dir.path().join("volume");
    std::fs::create_dir(&volume).unwrap();
    std::fs::set_permissions(&volume, std::fs::Permissions::from_mode(0o775)).unwrap();
    let rec = Recorder::new();
    rec.returns("effective_uid", Value::int(1000));
    for uid in [-1, 1i128 << 80] {
        let host = Host::new(serde_json::json!({"hostRoot" : dir.path(), "guestUid" : Value::int(uid)}), Deps::recorded(&rec)).unwrap();
        assert_eq!(host.own_volume(&volume.join("absent")).unwrap(), 0);
        assert_eq!(host.own_volume(&volume).unwrap(), 1);
    }
}

#[test]
fn missing_intent() {
    // No published snapshot asks nothing.
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("projects/f");
    std::fs::create_dir_all(&work).unwrap();
    assert!(!driver::driver::explicit_stop_requested(&work).unwrap());
}

#[test]
fn test_the_host_driver_posts_one_event_per_message_and_target_of_a_batch() {
    use driver::{host::Host, seam::{Deps, Recorder}};
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path();
    std::fs::create_dir(work.join("runtime")).unwrap();
    // The run's side of its control socket: answers each event, records it.
    let listener = std::os::unix::net::UnixListener::bind(work.join(kernel::affordance_control::SOCKET)).unwrap();
    let seen = std::thread::spawn(move || {
        let mut seen = vec![];
        for _ in 0..3 {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            writeln!(&stream, "{}", serde_json::json!({"type": "result", "id": request["id"], "value": {}})).unwrap();
            seen.push(serde_json::json!([request["target"], request["name"], request["key"], request["payload"]]));
        }
        seen
    });
    let rec = Recorder::new();
    rec.on("harness.message", common::integration::post);
    let host = Host::new(serde_json::json!({"hostRoot" : work}), Deps::recorded(&rec)).unwrap();
    let batch = loads(r#"{"operation":"messages","operation_id":"batch","workspace":"/w","fleet_uid":"u","spec":{"spec":{}},"payload":{"messages":[{"operation_id":"op1","targets":["a"],"text":"one","request_id":"r1"},{"operation_id":"op2","targets":["a","b"],"text":"two"}]}}"#).unwrap();
    assert_eq!(serde_json::to_string(&host.message(work, &common::operation(&batch)).unwrap()).unwrap(), r#"{"status":"stopped","delivery":"event","messages":2}"#);
    assert_eq!(seen.join().unwrap(), vec![
        serde_json::json!(["a", "message", "op1", {"request_id": "r1", "text": "one"}]),
        serde_json::json!(["a", "message", "op2", {"text": "two"}]),
        serde_json::json!(["b", "message", "op2", {"text": "two"}]),
    ]);
}

#[test]
fn test_a_stop_does_not_pack() {
    let source = include_str!("../src/host.rs").split_once("    pub fn stop(").unwrap().1.split("    pub fn ").next().unwrap();
    assert!(!source.contains(".archive_start(") && !source.contains(".cold_start("));
}

#[test]
fn test_process_identity_includes_boot_and_start_time() {
    let identity = system::pid_identity(std::process::id().into()).unwrap();
    assert!(system::alive(&system::RealKernel, &identity));
    for (key, value) in [("boot_id", "another-boot"), ("start_ticks", "0")] {
        let mut dict = identity.as_dict().unwrap().clone();
        dict.set(key, serde_json::json!(value));
        assert!(!system::alive(&system::RealKernel, &Value::Object(dict)));
    }
}

#[test]
fn driver_record_replace_is_atomic_and_cleans_up_a_failed_rename() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("record");
    std::fs::write(&state, "{}").unwrap();
    system::atomic_line(&state, r#"{"status":"complete"}"#.to_owned()).unwrap();
    assert_eq!(kernel::fs::read::<serde_json::Value>(&state).unwrap(),
        Some(serde_json::json!({"status": "complete"})));

    std::fs::remove_file(&state).unwrap();
    std::fs::create_dir(&state).unwrap();
    let kept = state.join("kept");
    std::fs::write(&kept, "original").unwrap();
    assert!(system::atomic_line(&state, "{}".to_owned()).is_err());
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "original");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn pending_cancellation() {
    use driver::pool::{as_completed, Executor};
    use std::sync::{mpsc, Mutex};
    let events = Mutex::new(Vec::new());
    let (cancelled, ran, count) = std::thread::scope(|scope| {
        let p = Executor::new(scope, 1).unwrap();
        let (running, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let log = &events;
        let active = p
            .submit(move || {
                running.send(()).unwrap();
                wait.recv().unwrap();
                log.lock().unwrap().push(0);
                Ok(())
            })
            .unwrap();
        started.recv().unwrap();
        let queued: Vec<_> = (1..=2)
            .map(|i| p.submit(move || { log.lock().unwrap().push(i); Ok(()) }).unwrap())
            .collect();
        let cancelled: Vec<_> = queued.iter().map(|f| f.cancel()).collect();
        release.send(()).unwrap();
        let count = as_completed(&[active, queued[0].clone(), queued[1].clone(), queued[0].clone()]).count();
        (cancelled, log.lock().unwrap().clone(), count)
    });
    assert_eq!(cancelled, vec![true, true]);
    assert_eq!(ran, vec![0]);
    assert_eq!(count, 3);
}

#[test]
fn directory_scan_error() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("DRIVER_TEST_SCAN_LIMIT").is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "directory_scan_error"])
            .env("DRIVER_TEST_SCAN_LIMIT", "1")
            .status()
            .unwrap()
            .success());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
    let next = std::fs::File::open(root.path()).unwrap().as_raw_fd();
    let mut old = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut old) }, 0);
    let lowered = libc::rlimit { rlim_cur: next as u64 + 1, ..old };
    let os = driver::driver::RealOs::default();
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
    let error = driver::driver::own_volume(&os, root.path(), -1, -1, Some(&|_, _, _, _| Ok(())), None, 512).unwrap_err();
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &old) }, 0);
    assert_eq!(error.errno, Some(libc::EMFILE));
    assert!(error.filename.is_none());
}
