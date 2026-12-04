//! What users and scripts see from every command: the requests sent, the exit status,
//! standard output and standard error, pinned byte for byte in `commands.pinned`. Each
//! case runs the real binary against a stub server; every case that reaches the server
//! also runs against a server that refuses (403), an endpoint where nothing listens, and
//! with an unknown option.
//!
//! After an intended change, `PIN=write cargo test --test commands` rewrites the file;
//! review its diff like code.
mod support;

use support::*;
use serde_json::json;
use sha2::{Digest, Sha256};

type Serve = Box<dyn Fn(&Seen) -> Option<Answer> + Send + Sync>;

struct Case {
    args: Vec<&'static str>,
    serve: Option<Serve>,
    token: &'static str,
    stdin: &'static [u8],
    /// Files in the home directory before the run.
    files: Vec<(&'static str, Vec<u8>)>,
    /// Whether the failure sweeps apply.
    sweep: bool,
    /// Whether the requests are shown sorted (they are sent in parallel).
    sorted: bool,
}

/// A case answered in order by `answers`.
fn case(args: &[&'static str], answers: Vec<Answer>) -> Case {
    let mut c = served(args, |_| None);
    c.serve = Some(Box::new(ordered(answers)));
    c
}

fn served(args: &[&'static str], serve: impl Fn(&Seen) -> Option<Answer> + Send + Sync + 'static) -> Case {
    Case { args: args.to_vec(), serve: Some(Box::new(serve)), token: "token", stdin: b"", files: vec![], sweep: true, sorted: false }
}

/// A case that sends nothing.
fn local(args: &[&'static str]) -> Case {
    Case { serve: None, sweep: false, ..case(args, vec![]) }
}

impl Case {
    fn admin(mut self) -> Self {
        self.token = "admin.token";
        self
    }
    fn stdin(mut self, data: &'static [u8]) -> Self {
        self.stdin = data;
        self
    }
    fn file(mut self, name: &'static str, data: impl AsRef<[u8]>) -> Self {
        self.files.push((name, data.as_ref().to_vec()));
        self
    }
    fn once(mut self) -> Self {
        self.sweep = false;
        self
    }
    fn sorted(mut self) -> Self {
        self.sorted = true;
        self
    }
}

fn ordered(answers: Vec<Answer>) -> impl Fn(&Seen) -> Option<Answer> + Send + Sync {
    let answers = std::sync::Mutex::new(std::collections::VecDeque::from(answers));
    move |_| answers.lock().unwrap().pop_front()
}

const FLEET: &str = "apiVersion: fleet/v1\nkind: Fleet\nmetadata:\n  name: test\nspec:\n  command: work\n  agents: [{count: 1, vm: {memoryMiB: 512}}]\n";
const BAD_FLEET: &str = "apiVersion: fleet/v1\nkind: Fleet\nspec:\n  agents: [{count: 1}]\n";

/// A one-file dataset version (`notes.txt`) served from the stub: its manifest, digest and blob.
struct Version {
    manifest: Vec<u8>,
    digest: String,
    blob: &'static [u8],
    blob_sha: String,
}

fn version() -> Version {
    let blob: &[u8] = b"result-bytes";
    let blob_sha = hex::encode(Sha256::digest(blob));
    let manifest = serde_json::to_vec(&json!({
        "format": "multiplet-dataset/v1",
        "blobs": [{"sha256": blob_sha, "size": blob.len()}],
        "files": [{"path": "notes.txt", "size": blob.len(), "mode": 0o644, "sha256": blob_sha, "data": [[0, 0, blob.len()]]}],
    }))
    .unwrap();
    let digest = hex::encode(Sha256::digest(&manifest));
    Version { manifest, digest, blob, blob_sha }
}

impl Version {
    /// The answers about this version and its bytes, `None` for anything else.
    fn serve(&self, s: &Seen) -> Option<Answer> {
        let path = s.path();
        if path.contains("/datasets/") && path.contains("/versions/") && s.method == "GET" {
            return Some(ok(json!({
                "name": "results",
                "digest": self.digest,
                "manifest": {"size": self.manifest.len(), "url": format!("{}/blob/manifest", s.base)},
                "blobs": [{"sha256": self.blob_sha, "size": self.blob.len(), "url": format!("{}/blob/data", s.base)}],
            })));
        }
        match path {
            "/blob/manifest" => Some(bytes(200, &self.manifest)),
            "/blob/data" => Some(bytes(200, self.blob)),
            _ => None,
        }
    }
}

fn cases() -> Vec<Case> {
    let receipt = |complete: bool, outcome: &str, reason: &str| {
        ok(json!({"fleet_id": ID, "complete": complete, "pending": if complete { json!([]) } else { json!(["verification"]) }, "outcome": outcome, "reason": reason}))
    };
    let accepted = || ok(json!({"status": "accepted", "phase": "delivered", "operation_id": 7}));
    let named = || ok(json!({"items": [{"fleet_id": ID}]}));
    let v = std::sync::Arc::new(version());
    let digest: &'static str = v.digest.clone().leak();
    let (pull_version, export_version, from_fleet_version) = (v.clone(), v.clone(), v.clone());
    let tar_bytes: &'static [u8] = b"tar-bytes";
    let tar_sha = hex::encode(Sha256::digest(tar_bytes));
    vec![
        // Accounts and logins.
        local(&["--help"]),
        local(&["status"]),
        local(&["no-such-command"]),
        case(&["login", "http://stub/v1"], vec![ok(json!({"max_agents": 8}))]).once().stdin(b"mpt_aaaaaaaaaaaaaaaaaaaaaaaaaa\n"),
        case(&["login", "--no-verify", "http://127.0.0.1:9/v1"], vec![]).once().stdin(b"mpt_bbbbbbbbbbbbbbbbbbbbbbbbbb\n"),
        local(&["login", "--no-verify", "http://cp.example:8200"]).stdin(b"\n"),
        local(&["login", "--no-verify", "http://api.example/v1"]).stdin(b"mpt_aaaaaaaaaaaaaaaaaaaaaaaaaa\n"),
        local(&["logout"]),
        local(&["logout"]).file(".config/multiplet/token", "{\"origin\": \"https://api.multiplet.ai\", \"token\": \"mpt_cccccccccccccccc\"}\n"),
        case(&["limits"], vec![ok(json!({"max_agents": 8, "credits": 12.5}))]),
        case(&["account"], vec![ok(json!({"account": "acct-1", "credits": 12.5}))]),
        case(&["account"], vec![]).admin(),
        case(&["capacity"], vec![ok(json!({"nodes": [{"name": "n1", "free_mib": 1024}]}))]).admin(),
        case(&["capacity"], vec![]),
        case(&["queue"], vec![ok(json!({"items": [{"fleet_id": ID, "position": 1}]}))]),
        case(&["usage", ID, "--agent", "a1", "--limit", "5"], vec![ok(json!({"items": [{"fleet_id": ID, "input_tokens": 100, "cpu_seconds": 2.5}], "next_cursor": null}))]),
        // Fleets.
        case(&["list"], vec![ok(json!({"items": [{"fleet_id": ID, "display_name": "two words", "phase": "running"}], "next_cursor": ID}))]),
        case(&["list", "--name", "two words", "--state", "stopped"], vec![ok(json!({"items": []}))]),
        case(&["list", "--state", "paused"], vec![]),
        case(&["status", ID], vec![ok(json!({"phase": "starting", "error": null, "agents": 2}))]),
        case(&["status", ID, "--live"], vec![ok(json!({"phase": "running", "agents": [{"id": "a1", "state": "busy"}]}))]),
        case(&["status", "my-fleet"], vec![named(), ok(json!({"phase": "running"}))]),
        case(&["status", "nobody"], vec![ok(json!({"items": []}))]),
        case(&["status", "Twice"], vec![ok(json!({"items": [{"fleet_id": ID}, {"fleet_id": ID}]}))]),
        // A stage time added without a phase change prints a line; an unchanged status does not.
        case(&["watch", ID, "--interval", "0"], vec![
            ok(json!({"phase": "starting", "agents": 2, "active_seconds": 0, "error": null})),
            ok(json!({"phase": "running", "agents": 2, "active_seconds": 3.7, "timings": {"stages": {"submitted": {"at": "2026-11-22T10:00:00Z"}}}})),
            ok(json!({"phase": "running", "agents": 2, "active_seconds": 4.2, "timings": {"stages": {
                "first_model_call": {"at": "2026-11-22T10:00:05Z"},
                "submitted": {"at": "2026-11-22T10:00:00Z"},
                "built": {"at": "2026-11-22T10:00:02Z"},
                "admitted": {"at": "2026-11-22T10:00:03Z"},
                "booted": {"at": "2026-11-22T10:00:04Z"},
            }}})),
            ok(json!({"phase": "running", "agents": 2, "active_seconds": 9, "timings": {"stages": {"submitted": {"at": "2026-11-22T10:00:00Z"}, "built": {"at": "2026-11-22T10:00:02Z"}, "admitted": {"at": "2026-11-22T10:00:03Z"}, "booted": {"at": "2026-11-22T10:00:04Z"}, "first_model_call": {"at": "2026-11-22T10:00:05Z"}}}})),
            ok(json!({"phase": "queued", "queue": {"position": 2, "reason": "capacity"}})),
            ok(json!({"phase": "waiting", "waiting_for": "a node"})),
            ok(json!({"phase": "stopped", "stop": {"reason": "requested"}, "resumable": true})),
        ]),
        case(&["watch", ID, "--interval", "0"], vec![ok(json!({"phase": "stopped", "agents": 1, "stop": {"reason": "start_failed", "error": "boom\u{1b}]0;owned\u{7}"}}))]),
        case(&["build-log", ID, "--image", "prepared", "--tail-bytes", "2048"], vec![ok(json!({"items": [{"log": "setup ran"}]}))]),
        case(&["image", "img-sha256-22"], vec![ok(json!({"tag": "img-sha256-22", "state": "ready"}))]),
        case(&["logs", ID], vec![ok(json!({"items": [{"seq": 1, "event": "booted"}], "next_after": 1})), ok(json!({"items": [], "next_after": 1}))]),
        case(&["logs", ID, "--after", "5"], vec![ok(json!({"items": [], "next_after": 5}))]),
        case(&["outbox", ID, "--agent", "a", "b", "--kind", "metric", "--reply-to", "req"], vec![ok(json!({"items": [{"seq": 1, "text": "done\u{1b}[2J \u{e9}"}], "next_after": 1, "head": 1}))]),
        case(&["replies", ID, "req-1"], vec![ok(json!({"answered": 0, "targets": 1, "replies": [], "pending": ["a1"]}))]),
        case(&["replies", ID, "req-1", "--follow", "--timeout", "0"], vec![
            ok(json!({"answered": 0, "targets": 1, "replies": [], "pending": ["a1"]})),
            ok(json!({"items": [], "next_after": 0})),
        ]),
        // Operations.
        case(&["message", ID, "two words", "--to", "a", "b", "--request-id", "req", "--yes"], vec![ok(json!({"status": "accepted", "phase": "queued"}))]),
        case(&["message", ID, "hello"], vec![]),
        case(&["message", "my-fleet", "hello", "--request-id", "req", "--dry-run"], vec![]),
        case(&["ask", ID, "hi", "--request-id", "req", "--yes", "--timeout", "5"], vec![
            accepted(),
            ok(json!({"answered": 1, "targets": 1, "replies": 1, "pending": []})),
            ok(json!({"items": [{"seq": 3, "reply_to": "req", "text": "hello back"}], "next_after": 3})),
            ok(json!({"answered": 1, "targets": 1, "replies": 1, "pending": []})),
            ok(json!({"items": [], "next_after": 3})),
        ]),
        case(&["ask", ID, "hi", "--request-id", "req", "--yes", "--timeout", "0"], vec![accepted()]),
        case(&["stop", ID, "--request-id", "req", "--yes"], vec![accepted()]),
        case(&["stop", "my-fleet", "--request-id", "req", "--yes"], vec![named(), accepted()]),
        case(&["resume", ID, "--request-id", "req", "--yes"], vec![accepted()]),
        case(&["resume", ID, "--request-id", "req"], vec![]),
        case(&["prioritize", ID, "-18446744073709551617", "--request-id", "req", "--yes"], vec![accepted()]),
        case(&["extend", ID, "3600", "--request-id", "req", "--dry-run"], vec![]),
        case(&["extend", ID, "3600", "--request-id", "req", "--yes"], vec![accepted()]),
        case(&["delete", ID], vec![]),
        case(&["delete", ID, "--dry-run"], vec![receipt(false, "pending", "would delete")]),
        case(&["delete", ID, "--yes"], vec![
            receipt(false, "pending", "verification: control storage: verification failed"),
            receipt(true, "complete", ""),
        ]),
        case(&["delete", ID, "--yes"], vec![receipt(false, "failed", "verification: left behind: control record: queue")]),
        case(&["delete", ID, "--yes"], vec![ok(json!({"fleet_id": ID, "complete": false, "pending": ["verification"], "reason": "verification: control storage: residual bytes"}))]),
        // An older control plane sends no outcome: a pending reason that is not a failure is followed.
        case(&["delete", ID, "--yes"], vec![
            ok(json!({"fleet_id": ID, "complete": false, "pending": ["node"], "reason": "node: awaiting node scoped verification"})),
            receipt(true, "complete", ""),
        ]),
        // Fleet files.
        local(&["validate", "fleet.yaml", "--local"]).file("fleet.yaml", FLEET),
        local(&["validate", "bad.yaml", "--local"]).file("bad.yaml", BAD_FLEET),
        local(&["validate", "missing.yaml", "--local"]),
        case(&["validate", "fleet.yaml"], vec![ok(json!({"valid": true, "errors": [], "warnings": ["remote warning"]}))]).file("fleet.yaml", FLEET),
        case(&["validate", "fleet.yaml"], vec![ok(json!({"valid": false, "errors": ["spec.agents: bad"]}))]).file("fleet.yaml", FLEET),
        case(&["validate", "fleet.yaml", "--dry-run"], vec![]).file("fleet.yaml", FLEET),
        case(&["run", "fleet.yaml", "--request-id", "req", "--yes"], vec![ok(json!({"fleet_id": ID, "phase": "queued"}))]).file("fleet.yaml", FLEET),
        case(&["run", "fleet.yaml", "--name", "other", "--priority", "3", "--request-id", "req", "--dry-run"], vec![]).file("fleet.yaml", FLEET),
        case(&["run", "fleet.yaml"], vec![]).file("fleet.yaml", FLEET),
        case(&["run", "fleet.yaml", "--request-id", "req", "--yes", "--watch", "--interval", "0"], vec![
            ok(json!({"fleet_id": ID, "phase": "queued"})),
            ok(json!({"phase": "stopped", "stop": {"reason": "lifetime"}})),
        ])
        .file("fleet.yaml", FLEET),
        case(&["build", "--setup", "setup.sh", "--request-id", "req", "--yes"], vec![ok(json!({"tag": "img-sha256-1", "state": "building"}))]).file("setup.sh", "echo hi\n"),
        case(&["build", "--setup", "setup.sh", "--base", "slim", "--request-id", "req", "--dry-run"], vec![]).file("setup.sh", "echo hi\n"),
        case(&["build", "--setup", "missing.sh", "--yes"], vec![]),
        // Files.
        case(&["files", ID, "/results here", "--volume", "output"], vec![ok(json!({"path": "/results here", "items": [{"name": "a.txt", "type": "file", "size": 3}], "truncated": false, "next_cursor": null}))]),
        case(&["pull", ID, "/a.txt", "-o", "a.txt"], vec![ok(json!({"items": [{"name": "a.txt", "type": "file", "size": 3}]})), bytes(200, b"abc")]),
        // The files of a folder are fetched in parallel: its requests are shown sorted.
        served(&["pull", ID, "/out", "-o", "out"], |s| {
            let item = |name: &str, kind: &str| json!({"name": name, "type": kind, "size": 1});
            Some(match s.target.split_once("path=").map_or("", |(_, p)| p) {
                "%2F" => ok(json!({"items": [item("out", "dir")]})),
                "%2Fout" => ok(json!({"items": [item("x", "file"), item("sub", "dir")]})),
                "%2Fout%2Fsub" => ok(json!({"items": [item("y", "file")]})),
                p if p.starts_with("%2Fout%2Fx&") => bytes(200, b"1"),
                p if p.starts_with("%2Fout%2Fsub%2Fy&") => bytes(200, b"2"),
                _ => return None,
            })
        })
        .sorted(),
        served(&["download", ID, "/results/out.tar", "--tar", "-o", "out.tar"], move |s| match (s.method.as_str(), s.path()) {
            ("POST", p) if p.ends_with("/exports") => Some(ok(json!({"state": "ready", "kind": "file", "export_id": "e1", "url": format!("{}/blob/tar", s.base), "size": 9, "sha256": tar_sha}))),
            (_, "/blob/tar") => Some(bytes(200, tar_bytes)),
            (_, p) if p.ends_with("/files") => Some(ok(json!({"items": [{"name": "out.tar", "type": "file", "size": 9, "mtime": "2024-01-02T03:04:05.123456Z"}]}))),
            _ => None,
        }),
        served(&["download", ID, "/results", "-o", "results"], move |s| match (s.method.as_str(), s.path()) {
            (_, p) if p.ends_with("/download") => Some(ok(json!({"origin": "dataset"}))),
            ("POST", p) if p.ends_with("/exports") => Some(ok(json!({"state": "ready", "dataset": "results", "digest": digest}))),
            (_, p) if p.ends_with("/files") => Some(ok(json!({"items": [{"name": "notes.txt", "type": "file", "size": 12, "mtime": "2024-01-02T03:04:05.123456Z"}]}))),
            _ => export_version.serve(s),
        }),
        // Datasets.
        case(&["dataset", "list"], vec![ok(json!({"items": [{"name": "small"}]}))]),
        case(&["dataset", "show", "two words"], vec![ok(json!({"name": "two words", "tags": {"latest": digest}}))]),
        case(&["dataset", "tag", "small", "v2", digest], vec![ok(json!({"tag": "v2"}))]),
        case(&["dataset", "tag", "small", "v2", "latest"], vec![ok(json!({"tags": {"latest": digest}})), ok(json!({"tag": "v2"}))]),
        case(&["dataset", "tag", "small", "v2", "nope"], vec![ok(json!({"tags": {}}))]),
        case(&["dataset", "rm", "small@v1"], vec![]).admin(),
        case(&["dataset", "rm", "small@v1", "--dry-run"], vec![]).admin(),
        case(&["dataset", "rm", "small@v2", "--tag-only", "--yes"], vec![ok(json!({"deleted": true}))]).admin(),
        case(&["dataset", "rm", "small", "--yes"], vec![status(409, json!({"error": "dataset version is in use by a fleet"}))]).admin(),
        case(&["dataset", "rm", "Bad Name", "--yes"], vec![]),
        served(&["dataset", "push", "src", "--name", "small", "--tag", "v1"], |s| {
            let path = s.path();
            Some(match (s.method.as_str(), path) {
                ("POST", "/v1/datasets") => ok(json!({"name": "small"})),
                ("POST", "/v1/datasets/small/versions") => {
                    let blobs = s.json()["manifest"]["blobs"].clone();
                    ok(json!({"digest": "d".repeat(64), "missing": blobs}))
                }
                ("POST", "/v1/uploads") => {
                    let size = s.json()["size"].clone();
                    ok(json!({"upload_id": "u1", "sha256": s.json()["sha256"], "state": "uploading", "parts": 1, "urls": [{"part_number": 1, "offset": 0, "length": size, "url": format!("{}/put/1", s.base)}]}))
                }
                ("PUT", "/put/1") => bytes(200, b""),
                ("POST", "/v1/uploads/u1/complete") => ok(json!({"state": "verified"})),
                ("POST", p) if p.ends_with("/complete") => ok(json!({"digest": "d".repeat(64), "state": "ready", "tags": {"v1": "d".repeat(64)}})),
                _ => return None,
            })
        })
        .file("src/a.txt", "alpha\n")
        .file("src/sub/b.txt", "beta\n"),
        served(&["dataset", "pull", "results@v1", "out"], move |s| pull_version.serve(s)),
        local(&["dataset", "pull", "Bad@", "out"]),
        served(&["dataset", "from-fleet", ID, "--path", "results/", "--name", "results", "--tag", "v1"], move |s| match (s.method.as_str(), s.path()) {
            ("POST", p) if p.ends_with("/exports") => Some(ok(json!({"state": "ready", "export_id": "e1", "dataset": "results", "digest": from_fleet_version.digest, "files": 1, "bytes": 12}))),
            _ => None,
        }),
        case(&["dataset", "from-fleet", ID, "--run", "2", "--path", "x"], vec![]),
        // Models and secrets.
        case(&["model", "list"], vec![ok(json!({"items": [{"name": "custom"}]}))]),
        case(&["model", "set", "custom", "--url", "https://models.example.com/v1", "--model", "example", "--key", "openai", "--context", "8192", "--template", "messages", "--tokenizer", "custom.json", "--sampling", "temperature=0.6"], vec![ok(json!({"name": "custom", "warnings": ["slow endpoint"]}))]),
        case(&["model", "set", "custom", "--url", "https://m", "--model", "m", "--sampling", "temperature"], vec![]),
        case(&["model", "rm", "custom"], vec![ok(json!({"deleted": true}))]),
        case(&["secret", "list"], vec![ok(json!({"items": [{"name": "openai"}]}))]),
        case(&["secret", "set", "openai"], vec![ok(json!({"name": "openai"}))]).stdin(b"  sk-test-value \n"),
        case(&["secret", "set", "openai", "--from-file", "key.txt"], vec![ok(json!({"name": "openai"}))]).file("key.txt", "sk-from-file\n"),
        case(&["secret", "set", "openai"], vec![]).stdin(b" \n"),
        case(&["secret", "rm", "openai"], vec![ok(json!({"deleted": true}))]),
        // Operator groups.
        local(&["node", "--help"]),
        local(&["config", "--help"]),
        local(&["archive", "ls", "no-such-run", "--json"]),
    ]
}

/// The text with what differs between runs replaced: the stub's address, the home
/// directory, wall-clock stamps, new request ids and measured seconds.
fn clean(text: &str, subs: &[(&str, &str)]) -> String {
    let mut text = text.to_owned();
    for (from, to) in subs {
        text = text.replace(from, to);
    }
    let stamps = regex::Regex::new(r"(?m)^\d\d:\d\d:\d\d ").unwrap();
    let ids = regex::Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}").unwrap();
    let seconds = regex::Regex::new(r#""seconds": \d+(\.\d+)?"#).unwrap();
    let text = stamps.replace_all(&text, "hh:mm:ss ");
    let text = ids.replace_all(&text, |m: &regex::Captures| if &m[0] == ID { m[0].to_owned() } else { "<uuid7>".into() });
    seconds.replace_all(&text, r#""seconds": <s>"#).into_owned()
}

fn transcript(out: &mut String, home: &Home, args: &[&str], endpoint: &str, seen: &[Seen], run: &Run) {
    let subs = [(endpoint, "http://stub"), (home.dir.path().to_str().unwrap(), "~")];
    out.push_str(&format!("=== multiplet {}\n", clean(&args.join(" "), &subs)));
    for s in seen {
        out.push_str(&format!("> {} {}\n", s.method, clean(&s.target, &subs)));
        if !s.body.is_empty() {
            match std::str::from_utf8(&s.body) {
                Ok(text) => out.push_str(&format!(">   {}\n", clean(text, &subs))),
                Err(_) => out.push_str(&format!(">   <{} bytes>\n", s.body.len())),
            }
        }
    }
    out.push_str(&format!("exit {}\n", run.code));
    for (name, text) in [("stdout", &run.stdout), ("stderr", &run.stderr)] {
        for line in clean(text, &subs).split_inclusive('\n') {
            out.push_str(&format!("{name}| {}", line));
        }
        if !text.is_empty() && !text.ends_with('\n') {
            out.push_str(&format!("\n{name}  (no newline at end)\n"));
        }
    }
    out.push('\n');
}

fn run_case(out: &mut String, c: &Case, endpoint: Option<&str>, serve: Option<Serve>, extra: Option<&'static str>) {
    let home = Home::new();
    for (name, data) in &c.files {
        home.write(name, data);
    }
    let stub = serve.map(Stub::serve);
    let endpoint = endpoint.map(str::to_owned).or(stub.as_ref().map(|s| s.url.clone())).unwrap_or_else(unreachable);
    let mut args = c.args.iter().map(|a| a.replace("http://stub", &endpoint)).collect::<Vec<_>>();
    args.extend(extra.map(str::to_owned));
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let run = home.run_as(c.token, &endpoint, &args, c.stdin);
    let mut seen = stub.map_or(vec![], |s| s.seen());
    if c.sorted {
        seen.sort_by(|a, b| (&a.method, &a.target).cmp(&(&b.method, &b.target)));
    }
    transcript(out, &home, &args, &endpoint, &seen, &run);
    // A login names the token file it wrote; show what it holds.
    if args.first() == Some(&"login") && run.code == 0 {
        for name in ["token", "config.json"] {
            let path = home.path(".config/multiplet").join(name);
            let text = std::fs::read_to_string(&path).unwrap();
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            out.push_str(&format!("file {name} {mode:o}| {}\n", clean(&text, &[(&endpoint, "http://stub")]).trim_end()));
        }
    }
}

#[test]
fn every_command_answers_as_pinned() {
    // The installed CLI delegates the node and config cases to its sibling executable.
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_multiplet")).parent().unwrap();
    if !bin.join("multiplet-node").is_file() {
        let profile = bin.file_name().unwrap().to_str().unwrap();
        let build = std::process::Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["build", "--offline", "-j", "24", "--bin", "multiplet-node", "-p", "multiplet-node",
                "--profile", if profile == "debug" { "dev" } else { profile }, "--target-dir"])
            .arg(bin.parent().unwrap()).status().unwrap();
        assert!(build.success(), "the CLI transcript requires the node binary");
    }
    let mut out = String::new();
    for mut c in cases() {
        let serve = c.serve.take();
        run_case(&mut out, &c, None, serve, None);
        if c.sweep {
            run_case(&mut out, &c, None, Some(Box::new(|_| Some(status(403, json!({"error": "forbidden: mpt_secret1234 lacks scope"}))))), None);
            let down = unreachable();
            run_case(&mut out, &c, Some(&down), None, None);
            run_case(&mut out, &c, None, None, Some("--no-such-option"));
        }
    }
    let pinned = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/commands.pinned");
    if std::env::var("PIN").as_deref() == Ok("write") {
        std::fs::write(&pinned, &out).unwrap();
    }
    let want = std::fs::read_to_string(&pinned).unwrap_or_default();
    if want != out {
        let actual = std::path::Path::new(env!("CARGO_BIN_EXE_multiplet")).with_file_name("commands.pinned.actual");
        std::fs::write(&actual, &out).unwrap();
        let line = want.lines().zip(out.lines()).take_while(|(a, b)| a == b).count();
        panic!("commands.pinned differs at line {}: expected {:?}, got {:?}; full output at {}",
            line + 1, want.lines().nth(line), out.lines().nth(line), actual.display());
    }
}
