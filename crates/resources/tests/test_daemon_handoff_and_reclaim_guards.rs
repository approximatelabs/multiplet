//! Guards for daemon handoff, FIFO safety, reclaim drain signals, authority refusal causes, and large-RAM precision.

#[path = "support/host.rs"]
mod host;

use resources::{enforce, manager::Manager, Kind};
use serde_json::{json, Value};
use std::fs;

fn contract() -> Value {
    json!({"version": 1, "workerCpus": [0], "harnessCpus": [1], "controlCpus": [2]})
}

#[test]
fn overlapping_same_root_daemons_hand_off_cleanly() {
    use resources::admission::{spawn_detached, take_child};
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let fifo = root.path().join("retiring");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let spawn = |args: &[&str]| {
        spawn_detached(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            root.path(),
            fs::File::create(root.path().join("log")).unwrap(),
        )
        .unwrap() as i32
    };
    let old = spawn(&[
        "/bin/sh",
        "-c",
        r#"exec 9>>"$2/daemon.lock"; flock -x 9 && read line < "$1""#,
        "sh",
        fifo.to_str().unwrap(),
        root.path().to_str().unwrap(),
    ]);
    let mut release = fs::File::options().write(true).open(&fifo).unwrap();
    fs::write(root.path().join("process.json"), "null").unwrap();
    // The daemon starts on the node's config store, which the registry names.
    let control = root.path().join("control");
    multiplet_config::store::Store::of_node(&control).import(&json!({}), "test", false).unwrap();
    fs::write(root.path().join("registry.json"), json!({"control_root": control}).to_string()).unwrap();
    resources::admission::spawn(root.path()).unwrap();
    assert!(!root.path().join("state.json").exists());
    release.write_all(b"go\n").unwrap();
    drop(release);
    assert!(take_child(root.path()).unwrap().wait().unwrap().success());
    assert_eq!(multiplet_kernel::fs::read::<serde_json::Value>(&root.path().join("state.json")).unwrap().unwrap()["idle"], true);
    let mut info = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::waitid(libc::P_PID, old as _, &mut info, libc::WEXITED | libc::WNOWAIT) }, 0);
    spawn(&["/bin/true"]);
    let waited = unsafe { libc::waitpid(old, std::ptr::null_mut(), libc::WNOHANG) };
    assert!(waited == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD));
    take_child(root.path()).unwrap().wait().unwrap();
}

#[test]
fn harness_directory_open_rejects_file_and_fifo_without_blocking() {
    // A file or a FIFO stands where the pool is: refused at once, never opened (a FIFO
    // opened as a directory would block without a writer).
    for fifo in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pool");
        if fifo {
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        } else {
            fs::File::create(&path).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(enforce::harness_place(&path, "f").map(|_| ()));
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("opening a FIFO as a directory must finish without a writer")
            .unwrap_err();
        assert_eq!(err.errno, Some(libc::EEXIST)); // refused, never opened
    }
}

#[test]
fn reclaim_drain_handles_timeout_and_preserves_alarm() {
    use resources::reclaim_worker::drain;
    use std::os::unix::{ffi::OsStrExt, process::CommandExt};
    const CHILD: &str = "RESOURCES_DRAIN_SIGNAL_TEST";
    let mut mask = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGALRM);
    }
    if std::env::var_os(CHILD).is_none() {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "reclaim_drain_handles_timeout_and_preserves_alarm"]).env(CHILD, "1");
        unsafe {
            cmd.pre_exec(move || {
                libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
                Ok(())
            });
        }
        assert!(cmd.status().unwrap().success());
        return;
    }
    unsafe {
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
        libc::alarm(60);
    }
    drain(&[] as &[&str], 1).unwrap();
    assert!(unsafe { libc::alarm(0) } > 0, "pre-existing alarm must be preserved");

    let tmp = tempfile::tempdir().unwrap();
    let fifo = tmp.path().join("memory.reclaim");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    fs::write(tmp.path().join("memory.current"), "4").unwrap();
    let group = tmp.path().to_str().unwrap();
    let timeout = drain(&[group, "2"], 1).unwrap();
    assert_eq!(timeout[group], (2, 0, None));
}

#[test]
fn authority_refusal_propagates_cause() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let work = root.join("projects/f");
    let home = root.join("fleet-control/f");
    fs::create_dir_all(work.join("runtime")).unwrap();
    fs::create_dir_all(&home).unwrap();
    let token = json!({"version": 1, "epoch": 7, "uid": "f", "workspace": work, "generation": 1, "layout_digest": null});
    let mut snapshot = token.clone();
    snapshot.as_object_mut().unwrap().extend(
        json!({"mode": "managed", "sequence": 1, "requested": "running", "effective": "running", "constraints": [], "vms": ["v"], "bindings": {}, "budget": {"deadline": 1}})
            .as_object()
            .unwrap()
            .clone(),
    );
    fs::write(home.join("execution-authority.json"), snapshot.to_string()).unwrap();

    let applied = json!({"model": {"kind": "sglang", "url": "http://127.0.0.1:1", "ranks": 1}, "instances": [{}], "model_threads": 1});
    let err1 = resources::admission::prepare(
        "f", &work, &json!({"hostRoot": root}), &applied, None, Some(&token),
    ).unwrap_err();
    let err2 = resources::runtime::vm_effect(&work, Some(&serde_json::from_value(token.clone()).unwrap()), "v").err().unwrap();
    for err in [err1, err2] {
        assert!(err.is(Kind::GateRefused));
        assert_eq!(err.cause.as_deref(), Some("authorization_exhausted"));
    }
}

#[test]
fn exact_large_memory_capacity_and_shortfall_avoid_float_rounding() {
    let big = 1i64 << 53;
    let mut node_map = serde_json::Map::new();
    node_map.insert("0".to_string(), json!([0, 1]));
    let pools = json!({"nodes": node_map, "workers": [0, 1], "inference": []});
    let nodes = vec![json!({"id": 0, "cpus": [0, 1], "available_mib": 2 * big})];
    let err = resources::placement::plan(
        &json!({"agents": [], "vms": [{"id": "v", "vcpu": 1, "memoryMiB": big + 1}]}),
        &json!({"capacity": {"cpu": 1, "memoryMiB": big, "vms": 1}, "hostReserveMiB": 0, "vmOverheadMiB": 0}),
        &nodes,
        &pools,
        &[],
        None,
        None,
        0.into(),
    )
    .unwrap_err();
    assert!(err.is(Kind::Capacity));

    let tmp = tempfile::tempdir().unwrap();
    let m = Manager::new(
        json!({"hostRoot": tmp.path(), "resourceContract": contract(), "capacity": {"memoryMiB": 65536}}),
        host::node(tmp.path()),
    )
    .unwrap();
    let err = m
        .compile(
            "f",
            &mut json!({"vms": [], "resources": {"memoryMiB": big + 1 + 65536 - 64}}),
            &Default::default(),
            &[json!({"id": 0, "cpus": [0, 1, 2]})],
        )
        .unwrap_err();
    assert!(err.is(Kind::AwaitingReclaim), "{err:?}");
    assert_eq!(err.mib, Some((big + 1) as f64));
}
