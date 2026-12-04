//! A fleet's files on a real node: volume listings and file reads through the host
//! service's guest reads (confined to the exports, never following a symlink), and the
//! agents' transcripts and viewed images read from the run folder.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;

/// A running fleet of `agents` agents with volume `shared` (`scope` fleet or vm): its id and run folder.
fn running(node: &TestNode, n: u8, agents: u64, storage: Value) -> (String, PathBuf) {
    let mut file = state::fleet_file(agents);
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

/// `GET path?query`: status, error code (if any) and raw body with its headers.
fn read(node: &TestNode, path: &str, query: &str) -> (u16, Option<String>, Vec<u8>, indexmap::IndexMap<String, String>) {
    let (status, headers, body) = node::api::handle(&node.root, "GET", &format!("/node/v1{path}"), query, b"", "").unwrap();
    let code = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["error"]["code"].as_str().map(str::to_owned));
    (status, code, body, headers)
}

#[test]
fn files_are_listed_a_page_at_a_time_and_read_in_slices_never_through_a_symlink() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, 1, json!({"shared": {}}));
    let shared = work.join("volumes/shared");
    let outside = node.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret"), "secret").unwrap();
    fs::create_dir(shared.join("results")).unwrap();
    fs::write(shared.join("results/a.txt"), "hello world").unwrap();
    symlink(&outside, shared.join("escape")).unwrap();
    symlink(outside.join("secret"), shared.join("results/link.txt")).unwrap();
    symlink("/etc/passwd", shared.join("host")).unwrap();
    fs::create_dir(shared.join("deep")).unwrap();
    symlink("../../../", shared.join("deep/up")).unwrap();
    let fifo = std::ffi::CString::new(shared.join("fifo").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let files = format!("/fleets/{id}/files");
    let content = format!("/fleets/{id}/files/content");

    // The volume's top: symlinks listed as what they are, not followed.
    let (status, _, body, _) = read(&node, &files, "");
    let listing: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, 200, "{listing}");
    let kinds: Vec<(&str, &str)> = listing["items"].as_array().unwrap().iter()
        .map(|i| (i["name"].as_str().unwrap(), i["type"].as_str().unwrap())).collect();
    assert_eq!(kinds, [("deep", "dir"), ("escape", "symlink"), ("fifo", "other"), ("host", "symlink"), ("results", "dir")]);
    assert_eq!((&listing["path"], &listing["truncated"], &listing["next_cursor"]), (&json!(""), &json!(false), &Value::Null));

    // A slice of a file, with its size and offset.
    let (status, _, body, headers) = read(&node, &content, "path=results/a.txt&offset=6&length=3");
    assert_eq!((status, body.as_slice()), (200, &b"wor"[..]));
    assert_eq!((headers["X-Multiplet-File-Size"].as_str(), headers["X-Multiplet-Offset"].as_str()), ("11", "6"));
    assert_eq!(headers["Content-Type"], "application/octet-stream");

    // Traversal, absolute paths, symlinks and a FIFO are refused, listed or read.
    for q in ["path=../outside/secret", "path=results/../../outside", "path=..%2Foutside", "path=/etc/passwd",
              "path=escape/secret", "path=results/link.txt", "path=fifo", "path=host", "path=deep/up",
              "path=deep/up/etc/passwd"] {
        assert_eq!(read(&node, &files, q).1.as_deref(), Some("bad_request"), "list {q}");
        assert_eq!(read(&node, &content, q).1.as_deref(), Some("bad_request"), "read {q}");
    }
    // A directory is not a file, a read is at most 1 MiB, a missing file is 404.
    let (_, code, body, _) = read(&node, &content, "path=results");
    assert_eq!(code.as_deref(), Some("bad_request"));
    assert!(String::from_utf8_lossy(&body).contains("path is a dir, not a regular file"), "{}", String::from_utf8_lossy(&body));
    assert_eq!(read(&node, &content, "path=results/a.txt&length=1048577").1.as_deref(), Some("bad_request"));
    assert_eq!(read(&node, &content, "").1.as_deref(), Some("bad_request"));
    let (status, code, _, _) = read(&node, &content, "path=missing");
    assert_eq!((status, code.as_deref()), (404, Some("not_found")));
    assert_eq!(read(&node, &files, "path=missing").0, 404);
    assert_eq!(read(&node, &files, "bogus=1").1.as_deref(), Some("bad_request"));
    assert_eq!(read(&node, &files, "volume=other").0, 404);

    // A file the service cannot open is 400, not an internal fault.
    let locked = shared.join("results/locked.txt");
    fs::write(&locked, "x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0)).unwrap();
    if fs::read(&locked).is_err() {
        let (_, code, body, _) = read(&node, &content, "path=results/locked.txt");
        assert_eq!(code.as_deref(), Some("bad_request"), "{}", String::from_utf8_lossy(&body));
    }

    // More than a page of names: every name once, in order, by cursor.
    let many = shared.join("many");
    fs::create_dir(&many).unwrap();
    for i in 0..1005 {
        fs::File::create(many.join(format!("f{i:04}"))).unwrap();
    }
    let page = |q: &str| -> Value { serde_json::from_slice(&read(&node, &files, q).2).unwrap() };
    let first = page("path=many");
    assert_eq!((first["items"].as_array().unwrap().len(), &first["truncated"]), (1000, &json!(true)));
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(cursor, "f0999");
    let rest = page(&format!("path=many&cursor={cursor}"));
    let names: Vec<&str> = rest["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["f1000", "f1001", "f1002", "f1003", "f1004"]);
    assert_eq!((&rest["truncated"], &rest["next_cursor"]), (&json!(false), &Value::Null));
    assert_eq!(page("path=many&limit=2")["next_cursor"], "f0001");
}

#[test]
fn a_private_volume_shows_each_vm_apart_and_an_unknown_fleet_has_no_files() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 2, 2, json!({"shared": {"scope": "vm"}}));
    let vms = work.join("volumes/shared/vms");
    for vm in ["a-0000", "a-0001"] {
        fs::create_dir_all(vms.join(vm).join("results")).unwrap();
        fs::write(vms.join(vm).join("results/answer.txt"), format!("from {vm}")).unwrap();
    }
    symlink(vms.join("a-0001"), vms.join("a-0000/peer")).unwrap();
    let (status, _, body, _) = read(&node, &format!("/fleets/{id}/files"), "path=vms");
    let listing: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, 200, "{listing}");
    let names: Vec<&str> = listing["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["a-0000", "a-0001"]);
    let (status, _, body, _) = read(&node, &format!("/fleets/{id}/files/content"), "path=vms/a-0000/results/answer.txt");
    assert_eq!((status, body.as_slice()), (200, &b"from a-0000"[..]));
    let (_, code, _, _) = read(&node, &format!("/fleets/{id}/files/content"), "path=vms/a-0000/peer/results/answer.txt");
    assert_eq!(code.as_deref(), Some("bad_request"));

    assert_eq!(read(&node, "/fleets/0190aaaa-0000-7000-8000-0000000000ff/files", "").0, 404);
}

#[test]
fn a_transcript_is_bounded_names_a_known_agent_and_never_follows_a_symlink() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, 1, json!({}));
    let journal = work.join("agents/a-0000/journal.jsonl");
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    fs::write(&journal, "{\"input\":\"event\",\"name\":\"message\",\"payload\":{\"text\":\"start\"},\"clock_ms\":1}\n").unwrap();
    let transcript = format!("/fleets/{id}/agents/a-0000/transcript");
    let (status, _, body, _) = read(&node, &transcript, "tail_bytes=4096");
    let answer: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["agent_id"], "a-0000");
    assert_eq!(answer["items"].as_array().unwrap().len(), 1, "{answer}");
    for q in ["tail_bytes=70000", "tail_bytes=10", "bogus=1"] {
        assert_eq!(read(&node, &transcript, q).1.as_deref(), Some("bad_request"), "{q}");
    }
    for agent in ["nobody", "..%2F..%2Fx"] {
        let (status, code, _, _) = read(&node, &format!("/fleets/{id}/agents/{agent}/transcript"), "");
        assert_eq!((status, code.as_deref()), (404, Some("not_found")), "{agent}");
    }
    // A journal replaced by a symlink out of the run is read as empty, not followed.
    fs::remove_file(&journal).unwrap();
    let secret = node.root.join("secret.jsonl");
    fs::write(&secret, "{\"input\":\"event\",\"name\":\"message\",\"payload\":{\"text\":\"secret\"},\"clock_ms\":1}\n").unwrap();
    symlink(&secret, &journal).unwrap();
    let (status, _, body, _) = read(&node, &transcript, "");
    let answer: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((status, &answer["items"]), (200, &json!([])), "{answer}");
}

#[test]
fn a_viewed_image_is_served_from_its_result_and_symlinked_or_oversized_results_are_refused() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, 1, json!({}));
    let media = |task: &str| read(&node, &format!("/fleets/{id}/agents/a-0000/media/{task}"), "");
    let result = |task: u64| work.join("executions").join(nodecore::vm_exec::execution_key("a-0000", task)).join("result.json");
    // A task is a decimal number; a missing result is not found.
    assert_eq!(media("deadbeef").1.as_deref(), Some("invalid_media"));
    let (status, code, body, _) = media("1");
    assert_eq!((status, code.as_deref()), (404, Some("not_found")), "{}", String::from_utf8_lossy(&body));
    // A result that is a symlink out of the run is never followed.
    let secret = node.root.join("outside-secret");
    fs::write(&secret, r#"{"output":"secret"}"#).unwrap();
    fs::create_dir_all(result(1).parent().unwrap()).unwrap();
    symlink(&secret, result(1)).unwrap();
    let (status, _, body, _) = media("1");
    assert_eq!(status, 404, "{}", String::from_utf8_lossy(&body));
    assert!(!String::from_utf8_lossy(&body).contains("secret"));
    // An oversized (sparse) result is refused.
    fs::create_dir_all(result(2).parent().unwrap()).unwrap();
    fs::File::create(result(2)).unwrap().set_len(20 << 20).unwrap();
    let (status, code, body, _) = media("2");
    assert_eq!((status, code.as_deref()), (422, Some("invalid_media")), "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("exceeds byte limit"));
    // Unknown and traversing agent ids are 404.
    for agent in ["nobody", "..%2F..%2Fx"] {
        assert_eq!(read(&node, &format!("/fleets/{id}/agents/{agent}/media/1"), "").0, 404, "{agent}");
    }
}

#[test]
fn a_guarded_runs_answer_showing_an_internal_address_is_refused_and_reported() {
    let _turn = serial();
    let model_host = "100.65.2.3";
    let node = TestNode::with_platform(json!({"models": {"m": {"url": format!("http://{model_host}:30001")}}})).with_fleet_host();
    let (id, work) = running(&node, 1, 1, json!({"shared": {}}));
    let shared = work.join("volumes/shared");
    fs::write(shared.join("leak.txt"), format!("the model is at http://{model_host}:30001/v1\n")).unwrap();
    fs::write(shared.join("clean.txt"), "nothing to see\n").unwrap();
    let content = format!("/fleets/{id}/files/content");

    // Not guarded: the run's answers are as they are.
    assert_eq!(read(&node, &content, "path=leak.txt").0, 200);

    // Guarded: an answer that shows the address is refused (500 internal_address, the address
    // not repeated) and an incident names the route; a clean answer passes.
    fs::create_dir_all(work.join("runtime")).unwrap();
    fs::write(work.join("runtime/address-guard.json"), "{}").unwrap();
    let (status, code, body, _) = read(&node, &content, "path=leak.txt");
    let text = String::from_utf8_lossy(&body).into_owned();
    assert_eq!((status, code.as_deref()), (500, Some("internal_address")), "{text}");
    assert!(!text.contains(model_host), "{text}");
    assert_eq!(read(&node, &content, "path=leak.txt").0, 500, "refused again, reported once");
    assert_eq!(read(&node, &content, "path=clean.txt").0, 200);
    // A JSON answer is scanned as its text.
    fs::write(shared.join(format!("{model_host}:30001.txt")), "named after the endpoint").unwrap();
    assert_eq!(read(&node, &format!("/fleets/{id}/files"), "").1.as_deref(), Some("internal_address"));
    let (_, events) = node.get(&format!("/fleets/{id}/events"));
    let incidents: Vec<&Value> = events["items"].as_array().unwrap().iter().filter(|e| e["kind"] == nodecore::exposure::INCIDENT).collect();
    assert_eq!(incidents.len(), 2, "one for each route, not one per answer: {events}");
    assert!(!incidents[0].to_string().contains(model_host), "{events}");
}
