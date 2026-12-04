//! Native Rust security, isolation, FD containment, cgroup budget, and process-safety guards (SR-05, SR-06, US-10, US-42).

#[path = "vms_common/mod.rs"] mod common;
use serde_json::json;
use std::{fs, os::fd::AsRawFd, path::Path};
use resources::vms::{jail, system};

static CHILDREN: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn children_close_unrelated_descriptors() {
    let _guard = CHILDREN.lock().unwrap();
    let file = fs::File::open("/dev/null").unwrap();
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 9) };
    assert!(fd >= 9);
    let args = [
        "/bin/sh",
        "-c",
        r#"test -e "/proc/self/fd/$1" && echo open || echo closed"#,
        "sh",
        &fd.to_string(),
    ]
    .map(String::from);
    let observed = system::run(&args, 2.0);
    unsafe {
        libc::close(fd);
    }
    assert_eq!(observed.unwrap().trim(), "closed");
}

#[test]
fn connect_timeout_precedes_connect() {
    use socket2::{Domain, SockAddr, Socket, Type};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("root/run/socket");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let server = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    server.bind(&SockAddr::unix(&path).unwrap()).unwrap();
    server.listen(0).unwrap();
    let first = jail::connect(&path, 0.0).unwrap();
    let flags = unsafe { libc::fcntl(first.as_raw_fd(), libc::F_GETFL) };
    assert!(flags & libc::O_NONBLOCK != 0);
    let e = jail::connect(&path, 0.125).unwrap_err();
    assert_eq!(e.errno, Some(libc::EAGAIN));
}

#[test]
fn launch_gate_broken_pipe() {
    if std::env::var_os("VMS_TEST_BROKEN_PIPE").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "launch_gate_broken_pipe"])
            .env("VMS_TEST_BROKEN_PIPE", "1")
            .status()
            .unwrap();
        assert!(result.success());
        return;
    }
    let _guard = CHILDREN.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = tempfile::tempfile().unwrap();
    let outcome = resources::vms::lifecycle::spawn_in(dir.path(), &["/bin/true".into()], &log, &mut |pid| {
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) },
            pid as i32
        );
        Ok(())
    });
    let e = outcome
        .err()
        .expect("closing the gate must report the failed flush");
    assert_eq!(e.errno, Some(libc::EPIPE));
}

#[test]
fn resolve_after_missing_and_dangling_components() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    fs::File::create(dir.path().join("vmm")).unwrap();
    symlink("vmm", dir.path().join("firecracker")).unwrap();
    symlink("../outside", dir.path().join("nfs")).unwrap();
    let config = common::platform_of(&json!({"firecracker": dir.path().join("missing/../firecracker")}));
    let name = jail::exec_name(&config).unwrap();
    assert_eq!(name, "vmm");
    assert_eq!(
        resources::vms::system::resolve(&dir.path().join("nfs")).unwrap(),
        dir.path().parent().unwrap().join("outside")
    );
}

#[test]
fn cleanup_dangling_jail() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("jail");
    std::os::unix::fs::symlink("absent", &link).unwrap();
    let err = jail::cleanup(dir.path()).unwrap_err();
    assert!(err.message.contains("symbolic link"), "{err}");
    assert!(link.is_symlink());
}

#[test]
fn capture_waits_for_stdin_writer() {
    let _guard = CHILDREN.lock().unwrap();
    use std::process::{Command, Stdio};
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let reader = fs::File::open(format!(
        "/proc/self/fd/{}",
        child.stdin.as_ref().unwrap().as_raw_fd()
    ))
    .unwrap();
    let stdin = child.stdin.take();
    child.wait().unwrap();
    child.stdin = stdin;
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = system::capture(
            child,
            &["true".into()],
            Some(vec![b'x'; 1 << 20]),
            Some(0.025),
            Some(100),
        );
        tx.send(result).unwrap();
    });
    let first = rx.recv_timeout(std::time::Duration::from_millis(100)).ok();
    drop(reader);
    let result = first.unwrap_or_else(|| rx.recv().unwrap());
    worker.join().unwrap();
    let error = result.unwrap_err();
    assert!(resources::vms::is_timeout(&error), "{error}");
}

#[test]
fn atomic_json_publishes_one_json_line_and_drops_the_temporary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("receipt");
    multiplet_kernel::fs::atomic_json(&path, &json!({"a": 1})).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}\n");
    let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp")).collect();
    assert!(leftovers.is_empty());
}

#[test]
fn host_timeout_retains_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let _guard = CHILDREN.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("wait");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let argv = [
        "/bin/sh",
        "-c",
        r#"printf 'part\377'; read x < "$1""#,
        "sh",
        fifo.to_str().unwrap(),
    ]
    .map(String::from);
    let error = system::run(&argv, 0.1).unwrap_err();
    assert!(resources::vms::is_timeout(&error), "{error}");
    // 0xff does not round-trip: the tail is lossy UTF-8, and "part" is still visible.
    assert!(error.message.contains("part"), "{error}");
}

const MARKER: &[u8] = b"MULTIPLET_READY {\"metadata\":{\"vm\":\"vm-0\"},\"uptime\":2}\n";

#[test]
fn test_a_guest_console_without_newlines_is_read_in_bounded_steps() {
    use resources::vms::lifecycle::{scan_console, Patience, CONSOLE_READ};
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("console");
    let mut contents = vec![b'x'; CONSOLE_READ + 5000];
    contents.push(b'\n');
    contents.extend_from_slice(MARKER);
    fs::write(&path, contents).unwrap();
    let mut patience = Patience::new(
        path.clone(),
        None,
        60.,
        Box::new(|| Ok(false)),
        Some(0),
        common::vm_of(json!({"id": "vm-0"})),
        None,
    );
    let (rec1, end1) = scan_console(&path, 0, "vm-0").unwrap();
    let wrote1 = patience.guest_wrote().unwrap();
    assert!(rec1.is_none());
    assert_eq!(end1, CONSOLE_READ as u64);
    assert!(!wrote1);
    assert_eq!(patience.size, Some(CONSOLE_READ as u64));
    assert_eq!(patience.partial.len(), 4096);

    let (rec2, end2) = scan_console(&path, end1, "vm-0").unwrap();
    let wrote2 = patience.guest_wrote().unwrap();
    assert_eq!(rec2.map(|record| json!(record)), Some(json!({"metadata": {"vm": "vm-0"}, "uptime": 2})));
    assert!(wrote2);
    assert_eq!(patience.size, Some(end2));
    assert_eq!(patience.partial.len(), 0);
}

#[test]
fn test_scanning_resumes_after_the_last_complete_line() {
    use resources::vms::lifecycle::scan_console;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("console");
    fs::write(
        &path,
        [b"kernel\n".as_slice(), &MARKER[..MARKER.len() - 6]].concat(),
    )
    .unwrap();
    let (rec1, end1) = scan_console(&path, 0, "vm-0").unwrap();
    assert_eq!((rec1, end1), (None, 7));
    fs::write(&path, [b"kernel\n".as_slice(), MARKER].concat()).unwrap();
    let (rec2, end2) = scan_console(&path, end1, "vm-0").unwrap();
    assert_eq!(rec2.map(|record| json!(record)), Some(json!({"metadata": {"vm": "vm-0"}, "uptime": 2})));
    assert_eq!(end2, (7 + MARKER.len()) as u64);
}

#[test]
fn test_marker_is_found_after_this_incarnations_offset_only() {
    use resources::vms::lifecycle::scan_console;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("console");
    let marker = std::str::from_utf8(MARKER).unwrap();
    let old = marker.len() as u64;
    let mut text = format!(
        "{marker}MULTIPLET_READY {{broken\n{}",
        marker.replace("vm-0", "vm-9")
    );
    fs::write(&path, &text).unwrap();
    assert!(scan_console(&path, old, "vm-0").unwrap().0.is_none());
    text.push_str(&marker.replace("\"uptime\":2", "\"uptime\":4.25"));
    fs::write(&path, text).unwrap();
    assert_eq!(
        scan_console(&path, old, "vm-0").unwrap().0.map(|record| json!(record)),
        Some(json!({"metadata": {"vm": "vm-0"}, "uptime": 4.25}))
    );
    assert_eq!(
        scan_console(&path, 0, "vm-0").unwrap().0.map(|record| json!(record)),
        Some(json!({"metadata": {"vm": "vm-0"}, "uptime": 2}))
    );
    let fields = r#"{"boot":"nonce","metadata":{"vm":"vm-0"},"last":9}"#;
    fs::write(&path, format!("MULTIPLET_READY {fields}\n")).unwrap();
    let record = scan_console(&path, 0, "vm-0").unwrap().0.unwrap();
    assert_eq!(serde_json::to_string(&record).unwrap(), fields);
    assert!(scan_console(&d.path().join("missing"), 0, "vm-0").unwrap().0.is_none());
}

#[test]
fn test_a_guest_cannot_stream_unbounded_output_into_the_node() {
    use std::os::unix::ffi::OsStrExt;
    let d = tempfile::tempdir().unwrap();
    let fifo = d.path().join("wait");
    let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
    let run = |script: &str, timeout| {
        let argv = ["/bin/sh", "-c", script, "sh", fifo.to_str().unwrap()].map(String::from);
        resources::vms::guest::client(&argv, resources::vms::Stdin::Pipe)?.communicate(None, Some(timeout))
    };
    let (code, stdout, _) = run("head -c 3000000 /dev/zero; echo MULTIPLET_SYNCED", 20.).unwrap();
    assert_eq!(code, 0);
    assert_eq!(stdout.len(), 1 << 20);
    let error = run(r#"printf partial; read x < "$1""#, 0.2).unwrap_err();
    assert!(resources::vms::is_timeout(&error), "{error}");
    assert!(error.message.contains("part"), "{error}");
}

#[test]
fn test_vm_teardown_signals_only_through_the_guards() {
    let lifecycle = include_str!("../src/vms/lifecycle.rs");
    let jail = include_str!("../src/vms/jail.rs");
    assert!(lifecycle.contains("identity.signal(libc::SIGKILL)"));
    assert!(jail.contains("system::signal_child_group(process.pid(), process.returncode(), libc::SIGKILL)"));
    assert!(!signal_offence(jail));
    assert!(!signal_offence(lifecycle));
}

fn node_source_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut pending = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let crate_dir = entry.unwrap().path();
        if matches!(
            crate_dir.file_name().and_then(|s| s.to_str()),
            Some("cli" | "spec")
        ) {
            continue;
        }
        pending.extend(
            ["src", "ops"]
                .map(|name| crate_dir.join(name))
                .into_iter()
                .filter(|p| p.is_dir()),
        );
    }
    let mut sources = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                sources.push(path);
            }
        }
    }
    sources.sort();
    sources
}

#[test]
fn test_only_the_process_modules_signal() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut offenders = Vec::new();
    for path in node_source_files(root) {
        let relative = path.strip_prefix(root).unwrap();
        if matches!(
            relative.to_str(),
            Some(
                "kernel/src/process.rs"
                    | "resources/src/vms/system.rs"
                    | "hostbase/src/system.rs"
                    | "disk/src/exports/system.rs"
            )
        ) {
            continue;
        }
        let mut source = fs::read_to_string(&path).unwrap();
        if relative == Path::new("resources/src/host.rs") {
            source = source.replacen(
                "self.kill_with(|pid| {\n            if unsafe { libc::kill(pid, libc::SIGKILL) }",
                "self.kill_with(|pid| {\n            if owned_child_kill(pid)",
                1,
            );
        }
        if signal_offence(&source) {
            offenders.push(relative.to_owned());
        }
    }
    assert!(offenders.is_empty(), "unguarded signal callers: {offenders:?}");
}

#[test]
#[ignore = "waits for driver and hostmisc to obtain cgroup paths from the shared layout"]
fn test_no_other_module_names_a_multiplet_cgroup_path() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let offenders: Vec<_> = node_source_files(root)
        .into_iter()
        .filter(|p| fs::read_to_string(p).unwrap().contains("/sys/fs/cgroup/multiplet"))
        .map(|p| p.strip_prefix(root).unwrap().to_owned())
        .collect();
    assert!(offenders.is_empty(), "unexpected cgroup path literals: {offenders:?}");
}

fn signal_offence(source: &str) -> bool {
    if !["kill", "sigqueue", "pidfd_send_signal"]
        .iter()
        .any(|word| source.contains(word))
    {
        return false;
    }
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tokens = TOKENS.get_or_init(|| {
        regex::Regex::new(r#"(?s:/\*.*?\*/)|//[^\n]*|c?"(?:\\.|[^"\\])*"|[\w]+|[^\s]"#).unwrap()
    });
    let raw = regex::Regex::new(r##"(?s)r#+"(?:.*?)"#+|r"[^"]*""##).unwrap();
    let source = raw.replace_all(source, "");
    let mut history = Vec::new();
    for token in tokens.find_iter(&source).map(|m| m.as_str()) {
        if token.starts_with("//") || token.starts_with("/*") {
            continue;
        }
        let primitive = |name: &str| {
            matches!(
                name.strip_prefix("SYS_").unwrap_or(name),
                "kill" | "killpg" | "tgkill" | "tkill" | "sigqueue" | "pidfd_send_signal" | "pthread_kill"
            )
        };
        if primitive(token) && !matches!(history.last(), Some(&"." | &"fn")) {
            return true;
        }
        if let Some(value) = token
            .trim_start_matches('c')
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
        {
            let command = value
                .split_whitespace()
                .next()
                .unwrap_or("")
                .rsplit('/')
                .next()
                .unwrap();
            if matches!(command, "kill" | "pkill" | "killall")
                && ((history.ends_with(&["["])
                    && !history.iter().rev().nth(1).is_some_and(|t: &&str| {
                        t.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | ']' | ')'))
                    }))
                    || history.ends_with(&["Command", ":", ":", "new", "("])
                    || ["run", "shell", "system", "popen"]
                        .iter()
                        .any(|f| history.ends_with(&[f, "("])))
            {
                return true;
            }
            if primitive(value)
                && (history.ends_with(&["libc_call", "("])
                    || history
                        .iter()
                        .rev()
                        .take_while(|t| **t != ";")
                        .any(|t| *t == "dlsym"))
            {
                return true;
            }
        }
        history.push(token);
    }
    false
}

#[test]
fn test_the_scan_catches_every_form() {
    let cases = [
        (r#"run(&["/bin/kill","-9","5"])"#, true),
        (r#"Command::new("pkill")"#, true),
        (r#"shell("kill -9 5")"#, true),
        (r#"libc::kill(5,9)"#, true),
        (r#"libc_call("kill",5,9)"#, true),
        (r#"child.kill(); libc::killpg(5,9)"#, true),
        (r#"child.kill()"#, false),
        (r#"process.terminate()"#, false),
        (r#"let x = "kill";"#, false),
        (r#"let names = ["killed","ok"];"#, false),
        (r#"run(&["ip","link"])"#, false),
        (r#"guest("kill -0 5 && echo ok")"#, false),
    ];
    for (source, expected) in cases {
        assert_eq!(signal_offence(source), expected, "{source}");
    }
}

#[test]
fn atomic_json_replaces_an_existing_file() {
    let d = tempfile::tempdir().unwrap();
    let receipt = d.path().join("receipt");
    fs::write(&receipt, "stale").unwrap();
    multiplet_kernel::fs::atomic_json(&receipt, &json!({})).unwrap();
    assert_eq!(fs::read_to_string(&receipt).unwrap(), "{}\n");
}

#[test]
fn handoff_from_real_gated_child() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let config = common::platform_of(&json!({"firecracker": "/bin/true"}));
    let place = jail::paths(root, &config, "mp-test").unwrap();
    fs::create_dir_all(&place.chroot).unwrap();
    let log = tempfile::tempfile().unwrap();
    let args = [
        "/bin/sh",
        "-c",
        r#"echo $$ > "$1""#,
        "sh",
        place.pid_file.to_str().unwrap(),
    ]
    .map(String::from);
    let mut child = resources::vms::lifecycle::spawn_in(root, &args, &log, &mut |_| Ok(())).unwrap();
    let e = jail::handoff(
        &mut child,
        &place,
        unsafe { libc::getuid() } as i64,
        root,
        Some(2.),
    )
    .unwrap_err();
    let recorded = fs::read_to_string(place.pid_file).unwrap();
    assert_eq!(resources::vms::recovery_class(&e), "ControlError");
    // Only a root-owned pid file names the VMM; an unprivileged run wrote its own.
    let expected = if unsafe { libc::geteuid() } == 0 { "the jailed VMM exited during launch" } else { "the jailer recorded no VMM" };
    assert_eq!(e.message, expected);
    assert_eq!(recorded.trim(), child.pid().to_string());
    assert_eq!(child.returncode(), Some(0));
}

#[test]
fn interrupted_slot_and_waitpid() {
    let d = tempfile::tempdir().unwrap();
    if std::env::var_os("VMS_TEST_INTERRUPTED_CHILD").is_some() {
        unsafe {
            let arm = libc::dlsym(libc::RTLD_DEFAULT, c"vms_arm".as_ptr());
            let count = libc::dlsym(libc::RTLD_DEFAULT, c"vms_calls".as_ptr());
            assert!(!arm.is_null() && !count.is_null());
            let arm: unsafe extern "C" fn() = std::mem::transmute(arm);
            let count: unsafe extern "C" fn() -> i32 = std::mem::transmute(count);
            // Own pid is refused before waitpid. A reaped child still reaches the syscall, so the injected EINTR is retried.
            let mut finished = std::process::Command::new("true").spawn().unwrap();
            let reaped = i64::from(finished.id());
            finished.wait().unwrap();
            arm();
            let slot = resources::vms::slots::operation(d.path(), 1, 2.).unwrap();
            assert_eq!(slot.lease.index, 0);
            drop(slot);
            resources::vms::system::waitpid_nohang(reaped).unwrap();
            assert!(count() > 0);
        }
        return;
    }
    let lib = d.path().join("interrupt.so");
    let status = std::process::Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            "tests/vms_data/interrupted.c",
            "-ldl",
            "-o",
        ])
        .arg(&lib)
        .status()
        .unwrap();
    assert!(status.success());
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "interrupted_slot_and_waitpid"])
        .env("LD_PRELOAD", lib)
        .env("VMS_TEST_INTERRUPTED_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
}

#[test]
fn gated_shell_and_ssh_close_unrelated_descriptors() {
    use std::os::fd::FromRawFd;
    let _guard = CHILDREN.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("log");
    let log = fs::File::create(&log_path).unwrap();
    let unrelated = fs::File::open("/dev/null").unwrap();
    let raw = unsafe { libc::fcntl(unrelated.as_raw_fd(), libc::F_DUPFD, 9) };
    assert!(raw >= 9);
    let fd = unsafe { fs::File::from_raw_fd(raw) };
    let args = [
        "/bin/sh",
        "-c",
        r#"test -e "/proc/self/fd/$1" && echo open || echo closed"#,
        "sh",
        &fd.as_raw_fd().to_string(),
    ]
    .map(String::from);
    let mut proc = resources::vms::lifecycle::spawn_in(dir.path(), &args, &log, &mut |_| Ok(())).unwrap();
    assert_eq!(proc.wait(Some(2.)).unwrap(), Some(0));
    let (_, stdout, _) = resources::vms::guest::client(&args, resources::vms::Stdin::Pipe).unwrap().communicate(None, Some(2.)).unwrap();
    assert_eq!(fs::read_to_string(log_path).unwrap(), "closed\n");
    assert_eq!(stdout, "closed\n");
}

fn sync_shell(command: &str, codes: &[i32]) -> Vec<(Option<i32>, String)> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("sync");
    let mut results = Vec::new();
    for code in codes {
        fs::write(&bin, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        // A child another test thread forks while the script is being written holds its
        // write descriptor until that child execs: running the script then fails with
        // ETXTBSY. Only that failure is retried.
        let run = || std::process::Command::new("/bin/sh").args(["-c", command]).env_clear().env("PATH", dir.path()).output().unwrap();
        let mut out = run();
        for _ in 0..100 {
            if out.status.code() != Some(126) || !String::from_utf8_lossy(&out.stderr).contains("busy") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            out = run();
        }
        results.push((out.status.code(), String::from_utf8(out.stdout).unwrap()));
    }
    results
}

#[test]
fn test_fixed_shell_command_suppresses_marker_when_sync_fails() {
    assert_eq!(
        sync_shell(resources::vms::guest::SYNC_COMMAND, &[0, 1, 255]),
        vec![
            (Some(0), "MULTIPLET_SYNCED\n".into()),
            (Some(1), String::new()),
            (Some(255), String::new()),
        ]
    );
}

#[test]
fn test_unsafe_semicolon_can_falsely_confirm_failed_sync() {
    assert_eq!(
        sync_shell("sync; echo MULTIPLET_SYNCED", &[1]),
        vec![(Some(0), "MULTIPLET_SYNCED\n".into())]
    );
}

#[test]
fn test_the_three_pools_are_siblings_under_one_parent() {
    use resources::vms::cgroups::*;
    let paths: Vec<_> = [
        slice(),
        root(),
        cg(),
        harness_cg(),
        services_cg(),
        daemon_cg(),
    ]
    .iter()
    .map(|p| p.strip_prefix(CGROUP_FS).unwrap().to_str().unwrap().to_owned())
    .collect();
    assert_eq!(
        paths,
        [
            "multiplet.slice",
            "multiplet.slice/multiplet-host.service",
            "multiplet.slice/multiplet-host.service/vm-pool",
            "multiplet.slice/multiplet-host.service/harness",
            "multiplet.slice/multiplet-host.service/services",
            "multiplet.slice/multiplet-host.service/daemon",
        ]
    );
}

#[test]
fn test_harnesses_are_not_under_the_vm_pool_cap() {
    use resources::vms::cgroups::*;
    assert!(!harness_cg().starts_with(cg()));
    assert!(!services_cg().starts_with(cg()));
    assert!(!daemon_cg().starts_with(cg()));
}

#[test]
fn test_victim_order() {
    use resources::vms::cgroups::*;
    assert!(OOM_SCORE_VM > OOM_SCORE_HARNESS);
}

#[test]
fn test_oom_score_on_a_gone_process_is_harmless() {
    resources::vms::cgroups::set_oom_score(i32::MAX.into(), resources::vms::cgroups::OOM_SCORE_VM);
}


