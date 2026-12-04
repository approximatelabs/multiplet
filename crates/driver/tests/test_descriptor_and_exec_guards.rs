use driver::{system, Value};
use driver::doc::DocExt as _;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

#[test]
fn exec_format_and_empty_exec() {
    use driver::{driver::RealOs, seam::Os};
    let flag = "DRIVER_TEST_EXEC_FORMAT";
    if std::env::var_os(flag).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let tool = temp.path().join("sh");
        fs::write(&tool, "printf executed").unwrap();
        fs::set_permissions(tool, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "exec_format_and_empty_exec", "--nocapture"])
            .env("PATH", temp.path())
            .env(flag, "1")
            .status()
            .unwrap()
            .success());
        return;
    }
    for limit in [None, Some(20)] {
        let err = system::run(&["sh".into()], &system::RunOptions { limit, ..Default::default() }).unwrap_err();
        assert_eq!(err.errno, Some(libc::ENOEXEC));
    }
    let log = tempfile::tempfile().unwrap();
    let err = RealOs::default().popen(&["sh".into()], Some(&log), &log).err().unwrap();
    assert_eq!(err.errno, Some(libc::ENOEXEC));
}

fn host(root: &Path) -> (driver::host::Host, std::sync::Arc<driver::seam::Recorder>) {
    use driver::seam::{Deps, Recorder};
    let rec = Recorder::new();
    let host = driver::host::Host::new(
        serde_json::json!({"hostRoot" : root.join("host"), "controlRoot" : root}),
        Deps::recorded(&rec),
    )
    .unwrap();
    (host, rec)
}

fn io_cases(test: &str, cases: &[&str]) {
    use driver::{driver::RealOs, seam::Os};
    use std::os::fd::AsRawFd;
    if let Some(case) = std::env::var_os("DRIVER_IO_CASE") {
        let work = std::path::PathBuf::from(std::env::var_os("DRIVER_IO_WORK").unwrap());
        let case = case.to_str().unwrap();
        let record = work.join("record");
        match case {
            "slots" => {
                let log = fs::File::create(work.join("worker.log")).unwrap();
                let n = (log.as_raw_fd() + 6) as u64;
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: n, rlim_max: n }) }, 0);
                let p = RealOs::default().popen(&["/bin/true".into()], Some(&log), &log).unwrap();
                let mut status = 0;
                assert_eq!(unsafe { libc::waitpid(p.pid() as _, &mut status, 0) }, p.pid() as i32);
                assert_eq!(libc::WEXITSTATUS(status), 0);
            }
            "collector" => {
                let (host, rec) = host(&work);
                rec.returns("alive", false.into());
                rec.returns("find_executable", "conntrack".into());
                rec.returns("vms.services_group", Value::Null);
                rec.returns("process.spawn", 42.into());
                rec.returns("pid_identity", Value::Null);
                let err = host.logger("u", &work, 1).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert!(!work.join("network/collector-process.json").exists());
            }
            "worker" => {
                let (host, rec) = host(&work);
                rec.returns("alive", false.into());
                rec.returns("process.spawn", 42.into());
                rec.returns("pid_identity", Value::Null);
                let id = "a".repeat(32);
                let request = serde_json::json!({
                    "protocol" : driver::driver::PROTOCOL,
                    "operation" : "message",
                    "operation_id" : id.clone(),
                    "workspace" : &work,
                    "fleet_uid" : "u",
                    "payload" : Value::dict(),
                    "policy" : serde_json::to_value(driver::hostops::POLICY).unwrap(),
                    "spec" : serde_json::json!({"spec" : Value::dict()}),
                });
                let err = driver::dispatch::dispatch_with(&host, &request, &work.join("config.json"), &work.join("entry")).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert_eq!(rec.count("process.spawn"), 1);
                assert_eq!(rec.count("pid_identity"), 0);
                assert!(!host.root.join("jobs").join(id).join("process.json").exists());
            }
            "durable" => {
                let err = system::read(&record).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
            }
            "retry" => {
                let err = system::write_beneath(&work, Path::new("record"), b"payload", true, None, 0o644).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert_eq!(fs::read_to_string(work.join("attempts")).unwrap(), "ww");
                assert!(!record.exists());
            }
            _ => unreachable!(),
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let shim = temp.path().join("shim.so");
    assert!(Command::new("cc").args(["-shared", "-fPIC", "tests/data/fs_fault.c", "-o"]).arg(&shim).status().unwrap().success());
    for case in cases {
        let work = temp.path().join(case);
        fs::create_dir(&work).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test, "--nocapture"])
            .env("LD_PRELOAD", &shim)
            .env("DRIVER_IO_WORK", &work)
            .env("DRIVER_IO_CASE", case);
        match *case {
            "collector" => { cmd.env("DRIVER_FAULT_CLOSE", work.join("network/collector.log")); }
            "worker" => { cmd.env("DRIVER_FAULT_CLOSE", work.join("host/jobs").join("a".repeat(32)).join("worker.log")); }
            "durable" => { fs::write(work.join("record"), "42").unwrap(); cmd.env("DRIVER_FAULT_CLOSE", work.join("record")); }
            "retry" => { cmd.env("DRIVER_WRITE_PREFIX", work.join(".record.")).env("DRIVER_ATTEMPTS", work.join("attempts")); }
            _ => {}
        }
        assert!(cmd.status().unwrap().success(), "{case}");
    }
}

#[test]
fn log_descriptors() {
    io_cases("log_descriptors", &["slots", "worker", "collector"]);
}

#[test]
fn buffered_file_failures() {
    io_cases("buffered_file_failures", &["durable", "retry"]);
}

#[test]
fn membership_checks_anchor() {
    use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
    struct Kernel(AtomicI32);
    impl system::Kernel for Kernel {
        fn pidfd_open(&self, _: i64) -> driver::Result<i32> { Ok(42) }
        fn proc_cgroup(&self, _: i64) -> driver::Result<String> { Ok("0::/example".into()) }
        fn pidfd_send(&self, _: i32, _: i32) -> driver::Result<()> {
            self.0.fetch_add(1, Relaxed);
            Ok(())
        }
        fn close(&self, _: i32) -> driver::Result<()> { Ok(()) }
    }
    let kernel = Kernel(AtomicI32::new(0));
    let sent = system::signal_member(&kernel, &123.into(), Path::new("//sys/fs/cgroup/example"), 0).unwrap();
    assert!(!sent);
    assert_eq!(kernel.0.load(Relaxed), 0);
}

#[test]
fn stale_registry_scan() {
    let temp = tempfile::tempdir().unwrap();
    let (host, rec) = host(temp.path());
    rec.returns("network_of", serde_json::json!({"messaging" : true, "peerNetwork" : true}));
    for (mode, expect_stale_kept) in [(0o111, true), (0o755, false)] {
        let work = temp.path().join(mode.to_string());
        let folder = work.join("fleet/agents");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(".json"), []).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
        let agents = if mode == 0o111 { Value::list() } else { Value::Array(vec![serde_json::json!({"id" : ""})]) };
        let spec = serde_json::json!({"vms" : Value::list(), "agents" : agents});
        driver::driver::write_registry(&host.deps, &work, driver::driver::registry_view(&driver::hostops::FleetDocument { spec: spec.as_object().unwrap().clone(), ..Default::default() }, &Default::default(), &Default::default(), None).unwrap()).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(folder.join(".json").exists(), expect_stale_kept);
        assert!(work.join("fleet/fleet.json").exists());
    }
}

#[test]
fn test_atomic_projection_preserves_normal_and_private_umasks() {
    let flag = "DRIVER_PROJECTION_MASK";
    if let Ok(mask) = std::env::var(flag) {
        let mask = mask.parse::<u32>().unwrap();
        let expected_mode = 0o666 & !mask;
        unsafe { libc::umask(mask); }
        let dest = tempfile::tempdir().unwrap();
        let file = dest.path().join("projection.json");
        system::atomic_json(&file, &serde_json::json!({"observed" : true})).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, expected_mode);
        assert_eq!(system::read(&file).unwrap().unwrap(), serde_json::json!({"observed" : true}));
    } else {
        for mask in [0o022u32, 0o077] {
            assert!(Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "test_atomic_projection_preserves_normal_and_private_umasks"])
                .env(flag, mask.to_string())
                .status()
                .unwrap()
                .success());
        }
    }
}

