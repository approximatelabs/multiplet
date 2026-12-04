//! Release-tree activation, garbage collection, and live/drained switch tests.
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
    path::Path,
    process::{Command, Output},
};

fn receipt(run: Output) -> Value {
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    serde_json::from_slice(&run.stdout)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&run.stdout)))
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_release-tree"))
        .arg(args[0])
        .arg(root)
        .args(&args[1..])
        .output()
        .unwrap()
}

fn put(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn make(root: &Path, name: &str, age: u64) -> std::path::PathBuf {
    let target = root.join("releases").join(name);
    put(
        &target.join("build.json"),
        json!({"multiplet_commit": name}).to_string().as_bytes(),
    );
    put(&target.join("harness/agents"), name.as_bytes());
    put(
        &target.join("harness/agents.build.json"),
        format!("record of {name}").as_bytes(),
    );
    put(
        &target.join(".release.json"),
        json!({"name": name, "sealed_at": age}).to_string().as_bytes(),
    );
    target
}

#[test]
fn versioned_releases_activate_switch_and_roll_back_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert_eq!(
        receipt(run(root, &["status"])),
        json!({"layout": "none", "current": null, "commit": null, "releases": []})
    );
    let installed = root.join("harness path");
    let binary = installed.to_str().unwrap();
    put(&installed, b"old");
    put(&root.join("harness path.build.json"), b"old record");

    let first = make(root, "abc12345", 1);
    let second = make(root, "def45678", 2);
    assert_eq!(
        receipt(run(root, &["status"])),
        json!({"layout": "none", "current": null, "commit": null, "releases": ["abc12345", "def45678"]})
    );

    let old_inode = fs::File::open(&installed).unwrap();
    assert_eq!(
        receipt(run(root, &["activate", "abc12345", "--binary", binary])),
        json!({"current": "abc12345", "previous": null, "binary_changed": true})
    );
    assert_ne!(
        installed.metadata().unwrap().ino(),
        old_inode.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(&installed).unwrap(), b"abc12345");
    assert_eq!(installed.metadata().unwrap().mode() & 0o777, 0o755);
    assert_eq!(root.join("app").canonicalize().unwrap(), first.canonicalize().unwrap());

    assert_eq!(
        receipt(run(root, &["activate", "def45678", "--binary", binary])),
        json!({"current": "def45678", "previous": "abc12345", "binary_changed": true})
    );
    assert_eq!(root.join("app").canonicalize().unwrap(), second.canonicalize().unwrap());
    assert_eq!(fs::read(&installed).unwrap(), b"def45678");

    // Rollback restores binary + build.json sidecar.
    assert_eq!(
        receipt(run(root, &["activate", "abc12345", "--binary", binary]))["previous"],
        "def45678"
    );
    assert_eq!(fs::read(&installed).unwrap(), b"abc12345");
    assert_eq!(
        fs::read(root.join("harness path.build.json")).unwrap(),
        b"record of abc12345"
    );

    fs::create_dir(root.join("releases/unfinished")).unwrap();
    assert!(!run(root, &["activate", "unfinished"]).status.success());
    assert!(!run(root, &["activate", "../app"]).status.success());
}

#[test]
fn gc_honors_processes_configuration_pins_newest_and_active_staging() {
    use std::{
        fs::{File, FileTimes},
        io::{BufRead, BufReader, Write},
        process::Stdio,
        time::SystemTime,
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("node root");
    let releases = root.join("releases");
    let control = root.join("control");
    for (i, name) in [
        "cwd",
        "env",
        "args",
        "mapped",
        "configured",
        "pinned",
        "recorded",
        "stopped",
        "abandoned",
        "protected",
        "newest",
        "current",
    ]
    .iter()
    .enumerate()
    {
        make(&root, name, i as u64);
    }
    let held = releases.join(".busy.partial");
    for name in [
        ".busy.partial",
        ".operator.partial",
        ".operator.transfer.partial",
        ".abandoned.partial",
    ] {
        let partial = releases.join(name);
        put(&partial.join("open"), b"data");
        File::open(&partial)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
    }
    let _fd = File::open(held.join("open")).unwrap();
    let _regular = File::open(releases.join("mapped/harness/agents")).unwrap();
    receipt(run(&root, &["activate", "cwd"]));
    put(&root.join("app/view"), b"resolved at start\n");
    let mut child = Command::new("sh")
        .args(["-c", "echo ready; read -r go; cat view", "pinned job"])
        .arg(releases.join("args/app"))
        .env("SEARCH", format!("/lib:{}/env/src", releases.display()))
        .current_dir(root.join("app"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");
    let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let ticks = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let runtime = control.join("projects/running/runtime");
    put(
        &control.join("fleet-control/running/fleet.json"),
        json!({"generation":1, "harness":{"process":{"pid":child.id(), "start_ticks":ticks}}})
            .to_string()
            .as_bytes(),
    );
    put(
        &runtime.join("affordance.json"),
        json!({"outbox": [releases.join("configured/outbox")]})
            .to_string()
            .as_bytes(),
    );
    // Both stopped fleets retain their respective releases.
    fs::create_dir_all(control.join("projects/stopped-pinned/runtime")).unwrap();
    put(
        &control.join("fleet-control/stopped-pinned/fleet.json"),
        br#"{"harness":{"pins":{"identity":"x","release":"pinned"}},"generation":1}"#,
    );
    fs::create_dir_all(control.join("projects/paused/runtime")).unwrap();
    put(
        &control.join("fleet-control/paused/fleet.json"),
        br#"{"harness":{"pins":{"identity":"y","release":"recorded","at":1.0}},"generation":1}"#,
    );
    let stale = control.join("projects/stopped/runtime");
    put(
        &control.join("fleet-control/stopped/fleet.json"),
        json!({"generation":1, "harness":{"process":{"pid":child.id(), "start_ticks":"wrong"}}})
            .to_string()
            .as_bytes(),
    );
    put(
        &stale.join("affordance.json"),
        json!({"outbox": releases.join("stopped/app")})
            .to_string()
            .as_bytes(),
    );
    receipt(run(&root, &["activate", "current"]));
    let gc = [
        "gc",
        "--keep",
        "2",
        "--control",
        control.to_str().unwrap(),
        "--protect",
        "operator",
    ];
    symlink(&held, releases.join(".alias.partial")).unwrap();
    let dry = receipt(run(&root, &[&gc[..], &["--dry-run"]].concat()));
    assert!(releases.join("abandoned").exists());
    assert_eq!(
        dry["removed"],
        json!(["abandoned", "protected", "stopped", ".abandoned.partial"])
    );
    assert_eq!(
        dry["kept"]["configured"],
        "named by a running harness's configuration"
    );
    assert_eq!(dry["kept"]["pinned"], "the runtime of 1 fleet(s): stopped-pinned");
    assert_eq!(dry["kept"]["recorded"], "the runtime of 1 fleet(s): paused");
    assert_eq!(dry["kept"]["newest"], "among the 2 newest");
    for name in ["cwd", "env", "args", "mapped"] {
        assert!(dry["kept"][name]
            .as_str()
            .unwrap()
            .starts_with("in use by pid"));
    }
    assert_eq!(receipt(run(&root, &gc)), dry);
    writeln!(child.stdin.take().unwrap(), "go").unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "resolved at start\n");
    assert!(child.wait().unwrap().success());
    let after = receipt(run(&root, &gc));
    assert!(after["removed"].as_array().unwrap().contains(&json!("cwd")));
    assert!(after["removed"]
        .as_array()
        .unwrap()
        .contains(&json!("configured")));
}

#[path = "support/deep_release.rs"]
mod deep_release;

#[path = "support/upgrade.rs"]
mod upgrade;
