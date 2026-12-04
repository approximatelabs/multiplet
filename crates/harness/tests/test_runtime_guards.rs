//! Native Rust guards for deployment encoding, HTTP framing, process/FD hygiene,
//! native launcher cgroup join, health probes, and deep JSON handling.
mod common;

use harness::{modelbackend as mb, system};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};

#[test]
fn test_deployment_encoding_and_dollar_escaping() {
    let raw = json!({"a": ["$", {"b": "${X}"}], "$": "$x", "n": 3, "t": true, "z": null});
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.json");
    harness::doc::write_run_config(&path, &raw).unwrap();
    assert_eq!(
        system::read_json::<Value>(&path).unwrap().unwrap(),
        json!({"a": ["$$", {"b": "$${X}"}], "$": "$$x", "n": 3, "t": true, "z": null})
    );
}

#[test]
fn test_http_get_rejects_truncated_body_and_accepts_complete_body() {
    for extra in [3usize, 0] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://localhost:{}/get_server_info", server.local_addr().unwrap().port());
        let thread = std::thread::spawn(move || {
            let (mut client, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&client);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = r#"{"max_total_num_tokens":123}"#;
            write!(client, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len() + extra).unwrap();
            if extra > 0 {
                client.shutdown(Shutdown::Write).unwrap();
            } else {
                let _ = client.read(&mut [0]);
            }
        });
        let result = harness::http_client::http_get(&url, None, 1.0);
        if extra > 0 {
            assert!(result.is_err(), "truncated Content-Length response must error");
        } else {
            let parsed: Value = serde_json::from_slice(&result.unwrap()).unwrap();
            assert_eq!(parsed["max_total_num_tokens"], json!(123));
        }
        thread.join().unwrap();
    }
}

#[test]
fn test_child_closes_inherited_fds_and_reaps_cleanly() {
    use std::os::fd::{AsRawFd, FromRawFd};
    let log = tempfile::NamedTempFile::new().unwrap();
    let fd = unsafe { libc::fcntl(log.as_raw_fd(), libc::F_DUPFD, 100) };
    assert!(fd >= 100);
    let _inherited = unsafe { std::fs::File::from_raw_fd(fd) };
    let cmd = [
        OsString::from("/bin/sh"),
        OsString::from("-c"),
        OsString::from(format!("test ! -e /proc/self/fd/{fd} && echo closed")),
    ];
    let env: [(OsString, OsString); 0] = [];
    let child = harness::host::launch(&cmd, &env, log.as_file()).unwrap();
    let pid = child.pid() as i32;
    drop(child);
    unsafe {
        libc::waitid(libc::P_PID, pid as _, &mut std::mem::zeroed(), libc::WEXITED | libc::WNOWAIT);
    }
    let next = harness::host::launch(&["/bin/true".into()], &env, log.as_file()).unwrap();
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    unsafe {
        libc::waitpid(pid, std::ptr::null_mut(), 0);
        libc::waitpid(next.pid() as i32, std::ptr::null_mut(), 0);
    }
    assert_eq!(std::fs::read_to_string(log.path()).unwrap(), "closed\n");
}

#[test]
fn test_native_launcher_joins_cgroup_and_execs() {
    let group = tempfile::tempdir().unwrap();
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_harness_launcher"))
        .args([group.path().to_str().unwrap(), "/bin/echo", "ready"])
        .output()
        .unwrap();
    assert!(run.status.success());
    assert_eq!(String::from_utf8(run.stdout).unwrap(), "ready\n");
    let joined = std::fs::read_to_string(group.path().join("cgroup.procs")).unwrap();
    assert!(joined.trim().parse::<u32>().is_ok(), "unexpected cgroup.procs: {joined:?}");
}

#[test]
fn test_health_probes_streaming_hash_and_deep_json() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let open_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let open = mb::parse_profile(&json!({"url": open_url})).unwrap();
    let (ok, detail) = mb::health(&open, 1.0, &mb::real_connect).unwrap();
    assert!(ok && detail.is_none());

    let closed = mb::parse_profile(&json!({"url": "http://127.0.0.1:1"})).unwrap();
    let (ok, detail) = mb::health(&closed, 1.0, &mb::real_connect).unwrap();
    assert!(!ok);
    assert!(detail.unwrap().contains("unreachable"));

    let missing = mb::parse_profile(&json!({"kind": "sglang"})).unwrap();
    let (ok, detail) = mb::health(&missing, 1.0, &mb::real_connect).unwrap();
    assert!(!ok);
    assert_eq!(detail.as_deref(), Some("no endpoint url"));

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("directory");
    std::fs::create_dir(&target).unwrap();
    assert!(system::atomic_json(&target, &json!({"ok": true})).is_err());
    let remaining: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(remaining, ["directory"]);

    let nested = format!("{}{}", "[".repeat(128), "]".repeat(128));
    let file = dir.path().join("nested.json");
    std::fs::write(&file, nested).unwrap();
    assert!(system::read_json::<Value>(&file).is_err());
}
