//! What every reader of a fleet's document answers, pinned: the fleet views (one fleet,
//! the list, the stored row, the console index) and the folder projection, the console
//! summaries its triggers keep, the image and dataset pins, the host's authority snapshot,
//! an operation's frozen inputs, and a delete's dry run (the assets only the fleet names).
//! The answers are the same byte for byte whether the fleets row carries the document
//! (as every release wrote it until the document moved to its revision) or not. Ids, the
//! state directory and times differ from run to run and are replaced (`normalized`);
//! everything else is compared exactly with `fixtures/fleet_documents.txt`.
#[path = "support/state.rs"]
mod state;
#[path = "support/lane.rs"]
mod lane;
use serde_json::{json, Value};
use state::{serial, TestNode};

const FIXTURE: &str = include_str!("fixtures/fleet_documents.txt");

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// `text` with the state directory, each 32-digit hex id (in order of appearance) and
/// each time replaced.
fn normalized(text: &str, root: &str, ids: &mut Vec<String>) -> String {
    let text = text.replace(root, "<root>");
    // Times, metered run time and the sizes a deletion measures (of folder files that hold
    // times, and of rows: the fleets row is smaller without its copy), as numbers, numeric
    // text or dates.
    let times = regex::Regex::new(r#"(\\?"[a-z_]*(created|updated|at|time|since|seconds|_s|deadline|until|started|stopped|ticks|bytes)\\?":)(\\?"[0-9]+\\?"|[0-9.e+-]+)"#).unwrap();
    let text = times.replace_all(&text, "${1}0").into_owned();
    let dates = regex::Regex::new(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z").unwrap();
    let text = dates.replace_all(&text, "<date>").into_owned();
    let hex = regex::Regex::new(r"\b[0-9a-f]{32}\b").unwrap();
    hex.replace_all(&text, |m: &regex::Captures| {
        let id = m[0].to_owned();
        let n = ids.iter().position(|i| *i == id).unwrap_or_else(|| {
            ids.push(id);
            ids.len() - 1
        });
        format!("<id{n}>")
    }).into_owned()
}

/// A fleet file whose two agent groups start from the assets `startups`.
fn fleet_file(startups: &[&str]) -> Value {
    let agents: Vec<Value> = startups.iter().enumerate().map(|(i, sha)| json!({
        "name": format!("a{i}"), "count": 2, "vm": {"memoryMiB": 512, "startup": {"asset": sha}}})).collect();
    json!({"apiVersion": "fleet/v1", "kind": "Fleet",
           "spec": {"command": "Wait.", "lifetime": {"seconds": 600},
                    "model": {"url": "https://models.example/v1", "model": "m-1", "context": 32768},
                    "agents": agents}})
}

fn create(node: &TestNode, n: u8, startups: &[&str]) -> String {
    let id = format!("0190aaaa-0000-7000-8000-0000000000{n:02x}");
    let body = json!({"request_id": format!("0190bbbb-0000-7000-8000-0000000000{n:02x}"), "fleet_id": id,
                      "lifetime_s": 600, "spec": fleet_file(startups)});
    let (status, v) = node.post("/fleets", &body);
    assert_eq!(status, 202, "{v}");
    id
}

/// Whether the fleets table has the column an earlier release kept a row's copy of its document in.
fn copies(db: &rusqlite::Connection) -> i64 {
    db.query_row("SELECT count(*) FROM pragma_table_info('fleets') WHERE name='spec'", [], |r| r.get(0)).unwrap()
}

fn check_written(node: &TestNode) {
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    assert_eq!(copies(&db), 0, "a fleets row has no column for a copy of its document");
    let revised: i64 = db.query_row("SELECT count(*) FROM fleets f JOIN revisions r ON r.fleet=f.name AND r.generation=f.generation", [], |r| r.get(0)).unwrap();
    assert_eq!(revised, 2, "each fleet's document is its revision");
}

/// Every reader's answer about fleet `a` (and the node's two fleets), one line each.
fn running_pins(node: &TestNode, a: &str, lines: &mut Vec<(String, String)>) {
    let mut pin = |what: &str, text: String| lines.push((what.to_owned(), text));
    pin("GET /fleets/{a}", node.get(&format!("/fleets/{a}")).1.to_string());
    pin("GET /fleets", node.get("/fleets").1.to_string());
    let store = nodecore::storage::Store::new(&node.root, controller::orchestration::intents::SCHEMA).unwrap();
    let views = controller::orchestration::views::FleetViews { store: &store, backend_kind: Some("command".into()), meter: None };
    pin("views row", serde_json::to_string(&views.get_row(a).unwrap()).unwrap());
    pin("views get", serde_json::to_string(&views.get(a).unwrap()).unwrap());
    pin("views list", serde_json::to_string(&views.list().unwrap()).unwrap());
    let (page, _) = views.index_page(0, 10).unwrap();
    pin("views index", serde_json::to_string(&page.iter().map(|(v, _)| v).collect::<Vec<_>>()).unwrap());
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    let mut console = db.prepare("SELECT seq, summary FROM fleet_console_specs ORDER BY seq").unwrap();
    let console: Vec<(i64, String)> = console.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    pin("console summaries", format!("{console:?}"));
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    let work = node.root.join("projects").join(a);
    for file in ["current.json", "launch.json"] {
        std::fs::remove_file(work.join(file)).unwrap();
    }
    controller.project_one(a).unwrap();
    for file in ["current.json", "launch.json"] {
        pin(&format!("projection {file}"), std::fs::read_to_string(work.join(file)).unwrap());
    }
    pin("image pins", format!("{:?}", controller.image_pins(None, None).unwrap()));
    pin("dataset pins", driver::doc::encode(&serde_json::to_value(controller.dataset_pins().unwrap()).unwrap()).unwrap());
    controller.connect(|db| controller.stage_control(db, a, None)).unwrap();
    let body: String = db.query_row("SELECT body FROM control_outbox WHERE scope=?", [a], |r| r.get(0)).unwrap();
    pin("control snapshot", body);
    let context = store.connect(|db| Ok(controller::orchestration::operations::context(&store, db, a, None).unwrap())).unwrap();
    pin("operation context", context.clone());
    let resolved = store.connect(|db| Ok(controller::orchestration::operations::resolved(db, Some(a), &context).unwrap())).unwrap();
    pin("operation context resolved", resolved);
}

/// A node whose host runs VM startup scripts and keeps a fleet's storage as a host does.
/// Its meter's frames (the node's log and every fleet's, the host's heartbeat included) carry
/// one instant of this boot that the test holds, not the clocks: what a fleet is billed, and
/// so its budget deadline and the publications that follow it, cannot depend on how long a
/// run of the test took or when the heartbeat thread wrote.
fn host_node() -> TestNode {
    host_node_erasing(|_, _| ())
}

/// `host_node` whose host calls `after_erase(control root, fleet)` once its erasure of a
/// fleet's storage has removed it (a writer that comes late).
fn host_node_erasing(after_erase: impl Fn(&std::path::Path, &str) + Send + Sync + 'static) -> TestNode {
    use multiplet_meter::effects::{capture, log as effects_log};
    let node = TestNode::new();
    let log = capture::log_path(&node.root);
    let (boot, at) = (effects_log::boot_id(None).unwrap(), kernel::clock::monotonic_ns());
    effects_log::use_clock(&log, &boot, std::sync::Arc::new(move || at));
    let wall = kernel::clock::wall_time();
    effects_log::use_wall(&log, std::sync::Arc::new(move || wall));
    let control = node.root.clone();
    node.with_fleet_host_answering(move |request| match (request["operation"].as_str(), request["action"].as_str()) {
        (Some("capabilities"), _) => {
            let capabilities: Vec<&str> = state::CAPABILITIES.iter().copied().chain(["message_batch", "vm_startup"]).collect();
            Some(Ok(state::receipt(&json!({"capabilities": capabilities}))))
        }
        (Some("storage"), Some("forget")) => {
            let work = control.join("projects").join(request["fleet"].as_str().unwrap());
            Some(if request["dry_run"] == true {
                node::forget::files(&work).map(|(files, bytes)| json!({"uid": request["uid"], "files": files, "bytes": bytes,
                    "records": {}, "record_bytes": 0, "former": []}))
            } else {
                node::forget::remove(&work).map(|_| {
                    let _ = multiplet_meter::effects::fleets::erase(&control, request["fleet"].as_str().unwrap(), false);
                    after_erase(&control, request["fleet"].as_str().unwrap());
                    json!({"forgotten": true, "former": []})
                })
            })
        }
        (Some("storage"), Some("verify-forget")) => Some(Ok(json!({"clean": true, "remaining": []}))),
        _ => None,
    })
}

/// The pins of one run: two running fleets sharing one asset, then the first one stopped
/// and its deletion's dry run.
fn pins() -> String {
    let node = host_node();
    let assets = node.root.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    let (own, shared) = (b"#!/bin/sh\necho own\n".to_vec(), b"#!/bin/sh\necho shared\n".to_vec());
    let (own, shared) = ({ let s = sha256_hex(&own); std::fs::write(assets.join(&s), &own).unwrap(); s },
                         { let s = sha256_hex(&shared); std::fs::write(assets.join(&s), &shared).unwrap(); s });
    let a = create(&node, 1, &[&own, &shared]);
    let b = create(&node, 2, &[&shared]);
    node.run(&a);
    node.run(&b);
    check_written(&node);
    let mut lines = vec![];
    running_pins(&node, &a, &mut lines);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{a}/operations"), &body).0, 202);
    node.tick();
    check_written(&node);
    let (status, dry, _) = node.send("DELETE", &format!("/fleets/{a}"), "dry_run=1", None);
    assert_eq!(status, 200, "{dry}");
    lines.push(("DELETE dry run".into(), dry.to_string()));
    let root = node.root.parent().unwrap().to_str().unwrap().to_owned();
    let mut ids = vec![];
    lines.iter().map(|(what, text)| format!("{what} {}\n", normalized(text, &root, &mut ids))).collect()
}

#[test]
fn every_reader_answers_the_same_for_a_fleet_written_now() {
    let _turn = serial();
    let got = pins();
    if got != FIXTURE {
        let kept = tempfile::Builder::new().prefix("fleet_documents.").tempdir().unwrap().keep();
        let out = kept.join("Written.txt");
        std::fs::write(&out, &got).unwrap();
        panic!("a reader's answer changed; this run's are in {}", out.display());
    }
}

/// The fleet's console summary as stored.
fn summary(db: &rusqlite::Connection, fleet: &str) -> Value {
    let text: String = db.query_row("SELECT summary FROM fleet_console_specs WHERE seq=(SELECT seq FROM fleets WHERE name=?)", [fleet], |r| r.get(0))
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn the_console_summary_follows_a_spec_change_and_no_other_update() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let a = node.create_fleet(1, 2);
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    assert_eq!(summary(&db, &a)["agents"], 2);
    // A spec change: the fleet's next revision, with two more agents.
    let controller = node::env::controller(node::env::NodeEnv::open(&node.root).unwrap());
    controller
        .mutate(&a, |body| {
            let agents = body["agents"].as_array_mut().unwrap();
            for n in 2..4 {
                let mut agent = agents[0].clone();
                agent["id"] = json!(format!("added-{n}"));
                agents.push(agent);
            }
            Ok(())
        })
        .unwrap();
    let generation: i64 = db.query_row("SELECT generation FROM fleets WHERE name=?", [&a], |r| r.get(0)).unwrap();
    assert_eq!(generation, 2);
    assert_eq!(summary(&db, &a)["agents"], 4);
    // An update of neither the document nor the generation leaves the summary unwritten.
    db.execute_batch("CREATE TEMP TABLE written(n INTEGER);
        CREATE TEMP TRIGGER summary_written AFTER UPDATE ON main.fleet_console_specs BEGIN INSERT INTO written VALUES(1); END;
        CREATE TEMP TRIGGER summary_inserted AFTER INSERT ON main.fleet_console_specs BEGIN INSERT INTO written VALUES(1); END;").unwrap();
    let written = || db.query_row("SELECT count(*) FROM temp.written", [], |r| r.get::<_, i64>(0)).unwrap();
    db.execute("UPDATE fleets SET status_note='noted',updated=updated+1,observed_generation=generation,prepared=1,error=NULL WHERE name=?", [&a])
        .unwrap();
    assert_eq!(written(), 0);
    // Writing the generation does (a new document is a new revision, then the row's
    // generation: what the trigger is for, the control of this check).
    db.execute("UPDATE fleets SET generation=generation WHERE name=?", [&a]).unwrap();
    assert_eq!(written(), 1);
    assert_eq!(summary(&db, &a)["agents"], 4);
}

/// What `table` holds of `fleet`.
fn count(db: &rusqlite::Connection, table: &str, fleet: &str) -> i64 {
    let column = if table == "fleets" { "name" } else { "fleet" };
    db.query_row(&format!("SELECT count(*) FROM {table} WHERE {column}=?"), [fleet], |r| r.get(0)).unwrap()
}

/// A revision is deleted only by a fleet's erasure (`control_erasure::fleet_rows`), which
/// runs after the deletion's job commit has deleted the fleets row, with no operation of
/// the fleet queued, pending or running; retention deletes journal rows only. Erasing a
/// fleet removes its row and every revision, and leaves another fleet's.
#[test]
fn erasing_a_fleet_removes_its_row_and_its_revisions() {
    let _turn = serial();
    let node = host_node();
    let (a, b) = (node.create_fleet(1, 1), node.create_fleet(2, 1));
    node.run(&a);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{a}/operations"), &body).0, 202);
    node.tick();
    let db = rusqlite::Connection::open(node.root.join("control.sqlite")).unwrap();
    assert_eq!((count(&db, "fleets", &a), count(&db, "revisions", &a)), (1, 1));
    // The DELETE removes the fleet's record and answers pending; the lane erases the rest.
    let (status, v, _) = node.send("DELETE", &format!("/fleets/{a}"), "", None);
    assert_eq!((status, &v["error"]["code"]), (409, &json!("verification_pending")), "{v}");
    assert_eq!(count(&db, "fleets", &a), 0);
    let (status, v, _) = lane::after_lane(&node.root, || node.send("DELETE", &format!("/fleets/{a}"), "", None));
    assert_eq!(status, 200, "{v}");
    assert_eq!((count(&db, "fleets", &a), count(&db, "revisions", &a), count(&db, "operations", &a)), (0, 0, 0));
    assert_eq!((count(&db, "fleets", &b), count(&db, "revisions", &b)), (1, 1));
    let document: Option<String> = db.query_row("SELECT spec FROM fleet_documents WHERE name=?", [&b], |r| r.get(0)).unwrap();
    assert!(document.is_some_and(|d| d.contains("\"agents\"")));
}

/// Between the DELETE's answer and the end of the erasure the fleet is gone for every
/// reader and writer: a start (resume) is refused, the list and the fleet's view lack it.
#[test]
fn a_fleet_being_erased_cannot_be_started_or_listed() {
    let _turn = serial();
    let node = host_node();
    let a = node.create_fleet(1, 1);
    node.run(&a);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{a}/operations"), &body).0, 202);
    node.tick();
    assert!(node.get("/fleets").1["items"].to_string().contains(&a), "listed before its DELETE");
    let (status, v, _) = node.send("DELETE", &format!("/fleets/{a}"), "", None);
    assert_eq!((status, &v["error"]["code"]), (409, &json!("verification_pending")), "{v}");
    let resume = json!({"op": "resume", "args": {}, "request_id": "0190cccc-0000-7000-8000-000000000002"});
    let (status, v) = node.post(&format!("/fleets/{a}/operations"), &resume);
    assert!(status >= 400, "a fleet being erased was started: {status} {v}");
    let (status, v) = node.get("/fleets");
    assert_eq!(status, 200, "{v}");
    assert!(v["items"].is_array() && !v["items"].to_string().contains(&a), "{v}");
    // Its view: refused by the fence (as after the erasure), never a live fleet.
    let gone = || {
        let (status, v) = node.get(&format!("/fleets/{a}"));
        assert!(status == 404 || (status, &v["error"]["message"]) == (409, &json!("fleet deletion fenced this writer")), "{status} {v}");
    };
    gone();
    let (status, v, _) = lane::after_lane(&node.root, || node.send("DELETE", &format!("/fleets/{a}"), "", None));
    assert_eq!(status, 200, "{v}");
    gone();
}

/// A writer that comes after the erasure has removed a fleet's effects folder (the node's
/// sample window coming due with readings taken while the fleet ran) does not bring the
/// folder back: its records of the erased fleet are dropped, the deletion completes and
/// nothing of the fleet is left under the effects logs.
#[test]
fn a_late_writer_cannot_bring_back_an_erased_fleets_effects_folder() {
    use multiplet_meter::effects::schema::{Effect, VmResourceSample};
    let _turn = serial();
    let node = host_node_erasing(|control, fleet| {
        let sample = VmResourceSample { memory_rss_bytes: Some(1 << 20), ..VmResourceSample::new(&format!("projects/{fleet}"), "vm-0") };
        let batch = Effect::ResourceSampleBatch { samples: vec![sample], ticks: vec![] };
        multiplet_meter::effects::ingest::append(control, &[batch]).unwrap();
    });
    let a = node.create_fleet(1, 1);
    node.run(&a);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{a}/operations"), &body).0, 202);
    node.tick();
    let (status, v, _) = node.send("DELETE", &format!("/fleets/{a}"), "", None);
    assert_eq!((status, &v["error"]["code"]), (409, &json!("verification_pending")), "{v}");
    let (status, v, _) = lane::after_lane(&node.root, || node.send("DELETE", &format!("/fleets/{a}"), "", None));
    assert_eq!(status, 200, "{v}");
    assert!(!multiplet_meter::effects::fleets::dir(&node.root, &a).exists());
}

/// A deletion already checking (`verifying`) when a writer of an earlier release made the
/// fleet's effects folder again after the host's erasure: the check erases it again and
/// the deletion completes, instead of answering 409 for ever.
#[test]
fn a_deletion_finishes_when_an_earlier_release_made_the_effects_folder_again() {
    let _turn = serial();
    let node = host_node_erasing(|control, fleet| {
        let dir = multiplet_meter::effects::fleets::dir(control, fleet);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("effects.log"), b"").unwrap();
    });
    let a = node.create_fleet(1, 1);
    node.run(&a);
    let body = json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"});
    assert_eq!(node.post(&format!("/fleets/{a}/operations"), &body).0, 202);
    node.tick();
    let (status, v, _) = node.send("DELETE", &format!("/fleets/{a}"), "", None);
    assert_eq!((status, &v["error"]["code"]), (409, &json!("verification_pending")), "{v}");
    let (status, v, _) = lane::after_lane(&node.root, || node.send("DELETE", &format!("/fleets/{a}"), "", None));
    assert_eq!(status, 200, "{v}");
    assert!(!multiplet_meter::effects::fleets::dir(&node.root, &a).exists());
}
