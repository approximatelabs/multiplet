//! The packaged entry point: the /usr/local/bin/multiplet wrapper install.sh writes, rendered
//! from the installer itself, routes `config` and `node` to the node release's multiplet-node
//! on this node's state, and answers the --help probes the stories use.
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

#[test]
fn node_init_starts_a_native_host_held() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let platform = dir.path().join("platform.json");
    std::fs::write(&platform, json!({
        "hostRoot": dir.path(),
        "controlRoot": state,
        "capacity": {"cpu": 8, "memoryMiB": 4096, "vms": 4}
    }).to_string()).unwrap();

    let socket = UnixListener::bind(dir.path().join("control.sock")).unwrap();
    let host = std::thread::spawn(move || {
        let (mut stream, _) = socket.accept().unwrap();
        let mut length = [0; 4];
        stream.read_exact(&mut length).unwrap();
        let mut request = vec![0; u32::from_be_bytes(length) as usize];
        stream.read_exact(&mut request).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&request).unwrap()["operation"], "capabilities");
        let response = br#"{"capabilities":[]}"#;
        stream.write_all(&(response.len() as u32).to_be_bytes()).unwrap();
        stream.write_all(response).unwrap();
    });
    let out = Command::new(env!("CARGO_BIN_EXE_multiplet-node"))
        .arg("--state").arg(&state).args(["init", "--platform"]).arg(&platform)
        .output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    host.join().unwrap();
    let response: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(response["queue_hold"], true);
    let out = Command::new(env!("CARGO_BIN_EXE_multiplet-node"))
        .arg("--state").arg(state).args(["hold", "status"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["held"], true);
}

/// The wrapper's text as install.sh writes it, for this ROOT and CONTROL_ROOT.
fn wrapper(root: &Path, control: &Path) -> String {
    let install = include_str!("../../../install.sh");
    let start = install.find("sudo tee /usr/local/bin/multiplet >/dev/null <<EOF\n").expect("the wrapper heredoc");
    let body = &install[start..];
    let body = &body[body.find('\n').unwrap() + 1..];
    let body = &body[..body.find("\nEOF\n").unwrap() + 1];
    let sh_quote = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
    body.replace("$Q_CONTROL_ROOT", &sh_quote(control))
        .replace("$Q_NODE_BIN", &sh_quote(&root.join("app/bin/multiplet-node")))
        .replace("$Q_CLI_BIN", &sh_quote(&root.join("app/bin/multiplet")))
        .replace("$CONTROL_ROOT", &control.display().to_string())
        .replace("$ROOT", &root.display().to_string())
        .replace("\\$", "$")
}

#[test]
fn the_installed_multiplet_routes_config_and_node_to_the_node_release() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let control = root.join("control");
    std::fs::create_dir_all(root.join("app/bin")).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_multiplet-node"), root.join("app/bin/multiplet-node")).unwrap();
    std::fs::write(root.join("app/bin/multiplet"), "#!/bin/sh\necho multiplet-cli \"$@\"\n").unwrap();
    std::fs::set_permissions(root.join("app/bin/multiplet"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mp = dir.path().join("multiplet");
    std::fs::write(&mp, wrapper(&root, &control)).unwrap();
    std::fs::set_permissions(&mp, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A node, its platform values imported (as init and service start do).
    let platform = dir.path().join("platform.json");
    std::fs::write(&platform, json!({"controlRoot": control, "hostReserveMiB": 12288}).to_string()).unwrap();
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store.set("backend", &serde_json::json!({"kind" : "simulation", "platform" : platform.as_path()})).unwrap();
    node::env::import_node(&control, false).unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(&mp).args(args).env_remove("FLEET_STATE").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "multiplet {args:?} exited {:?}: {text}", out.status.code());
        text
    };
    // The stories' probes.
    for probe in [&["node", "--help"][..], &["config", "list", "--help"], &["config", "set", "--help"]] {
        assert!(run(probe).contains("--dry-run"), "{probe:?}");
    }
    let list: serde_json::Value = serde_json::from_str(&run(&["config", "list", "resources.host_reserve_mib"])).unwrap();
    assert_eq!((&list["keys"][0]["value"], &list["keys"][0]["default"]), (&12288.into(), &16384.into()), "{list}");
    let dry = run(&["config", "set", "reclaim.hysteresis_mib", "2048", "--dry-run"]);
    assert!(dry.starts_with("dry run; nothing changed"), "{dry}");
    assert!(run(&["config", "set", "reclaim.hysteresis_mib", "2048"]).contains("-> 2048"));
    let got: serde_json::Value = serde_json::from_str(&run(&["config", "--state", control.to_str().unwrap(), "get", "reclaim.hysteresis_mib"])).unwrap();
    assert_eq!(got["value"], 2048);
    // Everything else is the release's CLI.
    assert_eq!(run(&["limits"]).trim(), "multiplet-cli limits");

    std::fs::write(control.join("link.json"), json!({
        "lifecycle_authority": "control-plane",
        "control_url": "https://cp.example"
    }).to_string()).unwrap();
    for (action, payload) in [("submit", "{}"), ("resume", "fleet-a")] {
        let refused = Command::new(&mp).args(["node", action, payload]).env_remove("FLEET_STATE").output().unwrap();
        let diagnostic = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{diagnostic}");
        assert!(diagnostic.contains("control plane"), "{diagnostic}");
    }
}
