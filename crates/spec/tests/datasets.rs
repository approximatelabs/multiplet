use multiplet_spec::{datasets::*, inputs::sha};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    io::{self, Cursor, Read},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

fn checked(m: Value) -> Value {
    check(&m, false, None, None).unwrap()
}

fn zstd_compress(data: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(data, 0).unwrap()
}

#[derive(Default)]
struct Blobs {
    data: Mutex<HashMap<String, Vec<u8>>>,
    decodes: AtomicUsize,
}

impl Blobs {
    fn put(&self, sha: String, data: Vec<u8>) {
        self.data.lock().unwrap().insert(sha, data);
    }
}

impl OpenBlob for Blobs {
    fn open_blob(&self, sha: &str) -> multiplet_spec::Result<Box<dyn SeekRead>> {
        Ok(Box::new(Cursor::new(self.data.lock().unwrap()[sha].clone())))
    }
    fn decompressor<'a>(&self, source: Box<dyn Read + 'a>) -> io::Result<Box<dyn Read + 'a>> {
        self.decodes.fetch_add(1, Ordering::Relaxed);
        Ok(decompressor(source))
    }
}

#[test]
fn test_a_run_version_reads_through_the_reader_and_detects_tampering() {
    let a_bytes = b"hello\n";
    let b_bytes = vec![b'x'; 100];
    let a_zstd = zstd_compress(a_bytes);
    let b_zstd = zstd_compress(&b_bytes);
    let mut blob = Vec::new();
    blob.extend_from_slice(&a_zstd);
    let b_off = blob.len();
    blob.extend_from_slice(&b_zstd);
    let blob_sha = sha(&blob);

    let manifest = checked(json!({
        "format": "multiplet-dataset/v2",
        "kind": "run",
        "blobs": [{"sha256": blob_sha, "size": blob.len()}],
        "files": [
            {"path": "shared/a.txt", "size": a_bytes.len(), "mode": 0o600, "sha256": sha(a_bytes), "data": [[0, 0, a_zstd.len(), "zstd"]]},
            {"path": "shared/b.txt", "size": b_bytes.len(), "mode": 0o755, "sha256": sha(&b_bytes), "data": [[0, b_off, b_zstd.len(), "zstd"]]},
            {"path": "shared/gone", "kind": "deleted", "mode": 0},
            {"path": "shared/link", "kind": "symlink", "target": "a.txt"},
            {"path": "shared/opaque", "kind": "opaque", "mode": 0o755},
            {"path": "shared/opaque/x", "kind": "special", "mode": 0o644}
        ]
    }));
    let blobs = Blobs::default();
    blobs.put(blob_sha, blob);
    let r = Reader::new(manifest.clone(), blobs, true).unwrap();

    assert_eq!(r.read_path("shared/a.txt", None).unwrap(), a_bytes);
    assert_eq!(
        r.read(&r.require("shared/b.txt").unwrap(), Some(10))
            .unwrap(),
        b"xxxxxxxxxx"
    );
    assert_eq!(r.children("shared").unwrap().len(), 5);
    assert_eq!(r.stat("shared").unwrap().unwrap()["size"], 106);

    // Corrupting the expected sha256 fails on read with DataError.
    let mut bad = manifest.clone();
    bad["files"][0]["sha256"] = json!("0".repeat(64));
    let r = Reader::new(checked(bad), r.open_blob, true).unwrap();
    let err = r.read_path("shared/a.txt", None).unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("sha256"));
}

#[test]
fn test_a_range_of_a_file_reads_only_the_extents_it_is_in() {
    let a = vec![b'A'; 1000];
    let b_raw = vec![b'B'; 1000];
    let c = vec![b'C'; 1000];
    let d = vec![b'D'; 1000];
    let a_z = zstd_compress(&a);
    let c_z = zstd_compress(&c);
    let d_z = zstd_compress(&d);

    let mut blob = Vec::new();
    let off0 = 0;
    blob.extend_from_slice(&a_z);
    let off1 = blob.len();
    blob.extend_from_slice(&b_raw);
    let off2 = blob.len();
    blob.extend_from_slice(&c_z);
    let off3 = blob.len();
    blob.extend_from_slice(&d_z);

    let mut whole = Vec::new();
    whole.extend_from_slice(&a);
    whole.extend_from_slice(&b_raw);
    whole.extend_from_slice(&c);
    whole.extend_from_slice(&d);

    let blob_sha = sha(&blob);
    let manifest = checked(json!({
        "format": "multiplet-dataset/v2",
        "kind": "run",
        "blobs": [{"sha256": blob_sha, "size": blob.len()}],
        "files": [{
            "path": "volumes/shared/big",
            "size": whole.len(),
            "mode": 0o644,
            "sha256": sha(&whole),
            "data": [
                [0, off0, a_z.len(), "zstd"],
                [0, off1, b_raw.len()],
                [0, off2, c_z.len(), "zstd"],
                [0, off3, d_z.len(), "zstd"]
            ]
        }]
    }));
    let blobs = Blobs::default();
    blobs.put(blob_sha, blob);
    let r = Reader::new(manifest, blobs, true).unwrap();
    let entry = r.require("volumes/shared/big").unwrap();

    for (off, len) in [
        (0, 4000),
        (0, 10),
        (990, 20),
        (1500, 100),
        (1990, 1020),
        (2999, 2),
        (3500, 10000),
        (4000, 10),
        (10, 0),
    ] {
        let got = r.read_range(&entry, off as u64, len as u64).unwrap();
        assert_eq!(got, whole[off.min(whole.len())..(off + len).min(whole.len())]);
    }

    // Reading inside the uncompressed B extent does not invoke the zstd decompressor.
    r.open_blob.decodes.store(0, Ordering::Relaxed);
    assert_eq!(r.read_range(&entry, 1200, 50).unwrap(), vec![b'B'; 50]);
    assert_eq!(r.open_blob.decodes.load(Ordering::Relaxed), 0);
}

#[test]
fn test_a_large_version_is_kept_in_parts_each_pinned_and_checked() {
    let payload = b"same bytes\n";
    let payload_sha = sha(payload);
    let blobs = Blobs::default();
    blobs.put(payload_sha.clone(), payload.to_vec());

    let mut entries_json = vec![serde_json::json!({
        "path": ".multiplet/run.json",
        "size": payload.len(),
        "mode": 0o644,
        "sha256": payload_sha,
        "data": [[0, 0, payload.len()]]
    })];
    for idx in 0..12 {
        entries_json.push(serde_json::json!({
            "path": format!("d/{idx:05}"),
            "size": payload.len(),
            "mode": 0o644,
            "sha256": payload_sha,
            "data": [[0, 0, payload.len()]]
        }));
    }
    let blob = serde_json::json!({"sha256": payload_sha, "size": payload.len()});

    let mut stored_shas = Vec::new();
    let mut record = |digest: &str, data: &[u8]| {
        stored_shas.push(digest.to_string());
        blobs.put(digest.to_string(), data.to_vec());
        Ok(())
    };
    let m = with_part_limits(
        &serde_json::json!({"format": "multiplet-dataset/v2"}),
        entries_json.clone(),
        vec![blob],
        &mut record,
        3,
        5,
    )
    .unwrap();
    assert!(m.get("files").is_none());
    assert_eq!(stored_shas.len(), 4);
    assert_eq!(totals(&m), (serde_json::json!(13), serde_json::json!(143)));

    let r = Reader::new(m.clone(), blobs, true).unwrap();
    let paths: Vec<_> = r
        .entries("d")
        .map(|v| v.unwrap()["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(paths, (0..12).map(|n| format!("d/{n:05}")).collect::<Vec<_>>());
    assert_eq!(r.read_path("d/00007", None).unwrap(), payload);
    assert_eq!(r.entry("d/00100").unwrap(), None);

    // Tampering with a stored part blob is caught by sha256 verification.
    r.open_blob.put(
        stored_shas[1].clone(),
        frame_part(&entries_json[1..5]).unwrap(),
    );
    let r = Reader::new(m.clone(), r.open_blob, true).unwrap();
    let err = r.entry("d/00001").unwrap_err();
    assert_eq!(err.kind, "DataError");
    assert!(err.message.contains("sha256"));

    // Contiguous part ranges and max_files limits are enforced.
    let mut bad = m.clone();
    bad["parts"][0]["from"] = serde_json::json!("a");
    assert_eq!(check(&bad, false, None, None).unwrap_err().kind, "SpecError");
    assert_eq!(check(&m, false, None, Some(5)).unwrap_err().kind, "SpecError");
}

fn listing(rows: &[(&str, &str, Vec<u8>)]) -> (Vec<PlanFile>, HashMap<String, FileHash>) {
    let mut files = vec![];
    let mut hashes = HashMap::new();
    for (rel, full, data) in rows {
        files.push(PlanFile { path: rel.to_string(), source: PathBuf::from(full), size: data.len() as u64, mode: 420 });
        let mut hasher = Hasher::new(data.len());
        hasher.update(data);
        hashes.insert(rel.to_string(), hasher.result());
    }
    (files, hashes)
}

#[test]
fn test_a_plan_can_read_through_any_reader() {
    let rows = [("a", "obj:a", b"alpha".to_vec()), ("b/c", "obj:b/c", b"bravo".repeat(3)), ("d", "obj:d", b"alpha".to_vec())];
    let (files, hashes) = listing(&rows);
    let mut reads = vec![];
    let mut read = |full: &Path, off: u64, n: u64| {
        let handle = full.to_str().unwrap().to_string();
        reads.push(handle.clone());
        let data = &rows.iter().find(|r| r.1 == handle).unwrap().2;
        Ok(data[off as usize..(off + n) as usize].to_vec())
    };
    let planned = plan(&files, &hashes, &mut PackCache::new(), &mut read).unwrap();
    let m = &planned.manifest;
    assert_eq!(m["files"][0]["sha256"], sha(b"alpha"));
    let blob = &m["blobs"][0];
    assert_eq!(
        read_segments(&planned.sources[blob["sha256"].as_str().unwrap()], 0, blob["size"].as_u64().unwrap(), &mut read).unwrap(),
        b"alphabravobravobravo"
    );
    assert!(reads.contains(&"obj:b/c".to_owned()));
    let err = plan(&files, &hashes, &mut PackCache::new(), &mut |_: &Path, _, _| Ok(vec![])).unwrap_err();
    assert_eq!(err.kind, "IoError");
    assert!(err.message.contains("changed after it was hashed"));
}

fn tmp() -> tempfile::TempDir {
    match std::env::var("CARGO_TARGET_DIR") {
        Ok(dir) => tempfile::tempdir_in(dir).unwrap(),
        Err(_) => tempfile::tempdir().unwrap(),
    }
}

#[test]
fn test_a_hasher_cuts_pieces_as_hash_file_does() {
    let root = tmp();
    let p = root.path().join("file");
    std::fs::write(&p, b"0123456789").unwrap();
    let mut h = Hasher::with_max_blob(10, 4);
    for block in [&b"012"[..], b"3456", b"789"] {
        h.update(block);
    }
    let expected = hash_file_with(&p, Hasher::with_max_blob(10, 4)).unwrap();
    assert_eq!(h.result(), expected);
    assert_eq!(expected.pieces.unwrap().len(), 3);
}

#[test]
fn test_the_same_tree_plans_to_the_same_version_wherever_it_is() {
    fn planned(dir: &Path) -> Planned {
        fn walk(dir: &Path, paths: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), paths);
                } else {
                    paths.push(entry.path());
                }
            }
        }
        std::fs::create_dir(dir.join("d")).unwrap();
        for (name, data) in [("x", b"one"), ("d/y", b"two"), ("z", b"one")] {
            std::fs::write(dir.join(name), data).unwrap();
        }
        let mut paths = vec![];
        walk(dir, &mut paths);
        paths.sort();
        let mut files = vec![];
        let mut hashes = HashMap::new();
        for path in paths {
            let rel = path.strip_prefix(dir).unwrap().to_str().unwrap().to_string();
            let size = path.metadata().unwrap().len();
            hashes.insert(rel.clone(), hash_file(&path, size as usize).unwrap());
            files.push(PlanFile { path: rel, source: path, size, mode: 0o644 });
        }
        plan(&files, &hashes, &mut PackCache::new(), &mut LocalReader).unwrap()
    }
    let a = tmp();
    let b = tmp();
    let ma = planned(a.path());
    let mb = planned(b.path());
    assert_eq!(digest(&ma.manifest), digest(&mb.manifest));
    let blobs = ma.manifest["blobs"].as_array().unwrap();
    assert_eq!(blobs.len(), 1);
    assert_eq!(
        read_segments(&ma.sources[blobs[0]["sha256"].as_str().unwrap()], 0, 6, &mut LocalReader).unwrap(),
        b"twoone"
    );
}

#[test]
fn test_zstd_extent_decoding_concatenation_and_corruption() {
    let payload = b"a tree with leaves";
    let frame = zstd_compress(payload);

    // Empty and valid single/concatenated frames decode cleanly.
    assert_eq!(decode_extent(&[], true).unwrap(), b"");
    assert_eq!(decode_extent(&frame, true).unwrap(), payload);
    let mut doubled = frame.clone();
    doubled.extend_from_slice(&frame);
    let mut expected_doubled = payload.to_vec();
    expected_doubled.extend_from_slice(payload);
    assert_eq!(decode_extent(&doubled, true).unwrap(), expected_doubled);

    // Invalid magic / garbage trailing byte fails with DataError.
    for bad in [b"x".as_slice(), b"wrong!"] {
        assert_eq!(decode_extent(bad, true).unwrap_err().kind, "DataError");
    }
    let mut trailing = frame.clone();
    trailing.push(b'x');
    assert_eq!(decode_extent(&trailing, true).unwrap_err().kind, "DataError");

    // Bit-flipped header/payload bytes are rejected with DataError (checksum/framing).
    let mut flipped = frame.clone();
    flipped[0] ^= 0xff;
    assert_eq!(decode_extent(&flipped, true).unwrap_err().kind, "DataError");
}

#[test]
fn validated_entries_keep_wire_order_and_both_extent_forms() {
    let digest = "a".repeat(64);
    let manifest = checked(json!({
        "format": FORMAT_V2, "kind": RUN, "blobs": [{"size": 5, "sha256": digest}],
        "files": [
            {"data": [[0, 0, 2], [0, 2, 3, "zstd"]], "stored": 8, "sha256": digest,
             "mode": 420, "size": 100, "path": "a", "mtime": -1, "kind": "sparse"},
            {"target": "a", "kind": "symlink", "path": "b"}
        ]
    }));
    let entry = &manifest["files"][0];
    assert_eq!(entry.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["path", "kind", "mode", "mtime", "size", "stored", "sha256", "data"]);
    assert_eq!(manifest["files"][1].to_string(), r#"{"path":"b","kind":"symlink","target":"a"}"#);
    for raw in entry["data"].as_array().unwrap() {
        let extent = Extent::parse(raw, 1).unwrap();
        assert_eq!(serde_json::to_string(&extent).unwrap(), raw.to_string());
    }
}
