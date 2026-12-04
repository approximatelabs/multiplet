//! The requests a node sends to presigned object-store URLs, pinned against a stub store on
//! a loopback socket: method, path, the headers that matter and the body bytes.
#[path = "support/object_store.rs"]
mod object_store;

use nodecore::presigned;
use sha2::{Digest, Sha256};
use std::fs;

#[test]
fn a_part_upload_puts_its_slice_of_the_file_and_returns_the_etag() {
    let store = object_store::serve(|r| match r.path.as_str() {
        "/ok?part=2" => Some((200, vec![("ETag", "\"e1\"".into())], b"<xml/>".to_vec())),
        "/no-etag" => Some((200, vec![], vec![])),
        _ => Some((403, vec![], b"denied".to_vec())),
    });
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), b"0123456789").unwrap();
    let mut seen = Vec::new();
    let mut paced = Vec::new();
    let etag = presigned::put_part(&store.url("/ok?part=2"), file.path(), 3, 4, 5.0,
        Some(&mut |b: &[u8]| Ok(seen.extend_from_slice(b))), Some(&mut |n| Ok(paced.push(n)))).unwrap();
    assert_eq!(etag, "\"e1\"");
    assert_eq!((seen.as_slice(), paced.as_slice()), (&b"3456"[..], &[4][..]));
    let put = &store.requests()[0];
    assert_eq!((put.method.as_str(), put.path.as_str()), ("PUT", "/ok?part=2"));
    assert_eq!(put.header("content-type"), Some("application/octet-stream"));
    assert_eq!(put.header("content-length"), Some("4"));
    assert_eq!(put.body, b"3456");

    let err = presigned::put_part(&store.url("/no-etag"), file.path(), 0, 1, 5.0, None, None)
        .unwrap_err();
    assert!(presigned::is_store_error(&err) && err.to_string().contains("no ETag"), "{err}");
    let err = presigned::put_part(&store.url("/gone"), file.path(), 0, 1, 5.0, None, None)
        .unwrap_err();
    assert!(presigned::url_refused(&err), "{err}");
    let err = presigned::put_part(&store.url("/ok?part=2"), file.path(), 8, 4, 5.0, None, None)
        .unwrap_err();
    assert!(err.to_string().contains("shorter than the part"), "{err}");
    assert_eq!(store.requests().len(), 3, "a part past the end is never sent");
}

#[test]
fn a_download_resumes_with_a_range_and_restarts_when_the_store_ignores_it() {
    let store = object_store::serve(|r| match (r.path.as_str(), r.header("range")) {
        ("/blob", None) => Some((200, vec![], b"abcdef".to_vec())),
        ("/blob", Some("bytes=2-")) => Some((206, vec![], b"cdef".to_vec())),
        ("/full", _) => Some((200, vec![], b"abcdef".to_vec())),
        ("/done", Some(_)) => Some((416, vec![], vec![])),
        ("/cut", _) => Some((200, vec![("Content-Length", "6".into())], b"abc".to_vec())),
        _ => Some((404, vec![], vec![])),
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blob");
    let digest = |path: &std::path::Path, url: &str, size: Option<i64>| {
        let mut hash = Sha256::new();
        let got = presigned::download(&store.url(url), path, size, 5.0,
            Some(&mut |b: &[u8]| Ok(hash.update(b))));
        got.map(|n| (n, format!("{:x}", hash.finalize())))
    };
    let whole = format!("{:x}", Sha256::digest(b"abcdef"));

    assert_eq!(digest(&path, "/blob", Some(6)).unwrap(), (6, whole.clone()));
    assert_eq!(digest(&path, "/blob", Some(6)).unwrap(), (6, whole.clone()), "complete: nothing sent");
    assert_eq!(store.requests().len(), 1);
    assert_eq!(store.requests()[0].header("range"), None);

    fs::write(&path, b"ab").unwrap();
    assert_eq!(digest(&path, "/blob", Some(6)).unwrap(), (6, whole.clone()));
    assert_eq!(store.requests()[1].header("range"), Some("bytes=2-"));
    assert_eq!(fs::read(&path).unwrap(), b"abcdef");

    fs::write(&path, b"ab").unwrap();
    let err = digest(&path, "/full", Some(6)).unwrap_err();
    assert!(err.to_string().contains("ignored Range"), "{err}");
    let got = presigned::download(&store.url("/full"), &path, Some(6), 5.0, None).unwrap();
    assert_eq!((got, fs::read(&path).unwrap()), (6, b"abcdef".to_vec()), "restarted from the first byte");

    fs::write(&path, b"abc").unwrap();
    assert_eq!(presigned::download(&store.url("/done"), &path, None, 5.0, None).unwrap(), 3);
    fs::write(&path, b"abcdefg").unwrap();
    assert!(digest(&path, "/blob", Some(6)).unwrap_err().to_string().contains("longer than the object"));

    fs::remove_file(&path).unwrap();
    let err = digest(&path, "/cut", Some(6)).unwrap_err();
    assert!(presigned::is_store_error(&err), "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"abc", "the bytes that came stay for a resume");
    let err = digest(&path, "/missing", Some(6)).unwrap_err();
    assert!(presigned::url_refused(&err), "{err}");
}

