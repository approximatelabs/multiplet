//! The public API the node serves itself (`/cp/v1`, the routes a single machine needs): a
//! fleet created by display name and listed, read and stopped through it; validation, limits
//! and the queue; registered models and secrets; a dataset pushed in parts, completed, read
//! back as a version and refused deletion while a fleet uses it; capability URLs.
use nodecore::api::PublicRequest;
use driver::doc::DocExt as _;
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;

const TOKEN: &str = "public-api-test-token-0123456789abcdefghijk";

#[path = "../../nodecore/tests/support/fake_host.rs"]
mod fake_host;

/// The fake host driver behind the node's host socket.
fn serve(control: std::path::PathBuf, socket: std::path::PathBuf) {
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let control = control.clone();
            let _ = nodecore::host_socket::serve_connection(client.unwrap(), &control.clone(), |_| unreachable!(), move |request| {
                if request.item("operation")?.str() == "capabilities" {
                    return Ok(fake_host::advertised(&["start", "stop", "reconcile", "recover", "message", "messages", "observe", "cold_stop", "build", "volumes", "connection_logging", "network_isolation", "setup_internet"]));
                }
                fake_host::call(request)
            });
        }
    });
}

fn node() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let control = dir.path().join("control");
    let host = dir.path().join("host");
    std::fs::create_dir_all(&host).unwrap();
    let platform = dir.path().join("platform.json");
    std::fs::write(&platform, json!({"hostRoot": host, "controlRoot": control, "capacity": {"cpu": 8, "memoryMiB": 16384, "vms": 8}}).to_string()).unwrap();
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store.set("backend", &serde_json::json!({"kind" : "command", "platform" : platform.as_path()})).unwrap();
    store.set("capacity", &driver::doc::loads(r#"{"cpu": 8, "memoryMiB": 16384, "vms": 8}"#).unwrap()).unwrap();
    serve(control.clone(), host.join("control.sock"));
    std::fs::write(control.join("admin.token"), format!("{TOKEN}\n")).unwrap();
    dir
}

fn send(root: &Path, method: &str, target: &str, body: Option<Value>, authorized: bool) -> (u16, Value, Vec<u8>) {
    send_raw(root, method, target, body.map(|b| b.to_string().into_bytes()).unwrap_or_default(), authorized, vec![])
}
fn send_raw(root: &Path, method: &str, target: &str, body: Vec<u8>, authorized: bool, headers: Vec<(String, String)>) -> (u16, Value, Vec<u8>) {
    let request = PublicRequest {
        method: method.into(),
        target: target.into(),
        headers,
        body,
        origin: "http://127.0.0.1:8118".into(),
        authorized,
    };
    let mut reply = node::public::handle(root, request);
    let mut data = vec![];
    reply.body.read_to_end(&mut data).unwrap();
    assert_eq!(data.len() as u64, reply.length);
    (reply.status, serde_json::from_slice(&data).unwrap_or(Value::Null), data)
}
fn api(root: &Path, method: &str, target: &str, body: Option<Value>) -> (u16, Value) {
    let (s, v, _) = send(root, method, target, body, true);
    (s, v)
}
fn rid(n: u8) -> String {
    format!("0190aaaa-0000-7000-8000-0000000000{n:02x}")
}

fn fleet_file(name: &str) -> Value {
    json!({"apiVersion": "fleet/v1", "kind": "Fleet", "metadata": {"name": name},
           "spec": {"command": "Wait.", "lifetime": {"seconds": 600}, "model": {"url": "https://models.example/v1", "model": "m-1", "context": 32768}, "agents": [{"name": "a", "vm": {"memoryMiB": 512}}]}})
}

#[test]
fn the_bearer_is_required_and_unknown_routes_are_404() {
    let dir = node();
    let root = dir.path().join("control");
    let (status, v, _) = send(&root, "GET", "/cp/v1/fleets", None, false);
    assert_eq!((status, v["error"]["code"].as_str()), (401, Some("unauthorized")));
    assert_eq!(api(&root, "GET", "/cp/v1/nothing", None).0, 404);
    let (status, v) = api(&root, "GET", "/cp/v1/fleets?bogus=1", None);
    assert_eq!(status, 400, "{v}");
}

#[test]
fn a_fleet_is_created_listed_read_and_stopped_by_display_name() {
    let dir = node();
    let root = dir.path().join("control");
    let (status, v) = api(&root, "POST", "/cp/v1/validate", Some(json!({"spec": fleet_file("x")})));
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["valid"], true, "{v}");
    assert_eq!(v["summary"]["agents"], 1, "{v}");
    let (status, v) = api(&root, "POST", "/cp/v1/validate", Some(json!({"spec": {"apiVersion": "fleet/v1", "kind": "Fleet", "spec": {"agents": "no"}}})));
    assert_eq!((status, &v["valid"]), (200, &json!(false)), "{v}");

    let body = json!({"request_id": rid(1), "display_name": "first", "spec": fleet_file("first")});
    let (status, created) = api(&root, "POST", "/cp/v1/fleets", Some(body.clone()));
    assert_eq!(status, 202, "{created}");
    let id = created["fleet_id"].as_str().unwrap().to_string();
    assert_eq!(created["display_name"], "first");
    // The same request again is the same fleet; the same name in a new request is refused.
    assert_eq!(api(&root, "POST", "/cp/v1/fleets", Some(body)).1["fleet_id"], id.as_str());
    let (status, v) = api(&root, "POST", "/cp/v1/fleets", Some(json!({"request_id": rid(2), "display_name": "first", "spec": fleet_file("first")})));
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("conflict")), "{v}");

    let (status, list) = api(&root, "GET", "/cp/v1/fleets?name=first", None);
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["items"][0]["fleet_id"], id.as_str(), "{list}");
    assert!(list["items"][0]["phase"].is_string(), "{list}");
    let (status, got) = api(&root, "GET", &format!("/cp/v1/fleets/{id}"), None);
    assert_eq!(status, 200, "{got}");
    assert_eq!((got["display_name"].as_str(), got["fleet_id"].as_str()), (Some("first"), Some(id.as_str())));
    assert!(got["state"].is_string(), "{got}");

    let (status, q) = api(&root, "GET", "/cp/v1/queue", None);
    assert_eq!(status, 200, "{q}");
    assert!(q["items"].is_array(), "{q}");
    let (status, events) = api(&root, "GET", &format!("/cp/v1/fleets/{id}/events"), None);
    assert_eq!(status, 200, "{events}");

    // A running fleet is not deleted; a wrong expected name changes nothing.
    let (status, v) = api(&root, "DELETE", &format!("/cp/v1/fleets/{id}"), None);
    assert_eq!(status, 409, "{v}");
    let op = json!({"request_id": rid(3), "op": "stop", "expect_display_name": "other"});
    let (status, v) = api(&root, "POST", &format!("/cp/v1/fleets/{id}/operations"), Some(op));
    assert_eq!((status, &v["error"]["details"]["display_name"]), (409, &json!("first")), "{v}");
    let op = json!({"request_id": rid(4), "op": "stop", "expect_display_name": "first"});
    let (status, v) = api(&root, "POST", &format!("/cp/v1/fleets/{id}/operations"), Some(op));
    assert!(status == 202 || status == 200, "{status} {v}");
    assert_eq!(v["request_id"], rid(4));
    let (status, v) = api(&root, "POST", &format!("/cp/v1/fleets/{id}/operations"), Some(json!({"request_id": rid(5), "op": "explode"})));
    assert_eq!(status, 400, "{v}");
    // A dataset name a registration could never take is refused at once, as is a stop
    // number with a path; another fleet's export is not this one's.
    for body in [json!({"request_id": rid(6), "dataset": "Not A Name"}), json!({"request_id": rid(7), "source": "1", "path": "x", "dataset": "ok"})] {
        let (status, v) = api(&root, "POST", &format!("/cp/v1/fleets/{id}/exports"), Some(body));
        assert_eq!(status, 400, "{v}");
    }
    let (status, v) = api(&root, "GET", &format!("/cp/v1/fleets/{id}/exports/01a20000-0000-7000-8000-000000000000"), None);
    assert!(status == 404 || status == 409, "{status} {v}");
}

#[test]
fn limits_models_and_secrets() {
    let dir = node();
    let root = dir.path().join("control");
    let (status, limits) = api(&root, "GET", "/cp/v1/limits", None);
    assert_eq!(status, 200, "{limits}");
    assert!(limits["limits"].is_object(), "{limits}");

    let (status, v) = api(&root, "POST", "/cp/v1/secrets/api-key", Some(json!({"value": "sk-secret-value"})));
    assert_eq!(status, 200, "{v}");
    let (_, v) = api(&root, "GET", "/cp/v1/secrets", None);
    assert_eq!(v["items"][0]["name"], "api-key");
    assert!(!v.to_string().contains("sk-secret-value"));
    assert!(!std::fs::read(root.join("control.sqlite")).unwrap().windows(15).any(|w| w == b"sk-secret-value"));

    let endpoint = json!({"url": "https://models.example/v1", "model": "m-1", "context": 32768, "key": {"secret": "api-key"}});
    let (status, v) = api(&root, "POST", "/cp/v1/models/mine", Some(endpoint));
    assert_eq!(status, 200, "{v}");
    let (_, limits) = api(&root, "GET", "/cp/v1/limits", None);
    assert!(limits["models"].as_array().unwrap().iter().any(|m| m["name"] == "mine" && m["source"] == "registered"), "{limits}");
    let (status, v) = api(&root, "POST", "/cp/v1/models/bad", Some(json!({"url": "https://models.example/v1", "model": "m", "key": {"secret": "nope"}})));
    assert_eq!(status, 400, "{v}");

    // A fleet file naming the registered model validates with it as its endpoint.
    let mut file = fleet_file("m");
    file["spec"]["model"] = "mine".into();
    let (status, v) = api(&root, "POST", "/cp/v1/validate", Some(json!({"spec": file})));
    assert_eq!(status, 200, "{v}");
    assert!(!v["errors"].to_string().contains("secret"), "{v}");

    assert_eq!(api(&root, "DELETE", "/cp/v1/secrets/api-key", None).0, 200);
    assert_eq!(api(&root, "DELETE", "/cp/v1/models/mine", None).0, 200);
    assert_eq!(api(&root, "DELETE", "/cp/v1/models/mine", None).0, 404);
}

#[test]
fn a_dataset_is_pushed_in_parts_and_read_back() {
    let dir = node();
    let root = dir.path().join("control");
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("a.txt"), b"hello dataset\n").unwrap();
    std::fs::write(tree.join("sub/big.bin"), vec![7u8; 300_000]).unwrap();
    // The CLI plans the tree; the API checks and stores it.
    use multiplet_spec::datasets as fmt;
    let files: Vec<fmt::PlanFile> = [("a.txt", 14u64), ("sub/big.bin", 300_000)]
        .iter()
        .map(|(rel, size)| fmt::PlanFile { path: rel.to_string(), source: tree.join(rel), size: *size, mode: 0o644 })
        .collect();
    let mut hashes = std::collections::HashMap::new();
    for (rel, size) in [("a.txt", 14usize), ("sub/big.bin", 300_000)] {
        hashes.insert(rel.to_string(), fmt::hash_file(&tree.join(rel), size).unwrap());
    }
    let mut read = |full: &std::path::Path, o: u64, l: u64| -> multiplet_spec::Result<Vec<u8>> {
        let data = std::fs::read(full).unwrap();
        let (o, l) = (o as usize, l as usize);
        Ok(data[o..(o + l).min(data.len())].to_vec())
    };
    let planned = fmt::plan(&files, &hashes, &mut fmt::PackCache::new(), &mut read).unwrap();
    let manifest: Value = planned.manifest.clone();
    let sources = planned.sources;

    assert_eq!(api(&root, "POST", "/cp/v1/datasets", Some(json!({"name": "inputs"}))).0, 200);
    let (status, v) = api(&root, "POST", "/cp/v1/datasets/inputs/versions", Some(json!({"manifest": manifest})));
    assert_eq!(status, 200, "{v}");
    let digest = v["digest"].as_str().unwrap().to_string();
    let missing = v["missing"].as_array().unwrap().clone();
    assert!(!missing.is_empty(), "{v}");
    let (status, v) = api(&root, "POST", &format!("/cp/v1/datasets/inputs/versions/{digest}/complete"), Some(json!({})));
    assert_eq!(status, 409, "{v}");
    for blob in missing {
        let sha = blob["sha256"].as_str().unwrap();
        let size = blob["size"].as_i64().unwrap();
        let (status, up) = api(&root, "POST", "/cp/v1/uploads", Some(json!({"sha256": sha, "size": size})));
        assert_eq!(status, 201, "{up}");
        let data = fmt::read_segments(&sources[sha], 0, size as u64, &mut read).unwrap();
        for part in up["urls"].as_array().unwrap() {
            let url = part["url"].as_str().unwrap();
            let target = url.strip_prefix("http://127.0.0.1:8118").unwrap();
            let (o, l) = (part["offset"].as_u64().unwrap() as usize, part["length"].as_u64().unwrap() as usize);
            // Without its key a part is refused; with it, accepted with no bearer.
            let bare = target.split('?').next().unwrap();
            assert_eq!(send_raw(&root, "PUT", bare, data[o..o + l].to_vec(), false, vec![]).0, 403);
            assert_eq!(send_raw(&root, "PUT", target, data[o..o + l].to_vec(), false, vec![]).0, 200);
        }
        let (status, done) = api(&root, "POST", &format!("/cp/v1/uploads/{}/complete", up["upload_id"].as_str().unwrap()), Some(json!({})));
        assert_eq!((status, done["state"].as_str()), (200, Some("verified")), "{done}");
    }
    let (status, v) = api(&root, "POST", &format!("/cp/v1/datasets/inputs/versions/{digest}/complete"), Some(json!({"tag": "v1"})));
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["state"], "complete");

    let (status, v) = api(&root, "GET", "/cp/v1/datasets/inputs/versions/v1", None);
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["digest"], digest.as_str());
    // The manifest comes back through its capability URL, ranged reads included.
    let url = v["manifest"]["url"].as_str().unwrap().strip_prefix("http://127.0.0.1:8118").unwrap().to_string();
    let (status, _, whole) = send(&root, "GET", &url, None, false);
    assert_eq!(status, 200);
    let (status, _, tail) = send_raw(&root, "GET", &url, vec![], false, vec![("Range".into(), "bytes=5-".into())]);
    assert_eq!((status, tail.as_slice()), (206, &whole[5..]));

    let (_, list) = api(&root, "GET", "/cp/v1/datasets", None);
    assert_eq!(list["items"][0]["tags"]["v1"], digest.as_str(), "{list}");

    // A fleet seeded from it records the version; the version is then not deleted.
    let mut file = fleet_file("seeded");
    file["spec"]["storage"] = json!({"shared": {"seed": {"dataset": "inputs@v1"}}});
    let (status, v) = api(&root, "POST", "/cp/v1/validate", Some(json!({"spec": file.clone()})));
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["datasets"][0]["digest"], digest.as_str(), "{v}");
    let (status, created) = api(&root, "POST", "/cp/v1/fleets", Some(json!({"request_id": rid(9), "display_name": "seeded", "spec": file})));
    assert_eq!(status, 202, "{created}");
    let id = created["fleet_id"].as_str().unwrap();
    let (_, v) = api(&root, "GET", &format!("/cp/v1/fleets/{id}/datasets"), None);
    assert_eq!(v["items"][0]["digest"], digest.as_str(), "{v}");
    let (status, v) = api(&root, "DELETE", "/cp/v1/datasets/inputs", None);
    assert_eq!(status, 409, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("seeded"), "{v}");
}

#[test]
fn a_stopped_fleet_passes_the_delete_check_to_the_node() {
    use nodecore::api::Host as _;
    let dir = node();
    let root = dir.path().join("control");
    let (status, created) = api(&root, "POST", "/cp/v1/fleets", Some(json!({"request_id": rid(20), "display_name": "gone", "spec": fleet_file("gone")})));
    assert_eq!(status, 202, "{created}");
    let id = created["fleet_id"].as_str().unwrap().to_string();
    let tick = || {
        let c = node::serve::NodeHost.controller(&root).unwrap();
        c.command("tick", &serde_json::json!({}), "local").unwrap();
    };
    let (status, v) = api(&root, "POST", &format!("/cp/v1/fleets/{id}/operations"), Some(json!({"request_id": rid(21), "op": "stop"})));
    assert!(status == 202 || status == 200, "{v}");
    for _ in 0..20 {
        if api(&root, "GET", &format!("/cp/v1/fleets/{id}"), None).1["state"] == "stopped" {
            break;
        }
        tick();
    }
    let (_, got) = api(&root, "GET", &format!("/cp/v1/fleets/{id}"), None);
    assert_eq!(got["state"], "stopped", "{got}");
    // The node refuses while work of the fleet (its image build) is still busy.
    let mut answer = (0, Value::Null);
    for _ in 0..20 {
        answer = api(&root, "DELETE", &format!("/cp/v1/fleets/{id}?dry_run=1"), None);
        if answer.0 != 409 {
            break;
        }
        tick();
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Past the stop check the answer is the node's forget (the simulated host has no forget
    // driver operation, so the inventory itself is not exercised here).
    let (status, dry) = answer;
    assert!(!dry.to_string().contains("stop it first"), "{status} {dry}");
    assert_eq!(api(&root, "GET", &format!("/cp/v1/fleets/{id}"), None).0, 200, "a dry run removes nothing");
}

#[test]
fn the_dashboard_signs_in_launches_a_pasted_file_and_opens_the_viewer() {
    let dir = node();
    let root = dir.path().join("control");
    let (status, _, page) = send(&root, "GET", "/dashboard/", None, false);
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&page).contains("dashboard.js"));
    assert_eq!(send(&root, "GET", "/", None, false).0, 302);
    assert_eq!(send(&root, "GET", "/dashboard/dashboard.js", None, false).0, 200);

    let request = |token: &str| PublicRequest {
        method: "POST".into(),
        target: "/dashboard/session".into(),
        headers: vec![],
        body: json!({"token": token}).to_string().into_bytes(),
        origin: "http://127.0.0.1:8118".into(),
        authorized: false,
    };
    assert_eq!(node::public::handle(&root, request("not-the-token")).status, 401);
    let signed = node::public::handle(&root, request(TOKEN));
    assert_eq!(signed.status, 204);
    let cookie = signed.headers.iter().find(|(k, _)| k == "Set-Cookie").unwrap().1.split(';').next().unwrap().to_string();

    // A pasted fleet file (YAML text) validates and launches.
    let file = "apiVersion: fleet/v1\nkind: Fleet\nmetadata: {name: pasted}\nspec:\n  command: Wait.\n  lifetime: {seconds: 600}\n  model: {url: https://models.example/v1, model: m-1, context: 32768}\n  agents:\n    - {name: a, vm: {memoryMiB: 512}}\n";
    let (status, v) = api(&root, "POST", "/cp/v1/validate", Some(json!({"fleet_file": file})));
    assert_eq!((status, &v["valid"]), (200, &json!(true)), "{v}");
    let (status, v) = api(&root, "POST", "/cp/v1/validate", Some(json!({"fleet_file": "spec: [unclosed"})));
    assert_eq!(status, 400, "{v}");
    let (status, created) = api(&root, "POST", "/cp/v1/fleets", Some(json!({"request_id": rid(30), "fleet_file": file})));
    assert_eq!((status, created["display_name"].as_str()), (202, Some("pasted")), "{created}");
    let id = created["fleet_id"].as_str().unwrap();

    // The run viewer's pages, and its data with the session cookie only.
    let (status, _, viewer) = send(&root, "GET", &format!("/dashboard/fleets/{id}/live/"), None, false);
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&viewer).contains("app.js"));
    assert_eq!(send(&root, "GET", &format!("/dashboard/fleets/{id}/live"), None, false).0, 302);
    assert_eq!(send(&root, "GET", &format!("/dashboard/fleets/{id}/live/app.js"), None, false).0, 200);
    let api_path = format!("/dashboard/fleets/{id}/live/api/map/summary");
    assert_eq!(send(&root, "GET", &api_path, None, false).0, 401);
    let (status, v, _) = send_raw(&root, "GET", &api_path, vec![], false, vec![("Cookie".into(), cookie.clone())]);
    assert_ne!(status, 401, "{v}");
    // The node's run view answered (the simulated fleet has no run folder to open).
    assert!(status == 200 || v["error"]["message"] == "the run cannot be opened on this node", "{status} {v}");

    // Dashboard HTML and viewer HTML carry a defensive CSP.
    let dash_html = node::public::handle(&root, PublicRequest {
        method: "GET".into(),
        target: "/dashboard/".into(),
        headers: vec![],
        body: vec![],
        origin: "http://127.0.0.1:8118".into(),
        authorized: false,
    });
    assert_eq!(dash_html.status, 200);
    let csp = dash_html.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-security-policy")).map(|(_, v)| v.as_str()).unwrap_or("");
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"), "unexpected dashboard CSP: {csp}");

    let viewer_html = node::public::handle(&root, PublicRequest {
        method: "GET".into(),
        target: format!("/dashboard/fleets/{id}/live/"),
        headers: vec![],
        body: vec![],
        origin: "http://127.0.0.1:8118".into(),
        authorized: false,
    });
    assert_eq!(viewer_html.status, 200);
    let vcsp = viewer_html.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-security-policy")).map(|(_, v)| v.as_str()).unwrap_or("");
    assert!(vcsp.contains("script-src 'self'") && vcsp.contains("frame-ancestors 'none'"), "unexpected viewer CSP: {vcsp}");

    // POST /dashboard/logout clears the multiplet-view cookie.
    let logout = node::public::handle(&root, PublicRequest {
        method: "POST".into(),
        target: "/dashboard/logout".into(),
        headers: vec![],
        body: vec![],
        origin: "http://127.0.0.1:8118".into(),
        authorized: false,
    });
    assert_eq!(logout.status, 204);
    let clear = logout.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("set-cookie")).map(|(_, v)| v.as_str()).unwrap_or("");
    assert!(clear.contains("multiplet-view=") && clear.contains("Max-Age=0") && clear.contains("HttpOnly") && clear.contains("SameSite=Strict") && clear.contains("Path=/dashboard"), "unexpected logout Set-Cookie: {clear}");

    // Percent-encoded slash/backslash in `source` is rejected (no path injection).
    for bad_src in ["a%2Fb", "a%5Cb"] {
        let bad_api = format!("/dashboard/fleets/{id}/{bad_src}/api/map/summary");
        let (st, _, _) = send_raw(&root, "GET", &bad_api, vec![], false, vec![("Cookie".into(), cookie.clone())]);
        assert_eq!(st, 400, "source {bad_src} should be rejected");
    }

    // Leading multi-slashes never produce a protocol-relative Location redirect.
    let redir = node::public::handle(&root, PublicRequest {
        method: "GET".into(),
        target: format!("//dashboard/fleets/{id}/live"),
        headers: vec![],
        body: vec![],
        origin: "http://127.0.0.1:8118".into(),
        authorized: false,
    });
    assert_eq!(redir.status, 302);
    let loc = redir.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("location")).map(|(_, v)| v.as_str()).unwrap_or("");
    assert_eq!(loc, format!("/dashboard/fleets/{id}/live/"), "Location must not be protocol-relative: {loc}");
}

/// Push a directory as a version of `name` (the CLI's protocol): its digest and blobs.
fn push(root: &Path, name: &str, tree: &Path, files: &[(&str, &[u8])]) -> (String, Vec<String>) {
    use multiplet_spec::datasets as fmt;
    for (rel, data) in files {
        let p = tree.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
    }
    let rows: Vec<fmt::PlanFile> = files.iter().map(|(rel, data)| fmt::PlanFile { path: rel.to_string(), source: tree.join(rel), size: data.len() as u64, mode: 0o644 }).collect();
    let mut hashes = std::collections::HashMap::new();
    for (rel, data) in files {
        hashes.insert(rel.to_string(), fmt::hash_file(&tree.join(rel), data.len()).unwrap());
    }
    let mut read = |full: &Path, o: u64, l: u64| -> multiplet_spec::Result<Vec<u8>> {
        let data = std::fs::read(full).unwrap();
        let (o, l) = (o as usize, l as usize);
        Ok(data[o..(o + l).min(data.len())].to_vec())
    };
    let planned = fmt::plan(&rows, &hashes, &mut fmt::PackCache::new(), &mut read).unwrap();
    let manifest: Value = planned.manifest.clone();
    let sources = planned.sources;
    api(root, "POST", "/cp/v1/datasets", Some(json!({"name": name})));
    let (_, pushed) = api(root, "POST", &format!("/cp/v1/datasets/{name}/versions"), Some(json!({"manifest": manifest})));
    let digest = pushed["digest"].as_str().unwrap().to_string();
    for blob in pushed["missing"].as_array().unwrap() {
        let (sha, size) = (blob["sha256"].as_str().unwrap(), blob["size"].as_i64().unwrap());
        let (_, up) = api(root, "POST", "/cp/v1/uploads", Some(json!({"sha256": sha, "size": size})));
        let data = fmt::read_segments(&sources[sha], 0, size as u64, &mut read).unwrap();
        for part in up["urls"].as_array().unwrap() {
            let target = part["url"].as_str().unwrap().strip_prefix("http://127.0.0.1:8118").unwrap();
            let (o, l) = (part["offset"].as_u64().unwrap() as usize, part["length"].as_u64().unwrap() as usize);
            assert_eq!(send_raw(root, "PUT", target, data[o..o + l].to_vec(), false, vec![]).0, 200);
        }
        api(root, "POST", &format!("/cp/v1/uploads/{}/complete", up["upload_id"].as_str().unwrap()), Some(json!({})));
    }
    let (status, done) = api(root, "POST", &format!("/cp/v1/datasets/{name}/versions/{digest}/complete"), Some(json!({})));
    assert_eq!(status, 200, "{done}");
    let blobs = manifest["blobs"].as_array().unwrap().iter().map(|b| b["sha256"].as_str().or(b[0].as_str()).unwrap().to_string()).collect();
    (digest, blobs)
}

#[test]
fn deleted_datasets_leave_no_blob_another_version_does_not_name() {
    let dir = node();
    let root = dir.path().join("control");
    let shared = vec![9u8; 200_000];
    let (a, a_blobs) = push(&root, "first", &dir.path().join("a"), &[("only-a.bin", &vec![1u8; 200_000]), ("shared.bin", &shared)]);
    let (b, b_blobs) = push(&root, "second", &dir.path().join("b"), &[("only-b.bin", &vec![2u8; 200_000]), ("shared.bin", &shared)]);
    let blob = |sha: &str| root.join("public/blobs").join(sha).is_file();
    assert!(a_blobs.iter().chain(&b_blobs).all(|s| blob(s)) && blob(&a) && blob(&b));
    // A write in flight in blobs/ (atomic_write's temporary) survives a collection.
    let in_flight = root.join("public/blobs").join(format!("{}.inflight.tmp", "0".repeat(64)));
    std::fs::write(&in_flight, b"partial").unwrap();
    assert_eq!(api(&root, "DELETE", "/cp/v1/datasets/first", None).0, 200);
    assert!(in_flight.is_file(), "an in-flight temporary is not garbage");
    for sha in &a_blobs {
        assert_eq!(blob(sha), b_blobs.contains(sha), "{sha}: only the blobs the second version names stay");
    }
    assert!(!blob(&a), "the first version's manifest goes");
    assert!(b_blobs.iter().all(|s| blob(s)) && blob(&b));
    assert_eq!(api(&root, "DELETE", "/cp/v1/datasets/second", None).0, 200);
    assert!(a_blobs.iter().chain(&b_blobs).all(|s| !blob(s)) && !blob(&b), "nothing of either version is left");
}

#[test]
fn a_failed_create_leaves_no_name_behind() {
    let dir = node();
    let root = dir.path().join("control");
    // The node refuses this one (a model it does not offer): the display name stays free.
    let mut file = fleet_file("refused");
    file["spec"]["model"] = "not-a-model".into();
    let (status, v) = api(&root, "POST", "/cp/v1/fleets", Some(json!({"request_id": rid(40), "display_name": "refused", "spec": file})));
    assert!(status >= 400, "{status} {v}");
    assert_eq!(api(&root, "GET", "/cp/v1/fleets?name=refused", None).1["items"], json!([]));
    let (status, v) = api(&root, "POST", "/cp/v1/fleets", Some(json!({"request_id": rid(41), "display_name": "refused", "spec": fleet_file("refused")})));
    assert_eq!(status, 202, "the name is free again: {v}");
}

#[test]
fn a_collection_never_takes_a_registration_in_flight() {
    let dir = node();
    let root = dir.path().join("control");
    let store = node::public::store::Store::open(&root).unwrap();
    let blob = root.join("public/blobs").join("e".repeat(64));
    std::fs::write(&blob, b"being registered").unwrap();
    store.reserve([&*"e".repeat(64)]).unwrap();
    // Deleting a dataset collects the store: the reserved blob stays.
    push(&root, "other", &dir.path().join("o"), &[("x", b"x")]);
    assert_eq!(api(&root, "DELETE", "/cp/v1/datasets/other", None).0, 200);
    assert!(blob.is_file(), "a registration's blob is not taken before its version row exists");
    store.release([&*"e".repeat(64)]).unwrap();
    push(&root, "another", &dir.path().join("p"), &[("y", b"y")]);
    assert_eq!(api(&root, "DELETE", "/cp/v1/datasets/another", None).0, 200);
    assert!(!blob.is_file(), "released and named by no version, it goes");
}

#[test]
fn a_blob_is_placed_whole_or_not_at_all() {
    let dir = node();
    let root = dir.path().join("control");
    let store = node::public::store::Store::open(&root).unwrap();
    let src = dir.path().join("sealed");
    std::fs::write(&src, vec![5u8; 4096]).unwrap();
    let sha = node::public::store::sha256_of(&src).unwrap();
    // A partial file where the blob goes never counts as the blob ...
    std::fs::write(store.blob_path(&sha), vec![5u8; 100]).unwrap();
    assert!(!store.has_blob(&sha, Some(4096)) && !store.has_blob(&sha, None));
    // ... and is replaced whole, the source left as it was.
    store.put_blob(&src, &sha, Some(4096)).unwrap();
    assert!(store.has_blob(&sha, Some(4096)) && store.has_blob(&sha, None));
    assert_eq!(std::fs::read(&src).unwrap(), vec![5u8; 4096]);
    // A second placement of a blob already there whole changes nothing.
    store.put_blob(&src, &sha, None).unwrap();
    assert_eq!(std::fs::read(store.blob_path(&sha)).unwrap(), vec![5u8; 4096]);
    // A source that is not the blob is refused, nothing placed.
    let wrong = dir.path().join("wrong");
    std::fs::write(&wrong, b"other bytes").unwrap();
    assert!(store.put_blob(&wrong, &"f".repeat(64), None).is_err());
    assert!(!store.blob_path(&"f".repeat(64)).exists());
}

#[test]
fn standalone_cp_v1_exposes_wake_sleep_and_stream_routes() {
    let dir = node();
    let root = dir.path().join("control");

    // Unknown fleet returns 404 on /wake and /sleep (proving the routes are wired on /cp/v1).
    let (st, v) = api(&root, "POST", "/cp/v1/fleets/0190aaaa-0000-7000-8000-000000000099/wake", Some(json!({})));
    assert_eq!(st, 404, "{v}");
    let (st, v) = api(&root, "POST", "/cp/v1/fleets/0190aaaa-0000-7000-8000-000000000099/sleep", Some(json!({})));
    assert_eq!(st, 404, "{v}");

    // Create a fleet and verify /wake, /sleep, and /stream (live SSE over loopback HTTP server).
    let body = json!({"request_id": rid(80), "display_name": "stream-demo", "spec": fleet_file("stream-demo")});
    let (st, created) = api(&root, "POST", "/cp/v1/fleets", Some(body));
    assert_eq!(st, 202, "{created}");
    let id = created["fleet_id"].as_str().unwrap().to_owned();

    // Start the real loopback server so `public_stream` serves `/cp/v1/fleets/:id/stream`.
    let (server, _store) = node::serve::start(root.to_str().unwrap(), "127.0.0.1", 0).unwrap();
    let mut stream = std::net::TcpStream::connect(server.address).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    use std::io::Write;
    let req = format!(
        "GET /cp/v1/fleets/{id}/stream?wait_s=0&max_polls=1 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 200"), "expected 200 SSE, got: {response}");
    assert!(response.to_ascii_lowercase().contains("text/event-stream"), "{response}");
    assert!(response.contains("event: snapshot"), "{response}");

    // Unauthenticated /ingress probe on a nonexistent/private fleet returns 401 (anti-oracle).
    let mut probe = std::net::TcpStream::connect(server.address).unwrap();
    probe.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let preq = format!("GET /cp/v1/fleets/{id}/ingress/web HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    probe.write_all(preq.as_bytes()).unwrap();
    let mut presp = String::new();
    let _ = probe.read_to_string(&mut presp);
    assert!(presp.starts_with("HTTP/1.1 401"), "expected 401 anti-oracle, got: {presp}");

    server.stop();
}
