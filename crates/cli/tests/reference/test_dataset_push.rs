use super::*;
use crate::support::{bytes, ok, status, Stub};
use multiplet_spec::datasets as fmt;

/// A temporary folder `src` holding `files` (name, bytes).
fn folder(files: &[(&str, Vec<u8>)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("src");
    fs::create_dir(&root).unwrap();
    for (name, data) in files {
        fs::write(root.join(name), data).unwrap();
    }
    (dir, root)
}

/// The plan of the folder `root` with 70-byte packs.
fn plan_of(root: &Path) -> fmt::Planned {
    let files = dataset::walk(root).unwrap();
    let hashes = files.iter().map(|f| (f.name.to_str().unwrap().to_owned(), fmt::hash_file(&f.source, f.size as usize).unwrap())).collect();
    let rows: Vec<fmt::PlanFile> = files
        .iter()
        .map(|f| fmt::PlanFile { path: f.name.to_str().unwrap().into(), source: f.source.clone(), size: f.size, mode: f.mode })
        .collect();
    let mut read = |p: &Path, o, l| fmt::read_file(p, o, l);
    fmt::plan_with_limits(&rows, &hashes, &mut fmt::PackCache::new(), &mut read, fmt::SMALL as u64, 70, fmt::MAX_BLOB as u64).unwrap()
}

#[test]
fn test_packs_split_at_the_pack_size_and_identical_files_are_stored_once() {
    let (_dir, root) = folder(&(0..5u8).map(|n| (["f0", "f1", "f2", "f3", "f4"][n as usize], vec![65 + n % 3; 30])).collect::<Vec<_>>());
    let planned = plan_of(&root);
    let m = &planned.manifest;
    let sizes: Vec<&Value> = m["blobs"].as_array().unwrap().iter().map(|b| &b["size"]).collect();
    assert_eq!(sizes, [&json!(60), &json!(30)]);
    let data: Vec<&Value> = m["files"].as_array().unwrap().iter().map(|f| &f["data"]).collect();
    assert_eq!(json!(data), json!([[[0, 0, 30]], [[0, 30, 30]], [[1, 0, 30]], [[0, 0, 30]], [[0, 30, 30]]]));
    let segments = &planned.sources[m["blobs"][0]["sha256"].as_str().unwrap()];
    let mut read = |p: &Path, o, l| fmt::read_file(p, o, l);
    assert_eq!(fmt::read_segments(segments, 0, 60, &mut read).unwrap(), [vec![b'A'; 30], vec![b'B'; 30]].concat())
}

#[test]
fn test_validate_and_run_ask_again_while_a_seed_source_is_fetched() {
    let bad = |errs: Vec<&str>| json!({"valid": false, "errors": errs});
    let fetch = "storage.shared.seed: still fetching git https://x (21 s so far)";
    let valid = json!({"valid": true, "errors": []});
    let other = bad(vec!["still fetching x", "spec.agents: bad"]);
    let made = json!({"fleet_id": "f"});
    for (answers, want, tries) in [
        (vec![ok(bad(vec![fetch])), ok(valid.clone())], valid, 2),
        (vec![ok(other.clone())], other, 1),
        (vec![status(400, bad(vec!["storage.shared.seed: still fetching x"])), ok(made.clone())], made, 2),
    ] {
        let stub = Stub::new(answers);
        let c = Client::new(&stub.url, TOKEN).unwrap();
        assert_eq!(fleetfile::until_fetched(&c, "/fleets", &json!({}), 0.).unwrap(), want);
        assert_eq!(stub.seen().len(), tries)
    }
    let stub = Stub::new(vec![status(400, json!("spec is not valid"))]);
    let c = Client::new(&stub.url, TOKEN).unwrap();
    assert_eq!(fleetfile::until_fetched(&c, "/fleets", &json!({}), 0.).unwrap_err().class, "ClientError")
}

#[test]
fn planner_repacks_when_file_size_changes() {
    let files: Vec<_> = (0..5u8).map(|n| (["f0", "f1", "f2", "f3", "f4"][n as usize], vec![65 + n % 3; if n == 1 { 31 } else { 30 }])).collect();
    let (_dir, root) = folder(&files);
    let manifest = plan_of(&root).manifest;
    // f0 (30) + f1 (31) = 61 in blob 0; f2 (30) + f4 (30) = 60 in blob 1; f3 deduplicates to f0.
    let sizes: Vec<&Value> = manifest["blobs"].as_array().unwrap().iter().map(|b| &b["size"]).collect();
    assert_eq!(sizes, [&json!(61), &json!(60)]);
    let entries = manifest["files"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0]["data"], entries[3]["data"]);
    assert_ne!(entries[1]["data"], entries[4]["data"]);
}

/// A push sends the parts the server asks for: after an interrupted push, only the rest.
#[test]
fn interrupted_push_resumes_with_only_missing_blobs() {
    let (_dir, root) = folder(&[("a", vec![b'A'; 50])]);
    let planned = plan_of(&root);
    let blobs = planned.manifest["blobs"].as_array().unwrap();
    assert_eq!(blobs.len(), 1);
    let sha = blobs[0]["sha256"].clone();
    let missing = [dataset::MissingBlob { sha256: sha.as_str().unwrap().into(), size: 50 }];
    let upload = |urls: Value, answers| {
        let stub = Stub::serve({
            let answers = std::sync::Mutex::new(std::collections::VecDeque::from(answers));
            move |s| match (s.method.as_str(), s.path()) {
                ("POST", "/v1/uploads") => {
                    let urls = serde_json::to_string(&urls).unwrap().replace("STUB", &s.base);
                    Some(ok(json!({"upload_id": "u1", "sha256": s.json()["sha256"], "state": "uploading", "parts": 2, "urls": serde_json::from_str::<Value>(&urls).unwrap()})))
                }
                _ => answers.lock().unwrap().pop_front(),
            }
        });
        let c = Client::new(&stub.url, TOKEN).unwrap();
        (dataset::upload(&c, &missing, &planned, 1), stub)
    };
    let part = |n: i32, offset: i32, url: &str| json!({"part_number": n, "offset": offset, "length": 25, "url": url});

    // The first push stops at part 2 (its URL cannot be used); part 1 was stored.
    let (first, stub) = upload(json!([part(1, 0, "STUB/part1"), part(2, 25, "ftp://store.test/part2")]), vec![bytes(200, b"")]);
    assert!(first.is_err());
    let puts: Vec<_> = stub.seen().into_iter().filter(|s| s.method == "PUT").map(|s| (s.target, s.body)).collect();
    assert_eq!(puts, [("/part1".to_owned(), vec![b'A'; 25])]);

    // The server now lists only part 2: only part 2 is sent, then the upload completes.
    let (second, stub) = upload(json!([part(2, 25, "STUB/part2")]), vec![bytes(200, b""), ok(json!({"state": "verified"}))]);
    assert_eq!(second.unwrap(), 25);
    let sent: Vec<_> = stub.seen().into_iter().map(|s| format!("{} {}", s.method, s.target)).collect();
    assert_eq!(sent, ["POST /v1/uploads", "PUT /part2", "POST /v1/uploads/u1/complete"]);
}

#[test]
fn interrupted_download_resumes_from_partial_file() {
    use sha2::{Digest, Sha256};
    let full = b"0123456789abcdefghij";
    let digest = hex::encode(Sha256::digest(full));
    let stub = Stub::new(vec![bytes(206, &full[6..])]);
    let dir = tempfile::tempdir().unwrap();
    // A partial download from an earlier interrupted run.
    fs::write(dir.path().join(format!("{digest}.part")), &full[..6]).unwrap();
    let item = dataset::DownloadLink { size: Some(full.len().into()), url: Some(format!("{}/blob", stub.url)) };
    let resumed = dataset::download_blob(&digest, &item, dir.path(), |_| unreachable!()).unwrap();
    assert_eq!(resumed, full.len() as u64 - 6);
    assert_eq!(fs::read(dir.path().join(&digest)).unwrap(), full);
    assert_eq!(stub.seen()[0].header("Range"), Some("bytes=6-"));
}

#[test]
fn pull_target_refuses_symlink_in_destination() {
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/tmp", dir.path().join("escape")).unwrap();
    let err = dataset::target(dir.path(), "escape/file.txt").unwrap_err();
    assert_eq!((err.class.as_str(), err.code), ("ClientError", 2));
    assert!(err.message.contains("symlink"), "{}", err.message);
}

#[test]
fn push_accepts_extended_missing_rows_and_starts_all_uploads_before_checking_offsets() {
    let home = crate::support::Home::new();
    home.write("src/a", b"hello");
    let stub = Stub::serve(|s| Some(match s.path() {
        "/v1/datasets" => ok(json!({})),
        "/v1/datasets/small/versions" => {
            let mut blob = s.json()["manifest"]["blobs"][0].clone();
            blob["extra"] = json!(true);
            ok(json!({"digest":"d".repeat(64), "missing":[blob,blob]}))
        }
        "/v1/uploads" => ok(json!({"state":"uploading","upload_id":"u","urls":[
            {"offset":-1,"length":1,"url":"unused"}
        ]})),
        _ => status(400, json!({"error":"unexpected transfer"})),
    }));
    let run = home.run(&stub.url, &["dataset", "push", "src", "--name", "small"]);
    assert_ne!(run.code, 0);
    assert!(run.stderr.contains("a byte offset must not be negative"), "{run:?}");
    assert_eq!(stub.seen().iter().filter(|s| s.path() == "/v1/uploads").count(), 2);
}
