mod common;

use multiplet_spec::{datasets::*, errors::*, inputs::sha};
use serde_json::json;
use std::{
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone)]
struct FaultyStore {
    blob: Vec<u8>,
    ops: Arc<AtomicUsize>,
    opens: Arc<AtomicUsize>,
    closes: Arc<AtomicUsize>,
    fail_at: Option<usize>,
}

impl FaultyStore {
    fn new(blob: Vec<u8>, fail_at: Option<usize>) -> Self {
        Self {
            blob,
            ops: Default::default(),
            opens: Default::default(),
            closes: Default::default(),
            fail_at,
        }
    }
    fn step(&self) -> io::Result<()> {
        let n = self.ops.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fail_at == Some(n) {
            Err(io::Error::other("injected"))
        } else {
            Ok(())
        }
    }
}

struct TraceFile(FaultyStore, Cursor<Vec<u8>>);
impl Read for TraceFile {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.step()?;
        self.1.read(b)
    }
}
impl Seek for TraceFile {
    fn seek(&mut self, how: SeekFrom) -> io::Result<u64> {
        self.0.step()?;
        self.1.seek(how)
    }
}

fn io_err(e: io::Error) -> Error {
    Error::new("IoError", e.to_string())
}

impl OpenBlob for FaultyStore {
    fn open_blob(&self, _: &str) -> Result<Box<dyn SeekRead>> {
        self.step().map_err(io_err)?;
        self.opens.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(TraceFile(self.clone(), Cursor::new(self.blob.clone()))))
    }
    fn close_blob(&self, _: Box<dyn SeekRead>) -> Result<()> {
        self.closes.fetch_add(1, Ordering::Relaxed);
        self.step().map_err(io_err)
    }
}

struct TraceSink(FaultyStore, Vec<u8>);
impl Write for TraceSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.step()?;
        self.1.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[test]
fn a_limited_read_checks_only_the_extents_it_reaches() {
    let store = FaultyStore::new(b"x".to_vec(), None);
    let manifest = json!({"blobs": [{"sha256": sha(b"x"), "size": 1}], "files": []});
    let reader = Reader::new(manifest, store.clone(), true).unwrap();
    let entry = json!({"data": [[0, 0, 1], []]});
    assert_eq!(reader.read(&entry, Some(1)).unwrap(), b"x");
    assert_eq!(reader.read(&entry, Some(0)).unwrap(), b"");
    assert_eq!(store.opens.load(Ordering::Relaxed), 2);
    let error = reader.read(&json!({"data": [[]]}), Some(0)).unwrap_err();
    assert_eq!(error.kind, "InvalidValue");
    assert_eq!(error.message, "expected at least 3 elements, got 0");
}

#[test]
fn test_reader_closes_blobs_on_every_injected_io_failure() {
    let data = b"abcd".to_vec();
    let digest = sha(&data);
    let manifest = check(
            &common::load_json_text(&format!(
            r#"{{
                "format": "multiplet-dataset/v1",
                "blobs": [{{"sha256": "{digest}", "size": 4}}],
                "files": [{{"path": "a", "size": 4, "mode": 420, "sha256": "{digest}", "data": [[0, 0, 2], [0, 2, 2]]}}]
            }}"#
        )),
            false,
            None,
            None,
        )
        .unwrap();

    // Baseline copy, range, contents, and sparse write succeed.
    let store = FaultyStore::new(data.clone(), None);
    let r = Reader::new(manifest.clone(), store.clone(), true).unwrap();
    let entry = r.require("a").unwrap();
    let mut sink = TraceSink(store.clone(), vec![]);
    r.copy(&entry, &mut sink).unwrap();
    assert_eq!(sink.1, b"abcd");
    assert_eq!(store.opens.load(Ordering::Relaxed), store.closes.load(Ordering::Relaxed));

    assert_eq!(r.read_range(&entry, 1, 3).unwrap(), b"bcd");
    assert_eq!(store.opens.load(Ordering::Relaxed), store.closes.load(Ordering::Relaxed));

    // Injecting a failure at every I/O step propagates IoError and never leaks open blobs.
    let total_ops = store.ops.load(Ordering::Relaxed);
    for fail_at in 1..=total_ops {
        let store = FaultyStore::new(data.clone(), Some(fail_at));
        let r = Reader::new(manifest.clone(), store.clone(), true).unwrap();
        let mut sink = TraceSink(store.clone(), vec![]);
        let _ = r.copy(&entry, &mut sink);
        assert_eq!(
            store.opens.load(Ordering::Relaxed),
            store.closes.load(Ordering::Relaxed),
            "blob handle leaked when copy failed at op {fail_at}"
        );

        let store = FaultyStore::new(data.clone(), Some(fail_at));
        let r = Reader::new(manifest.clone(), store.clone(), true).unwrap();
        let _ = r.read_range(&entry, 1, 3);
        assert_eq!(
            store.opens.load(Ordering::Relaxed),
            store.closes.load(Ordering::Relaxed),
            "blob handle leaked when read_range failed at op {fail_at}"
        );
    }

    // Sparse stream decoding zeroes holes and writes non-zero runs cleanly.
    let header = format!(
        "{{\"format\":\"{}\",\"size\":6,\"extents\":[[0,2],[4,2]]}}\n",
        SPARSE
    );
    let mut sparse_stream = header.into_bytes();
    sparse_stream.extend_from_slice(b"abcd");
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("upper.ext4");
    sparse_decode(&mut Cursor::new(&sparse_stream), &mut std::fs::File::create(&disk).unwrap()).unwrap();
    assert_eq!(std::fs::read(&disk).unwrap(), b"ab\0\0cd");

    // Negative / out-of-range sparse extent fails cleanly.
    let bad_sparse = format!(
        "{{\"format\":\"{}\",\"size\":4,\"extents\":[[-1,2]]}}\nxx",
        SPARSE
    );
    let error = sparse_decode(&mut Cursor::new(bad_sparse.as_bytes()), &mut tempfile::tempfile().unwrap()).unwrap_err();
    assert_eq!((error.kind, error.message.as_str()), ("IoError", "[Errno 22] Invalid argument"));

    // Non-array extents or extent entries (strings, objects) are rejected strictly.
    for bad in [
        format!("{{\"format\":\"{SPARSE}\",\"size\":4,\"extents\":\"01\"}}\n"),
        format!("{{\"format\":\"{SPARSE}\",\"size\":4,\"extents\":{{\"0\":1}}}}\n"),
        format!("{{\"format\":\"{SPARSE}\",\"size\":4,\"extents\":[\"01\"]}}\n"),
        format!("{{\"format\":\"{SPARSE}\",\"size\":4,\"extents\":[{{\"0\":1,\"2\":3}}]}}\n"),
    ] {
        let error = sparse_decode(&mut Cursor::new(bad.as_bytes()), &mut tempfile::tempfile().unwrap()).unwrap_err();
        assert_eq!(error.kind, "InvalidType", "expected InvalidType for {bad:?}, got {error:?}");
    }
}

#[test]
fn test_bounded_reads_and_corrupt_extent_refusals() {
    struct Tiny;
    impl OpenBlob for Tiny {
        fn open_blob(&self, _: &str) -> Result<Box<dyn SeekRead>> {
            Ok(Box::new(Cursor::new(b"x")))
        }
    }
    let manifest = common::load_json_text(
        r#"{
            "format": "multiplet-dataset/v2",
            "parts": [{"from": "", "to": null, "sha256": "0000000000000000000000000000000000000000000000000000000000000000", "size": 9223372036854775807, "files": 1, "bytes": 0}],
            "blobs": [{"sha256": "0000000000000000000000000000000000000000000000000000000000000000", "size": 9223372036854775807}]
        }"#,
    );
    let reader = Reader::new(manifest, Tiny, true).unwrap();
    let entry = |length: i64| json!({"data": [[0, 0, length]]});

    // A declared 4 MiB extent on a 1-byte blob must not pre-allocate 4 MiB.
    let (data, peak) = common::peak::measure(|| reader.read_range(&entry(4 << 20), 0, 4 << 20).unwrap());
    assert_eq!(data, b"x");
    assert!(peak < 1 << 20, "allocated {peak} bytes for a 1-byte blob");

    // Corrupt part sha256 fails with DataError.
    assert_eq!(reader.part(0).unwrap_err().kind, "DataError");

    // Negative extent length fails cleanly.
    assert_eq!(
        reader.contents(vec![entry(-1)]).next().unwrap().unwrap_err().kind,
        "DataError"
    );
}

#[test]
fn test_pack_rollover_and_retry_on_put_failure() {
    let stored: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Default::default();
    let fail_once = Arc::new(AtomicUsize::new(1));
    let mut put = |digest: &str, data: &[u8]| {
        if fail_once.fetch_sub(1, Ordering::Relaxed) == 1 {
            return Err(Error::new("IoError", "transient upload error"));
        }
        stored.lock().unwrap().push((digest.to_string(), data.to_vec()));
        Ok(())
    };
    let entries: Vec<serde_json::Value> = serde_json::from_str(
        r#"[
            {"path": "a", "size": 1, "mode": 420, "sha256": "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb", "data": [[0, 0, 1]]},
            {"path": "b", "size": 1, "mode": 420, "sha256": "3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d", "data": [[0, 0, 1]]}
        ]"#,
    )
    .unwrap();
    let blobs: Vec<serde_json::Value> = serde_json::from_str(
        r#"[{"sha256": "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb", "size": 1}]"#,
    )
    .unwrap();
    // First attempt fails cleanly; retrying succeeds.
    assert!(with_part_limits(
        &serde_json::json!({"format": "multiplet-dataset/v2"}),
        entries.clone(),
        blobs.clone(),
        &mut put,
        1,
        1,
    )
    .is_err());
    let m = with_part_limits(
        &serde_json::json!({"format": "multiplet-dataset/v2"}),
        entries,
        blobs,
        &mut put,
        1,
        1,
    )
    .unwrap();
    assert_eq!(m["parts"].as_array().unwrap().len(), 2);
    assert_eq!(stored.lock().unwrap().len(), 2);
}
