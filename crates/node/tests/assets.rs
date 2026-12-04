//! Assets on a real node state: uploaded when their bytes match their digest, pulled from a
//! presigned URL (a local HTTP server) resuming a partial download, refused when the bytes do
//! not match, and an expired URL is a failure the caller retries.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use state::{serial, TestNode};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

/// A local object store: every GET answers `status` with `body` from the requested offset
/// (`Range: bytes=N-`); the Range headers it saw, in order.
struct ObjectStore {
    url: String,
    ranges: Arc<Mutex<Vec<Option<String>>>>,
}

fn serve(status: u16, body: Vec<u8>) -> ObjectStore {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/object", listener.local_addr().unwrap().port());
    let ranges = Arc::new(Mutex::new(vec![]));
    let seen = ranges.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = Some(v.trim().to_owned());
                }
            }
            seen.lock().unwrap().push(range.clone());
            let offset: usize = range.as_deref().and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok()).unwrap_or(0);
            let (status, data) = if status == 200 && offset > 0 { (206, &body[offset..]) } else { (status, &body[..]) };
            let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len());
            let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(data));
            let _ = reader.read(&mut [0; 1]);
        }
    });
    ObjectStore { url, ranges }
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn pull(node: &TestNode, sha: &str, url: &str, size: usize) -> (u16, Option<String>, Value) {
    let body = json!({"url": url, "size": size}).to_string();
    let (status, headers, data) = node::api::handle(&node.root, "POST", &format!("/node/v1/assets/{sha}/pull"), "", body.as_bytes(), "application/json").unwrap();
    (status, headers.get("Retry-After").cloned(), serde_json::from_slice(&data).unwrap())
}

#[test]
fn an_upload_is_kept_when_its_bytes_match_its_digest() {
    let _turn = serial();
    let node = TestNode::new();
    let data = b"#!/bin/sh\necho hello\n";
    let sha = digest(data);
    let put = |sha: &str| {
        let (status, _, body) = node::api::handle(&node.root, "PUT", &format!("/node/v1/assets/{sha}"), "", data, "application/octet-stream").unwrap();
        (status, serde_json::from_slice::<Value>(&body).unwrap())
    };
    assert_eq!(put(&sha), (200, json!({"sha256": sha, "size": data.len()})));
    assert_eq!(std::fs::read(node.root.join("assets").join(&sha)).unwrap(), data);
    let (status, v) = put(&"a".repeat(64));
    assert_eq!((status, v["error"]["message"].as_str()), (400, Some("asset body does not match its sha256")), "{v}");
    let (status, v) = put("not-a-digest");
    assert_eq!((status, v["error"]["message"].as_str()), (400, Some("asset path must be a sha256 hex digest")), "{v}");
}

#[test]
fn a_pull_resumes_a_partial_download_checks_the_digest_and_is_not_fetched_again() {
    let _turn = serial();
    let node = TestNode::new();
    let data: Vec<u8> = (0..256 * 1024).map(|i| (i * 7 % 251) as u8).collect();
    let sha = digest(&data);
    let store = serve(200, data.clone());
    let path = node.root.join("assets").join(&sha);
    let partial = path.with_file_name(format!(".{sha}.partial"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&partial, &data[..64 * 1024]).unwrap();

    let (status, _, reply) = pull(&node, &sha, &store.url, data.len());
    assert_eq!(status, 200, "{reply}");
    assert_eq!((reply["sha256"].as_str(), reply["size"].as_u64()), (Some(sha.as_str()), Some(data.len() as u64)));
    assert_eq!(*store.ranges.lock().unwrap(), vec![Some(format!("bytes={}-", 64 * 1024))]);
    assert!(!partial.exists());
    assert_eq!(std::fs::read(&path).unwrap(), data);
    // Held already: answered without another request.
    assert_eq!(pull(&node, &sha, &store.url, data.len()).0, 200);
    assert_eq!(store.ranges.lock().unwrap().len(), 1);
}

#[test]
fn bytes_that_do_not_match_are_refused_and_an_expired_url_is_retried() {
    let _turn = serial();
    let node = TestNode::new();
    let sha = "ab".repeat(32);
    let store = serve(200, b"not those bytes".to_vec());
    let (status, _, reply) = pull(&node, &sha, &store.url, 15);
    assert_eq!((status, reply["error"]["code"].as_str()), (400, Some("bad_request")), "{reply}");
    assert!(!node.root.join("assets").join(&sha).exists());

    let sha = "cd".repeat(32);
    let store = serve(403, b"<Error><Code>AccessDenied</Code></Error>".to_vec());
    let (status, retry, reply) = pull(&node, &sha, &store.url, 1);
    assert_eq!((status, reply["error"]["code"].as_str(), retry.as_deref()), (503, Some("unavailable"), Some("5")), "{reply}");
    assert!(!node.root.join("assets").join(&sha).exists());
}
