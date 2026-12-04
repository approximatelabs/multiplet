//! The host service's side of erasing a fleet (`host_forget`), run on a real temporary
//! tree: what it answers the node for a preview, an erasure and the check after it, what
//! it refuses, and what it leaves on disk. Pinned in `tests/data/host_forget.txt`.
use driver::seam::{Deps, Recorder};
use node::host_forget::{self, Eraser};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

const FLEET: &str = "0190aaaa-0000-7000-8000-00000000f001";
const UID: &str = "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1";
const OTHER: &str = "0190aaaa-0000-7000-8000-00000000f002";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Every file below `root`, relative, sorted.
fn tree(root: &Path) -> Vec<String> {
    let mut found = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() && !path.is_symlink() {
                stack.push(path);
            } else {
                found.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    found.sort();
    found
}

#[test]
fn the_host_answers_for_a_fleet_erasure_are_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (control, host_root) = (root.join("state"), root.join("host"));
    let work = control.join("projects").join(FLEET);
    let archive = control.join("run-archives").join(FLEET);
    write(&work.join("données.txt"), "crème brûlée");
    write(&work.join("runtime/notes/été"), "x");
    write(&archive.join("1.pack"), "archive bytes");
    write(&control.join("projects").join(OTHER).join("keep"), "other");
    // Two of this fleet's driver jobs (by workspace, by uid) and another fleet's.
    write(&host_root.join("jobs/j1/request.json"), &json!({"workspace": work.join("x")}).to_string());
    write(&host_root.join("jobs/j1/log"), "job log");
    write(&host_root.join("jobs/j2/request.json"), &json!({"fleet_uid": UID}).to_string());
    write(&host_root.join("jobs/j3/request.json"), &json!({"workspace": control.join("projects").join(OTHER)}).to_string());
    write(&host_root.join(format!("resource-reclaim/{UID}/process.json")), "{}");
    write(&host_root.join(format!("resource-reclaim/{UID}/w/log")), "reclaim");
    let config = json!({"hostRoot": host_root, "controlRoot": control, "archive": {"root": control.join("run-archives")}});
    let rec = Recorder::new();
    for name in ["run_storage.request", "exportfs.release", "nfs.stop", "network.teardown"] {
        rec.returns(name, Value::Null);
    }
    let host = || driver::host::Host::new(config.clone(), Deps::recorded(&rec)).unwrap();
    let quotas = multiplet_disk::disk_quota::Quotas::new(
        config.clone(),
        multiplet_disk::disk_quota::QuotaOptions { mountinfo: "/nonexistent/mountinfo".into(), ..Default::default() },
    )
    .unwrap();
    let eraser = Eraser {
        mounts: Arc::new(node::host_mounts::HostMounts::new("/bin/false".into(), "/nonexistent/sealed".into())),
        network: Arc::new(node::host_network::HostNetwork),
        quotas: Arc::new(quotas),
    };
    let shown = |text: String| text.replace(&root.display().to_string(), "<dir>");
    let mut lines = vec![];
    let request = |fields: Value| {
        let mut request = json!({"protocol": "fleet-driver/v1alpha1", "operation": "storage", "action": "forget",
                                 "fleet": FLEET, "uid": UID, "workspace": work, "dry_run": true});
        for (key, value) in fields.as_object().unwrap() {
            if value.is_null() {
                request.as_object_mut().unwrap().remove(key);
            } else {
                request[key] = value.clone();
            }
        }
        request
    };
    let answer = |result: driver::errors::Result<Value>| match result {
        // As the host socket sends it (in the answer's own key order).
        Ok(value) => serde_json::to_string(&value).unwrap(),
        Err(err) => format!("error {err}"),
    };
    // The host service's routing (host_service's socket handler): an erasure request goes
    // to the eraser, anything else to the driver, whose answer is shown too.
    let platform = root.join("platform.json");
    write(&platform, &config.to_string());
    let route = |request: &Value| -> String {
        match eraser.serve(request, || Ok(host())) {
            Some(result) => shown(answer(result)),
            None => shown(format!("driver {}", answer(driver::dispatch::dispatch_with(&host(), request, &platform, Path::new("/bin/false"))))),
        }
    };
    for (label, req) in [
        ("other operation", request(json!({"operation": "observe"}))),
        ("no action", request(json!({"action": null}))),
        ("numeric action", request(json!({"action": 3}))),
        ("list", json!([])),
        ("text", json!("forget")),
    ] {
        lines.push(format!("route {label} {}", route(&req)));
    }
    // Refusals before anything is touched.
    for (label, fields) in [
        ("wrong protocol", json!({"protocol": "fleet-driver/v0"})),
        ("no protocol", json!({"protocol": null})),
        ("no fleet", json!({"fleet": null})),
        ("numeric fleet", json!({"fleet": 7})),
        ("no uid", json!({"uid": null})),
        ("bad uid", json!({"uid": "zz"})),
        ("bad fleet", json!({"fleet": "../etc"})),
        ("other workspace", json!({"workspace": control.join("projects").join(OTHER)})),
        ("no workspace", json!({"workspace": null})),
        ("numeric workspace", json!({"workspace": 5})),
        ("no dry_run", json!({"dry_run": null})),
        ("text dry_run", json!({"dry_run": "true"})),
        ("numeric dry_run", json!({"dry_run": 1})),
        ("unfenced", json!({"dry_run": false})),
    ] {
        lines.push(shown(format!("erase {label} {}", route(&request(fields)))));
    }
    lines.push(shown(format!("erase dry {}", route(&request(json!({}))))));
    lines.push(shown(format!("erase dry no uid {}", route(&request(json!({"uid": ""}))))));
    lines.push(format!("tree after dry {:?}", tree(&root).len()));
    nodecore::deletion_fence::close(&work).unwrap();
    let verify = |fields: Value| request(json!({"action": "verify-forget", "dry_run": null})).as_object().unwrap().clone().into_iter()
        .chain(fields.as_object().unwrap().clone()).collect::<serde_json::Map<_, _>>();
    lines.push(shown(format!("verify before {}", route(&Value::Object(verify(json!({"former": ["jobs/j1"]})))))));
    lines.push(shown(format!("erase {}", route(&request(json!({"dry_run": false}))))));
    lines.push(shown(format!("left {:?}", tree(&root))));
    lines.push(shown(format!("erase again {}", route(&request(json!({"dry_run": false}))))));
    for (label, fields) in [
        ("former", json!({"former": ["jobs/j1", "jobs/j2", format!("resource-reclaim/{UID}")]})),
        ("no former", json!({})),
        ("former text", json!({"former": "jobs/j1"})),
        ("former numbers", json!({"former": [1, true]})),
        ("former outside", json!({"former": ["../state"]})),
        ("wrong protocol", json!({"protocol": "x"})),
    ] {
        lines.push(shown(format!("verify {label} {}", route(&Value::Object(verify(fields))))));
    }
    let names: Vec<String> = rec.calls().into_iter().map(|(name, args)| shown(format!("{name} {args}"))).collect();
    lines.push(format!("seams {names:?}"));
    // The operator's audit reads the roots from the platform config.
    write(&root.join("saved").join(FLEET).join("x"), "crème");
    for (label, config) in [
        ("default archive", json!({"hostRoot": host_root, "controlRoot": control})),
        ("archive root", json!({"hostRoot": host_root, "controlRoot": control, "archive": {"root": root.join("saved")}})),
        ("empty archive", json!({"hostRoot": host_root, "controlRoot": control, "archive": {}})),
        ("empty root", json!({"hostRoot": host_root, "controlRoot": control, "archive": {"root": ""}})),
        ("archive true", json!({"hostRoot": host_root, "controlRoot": control, "archive": true})),
        ("archive false", json!({"hostRoot": host_root, "controlRoot": control, "archive": false})),
        ("no host root", json!({"controlRoot": control})),
        ("numeric control root", json!({"hostRoot": host_root, "controlRoot": 3})),
    ] {
        let report = host_forget::audit(&config, FLEET, UID, Some("crème"));
        lines.push(shown(format!("audit {label} {}", answer(report))));
    }
    let got = lines.join("\n") + "\n";
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/host_forget.txt");
    if std::env::var_os("PIN_RECORD").is_some() {
        std::fs::write(&path, &got).unwrap();
    }
    assert_eq!(got, std::fs::read_to_string(&path).unwrap());
}
