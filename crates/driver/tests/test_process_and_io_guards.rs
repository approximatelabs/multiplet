use driver::{doc::{loads, Value}, system};
use driver::doc::DocExt as _;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

#[test]
fn export_parent_equality() {
    let temp = tempfile::tempdir().unwrap();
    let configured = temp.path().join("\u{fffd}");
    let sibling = temp.path().join(OsStr::from_bytes(b"\xff"));
    std::fs::create_dir(&configured).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    let work = system::resolve(&sibling.join("fleet")).unwrap();
    assert_ne!(system::parts(work.parent().unwrap()), system::parts(&system::resolve(&configured).unwrap()));
}

#[test]
fn native_worker_entry() {
    use driver::{driver::RealOs, seam::Os};
    let os = RealOs::default();
    let command = os.worker_command("entry".as_ref(), "config".as_ref(), "job".as_ref());
    let args: Vec<_> = command[1..].iter().map(|s| s.to_str().unwrap()).collect();
    assert_eq!(args, vec!["config", "--work", "job"]);
    assert_eq!(os.launcher(), ["launcher"]);
    assert_eq!(os.connection_log(), ["connection_log"]);
}

#[test]
fn close_inherited_descriptors() {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open("/dev/null").unwrap();
    let fd = file.as_raw_fd();
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
    let check = format!("test -e /proc/self/fd/{fd} && echo open || echo closed");
    let output = system::run(&["/bin/sh".into(), "-c".into(), check], &Default::default()).unwrap();
    assert_eq!(output.trim(), "closed");
}

#[test]
fn tool_timeout_reaps_the_child_in_bounded_and_unbounded_modes() {
    use system::RunOptions;
    for limit in [None, Some(64)] {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("pid");
        let args = ["sh", "-c", r#"echo "$$" > "$1"; exec sleep 60"#, "sh", record.to_str().unwrap()];
        let error = system::run(
            &args.map(str::to_owned),
            &RunOptions { timeout: Some(0.5), limit, ..RunOptions::default() },
        ).unwrap_err();
        assert_eq!(error.kind, kernel::Kind::Timeout);
        let pid = std::fs::read_to_string(record).unwrap();
        assert!(!std::path::Path::new("/proc").join(pid.trim()).exists());
    }
}

#[test]
fn a_negative_tool_timeout_is_an_immediate_deadline() {
    let error = system::run(
        &["/bin/sleep".into(), "60".into()],
        &system::RunOptions { timeout: Some(-1.0), ..Default::default() },
    ).unwrap_err();
    assert_eq!(error.kind, kernel::Kind::Timeout);
}

#[test]
fn cleanup_context() {
    struct Fault;
    impl system::Kernel for Fault {
        fn pidfd_open(&self, _: i64) -> driver::Result<i32> { Ok(42) }
        fn proc_cgroup(&self, _: i64) -> driver::Result<String> { Err(driver::Error::control("setup failed")) }
        fn close(&self, _: i32) -> driver::Result<()> { Err(driver::Error::os(libc::EIO, None)) }
    }
    let e = system::signal_member(&Fault, &Value::int(123), "/group".as_ref(), 0).unwrap_err();
    assert_eq!(e.errno, Some(libc::EIO));
    let ctx = e.context.expect("close error should preserve setup context");
    assert_eq!(ctx.class, "ControlError");
    assert_eq!(ctx.to_string(), "setup failed");
}

#[test]
fn parent_close_before_write() {
    use std::process::Command;
    if let Some(root) = std::env::var_os("DRIVER_FAULT_CLOSE") {
        let err = system::open_beneath(root.as_ref(), &["child".into()], false).unwrap_err();
        assert_eq!(err.errno, Some(libc::EIO));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir_all(root.join("child")).unwrap();
    let lib = temp.path().join("fault.so");
    assert!(Command::new("cc").args(["-shared", "-fPIC", "tests/data/fs_fault.c", "-o"]).arg(&lib).status().unwrap().success());
    assert!(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "parent_close_before_write"])
        .env("LD_PRELOAD", lib)
        .env("DRIVER_FAULT_CLOSE", root)
        .status()
        .unwrap()
        .success());
}

#[test]
fn archive_name_and_copy_close() {
    use std::process::Command;
    if let Some(path) = std::env::var_os("DRIVER_FAULT_CLOSE") {
        let source = std::path::Path::new(&path);
        let root = source.parent().unwrap();
        let created = driver::host::mkdtemp(root, "attempt-").unwrap();
        assert!(created.file_name().unwrap().to_str().unwrap().starts_with("attempt-"));
        assert!(created.is_dir());
        let err = driver::host::copyfile(source, &root.join("copy")).unwrap_err();
        assert_eq!(err.errno, Some(libc::EIO));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("disk-preparation.json");
    std::fs::write(&src, "content").unwrap();
    let lib = temp.path().join("fault.so");
    assert!(Command::new("cc").args(["-shared", "-fPIC", "tests/data/fs_fault.c", "-o"]).arg(&lib).status().unwrap().success());
    assert!(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "archive_name_and_copy_close"])
        .env("LD_PRELOAD", lib)
        .env("DRIVER_FAULT_CLOSE", src)
        .status()
        .unwrap()
        .success());
}

#[test]
fn large_protocol_object() {
    if std::env::var_os("DRIVER_LARGE_OBJECT").is_none() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "large_protocol_object"]).env("DRIVER_LARGE_OBJECT", "1");
        unsafe {
            child.pre_exec(|| {
                let limit = libc::rlimit { rlim_cur: 3, rlim_max: 3 };
                if libc::setrlimit(libc::RLIMIT_CPU, &limit) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        assert!(child.status().unwrap().success());
        return;
    }
    let fields: Vec<_> = (0..100000).map(|i| format!(r#""{i}":{i}"#)).collect();
    let object = loads(&format!("{{{}}}", fields.join(","))).unwrap();
    let reverse = loads(&format!("{{{}}}", fields.into_iter().rev().collect::<Vec<_>>().join(","))).unwrap();
    assert_eq!(object.len().unwrap(), 100000);
    assert_eq!(object, reverse);
    assert_eq!(object.item("99999").unwrap(), &Value::int(99999));
}

#[test]
fn write_lock_and_drain_failures() {
    use std::process::Command;
    if let Ok(case) = std::env::var("DRIVER_BOUNDARY_CASE") {
        let root = std::path::PathBuf::from(std::env::var_os("DRIVER_CASE_ROOT").unwrap());
        let file = root.join("file");
        let remaining = || {
            root.read_dir()
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().as_encoded_bytes().starts_with(b".file."))
                .count()
        };
        match case.as_str() {
            "directory_sync" => {
                let err = system::write_beneath(&root, "file".as_ref(), b"written", true, None, 0o644).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert!(file.is_file());
                assert_eq!(remaining(), 0);
            }
            "unlink" => {
                let err = system::write_beneath(&root, "file".as_ref(), b"written", true, None, 0o644).unwrap_err();
                assert_eq!(err.errno, Some(libc::EACCES));
                assert_eq!(err.context.as_deref().and_then(|c| c.errno), Some(libc::EISDIR));
                assert!(!file.is_file());
                assert_eq!(remaining(), 1);
            }
            "locked" => {
                let err = system::locked(&root.join("lock")).unwrap().with(|| Err::<(), _>(driver::Error::value("body"))).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert!(err.context.is_some());
            }
            "process_lock" => {
                let err = system::process_lock(&root.join("lock"), true).unwrap().with(|| Err::<(), _>(driver::Error::value("body"))).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert!(err.context.is_some());
            }
            "atomic_write" => {
                let limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                unsafe {
                    assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                }
                let err = system::atomic_json(&file, &Value::int(42)).unwrap_err();
                assert_eq!(err.errno, Some(libc::EFBIG));
                assert!(!file.is_file());
                assert_eq!(remaining(), 0);
            }
            "own_close" => {
                use std::os::unix::fs::PermissionsExt;
                let count = driver::driver::own_volume(
                    &driver::driver::RealOs::default(),
                    &root,
                    unsafe { libc::getuid() } as i128,
                    unsafe { libc::getgid() } as i128,
                    None,
                    None,
                    system::WALK_DEPTH_MAX,
                )
                .unwrap();
                assert_eq!(count, 0);
                assert_eq!(std::fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o775);
            }
            "private_close" => {
                let rec = driver::seam::Recorder::new();
                rec.returns("run", serde_json::json!(""));
                let config = loads(r#"{"volumes":{"seed":{"scope":"vm"}},"vms":[{"id":"a"}]}"#).unwrap();
                let err = driver::driver::make_private(&driver::seam::Deps::recorded(&rec), &root, &driver::driver::Layout::of(&config).unwrap()).unwrap_err();
                assert_eq!(err.errno, Some(libc::EIO));
                assert_eq!(rec.count("run"), 0);
                assert!(!root.join("volumes/seed/vms/a").exists());
            }
            _ => unreachable!(),
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let shim = temp.path().join("fault.so");
    assert!(Command::new("cc").args(["-shared", "-fPIC", "tests/data/fs_fault.c", "-o"]).arg(&shim).status().unwrap().success());
    for case in ["directory_sync", "unlink", "locked", "process_lock", "own_close", "private_close", "atomic_write"] {
        let root = temp.path().join(case);
        std::fs::create_dir(&root).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "write_lock_and_drain_failures", "--nocapture"])
            .env("LD_PRELOAD", &shim)
            .env("DRIVER_BOUNDARY_CASE", case)
            .env("DRIVER_CASE_ROOT", &root);
        match case {
            "directory_sync" => { cmd.env("DRIVER_FAULT_FSYNC", &root); }
            "unlink" => {
                std::fs::create_dir(root.join("file")).unwrap();
                cmd.env("DRIVER_FAULT_UNLINK", &root);
            }
            "own_close" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
                cmd.env("DRIVER_FAULT_CLOSE", &root);
            }
            "private_close" => {
                std::fs::create_dir_all(root.join("volumes/seed")).unwrap();
                std::fs::write(root.join("volumes/seed/payload"), []).unwrap();
                cmd.env("DRIVER_FAULT_CLOSE", root.join("volumes/seed/vms"));
            }
            "locked" | "process_lock" => { cmd.env("DRIVER_FAULT_CLOSE", root.join("lock")); }
            _ => {}
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{case}: {}", String::from_utf8_lossy(&output.stderr));
    }
}
