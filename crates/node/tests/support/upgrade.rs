use super::{put, receipt};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::{
        fs::{symlink, PermissionsExt},
        net::UnixListener,
    },
    path::Path,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const ALL_BINS: &[&str] = &[
    "multiplet-node",
    "multiplet-host",
    "release-tree",
    "vm_exec",
    "image_validation_worker",
    "indexes",
    "launcher",
    "archive_job",
    "connection_log",
    "multiplet-nfs-sealed",
    "outbox_post",
    "resource-io",
    "multiplet-egress",
    "memreclaim",
    "multiplet",
];

fn populate_release(root: &Path, name: &str, contract: u64, policy_hash: &str) {
    let tree = root.join("releases").join(name);
    put(&tree.join(".release.json"), b"{}");
    put(
        &tree.join("ops/layout.json"),
        br#"{"features":["fleet-control","disk-quota-split","effects-per-fleet"]}"#,
    );
    put(
        &tree.join("ops/needrestart.conf"),
        include_bytes!("../../../../node/ops/needrestart.conf"),
    );
    put(
        &tree.join("runtime/affordance.lock.json"),
        json!({"runtime_break": contract}).to_string().as_bytes(),
    );
    put(&tree.join("harness/agents"), name.as_bytes());
    put(&tree.join("ops/unit-policy.sha256"), policy_hash.as_bytes());
    fs::create_dir_all(tree.join("bin")).unwrap();
    let rel_paths: Vec<String> = ALL_BINS.iter().map(|b| format!("bin/{b}")).collect();
    for file in &rel_paths {
        fs::copy("/bin/true", tree.join(file)).unwrap();
    }
    let sums = Command::new("sha256sum")
        .args(&rel_paths)
        .current_dir(&tree)
        .output()
        .unwrap();
    assert!(sums.status.success());
    put(&tree.join("bin/native.sha256"), &sums.stdout);
}

#[test]
fn live_switch_unit_gating_and_rust_rollback_without_interpreters() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    populate_release(root, "next", 0, "policy-v1\n");
    populate_release(root, "next2", 0, "policy-v1\n");
    populate_release(root, "policy-change", 0, "policy-v2\n");
    populate_release(root, "incompatible", 1, "policy-v1\n");
    populate_release(root, "unknown-layout", 0, "policy-v1\n");
    put(&root.join("releases/unknown-layout/ops/layout.json"), br#"{"features":["fleet-control"]}"#);

    symlink("releases/next", root.join("app")).unwrap();
    let control = root.join("state");
    let host = root.join("host");
    fs::create_dir_all(&host).unwrap();
    // Bind real host Unix socket and console /healthz endpoint for H3 readiness checks.
    let _host_socket = UnixListener::bind(host.join("control.sock")).unwrap();
    let health_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let console_port = health_listener.local_addr().unwrap().port();
    health_listener.set_nonblocking(true).unwrap();
    let health_stop = Arc::new(AtomicBool::new(false));
    let stop_flag = health_stop.clone();
    let health_thread = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            if let Ok((mut s, _)) = health_listener.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let runtime = control.join("projects/pinned/runtime");
    fs::create_dir_all(&runtime).unwrap();
    let database = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    database
        .execute_batch(
            r#"PRAGMA user_version=14; CREATE TABLE intent_heads (scope,state);
            INSERT INTO intent_heads VALUES ('node','{"hold":true}');"#,
        )
        .unwrap();
    let running = kernel::process::Identity::of(std::process::id().into()).unwrap();
    let work = runtime.parent().unwrap();
    resources::harness_record::update(work, |held| held.process = Some(running.clone())).unwrap();
    let binary = root.join("harness");
    put(&binary, b"next");
    put(
        &root.join("platform.json"),
        json!({
            "service": {"runtime": "rust", "user": "multiplet", "port": console_port},
            "controlRoot": control,
            "hostRoot": host,
            "harnessBinary": binary,
            "release": {"restartSettleSecs": 0, "hostSocketWaitSecs": 2}
        })
        .to_string()
        .as_bytes(),
    );

    let tools = root.join("tools");
    let script = |name: &str, body: &str| {
        let path = tools.join(name);
        put(&path, format!("#!/bin/sh\nset -eu\n{body}\n").as_bytes());
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    script(
        "sudo",
        r#"test "$1" = -n && test "$2" = -u && test "$4" = --
shift 4
exec "$@""#,
    );
    script(
        "systemctl",
        r#"
if test "$1" = show; then
    if test "$2" = --property=KillMode; then echo process; exit 0; fi
    case "$4" in
      multiplet-console) exe=multiplet-node;;
      multiplet-host) exe=multiplet-host;;
      multiplet-requests) exe=multiplet-request-index;;
      multiplet-memreclaim) exe=memreclaim;;
      *) exit 91;;
    esac
    printf '{ path=%s/app/bin/%s ; argv[]=... }\n' "$NODE" "$exe"
else
    printf '%s\n' "$*" >> "$NODE/service-log"
fi"#,
    );
    for tool in ["python", "python3", "uv", "uvx"] {
        script(tool, r#"touch "$NODE/interpreter-ran"; exit 92"#);
    }

    let switch = |release: &str| {
        Command::new(env!("CARGO_BIN_EXE_release-tree"))
            .arg("switch-upgrade")
            .arg(root)
            .args([release, "--live"])
            .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
            .env("NODE", root)
            .output()
            .unwrap()
    };

    // Same policy + same contract -> live switch succeeds!
    assert_eq!(receipt(switch("next2"))["summary"]["active"], "next2");
    // Activation is durable before verification. A replay must keep the original source.
    let journal = root.join("releases/.switch.json");
    put(&journal, br#"{"from":"next","to":"next2","now":"activate and start services"}"#);
    assert_eq!(switch("next").status.code(), Some(3));
    assert!(journal.is_file());
    let resumed = receipt(switch("next2"));
    assert_eq!(resumed["summary"]["from"], "next");
    assert_eq!(resumed["summary"]["active"], "next2");
    assert!(!journal.exists());
    assert_eq!(fs::read(&binary).unwrap(), b"next2");
    let log = fs::read_to_string(root.join("service-log")).unwrap();
    // Services stopped in reverse dependency order and restarted in dependency order!
    assert!(log.contains("stop multiplet-console multiplet-memreclaim multiplet-host\n"));
    assert!(log.contains("restart multiplet-host multiplet-memreclaim multiplet-console\n"));

    // Any storage layout difference is refused.
    let unknown_layout = switch("unknown-layout");
    assert!(!unknown_layout.status.success());
    assert!(String::from_utf8_lossy(&unknown_layout.stderr).contains("release requires a storage layout migration"));

    // Policy hash change under --live MUST be refused!
    let refused_policy = switch("policy-change");
    assert!(!refused_policy.status.success());
    assert!(String::from_utf8_lossy(&refused_policy.stderr).contains("--live refused"));

    // Contract break under --live MUST be refused!
    let refused_contract = switch("incompatible");
    assert!(!refused_contract.status.success());
    assert!(String::from_utf8_lossy(&refused_contract.stderr).contains("--live refused"));

    // Simulate a failed switch (restart fails on the new release) and verify automatic recovery
    // restores `app`, `harnessBinary`, and restarts services on the previous release.
    let _ = fs::remove_file(root.join("app"));
    symlink("releases/next", root.join("app")).unwrap();
    put(&binary, b"next");
    script(
        "systemctl",
        r#"
if test "$1" = show; then
    if test "$2" = --property=KillMode; then echo process; exit 0; fi
    case "$4" in
      multiplet-console) exe=multiplet-node;;
      multiplet-host) exe=multiplet-host;;
      multiplet-requests) exe=multiplet-request-index;;
      multiplet-memreclaim) exe=memreclaim;;
      *) exit 91;;
    esac
    printf '{ path=%s/app/bin/%s ; argv[]=... }\n' "$NODE" "$exe"
elif test "$1" = restart; then
    if test ! -f "$NODE/failed-once"; then
        touch "$NODE/failed-once"
        printf 'fail-%s\n' "$*" >> "$NODE/recovery-log"
        exit 1
    fi
    printf 'ok-%s\n' "$*" >> "$NODE/recovery-log"
else
    printf '%s\n' "$*" >> "$NODE/recovery-log"
fi"#,
    );
    let failed = switch("next2");
    assert!(!failed.status.success());
    assert_eq!(
        fs::read_link(root.join("app")).unwrap(),
        Path::new("releases/next")
    );
    assert_eq!(fs::read(&binary).unwrap(), b"next");
    let rec_log = fs::read_to_string(root.join("recovery-log")).unwrap();
    assert!(rec_log.contains("ok-restart multiplet-host multiplet-memreclaim multiplet-console\n"));

    // M5: a signal (SIGTERM) arriving during/after a successful switch must NOT report failure.
    script(
        "systemctl",
        r#"
if test "$1" = show; then
    if test "$2" = --property=KillMode; then echo process; exit 0; fi
    case "$4" in
      multiplet-console) exe=multiplet-node;;
      multiplet-host) exe=multiplet-host;;
      multiplet-requests) exe=multiplet-request-index;;
      multiplet-memreclaim) exe=memreclaim;;
      *) exit 91;;
    esac
    printf '{ path=%s/app/bin/%s ; argv[]=... }\n' "$NODE" "$exe"
elif test "$1" = is-active; then
    # Send SIGTERM to the parent release-tree process right as the switch finishes.
    kill -TERM "$PPID" 2>/dev/null || true
    printf '%s\n' "$*" >> "$NODE/signal-log"
else
    printf '%s\n' "$*" >> "$NODE/signal-log"
fi"#,
    );
    let signaled = switch("next2");
    assert!(
        signaled.status.success(),
        "signal during/after successful switch must not fail: {}",
        String::from_utf8_lossy(&signaled.stderr)
    );
    assert_eq!(receipt(signaled)["summary"]["active"], "next2");

    assert_eq!(resources::harness_record::read(work).unwrap().process, Some(running.clone()));
    assert!(!root.join("interpreter-ran").exists());
    health_stop.store(true, Ordering::Relaxed);
    health_thread.join().unwrap();
}
