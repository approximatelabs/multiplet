//! A fleet's saved runs on a real node: listed with why there is none yet, sealed and copied
//! to an object store file by file (resuming what failed), confirmed stored, and the storage
//! view; a fleet whose run data is on the node has nothing to restore.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use sha2::Digest;
use state::{serial, TestNode};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A local object store: PUT keeps its body at its path and answers an ETag; a path under
/// `/bad/` fails with 500.
fn store() -> (String, Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::default();
    let held = objects.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut start = String::new();
            reader.read_line(&mut start).unwrap();
            let path = start.split_whitespace().nth(1).unwrap_or_default().to_owned();
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let head = if path.starts_with("/bad/") {
                "HTTP/1.1 500 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else {
                let etag = format!("\"{:x}\"", md5::Md5::digest(&body));
                held.lock().unwrap().insert(path, body);
                format!("HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            };
            let _ = stream.write_all(head.as_bytes());
        }
    });
    (base, objects)
}

/// A running fleet whose run folder holds a real recorded run: its id and run folder.
fn running(node: &TestNode, n: u8) -> (String, PathBuf) {
    let id = node.create_fleet(n, 1);
    node.run(&id);
    let work = node.root.join("projects").join(&id);
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run/.");
    assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&work).status().unwrap().success());
    (id, work)
}

/// The run folder saved as version `n` where the node keeps its saved runs.
fn save(node: &TestNode, id: &str, work: &Path, n: u64) -> PathBuf {
    let out = node.root.join("run-archives").join(id).join(n.to_string());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    multiplet_archive::runpack::pack(work, &out, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    out
}

/// Poll `GET path` until `done` holds of its answer (10 s at most).
fn until(node: &TestNode, path: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, v) = node.get(path);
        assert_eq!(status, 200, "{path}: {v}");
        if done(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "{path}: {v}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_listing_shows_saved_runs_and_why_a_fleet_has_none() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1);
    let (status, listing) = node.get(&format!("/fleets/{id}/archives"));
    assert_eq!(status, 200, "{listing}");
    assert_eq!((&listing["fleet_id"], &listing["enabled"], &listing["saved"], &listing["latest"]),
               (&json!(id), &json!(true), &json!([]), &Value::Null), "{listing}");
    assert!(listing["nothing_to_pack"].is_null(), "a running fleet may still have a run: {listing}");
    save(&node, &id, &work, 1);
    std::fs::create_dir_all(node.root.join("run-archives").join(&id).join("2")).unwrap();
    let (_, listing) = node.get(&format!("/fleets/{id}/archives"));
    assert_eq!((&listing["saved"], &listing["latest"]), (&json!(["1"]), &json!("1")), "{listing}");
    assert_eq!(node.send("GET", &format!("/fleets/{id}/archives"), "x=1", None).0, 400);
    assert_eq!(node.get("/fleets/0190aaaa-0000-7000-8000-0000000000ff/archives").0, 404);

    // A fleet created and stopped before it ever started never ran: nothing to pack.
    let idle = node.create_fleet(2, 1);
    let (status, v) = node.post(&format!("/fleets/{idle}/operations"),
        &json!({"request_id": "0190cccc-0000-7000-8000-000000000002", "op": "stop", "args": {"reason": "requested"}}));
    assert!(status == 200 || status == 202, "{v}");
    node.tick();
    let (_, listing) = node.get(&format!("/fleets/{idle}/archives"));
    assert_eq!(listing["nothing_to_pack"], "the fleet never ran: no run to archive", "{listing}");
}

#[test]
fn a_saved_run_is_sealed_then_copied_file_by_file_resuming_what_failed() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (base, objects) = store();
    let (id, work) = running(&node, 1);
    let version = save(&node, &id, &work, 1);
    let archive = format!("/fleets/{id}/archives/1");

    // The first read starts the seal; it ends sealed, listing every file of the version.
    let sealed = until(&node, &archive, |v| v["state"] != "sealing");
    assert_eq!(sealed["state"], "sealed", "{sealed}");
    let files: Vec<String> = sealed["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap().to_owned()).collect();
    assert!(files.contains(&"manifest.json".to_owned()) && files.len() > 1, "{sealed}");

    // One file's upload fails: the others are kept, the failure is said.
    let url = |f: &str, bad: bool| format!("{base}/{}{f}", if bad { "bad/" } else { "" });
    let body = |files: &[(String, bool)]| json!({"files": files.iter().map(|(f, bad)| json!({"path": f, "url": url(f, *bad)})).collect::<Vec<_>>()});
    let blobs: Vec<String> = files.iter().filter(|f| *f != "manifest.json").cloned().collect();
    let first: Vec<(String, bool)> = blobs.iter().enumerate().map(|(i, f)| (f.clone(), i == 0)).collect();
    let (status, v) = node.post(&format!("{archive}/upload"), &body(&first));
    assert_eq!(status, 202, "{v}");
    let failed = until(&node, &archive, |v| v["upload"]["error"].is_string() || v["upload"]["state"] == "failed");
    assert!(failed["upload"]["error"].is_string(), "{failed}");
    assert_eq!(objects.lock().unwrap().len(), blobs.len() - 1);
    // Resumed with what is missing, and the manifest last.
    let rest = vec![(blobs[0].clone(), false), ("manifest.json".to_owned(), false)];
    let (status, v) = node.post(&format!("{archive}/upload"), &body(&rest));
    assert_eq!(status, 202, "{v}");
    until(&node, &archive, |v| objects.lock().unwrap().len() == files.len() && v["upload"]["error"].is_null());
    for f in &files {
        assert_eq!(objects.lock().unwrap()[&format!("/{f}")], std::fs::read(version.join(f)).unwrap(), "{f}");
    }

    // Refused: an archive the node does not keep, a source that is not a number, files not a list.
    assert_eq!(node.get(&format!("/fleets/{id}/archives/7")).0, 404);
    assert_eq!(node.get(&format!("/fleets/{id}/archives/x")).0, 404);
    assert_eq!(node.post(&format!("{archive}/upload"), &json!({"files": "x"})).0, 400);
    assert_eq!(node.post(&format!("{archive}/upload"), &json!({})).0, 400);
}

#[test]
fn a_copy_confirmed_stored_is_recorded_and_there_is_no_restore_route() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1);
    save(&node, &id, &work, 1);
    let (status, storage) = node.get(&format!("/fleets/{id}/storage"));
    assert_eq!((status, &storage["fleet_id"], &storage["tier"]), (200, &json!(id), &json!("hot")), "{storage}");

    let stored = format!("/fleets/{id}/archives/1/stored");
    assert_eq!(node.post(&format!("/fleets/{id}/archives/7/stored"), &json!({})).0, 404);
    assert_eq!(node.post(&stored, &json!({"bytes": "many"})).0, 400);
    assert_eq!(node.post(&stored, &json!({"other": 1})).0, 400);
    let (status, v) = node.post(&stored, &json!({"bytes": 10, "files": 3}));
    assert_eq!((status, &v["source"], &v["bytes"]), (200, &json!("1"), &json!(10)), "{v}");
    assert!(v["confirmed_at"].is_number(), "{v}");

    // A saved run is not restored onto its node: the route is gone.
    let (status, v) = node.post(&format!("/fleets/{id}/archives/1/restore"), &json!({"files": []}));
    assert_eq!(status, 404, "{v}");
}
