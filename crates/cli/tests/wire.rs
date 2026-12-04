//! Run the executable over real pipes and a private loopback socket.
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::process::ExitStatusExt,
    process::{Command, Stdio},
};

#[test]
fn watch_handles_sigint_while_waiting_for_http() {
    let tmp = tempfile::tempdir().unwrap();
    let token = tmp.path().join("watch.token");
    fs::write(&token, "test-admin\n").unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_multiplet"))
        .args([
            "--endpoint",
            &format!("http://{}", listener.local_addr().unwrap()),
            "--token-file",
            token.to_str().unwrap(),
            "watch",
            "01900000-0000-7000-8000-000000000001",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (socket, _) = listener.accept().unwrap();
    let mut request = String::new();
    BufReader::new(&socket).read_line(&mut request).unwrap();
    assert!(request.starts_with("GET /cp/v1/fleets/"));
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    drop(socket);
    let done = child.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(130), "{:?}", done.stderr);
    assert!(done.stdout.is_empty());
    assert!(done.stderr.is_empty());
}

fn check_interrupted_command(name: &str) {
    let root = tempfile::tempdir().unwrap();
    let token = root.path().join("token");
    let result = root.path().join("result");
    fs::write(&token, "test-admin\n").unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_multiplet"));
    command
        .args([
            "--endpoint",
            &format!("http://{}", listener.local_addr().unwrap()),
            "--token-file",
        ])
        .arg(&token)
        .env("no_proxy", "*")
        .env("MULTIPLET_CONFIG_DIR", root.path());
    let id = "01900000-0000-7000-8000-000000000001";
    let responses = if name == "pull" {
        command.args(["pull", id, "/file", "-o"]).arg(&result);
        vec![
            br#"{"items":[{"name":"file","type":"file"}]}"#.to_vec(),
            vec![b'x'; 1 << 20],
        ]
    } else {
        let manifest = root.path().join("fleet.yaml");
        fs::write(
            &manifest,
            "apiVersion: fleet/v1\nkind: Fleet\nspec:\n  command: work\n  agents: [{count: 1, vm: {memoryMiB: 512}}]\n",
        )
        .unwrap();
        command
            .arg("run")
            .arg(manifest)
            .args(["--name", "test", "--yes", "--watch"]);
        vec![format!(r#"{{"fleet_id":"{id}"}}"#).into_bytes()]
    };
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    for body in responses.into_iter().map(Some).chain([None]) {
        use std::os::fd::AsRawFd;
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 5000) }, 1);
        let mut stream = BufReader::new(listener.accept().unwrap().0);
        let mut size = 0;
        loop {
            let mut line = String::new();
            assert_ne!(stream.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("Content-Length") {
                    size = v.trim().parse().unwrap();
                }
            }
        }
        stream.read_exact(&mut vec![0; size]).unwrap();
        if let Some(body) = body {
            stream
                .get_mut()
                .write_all(b"HTTP/1.0 200 OK\r\n\r\n")
                .unwrap();
            stream.get_mut().write_all(&body).unwrap();
        } else {
            if name == "pull" {
                assert_eq!(fs::metadata(&result).unwrap().len(), 1 << 20);
            }
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
            let done = child.wait_with_output().unwrap();
            assert!(!result.exists(), "partial output must be cleaned up on interrupt");
            let status = done
                .status
                .code()
                .unwrap_or_else(|| 128 + done.status.signal().unwrap());
            assert_eq!(status, 130);
            if name == "run" {
                let out: serde_json::Value = serde_json::from_slice(&done.stdout).unwrap();
                assert_eq!(out["fleet_id"], id);
                assert!(done.stderr.is_empty());
            } else {
                assert!(done.stdout.is_empty());
            }
            return;
        }
    }
}

#[test]
fn interrupt_removes_partial_pull() {
    check_interrupted_command("pull")
}

#[test]
fn run_watch_handles_interrupt() {
    check_interrupted_command("run")
}

#[test]
fn request_json_preserves_wide_integers_decimal_rounding_and_ascii_escapes() {
    let body: serde_json::Value = serde_json::from_str(r#"{"text":"é💡","n":[18446744073709551617,1.5000,-0,1e-2]}"#).unwrap();
    assert_eq!(multiplet_cli::dump(&body).unwrap(), r#"{"text": "\u00e9\ud83d\udca1", "n": [18446744073709551617, 1.5, 0, 0.01]}"#);
    let overflow: serde_json::Value = serde_json::from_str(r#"{"x":1e400}"#).unwrap();
    assert_eq!(multiplet_cli::dump(&overflow).unwrap_err().class, "InvalidValue");
}
