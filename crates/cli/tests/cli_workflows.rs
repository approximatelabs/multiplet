//! Behaviour found in use, each run through the real binary against a stub server.
mod support;

use support::*;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    process::{Command, Stdio},
};

fn targets(stub: &Stub) -> Vec<String> {
    stub.seen().into_iter().map(|s| s.target).collect()
}

#[test]
fn files_lists_past_the_server_page_limit() {
    let names = (0..1001)
        .map(|n| if n == 999 { "file-0999 +#".into() } else { format!("file-{n:04}") })
        .collect::<Vec<String>>();
    let page = |names: &[String], cursor: Option<&str>| {
        let items: Vec<Value> = names.iter().map(|n| json!({"name": n})).collect();
        ok(json!({"path": "results here", "items": items, "truncated": cursor.is_some(), "next_cursor": cursor}))
    };
    let home = Home::new();
    let stub = Stub::new(vec![page(&names[..1000], Some(&names[999])), page(&names[1000..], None)]);
    let run = home.run(&stub.url, &["files", ID, "/results here", "--volume", "output"]);
    assert_eq!(run.code, 0, "{run:?}");
    let out = run.json();
    let returned: Vec<&str> = out["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(returned, names);
    assert_eq!((&out["truncated"], &out["next_cursor"]), (&json!(false), &Value::Null));
    let url = format!("/v1/fleets/{ID}/files?volume=output&path=%2Fresults+here");
    assert_eq!(targets(&stub), [url.clone(), format!("{url}&cursor=file-0999+%2B%23")]);

    // Malformed later pages and missing items are a ClientError (exit 1), not a crash.
    for bad in [json!("not-a-dict"), json!({"truncated": false}), json!({"items": 42})] {
        let stub = Stub::new(vec![page(&names[..1], Some("file-0000")), ok(bad)]);
        assert_eq!(home.run(&stub.url, &["files", ID, "/"]).code, 1);
    }
}

#[test]
fn entries_pagination_rejects_repeating_cursor_truncated_and_malformed_pages() {
    let cases = [
        // A repeating cursor must not loop forever.
        vec![
            ok(json!({"items": [{"name": "a", "type": "file"}], "next_cursor": "a"})),
            bytes(200, b"x"),
            ok(json!({"items": [], "next_cursor": "a"})),
        ],
        // Truncated without a cursor.
        vec![ok(json!({"items": [], "truncated": true, "next_cursor": null}))],
        // A later page that is not an object.
        vec![ok(json!({"items": [], "next_cursor": "a"})), ok(json!(["bad"]))],
    ];
    for answers in cases {
        let home = Home::new();
        let run = home.run(&Stub::new(answers).url, &["pull", ID, "/", "-o", "out"]);
        assert_eq!(run.code, 1);
        assert!(run.stderr.contains("files listing"), "{run:?}");
    }
}

/// A stored token without an endpoint goes to the hosted API only when it was issued for
/// it. The hosted origin is reached through the stub as an HTTPS proxy, so the test sees
/// the CONNECT and nothing leaves the machine.
#[test]
fn stored_token_defaults_to_hosted_only_for_hosted_or_unbound_mpt() {
    for contents in [TOKEN.to_owned(), format!(r#"{{"origin": "https://api.multiplet.ai", "token": "{TOKEN}"}}"#)] {
        let home = Home::new();
        home.write(".config/multiplet/token", &contents);
        let proxy = Stub::new(vec![]);
        let mut command = home.command();
        command.env_remove("no_proxy").env("https_proxy", &proxy.url).arg("list");
        let run = output(&mut command, b"");
        assert_eq!(run.code, 1, "{run:?}");
        assert!(run.stderr.contains("cannot reach https://api.multiplet.ai/v1"), "{run:?}");
        let seen = proxy.seen();
        assert_eq!((seen[0].method.as_str(), seen[0].target.as_str()), ("CONNECT", "api.multiplet.ai:443"));
        assert!(!home.path(".config/multiplet/config.json").exists());
        let record: Value = serde_json::from_str(&fs::read_to_string(home.path(".config/multiplet/token")).unwrap()).unwrap();
        assert_eq!(record["origin"], "https://api.multiplet.ai");
    }

    // Self-hosted or other-origin stored tokens report "no endpoint".
    for contents in [
        "self-hosted-admin-token".to_owned(),
        r#"{"origin": "https://cp.internal", "token": "self-hosted-admin-token"}"#.to_owned(),
        format!(r#"{{"origin": "https://cp.internal", "token": "{TOKEN}"}}"#),
    ] {
        let home = Home::new();
        home.write(".config/multiplet/token", &contents);
        let run = output(home.command().arg("list"), b"");
        assert_eq!(run.code, 2);
        assert!(run.stderr.contains("no endpoint"), "{run:?}");
    }
}

#[test]
fn nested_connection_options_override_parent_and_environment() {
    let home = Home::new();
    home.write("leaf.token", "mpt_leaf_token");
    let stub = Stub::new(vec![ok(json!({})), ok(json!({}))]);
    let down = unreachable();
    let nested = [
        "--endpoint", &down, "--token-file", "missing.token", "dataset", "--endpoint", &down, "list",
        "--endpoint", &stub.url, "--token-file", "leaf.token",
    ];
    assert_eq!(home.run(&down, &nested).code, 0);
    assert_eq!(home.run(&stub.url, &["dataset", "list"]).code, 0);
    let seen = stub.seen();
    for (s, token) in seen.iter().zip(["mpt_leaf_token", TOKEN]) {
        assert_eq!(s.target, "/v1/datasets");
        assert_eq!(s.header("Authorization"), Some(format!("Bearer {token}").as_str()));
        // Requests name the CLI.
        assert!(regex::Regex::new(r"^multiplet-cli/\S+$").unwrap().is_match(s.header("User-Agent").unwrap()));
    }
}

#[test]
fn registered_download_backfills_only_missing_entries() {
    use sha2::{Digest, Sha256};
    let data: &[u8] = b"result-bytes";
    let blob_sha = hex::encode(Sha256::digest(data));
    let manifest = serde_json::to_vec(&json!({
        "format": "multiplet-dataset/v1",
        "blobs": [{"sha256": blob_sha, "size": data.len()}],
        "files": [{"path": "notes.txt", "size": data.len(), "mode": 0o644, "sha256": blob_sha, "data": [[0, 0, data.len()]]}],
    }))
    .unwrap();
    let digest = hex::encode(Sha256::digest(&manifest));
    let stub = Stub::serve(move |s| {
        let path = s.path();
        Some(if path.ends_with("/download") {
            ok(json!({"origin": "dataset"}))
        } else if s.method == "POST" && path.ends_with("/exports") {
            ok(json!({"state": "ready", "dataset": "fleet-ds", "digest": digest}))
        } else if path.contains("/datasets/fleet-ds/versions/") {
            ok(json!({
                "name": "fleet-ds",
                "digest": digest,
                "manifest": {"size": manifest.len(), "url": format!("{}/blob/manifest", s.base)},
                "blobs": [{"sha256": blob_sha, "size": data.len(), "url": format!("{}/blob/data", s.base)}],
            }))
        } else if path == "/blob/manifest" {
            bytes(200, &manifest)
        } else if path == "/blob/data" {
            bytes(200, data)
        } else if path.ends_with("/files") {
            ok(json!({"items": [{"name": "notes.txt", "type": "file", "size": data.len(), "mtime": "2024-01-02T03:04:05.123456Z"}]}))
        } else {
            return None;
        })
    });
    let home = Home::new();
    // The second download finds every file unchanged and asks for no times.
    for (listings, unchanged) in [(1, 0), (1, 1)] {
        let run = home.run(&stub.url, &["download", ID, "/results", "-o", "results"]);
        assert_eq!(run.code, 0, "{run:?}");
        assert_eq!(run.json()["unchanged"], unchanged);
        assert_eq!(stub.seen().iter().filter(|s| s.path().ends_with("/files")).count(), listings);
    }
    let meta = fs::symlink_metadata(home.path("results/notes.txt")).unwrap();
    assert_eq!((meta.mtime(), meta.mtime_nsec()), (1704164645, 123456000));
}

#[test]
fn download_mtime_backfill_is_best_effort_and_preserves_verified_downloads() {
    use sha2::{Digest, Sha256};
    let data: &'static [u8] = b"result bytes";
    let sha = hex::encode(Sha256::digest(data));
    let serve = move |files: Answer| {
        let files = std::sync::Mutex::new(Some(files));
        let sha = sha.clone();
        Stub::serve(move |s| match s.path() {
            p if p.ends_with("/exports") => Some(ok(json!({"state": "ready", "kind": "file", "export_id": ID, "url": format!("{}/file", s.base), "size": data.len(), "sha256": sha}))),
            "/file" => Some(bytes(200, data)),
            p if p.ends_with("/files") => files.lock().unwrap().take(),
            _ => None,
        })
    };
    let args = ["download", ID, "/nested/result", "--tar", "-o", "result"];
    let home = Home::new();
    let listing = ok(json!({"items": [{"name": "result", "type": "file", "size": data.len(), "mtime": "2024-01-02T03:04:05.123456Z"}]}));
    assert_eq!(home.run(&serve(listing).url, &args).code, 0);
    let meta = fs::metadata(home.path("result")).unwrap();
    assert_eq!((meta.mtime(), meta.mtime_nsec()), (1704164645, 123456000));
    assert_eq!(fs::read(home.path("result")).unwrap(), data);

    // A 409 or 503 from `/files` never fails a verified download or leaves its parts behind.
    for code in [409, 503] {
        let home = Home::new();
        assert_eq!(home.run(&serve(status(code, json!({"error": "busy"}))).url, &args).code, 0);
        assert_eq!(fs::read(home.path("result")).unwrap(), data);
        assert!(!home.path("result.part").exists());
        assert!(!home.path("result.part.json").exists());
    }
}

#[test]
fn pull_preserves_existing_file_on_remote_error_and_refuses_symlinks() {
    let home = Home::new();
    home.write("out", "precious user file");
    let stub = Stub::new(vec![status(500, json!({"error": "boom"}))]);
    assert_eq!(home.run(&stub.url, &["pull", ID, "/", "-o", "out"]).code, 1);
    assert_eq!(fs::read(home.path("out")).unwrap(), b"precious user file");

    fs::create_dir(home.path("real_dir")).unwrap();
    std::os::unix::fs::symlink(home.path("real_dir"), home.path("out_link")).unwrap();
    let run = home.run(&Stub::new(vec![]).url, &["pull", ID, "/", "-o", "out_link"]);
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("is not a directory"), "{run:?}");
}

#[test]
fn pull_file_keeps_original_error_when_unlink_fails() {
    let home = Home::new();
    let dir = home.path("ro");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("f"), b"old").unwrap();
    // The directory is not writable (unlink fails with EACCES); the file itself is.
    fs::set_permissions(dir.join("f"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let stub = Stub::new(vec![
        ok(json!({"items": [{"name": "f", "type": "file"}]})),
        status(500, json!({"error": "upstream failed"})),
    ]);
    let run = home.run(&stub.url, &["pull", ID, "/f", "-o", "ro/f"]);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(run.code, 1);
    assert!(run.stderr.contains("HTTP 500") && run.stderr.contains("upstream failed"), "{run:?}");
}

#[test]
fn directory_pull_uses_bounded_pool_across_subdirs_and_updates_existing_destination() {
    fn accept(listener: &TcpListener) -> (TcpStream, String) {
        let mut poll = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1, "waiting for pull request");
        let mut stream = BufReader::new(listener.accept().unwrap().0);
        let mut request = String::new();
        stream.read_line(&mut request).unwrap();
        loop {
            let mut header = String::new();
            assert_ne!(stream.read_line(&mut header).unwrap(), 0);
            if header == "\r\n" {
                break;
            }
        }
        (stream.into_inner(), request)
    }
    fn reply(mut stream: TcpStream, body: &[u8]) {
        write!(stream, "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
        stream.write_all(body).unwrap();
    }

    let home = Home::new();
    let dest = home.path("out");
    fs::write(&dest, "previous single-file pull").unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let names = (0..500).map(|n| format!("file-{n:03}")).collect::<Vec<_>>();
    let file = |name: &String| json!({"name": name, "type": "file", "size": 3});
    let mut root_items: Vec<Value> = names[..250].iter().map(file).collect();
    root_items.push(json!({"name": "sub", "type": "dir"}));
    let root_listing = serde_json::to_vec(&json!({"items": root_items})).unwrap();
    let sub_items: Vec<Value> = names[250..].iter().map(file).collect();
    let sub_listing = serde_json::to_vec(&json!({"items": sub_items})).unwrap();

    for content in ["old", "new"] {
        let child = home
            .command()
            .env("MULTIPLET_ENDPOINT", &endpoint)
            .env("MULTIPLET_TOKEN_FILE", home.path("token"))
            .args(["pull", ID, "/", "-o", "out"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (stream, req) = accept(&listener);
        assert!(req.contains("/files?path=%2F "));
        reply(stream, &root_listing);
        // Two requests are open at once before either is answered: the pool overlaps them.
        let mut pending = vec![accept(&listener), accept(&listener)];
        let mut paths = std::collections::BTreeSet::new();
        let mut sub_listed = false;
        while paths.len() < names.len() || !sub_listed {
            let (stream, req) = if pending.is_empty() { accept(&listener) } else { pending.remove(0) };
            if req.contains("/files?path=%2Fsub ") {
                sub_listed = true;
                reply(stream, &sub_listing);
                continue;
            }
            let path = req.split_once("/files/content?path=%2F").unwrap().1.split_once("&offset=0&length=1048576 ").unwrap().0;
            assert!(paths.insert(path.to_owned()));
            reply(stream, if path == "file-000" { b"" } else { content.as_bytes() });
        }
        let done = child.wait_with_output().unwrap();
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        assert_eq!(serde_json::from_slice::<Value>(&done.stdout).unwrap().as_array().unwrap().len(), 500);
        for (idx, name) in names.iter().enumerate() {
            let file = if idx < 250 { dest.join(name) } else { dest.join("sub").join(name) };
            assert_eq!(fs::read_to_string(file).unwrap(), if idx == 0 { "" } else { content });
        }
    }
}

/// On a terminal, text from agents is escaped so it cannot drive the terminal; JSON stays valid.
#[test]
fn agent_text_reaches_a_terminal_escaped_and_json_stays_valid() {
    let hostile = "done\x1b]52;c;cm0gLXJmIH4=\x07\x1b[2J\u{9b}31m\u{202e}evil\x7f é";
    let on_tty = |args: &[&str], answer: Value| {
        let (mut master, mut slave) = (0, 0);
        let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) };
        assert_eq!(rc, 0);
        let (mut master, slave) = unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        let home = Home::new();
        let stub = Stub::new(vec![ok(answer)]);
        let mut child = home
            .command()
            .env("MULTIPLET_ENDPOINT", &stub.url)
            .env("MULTIPLET_TOKEN_FILE", home.path("token"))
            .args(args)
            .stdout(slave)
            .spawn()
            .unwrap();
        let code = child.wait().unwrap().code().unwrap();
        // Everything written is in the pty's buffer now; the slave end is closed.
        let mut out = vec![];
        let _ = master.read_to_end(&mut out);
        (code, String::from_utf8(out).unwrap().replace("\r\n", "\n"))
    };
    let (code, out) = on_tty(&["outbox", ID], json!({"items": [{"text": hostile}], "next_after": 1}));
    assert_eq!(code, 0);
    assert!(out.is_ascii() && !out.contains(['\x1b', '\x07', '\u{9b}', '\u{202e}', '\x7f']), "{out:?}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["text"], hostile);
    let (code, out) = on_tty(
        &["watch", ID],
        json!({"phase": "stopped", "agents": 1, "stop": {"reason": "start_failed", "error": "boom\x1b]0;owned\x07\u{9b}2J"}}),
    );
    assert_eq!(code, 1);
    assert!(out.contains(r"boom\u001b]0;owned\u0007\u009b2J"), "{out:?}");
}

/// A copy of the executable `from` at `to`, made by a child `cp`: copied here, the open write
/// handle could be inherited by a fork in another test thread until that child execs, and
/// running the copy then fails with ETXTBSY (text file busy).
fn copy_executable(from: &std::path::Path, to: &std::path::Path) {
    let copied = Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(copied.success(), "could not copy {} to {}", from.display(), to.display());
}

/// `multiplet node` and `multiplet config` hand their arguments, unchanged, to the
/// multiplet-node binary beside the CLI, and say so when it is missing.
#[test]
fn operator_groups_get_their_arguments_unchanged() {
    let home = Home::new();
    let bin = home.path("bin");
    fs::create_dir(&bin).unwrap();
    copy_executable(std::path::Path::new(env!("CARGO_BIN_EXE_multiplet")), &bin.join("multiplet"));
    let run = |args: &[&str]| output(&mut {
        let mut command = Command::new(bin.join("multiplet"));
        command.env_clear().env("HOME", home.dir.path()).args(args);
        command
    }, b"");
    let missing = run(&["node", "list"]);
    assert_eq!((missing.code, missing.stderr.as_str()), (2, "multiplet node needs the installed multiplet-node binary\n"));
    // An ELF that prints its arguments stands in for multiplet-node.
    copy_executable(std::path::Path::new("/bin/echo"), &bin.join("multiplet-node"));
    for (args, printed) in [
        (&["node", "--url", "http://n:8118", "list"][..], "--url http://n:8118 list\n"),
        (&["--endpoint", "http://x", "node", "queue"][..], "queue\n"),
        (&["config", "--state", "s", "list"][..], "config --state s list\n"),
    ] {
        let done = run(args);
        assert_eq!((done.code, done.stdout.as_str()), (0, printed), "{args:?}");
    }
}

#[test]
fn non_loopback_plain_http_refuses_all_bearer_tokens() {
    let home = Home::new();
    let run = output(
        home.command().args(["login", "--no-verify", "http://cp.example:8200"]),
        b"self-hosted-admin-token\n",
    );
    assert_eq!(run.code, 2, "{run:?}");
    assert!(
        run.stderr.contains("refusing to send an API token over plain http to http://cp.example:8200: use https"),
        "{run:?}"
    );

    // Loopback remains allowed for local nodes and tunnels.
    let local = output(
        home.command().args(["login", "--no-verify", "http://127.0.0.1:8118"]),
        b"self-hosted-admin-token\n",
    );
    assert_eq!(local.code, 0, "{local:?}");
}
