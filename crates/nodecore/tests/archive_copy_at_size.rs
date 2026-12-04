//! An archive copy at size: a version folder of a few hundred blobs and tens of MB, as
//! the control plane offers it (whole PUTs for small files, multipart for large ones).
//! Recorded: every request (key, length, md5), the parts per file, the upload record,
//! how many PUTs were in flight at once, and what `copying` reports until when.
#[path = "support/object_store.rs"]
mod object_store;

use md5::{Digest, Md5};
use nodecore::archive_copy as c;
use serde_json::json;
use sha2::Sha256;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, path::Path};

const PART: u64 = nodecore::presigned::MIN_PART as u64;

fn version(at: &Path) -> Vec<(String, u64)> {
    let mut blobs: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..300u64 {
        // 290 small files (1 to 60 KB) and 10 large ones (3 to 12 MB).
        let size = if i % 30 == 29 { (3 + i / 30) * 1024 * 1024 + i } else { 1024 + (i * 7919) % 60_000 };
        let data: Vec<u8> = (0..size).map(|n| ((n * 31 + i * 17) % 251) as u8).collect();
        blobs.push((format!("{:x}", Sha256::digest(&data)), data));
    }
    blobs.sort();
    let files: Vec<_> = blobs.iter().enumerate()
        .map(|(i, (sha, b))| json!({"path": format!("f{i:03}"), "mode": 420, "size": b.len(), "sha256": sha, "data": [[i, 0, b.len()]]})).collect();
    let manifest = json!({"format": "multiplet-dataset/v1", "files": files,
        "blobs": blobs.iter().map(|(sha, b)| json!({"sha256": sha, "size": b.len()})).collect::<Vec<_>>()});
    fs::create_dir_all(at.join("blobs")).unwrap();
    fs::write(at.join("manifest.json"), kernel::json::canonical_text(&manifest).unwrap()).unwrap();
    for (sha, b) in &blobs {
        fs::write(at.join("blobs").join(sha), b).unwrap();
    }
    blobs.iter().map(|(sha, b)| (sha.clone(), b.len() as u64)).collect()
}

#[test]
fn an_archive_copy_at_size_puts_what_the_control_plane_offers() {
    let root = tempfile::tempdir().unwrap();
    let control = root.path().join("control");
    let archive = root.path().join("archive/1");
    fs::create_dir_all(&control).unwrap();
    let blobs = version(&archive);
    let total: u64 = blobs.iter().map(|b| b.1).sum();

    let deadline = Instant::now() + Duration::from_secs(120);
    let sealed = loop {
        let st = shim::status(&control, &archive);
        if st.state != c::SealState::Sealing { break st; }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(sealed.state, c::SealState::Sealed, "{sealed:?}");
    let files = sealed.files.clone().unwrap();
    assert_eq!((files.len(), sealed.bytes.unwrap()), (301, 87_530_661));

    let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (n2, m2) = (now.clone(), most.clone());
    let store = object_store::serve(move |r| {
        let k = n2.fetch_add(1, SeqCst) + 1;
        m2.fetch_max(k, SeqCst);
        std::thread::sleep(Duration::from_millis(5));
        n2.fetch_sub(1, SeqCst);
        Some((200, vec![("ETag", format!("\"{:x}\"", Md5::digest(&r.body)))], vec![]))
    });
    // The control plane's offer: a single PUT up to a part, else parts of PART bytes.
    let offer: Vec<_> = files.iter().map(|f| {
        if f.size <= PART {
            json!({"path": f.path, "url": store.url(&format!("/{}", f.path))})
        } else {
            let parts: Vec<_> = (1..=f.size.div_ceil(PART)).map(|n| json!({"part_number": n,
                "url": store.url(&format!("/{}?partNumber={n}&uploadId=u-{}", f.path, f.path))})).collect();
            json!({"path": f.path, "upload_id": format!("u-{}", f.path), "part_size": PART, "parts": parts})
        }
    }).collect();
    let offer = serde_json::from_value::<Vec<c::UploadFile>>(json!(offer)).unwrap();
    assert!(!c::copying(&control, "fleet"));
    let started = Instant::now();
    shim::upload(&control, &archive, &offer);
    assert!(c::copying(&control, "fleet"), "copying from the moment the upload is accepted");
    let done = loop {
        let copying = c::copying(&control, "fleet");
        let st = shim::status(&control, &archive);
        if st.upload.finished_at.is_some() {
            // finished_at is written just before the copy lets go of the fleet
            let mut waited = 0;
            while c::copying(&control, "fleet") { waited += 1; std::thread::sleep(Duration::from_millis(1)); assert!(waited < 2000); }
            eprintln!("copying while finished_at set: {copying}, let go within {waited} ms");
            break st;
        }
        assert!(copying || !st.upload.active);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(done.upload.error, None);
    assert_eq!(done.upload.bytes, sealed.bytes.unwrap());
    let mut seen: Vec<_> = store.requests().into_iter()
        .map(|r| format!("{} {} {} {:x}", r.method, r.path, r.body.len(), Md5::digest(&r.body))).collect();
    seen.sort();
    let mut digest = Md5::new();
    for line in &seen { digest.update(line.as_bytes()); digest.update(b"\n"); }
    let multipart = seen.iter().filter(|l| l.contains("partNumber")).count();
    assert_eq!((seen.len(), multipart, format!("{:x}", digest.finalize())), (312, 19, "0841a7d3911da09d576227cfc8e25087".to_string()));
    assert_eq!({ let mut s: Vec<_> = seen.iter().filter(|l| l.contains("partNumber")).map(|l| l.split(' ').nth(2).unwrap().parse::<u64>().unwrap()).collect(); s.sort(); s.dedup(); s }, [89, 239, 1048695, 1048845, 2097301, 2097451, 3145907, 4194513, 5242880]);
    eprintln!("most in flight {} of {} units, {:.2} s, blob bytes {total}", most.load(SeqCst), seen.len(), started.elapsed().as_secs_f64());
    let record: serde_json::Value = serde_json::from_slice(&fs::read(control.join("archive-copies/fleet-1.json")).unwrap()).unwrap();
    let files_rec = record["files"].as_object().unwrap();
    let parts_rec: usize = files_rec.values().map(|f| f["parts"].as_object().unwrap().len()).sum();
    let whole = files_rec.values().filter(|f| f["etag"].is_string()).count();
    eprintln!("record files {} whole {whole} parts {parts_rec} keys {:?}", files_rec.len(), record.as_object().unwrap().keys().collect::<Vec<_>>());
    // what the record holds must account for every request
    assert_eq!(whole + parts_rec, seen.len());
    assert_eq!(seen.len(), files.iter().map(|f| if f.size <= PART { 1 } else { f.size.div_ceil(PART) as usize }).sum::<usize>());
}

mod shim {
    use nodecore::archive_copy as c;
    use std::path::Path;
    pub fn status(control: &Path, archive: &Path) -> c::CopyStatus {
        c::status(control, "fleet", 1, archive).unwrap()
    }
    pub fn upload(control: &Path, archive: &Path, files: &[c::UploadFile]) {
        c::upload(control, "fleet", 1, archive, files, None).unwrap()
    }
}
