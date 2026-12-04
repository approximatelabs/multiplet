//! Exports and dataset pulls on a real node, against a local object store: an export packs a
//! volume (or a file of it) in the background, belongs to its fleet, uploads in parts and
//! resumes the parts that failed; a dataset version is pulled, verified, kept read-only and
//! reused, a corrupt one is refused, and the cache evicts what no fleet pins.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use state::{serial, TestNode};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A local object store: GET answers what is stored at a path, PUT stores its body there and
/// answers an ETag; a path under `/bad/` fails with 500. Every request it saw, in order.
#[derive(Clone)]
struct Store {
    base: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

fn store() -> Store {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::default();
    let held = objects.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let held = held.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut start = String::new();
                reader.read_line(&mut start).unwrap();
                let mut parts = start.split_whitespace();
                let (method, path) = (parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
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
                let (status, extra, data) = if path.starts_with("/bad/") {
                    (500, String::new(), vec![])
                } else if method == "PUT" {
                    let etag = format!("\"{:x}\"", Sha256::digest(&body));
                    held.lock().unwrap().insert(path, body);
                    (200, format!("ETag: {etag}\r\n"), vec![])
                } else {
                    match held.lock().unwrap().get(&path) {
                        Some(data) => (200, String::new(), data.clone()),
                        None => (404, String::new(), vec![]),
                    }
                };
                let head = format!("HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", data.len());
                let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(&data));
            });
        }
    });
    Store { base, objects }
}

impl Store {
    fn put(&self, path: &str, data: Vec<u8>) -> String {
        self.objects.lock().unwrap().insert(path.into(), data);
        format!("{}{path}", self.base)
    }
    fn get(&self, path: &str) -> Option<Vec<u8>> {
        self.objects.lock().unwrap().get(path).cloned()
    }
}

/// A running fleet with writable volumes `storage`: its id and run folder.
fn running(node: &TestNode, n: u8, storage: Value) -> (String, PathBuf) {
    let mut file = state::fleet_file(1);
    file["spec"]["storage"] = storage;
    let id = format!("0190aaaa-0000-7000-8000-0000000000{n:02x}");
    let body = json!({"request_id": format!("0190bbbb-0000-7000-8000-0000000000{n:02x}"), "fleet_id": id,
                      "lifetime_s": 600, "spec": file});
    let (status, v) = node.post("/fleets", &body);
    assert_eq!(status, 202, "{v}");
    node.run(&id);
    let work = node.root.join("projects").join(&id);
    (id, work)
}

fn eid(n: u64) -> String {
    format!("018f1234-1234-7000-8000-{n:012x}")
}
/// Poll `GET path` until `done` holds of its answer. The minute is a hang guard: packing and
/// uploading run in the background and take what a loaded machine gives them.
fn until(node: &TestNode, path: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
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

/// Deterministic bytes that do not compress.
fn blob(len: usize) -> Vec<u8> {
    let mut block = Sha256::digest(b"n");
    let mut bytes = Vec::with_capacity(len + 2048);
    while bytes.len() < len {
        block = Sha256::digest(block);
        for _ in 0..64 {
            bytes.extend(&block);
        }
    }
    bytes.truncate(len);
    bytes
}

/// The names in an uploaded tar bundle, in order, with each file's bytes.
fn members(bundle: &[u8]) -> Vec<(String, u32, Option<Vec<u8>>)> {
    let mut out = vec![];
    for entry in tar::Archive::new(bundle).entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_str().unwrap().trim_end_matches('/').to_owned();
        let mode = entry.header().mode().unwrap();
        let data = entry.header().entry_type().is_file().then(|| {
            let mut buf = vec![];
            entry.read_to_end(&mut buf).unwrap();
            buf
        });
        out.push((path, mode, data));
    }
    out.sort();
    out
}

#[test]
fn an_export_packs_in_the_background_belongs_to_its_fleet_and_uploads_in_parts() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let objects = store();
    let (id, work) = running(&node, 1, json!({"shared": {}}));
    let (other, _) = running(&node, 2, json!({"shared": {}}));
    let src = work.join("volumes/shared");
    fs::create_dir_all(src.join("results/deep")).unwrap();
    fs::write(src.join("results/deep/a.txt"), "hello").unwrap();
    fs::write(src.join("results/big.bin"), blob(12 << 20)).unwrap();
    fs::write(src.join("results/run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(src.join("results/run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&node.root, src.join("results/escape")).unwrap();
    let fifo = std::ffi::CString::new(src.join("results/pipe").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let exports = format!("/fleets/{id}/exports");

    // Refused before anything is staged: a symlink or a path through one, a source that is not a
    // volume's name (a run version), a volume the fleet does not have, a snapshot that is not a
    // flag, an export id that is not a UUID, unknown fields.
    for (body, status) in [(json!({"export_id": eid(10), "path": "results/escape"}), 400),
                           (json!({"export_id": eid(11), "path": "results/escape/etc"}), 400),
                           (json!({"export_id": eid(12), "path": "results/pipe"}), 400),
                           (json!({"export_id": eid(13), "source": "1"}), 400),
                           (json!({"export_id": eid(14), "source": "nope"}), 404),
                           (json!({"export_id": eid(15), "snapshot": "yes"}), 400),
                           (json!({"export_id": "e1"}), 400),
                           (json!({"export_id": eid(16), "bogus": 1}), 400)] {
        let (s, v) = node.post(&exports, &body);
        assert_eq!(s, status, "{body}: {v}");
    }
    assert_eq!(node.get(&format!("{exports}/{}", eid(10))).0, 404);

    // A subtree: packed in the background, the symlink and the FIFO skipped.
    let one = eid(1);
    let (s, v) = node.post(&exports, &json!({"export_id": one, "path": "results"}));
    assert_eq!((s, v["export_id"].as_str()), (202, Some(one.as_str())), "{v}");
    assert!(matches!(v["state"].as_str(), Some("packing" | "packed")), "{v}");
    let packed = until(&node, &format!("{exports}/{one}"), |v| v["state"] != "packing");
    assert_eq!((packed["state"].as_str(), packed["kind"].as_str(), &packed["skipped"]), (Some("packed"), Some("tar"), &json!(2)), "{packed}");
    // Posted again it is the same export.
    let (s, again) = node.post(&exports, &json!({"export_id": one, "path": "results"}));
    assert_eq!((s, &again["sha256"]), (202, &packed["sha256"]));

    // Another fleet neither sees, deletes nor reuses it.
    assert_eq!(node.get(&format!("/fleets/{other}/exports/{one}")).0, 404);
    assert_eq!(node.send("DELETE", &format!("/fleets/{other}/exports/{one}"), "", None).0, 404);
    assert_eq!(node.post(&format!("/fleets/{other}/exports"), &json!({"export_id": one})).0, 409);

    // Uploaded in three parts; one that fails is said, and only the missing ones are sent again.
    let parts = |paths: &[(u64, &str)]| json!({"part_size": 5_242_880, "parts": paths.iter()
        .map(|(n, p)| json!({"part_number": n, "url": format!("{}{p}", objects.base)})).collect::<Vec<_>>()});
    let upload = format!("{exports}/{one}/upload");
    // An upload is over when its export is no longer "uploading": its error is written last,
    // and its claim released after that (a second upload posted before is not started).
    let uploaded = || until(&node, &format!("{exports}/{one}"), |v| v["state"] != "uploading");
    let (s, v) = node.post(&upload, &parts(&[(1, "/up/1"), (2, "/bad/2"), (3, "/bad/3")]));
    assert_eq!(s, 202, "{v}");
    let partial = uploaded();
    assert!(partial["upload_error"].is_string(), "{partial}");
    assert_eq!(partial["parts"].as_object().unwrap().len(), 1, "{partial}");
    let (s, v) = node.post(&upload, &parts(&[(2, "/up/2"), (3, "/up/3")]));
    assert_eq!(s, 202, "{v}");
    let done = uploaded();
    assert_eq!(done["parts"].as_object().unwrap().len(), 3, "{done}");
    assert!(done["upload_error"].is_null(), "{done}");
    let bundle: Vec<u8> = (1..=3).flat_map(|n| objects.get(&format!("/up/{n}")).unwrap()).collect();
    assert_eq!(format!("{:x}", Sha256::digest(&bundle)), packed["sha256"].as_str().unwrap());
    // Packed from the live tree a file is 0644 (only a snapshot keeps the executable bit).
    let names: Vec<(String, u32)> = members(&bundle).into_iter().map(|(n, mode, _)| (n, mode)).collect();
    assert_eq!(names, [("big.bin".into(), 0o644), ("deep".into(), 0o755), ("deep/a.txt".into(), 0o644), ("run.sh".into(), 0o644)]);
    // More parts than an upload may have, or no part size, are refused.
    assert_eq!(node.post(&upload, &json!({"part_size": 5_242_880})).0, 400);
    let many: Vec<Value> = (1..=10001).map(|n| json!({"part_number": n, "url": "http://x/"})).collect();
    assert_eq!(node.post(&upload, &json!({"part_size": 5_242_880, "parts": many})).0, 400);

    // Deleted: the staged bundle goes, the volume stays.
    let (s, v, _) = node.send("DELETE", &format!("{exports}/{one}"), "", None);
    assert_eq!((s, v), (200, json!({"export_id": one, "removed": true})));
    assert_eq!(node.get(&format!("{exports}/{one}")).0, 404);
    assert!(src.join("results/big.bin").is_file());

    // One file of a volume is exported as a file; a snapshot of a plain directory packs it as it is.
    let (s, _) = node.post(&exports, &json!({"export_id": eid(2), "source": "shared", "path": "results/deep/a.txt"}));
    assert_eq!(s, 202);
    let file = until(&node, &format!("{exports}/{}", eid(2)), |v| v["state"] != "packing");
    assert_eq!((file["state"].as_str(), file["kind"].as_str()), (Some("packed"), Some("file")), "{file}");
    let (s, _) = node.post(&exports, &json!({"export_id": eid(3), "path": "results/deep", "snapshot": true}));
    assert_eq!(s, 202);
    let snap = until(&node, &format!("{exports}/{}", eid(3)), |v| v["state"] != "packing");
    assert_eq!(snap["state"], "packed", "{snap}");
}

#[test]
fn a_fleet_keeps_its_last_staged_exports_and_another_fleets_are_left_alone() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, json!({"shared": {}}));
    let (other, other_work) = running(&node, 2, json!({"shared": {}}));
    fs::write(work.join("volumes/shared/a.txt"), "a").unwrap();
    fs::write(other_work.join("volumes/shared/b.txt"), "b").unwrap();
    let export = |fleet: &str, n: u64| {
        let (s, v) = node.post(&format!("/fleets/{fleet}/exports"), &json!({"export_id": eid(n)}));
        assert_eq!(s, 202, "{v}");
        until(&node, &format!("/fleets/{fleet}/exports/{}", eid(n)), |v| v["state"] == "packed");
    };
    export(&other, 20);
    for n in 1..=6 {
        export(&id, n);
    }
    assert_eq!(node.get(&format!("/fleets/{other}/exports/{}", eid(20))).0, 200);
    let kept: Vec<u64> = (1..=6).filter(|n| node.get(&format!("/fleets/{id}/exports/{}", eid(*n))).0 == 200).collect();
    assert_eq!(kept, [3, 4, 5, 6]);
}

/// A dataset version of `files` in the store: its digest and the pull request's body.
fn dataset(objects: &Store, files: &[(&str, &[u8])]) -> (String, Value) {
    let (mut blobs, mut entries, mut pulls) = (vec![], vec![], vec![]);
    for (i, (path, data)) in files.iter().enumerate() {
        let sha = format!("{:x}", Sha256::digest(data));
        let url = objects.put(&format!("/blobs/{sha}"), data.to_vec());
        blobs.push(json!({"sha256": sha, "size": data.len()}));
        entries.push(json!({"path": path, "size": data.len(), "mode": 0o644, "sha256": sha, "data": [[i, 0, data.len()]]}));
        pulls.push(json!({"sha256": sha, "size": data.len(), "url": url}));
    }
    let manifest = json!({"format": "multiplet-dataset/v1", "blobs": blobs, "files": entries});
    let digest = multiplet_spec::datasets::digest(&manifest);
    let bytes = kernel::json::canonical_text(&manifest).unwrap().into_bytes();
    let size = bytes.len();
    let url = objects.put(&format!("/manifests/{digest}"), bytes);
    (digest, json!({"manifest": {"url": url, "size": size}, "blobs": pulls}))
}

fn pull(node: &TestNode, digest: &str, body: &Value) -> (u16, Value) {
    node.post(&format!("/datasets/{digest}/pull"), body)
}

/// Ask for the version, then wait until it is no longer being pulled: its status.
fn pulled(node: &TestNode, digest: &str, body: &Value) -> Value {
    let (status, v) = pull(node, digest, body);
    assert_eq!(status, 200, "{v}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = nodecore::datasets::status(&node.root, digest).unwrap();
        let v = serde_json::to_value(now).unwrap();
        if v["state"] != "pulling" {
            return v;
        }
        assert!(Instant::now() < deadline, "{v}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_dataset_version_is_pulled_once_kept_read_only_and_a_corrupt_one_is_refused() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let objects = store();
    let (digest, body) = dataset(&objects, &[("docs/a.txt", b"alpha"), ("docs/b.txt", b"bravo")]);
    let (status, first) = pull(&node, &digest, &body);
    assert_eq!(status, 200, "{first}");
    assert!(matches!(first["state"].as_str(), Some("pulling" | "ready")), "{first}");
    let ready = pulled(&node, &digest, &body);
    assert_eq!((ready["state"].as_str(), &ready["files"]), (Some("ready"), &json!(2)), "{ready}");
    let version = node.root.join("datasets").join(&digest);
    assert_eq!(fs::read(version.join("docs/a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::metadata(version.join("docs/a.txt")).unwrap().permissions().mode() & 0o777, 0o444);
    assert_eq!(fs::metadata(version.join("docs")).unwrap().permissions().mode() & 0o777, 0o555);
    // Held already: ready at once, nothing fetched again.
    objects.objects.lock().unwrap().clear();
    assert_eq!(pull(&node, &digest, &body).1["state"], "ready");

    // Refused: a digest that is not one, a body that is not a pull request, unknown parameters.
    assert_eq!(pull(&node, "not-a-sha256", &body).0, 400);
    assert_eq!(pull(&node, &digest, &json!({"manifest": "x"})).0, 400);
    assert_eq!(node.send("POST", &format!("/datasets/{digest}/pull"), "x=1", Some(&body)).0, 400);

    // A blob whose bytes do not match fails the pull and leaves no version.
    let (bad, bad_body) = dataset(&objects, &[("a.txt", b"expected")]);
    let sha = bad_body["blobs"][0]["sha256"].as_str().unwrap().to_owned();
    objects.put(&format!("/blobs/{sha}"), b"tampered".to_vec());
    let failed = pulled(&node, &bad, &bad_body);
    assert_eq!(failed["state"], "failed", "{failed}");
    assert!(!node.root.join("datasets").join(&bad).exists());
}

#[test]
fn the_dataset_cache_makes_room_by_evicting_versions_no_fleet_pins() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let objects = store();
    let (one, one_body) = dataset(&objects, &[("shared.bin", b"shared-payload"), ("v1.txt", b"one")]);
    let (two, two_body) = dataset(&objects, &[("shared.bin", b"shared-payload"), ("v2.txt", b"two")]);
    assert_eq!(pulled(&node, &one, &one_body)["state"], "ready");
    assert_eq!(pulled(&node, &two, &two_body)["state"], "ready");
    let (a, b) = (node.root.join("datasets").join(&one), node.root.join("datasets").join(&two));
    fs::File::open(&a).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(100)).unwrap();
    fs::File::open(&b).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(200)).unwrap();
    // Asked for over an hour ago: only the pins hold them.
    for digest in [&one, &two] {
        let asked = node.root.join("datasets/.reserved").join(digest);
        fs::File::options().write(true).open(asked).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(300)).unwrap();
    }
    multiplet_config::set_thread(multiplet_config::config_with(json!({"datasets.cache_bytes": 30})));
    let pinned = std::collections::BTreeSet::from([one.clone()]);
    nodecore::datasets::make_room(&node.root, 10, &move || Ok(pinned.clone()), None, None).unwrap();
    assert!(a.exists(), "a pinned version is never evicted");
    assert!(!b.exists(), "the version no fleet pins makes room");
}