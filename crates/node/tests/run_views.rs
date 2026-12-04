//! A fleet's run views on a real node: the live run folder of a running fleet and the saved
//! versions of its stops, opened by the node's own viewer and answered through the API.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::io::Read;
use std::path::{Path, PathBuf};

/// A running fleet whose run folder holds a real recorded run: its id and run folder.
fn running(node: &TestNode, n: u8) -> (String, PathBuf) {
    let id = node.create_fleet(n, 1);
    node.run(&id);
    let work = node.root.join("projects").join(&id);
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../kernel/tests/data/contract9-run/.");
    assert!(std::process::Command::new("cp").arg("-r").arg(fixture).arg(&work).status().unwrap().success());
    (id, work)
}

/// `GET /fleets/{id}{rest}` with `accept_encoding`: status, headers, body.
fn view(node: &TestNode, id: &str, rest: &str, accept_encoding: &str) -> (u16, indexmap::IndexMap<String, String>, Vec<u8>) {
    let full = format!("/node/v1/fleets/{id}{rest}");
    let (path, query) = full.split_once('?').unwrap_or((&full, ""));
    node::api::handle_encoded(&node.root, "GET", path, query, b"", "", accept_encoding, "test").unwrap()
}

fn json_of(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(body)))
}

/// The run folder saved as version `n` where the node keeps its saved runs.
fn save(node: &TestNode, id: &str, work: &Path, n: u64) -> PathBuf {
    let out = node.root.join("run-archives").join(id).join(n.to_string());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    multiplet_archive::runpack::pack(work, &out, &Default::default(), &|| {},
        |w, root, agents, run, totals| multiplet_viewer::archive_analysis::analyze(w, root, agents, run, totals, &[])).unwrap();
    out
}

#[test]
fn a_running_fleets_view_is_its_live_run_and_bad_requests_are_refused() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, _) = running(&node, 1);
    let (status, _, body) = view(&node, &id, "/view", "");
    let sources = json_of(&body);
    assert_eq!(status, 200, "{sources}");
    assert_eq!((&sources["fleet_id"], &sources["default"], &sources["running"]), (&json!(id), &json!("live"), &json!(true)), "{sources}");
    assert_eq!(sources["sources"][0]["source"], "live");

    // The live run answered, gzipped for a caller that takes it.
    let (status, headers, body) = view(&node, &id, "/view/live/api/map/summary", "");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(headers["Content-Type"].starts_with("application/json"), "{headers:?}");
    let summary = json_of(&body);
    let (status, headers, gz) = view(&node, &id, "/view/default/api/map/summary", "gzip");
    assert_eq!(status, 200);
    if headers.get("Content-Encoding").is_some() {
        assert_eq!(headers["Content-Encoding"], "gzip");
        let mut raw = vec![];
        flate2::read::GzDecoder::new(gz.as_slice()).read_to_end(&mut raw).unwrap();
        assert_eq!(json_of(&raw), summary);
    } else {
        assert!(gz.len() <= 1024, "a large answer is gzipped for a caller that takes it");
        assert_eq!(json_of(&gz), summary);
    }

    // An unknown parameter is 400; a missing version, a traversing source, an unknown answer and
    // an unknown fleet are 404.
    let code = |rest: &str| {
        let (status, _, body) = view(&node, &id, rest, "");
        (status, json_of(&body)["error"]["code"].as_str().map(str::to_owned))
    };
    assert_eq!(code("/view/live/api/map/summary?bogus=1"), (400, Some("bad_request".into())));
    assert_eq!(code("/view?x=1"), (400, Some("bad_request".into())));
    assert_eq!(code("/view/7/api/map/summary").0, 404);
    assert_eq!(code("/view/..%2f..%2fetc/api/map/summary").0, 404);
    assert_eq!(code("/view/live/api/nothing").0, 404);
    let (status, _, _) = view(&node, "01a18999-e707-73a5-b39a-ff3b0e962600", "/view", "");
    assert_eq!(status, 404);
}

#[test]
fn a_saved_version_is_read_frozen_beside_the_live_run_and_an_incomplete_one_is_not_found() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 2);
    save(&node, &id, &work, 1);
    std::fs::create_dir_all(node.root.join("run-archives").join(&id).join("2")).unwrap();
    let (status, _, body) = view(&node, &id, "/view", "");
    let sources = json_of(&body);
    assert_eq!(status, 200, "{sources}");
    let names: Vec<&str> = sources["sources"].as_array().unwrap().iter().map(|s| s["source"].as_str().unwrap()).collect();
    assert_eq!(names, ["live", "1", "2"], "{sources}");
    assert_eq!(sources["sources"][1]["state"], "saved");
    assert_ne!(sources["sources"][2]["state"], "saved", "{sources}");
    let (status, _, saved) = view(&node, &id, "/view/1/api/map/summary", "");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&saved));
    assert_eq!(view(&node, &id, "/view/2/api/map/summary", "").0, 404);
    // The saved version answers as it was when the live run changes after it.
    std::fs::remove_dir_all(work.join("agents")).unwrap();
    std::fs::create_dir(work.join("agents")).unwrap();
    assert_eq!(view(&node, &id, "/view/1/api/map/summary", "").2, saved);
}

#[test]
fn a_run_that_cannot_be_opened_is_answered_without_the_cause() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, _) = running(&node, 3);
    // A saved version whose manifest is not one.
    let version = node.root.join("run-archives").join(&id).join("1");
    std::fs::create_dir_all(&version).unwrap();
    std::fs::write(version.join("manifest.json"), "{}").unwrap();
    let (status, _, body) = view(&node, &id, "/view/1/api/map/summary", "");
    let message = json_of(&body)["error"]["message"].as_str().unwrap_or_else(|| panic!("{status} {}", String::from_utf8_lossy(&body))).to_owned();
    assert_eq!((status, message.as_str()), (404, "the run cannot be opened on this node"));
}

#[test]
fn a_download_past_the_nodes_limit_is_refused() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 4);
    std::fs::create_dir_all(work.join("shared")).unwrap();
    std::fs::File::create(work.join("shared/big.bin")).unwrap().set_len(multiplet_config::get().viewer.download_max_bytes + 1).unwrap();
    let (status, _, body) = view(&node, &id, "/view/live/api/file?full=1&path=shared/big.bin", "");
    assert_eq!(status, 413, "{}", String::from_utf8_lossy(&body));
}
