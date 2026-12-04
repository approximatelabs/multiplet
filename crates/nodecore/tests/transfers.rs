#[path = "support/object_store.rs"]
mod object_store;

use hostbase::filetree::LocalTree;
use nodecore::transfers as t;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const ID: &str = "00000000-0000-0000-0000-000000000001";


#[test]
fn test_resumable_download_verifies_checksum_and_preserves_partial_on_error() {
    let sha = format!("{:x}", Sha256::digest(b"abc"));
    let store = object_store::serve(|r| match r.path.as_str() {
        "/ok" => Some((200, vec![], b"abc".to_vec())),
        "/bad" => Some((200, vec![], b"bad".to_vec())),
        "/short" => Some((200, vec![], b"a".to_vec())),
        _ => Some((200, vec![("Content-Length", "3".into())], b"ab".to_vec())),
    });

    // Valid download publishes the file and verifies SHA-256.
    let d = tempfile::tempdir().unwrap();
    assert_eq!(t::pull(d.path(), &sha, &store.url("/ok"), 3).unwrap(), 3);
    assert_eq!(fs::read(d.path().join(&sha)).unwrap(), b"abc");

    // Corrupt digest is rejected and not published.
    let d = tempfile::tempdir().unwrap();
    assert!(t::pull(d.path(), &sha, &store.url("/bad"), 3).is_err());
    assert!(!d.path().join(&sha).exists());

    // Short read is rejected.
    let d = tempfile::tempdir().unwrap();
    assert!(t::pull(d.path(), &sha, &store.url("/short"), 3).is_err());
    assert!(!d.path().join(&sha).exists());

    // Interrupted download leaves partial bytes for resume without publishing final blob.
    let d = tempfile::tempdir().unwrap();
    let err = t::pull(d.path(), &sha, &store.url("/cut"), 3).unwrap_err();
    assert!(err.to_string().contains("resumable"), "{err}");
    assert!(!d.path().join(&sha).exists());
    assert_eq!(fs::read(d.path().join(format!(".{sha}.partial"))).unwrap(), b"ab");
}

#[test]
fn an_empty_asset_can_be_pulled() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = format!("{:x}", Sha256::digest([]));
    let bytes = t::pull(tmp.path(), &sha, "http://127.0.0.1:9", 0).unwrap();
    assert_eq!(bytes, 0);
    assert_eq!(fs::read(tmp.path().join(sha)).unwrap(), b"");
}

#[test]
fn an_interrupted_pack_leaves_the_export_retryable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report.txt"), "report").unwrap();
    let begin = || t::start(root, ID, "f", Box::new(LocalTree { root: source.clone() }), &[], None, "report", true, None);
    begin().unwrap();
    assert_eq!(settled(root, ID)["state"], "packed");

    // A node that stopped mid-pack left its record packing and no worker.
    let path = t::_dir(root, ID).unwrap().join("export.json");
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["state"] = "packing".into();
    fs::write(&path, record.to_string()).unwrap();
    let view = t::status(root, ID, "f").unwrap().unwrap();
    assert_eq!(view.state, t::ExportState::Interrupted);
    assert!(t::status(root, ID, "another fleet").unwrap().is_none());
    begin().unwrap();
    assert_eq!(settled(root, ID)["state"], "packed");
}

#[test]
fn test_holes_are_not_staged_past_the_exports_bound() {
    let scratch = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = tempfile::tempdir_in(scratch).unwrap();
    let root = d.path();
    let src = root.join("sparse-source");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("small.txt"), b"kept").unwrap();
    File::create(src.join("hole"))
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    for (i, lim) in [4, 65].into_iter().enumerate() {
        let id = format!("00000000-0000-0000-0000-{i:012x}");
        t::start(
            root,
            &id,
            "f",
            Box::new(LocalTree { root: src.clone() }),
            &[],
            None,
            "x",
            false,
            Some(lim << 20),
        )
        .unwrap();
        let view = settled(root, &id);
        if i == 0 {
            assert_eq!(view["state"], "failed");
            assert!(view["error"]
                .as_str()
                .unwrap()
                .contains("larger than its fleet's disk limit allows"));
            assert!(!t::_dir(root, &id).unwrap().join("bundle.tar").exists())
        } else {
            assert_eq!(view["state"], "packed")
        }
    }
}

fn deep_export(root: &Path) -> PathBuf {
    let mut leaf = PathBuf::new();
    let shared = root.join("shared");
    fs::create_dir(&shared).unwrap();
    for _ in 0..1100 {
        leaf.push("d");
        fs::create_dir(shared.join(&leaf)).unwrap();
    }
    leaf.push("leaf.txt");
    fs::write(shared.join(&leaf), b"deep").unwrap();
    leaf
}

#[test]
fn test_an_export_bundle_reaches_the_bottom() {
    let tmp = tempfile::tempdir().unwrap();
    let leaf = deep_export(tmp.path());
    let mut writer = t::_Hashing::new(Vec::new(), None);
    let mut archive = tar::Builder::new(&mut writer);
    let mut counts = t::Counts::default();
    t::_add_tree(
        &mut archive,
        &LocalTree { root: tmp.path().into() },
        &["shared".into()],
        "",
        &mut counts,
        false,
    )
    .unwrap();
    archive.into_inner().unwrap();
    assert_eq!(counts, t::Counts { skipped: 0, files: 1 });
    let mut tar = tar::Archive::new(writer.stream.as_slice());
    let mut count = 0;
    let mut content = Vec::new();
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        assert_eq!(entry.header().uid().unwrap(), 0);
        assert_eq!(entry.header().gid().unwrap(), 0);
        count += 1;
        if entry.path().unwrap() == leaf {
            entry.read_to_end(&mut content).unwrap();
        }
    }
    assert_eq!(count, 1101);
    assert_eq!(content, b"deep");
}

#[test]
fn test_a_snapshot_clone_makes_every_level() {
    let tmp = tempfile::tempdir().unwrap();
    let leaf = deep_export(tmp.path());
    let target = tmp.path().join("snapshot");
    fs::create_dir(&target).unwrap();
    let result = t::_clone_tree(
        &LocalTree { root: tmp.path().into() },
        &["shared".into()],
        &target,
        &mut t::Counts::default(),
    );
    let cloned = match result {
        Ok(()) => true,
        Err(e) if e.class == "NoClone" => false,
        Err(e) => panic!("{}: {e}", e.class),
    };
    let final_dir = File::open(target.join(leaf.parent().unwrap())).unwrap();
    assert!(final_dir.metadata().unwrap().is_dir());
    if cloned {
        assert_eq!(fs::metadata(target.join(leaf)).unwrap().len(), 4);
    }
}

/// The export once its worker is done with it.
fn settled(root: &Path, id: &str) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let view = t::status(root, id, "f").unwrap().unwrap();
        if !matches!(view.state, t::ExportState::Packing | t::ExportState::Uploading) {
            return serde_json::to_value(view).unwrap();
        }
        assert!(std::time::Instant::now() < deadline, "the export never settled");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn an_upload_puts_each_part_of_the_bundle_and_records_its_etag() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let src = root.join("upload-source");
    fs::create_dir(&src).unwrap();
    let data: Vec<u8> = (0..6u32 << 20).map(|i| (i % 251) as u8).collect();
    fs::write(src.join("data.bin"), &data).unwrap();
    t::start(root, ID, "f", Box::new(LocalTree { root: src }), &[], None, "x", false, None).unwrap();
    let packed = settled(root, ID);
    assert_eq!(packed["state"], "packed");
    let size = packed["size"].as_u64().unwrap();

    let store = object_store::serve(|r| match r.path.as_str() {
        "/b?partNumber=2" => Some((500, vec![], b"busy".to_vec())),
        p => Some((200, vec![("ETag", format!("\"{}\"", &p[p.len() - 1..]))], vec![])),
    });
    let part = 5u64 << 20;
    let parts = |n: &[u64]| n.iter().map(|&n| t::UploadPart { part_number: n, url: store.url(&format!("/b?partNumber={n}")) }).collect();
    let small = t::upload(root, ID, "f", 1 << 20, parts(&[1]));
    assert!(small.unwrap_err().to_string().contains("part_size is too small"));
    t::upload(root, ID, "f", part, parts(&[1, 2])).unwrap();
    let uploaded = settled(root, ID);
    assert_eq!(uploaded["parts"], serde_json::json!({"1": "\"1\""}));
    assert!(uploaded["upload_error"].as_str().unwrap().contains("500"), "{uploaded}");

    let bundle = fs::read(t::_dir(root, ID).unwrap().join("bundle.tar")).unwrap();
    let mut puts = store.requests();
    puts.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(puts.len(), 2);
    assert!(puts.iter().all(|r| r.method == "PUT" && r.header("content-type") == Some("application/octet-stream")));
    assert_eq!(puts[0].body, bundle[..part as usize]);
    assert_eq!(puts[1].body, bundle[part as usize..]);
    assert_eq!(bundle.len() as u64, size);
}
