//! What a node tells about its fleets, on a real node: the fleet list by cursor and by ids
//! (and the console's index), each fleet's agents, events, metrics and VMs, its usage and
//! its OOM terminations, and the lifetime a fleet file without one gets.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{serial, TestNode};
use std::path::PathBuf;

/// A running fleet of `agents` agents: its id and run folder.
fn running(node: &TestNode, n: u8, agents: u64) -> (String, PathBuf) {
    let id = node.create_fleet(n, agents);
    node.run(&id);
    (id.clone(), node.root.join("projects").join(&id))
}

fn operation(node: &TestNode, fleet: &str, body: &Value) -> (u16, Value) {
    node.post(&format!("/fleets/{fleet}/operations"), body)
}

fn get(node: &TestNode, path: &str, query: &str) -> (u16, Value) {
    let (status, v, _) = node.send("GET", path, query, None);
    (status, v)
}

#[test]
fn fleets_are_listed_by_cursor_by_ids_and_as_the_consoles_index() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (one, _) = running(&node, 1, 1);
    let two = node.create_fleet(2, 1);
    let three = node.create_fleet(3, 1);
    let (status, page) = get(&node, "/fleets", "limit=2");
    assert_eq!(status, 200, "{page}");
    let ids = |page: &Value| page["items"].as_array().unwrap().iter().map(|f| f["fleet_id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!((ids(&page), &page["next_cursor"]), (vec![one.clone(), two.clone()], &json!("2")), "{page}");
    let (_, rest) = get(&node, "/fleets", "limit=2&cursor=2");
    assert_eq!((ids(&rest), &rest["next_cursor"]), (vec![three.clone()], &Value::Null), "{rest}");
    let unknown = "0190aaaa-0000-7000-8000-0000000000ff";
    let (status, picked) = get(&node, "/fleets", &format!("ids={three},{unknown},{one}"));
    assert_eq!((status, ids(&picked)), (200, vec![three.clone(), one.clone()]), "{picked}");
    for q in ["limit=101", "limit=0", "view=other", &format!("ids={one}&limit=2"), "ids=x", "bogus=1"] {
        assert_eq!(get(&node, "/fleets", q).0, 400, "{q}");
    }

    // The console's index: each fleet's lifecycle and counts; usage.at only as a last resort
    // for when it stopped, so a fleet with a stop time has none.
    let (status, index) = get(&node, "/fleets", "view=console");
    assert_eq!(status, 200, "{index}");
    let first = &index["items"][0];
    assert_eq!((&first["fleet_id"], &first["phase"]), (&json!(one), &json!("running")), "{index}");
    assert!(first["created_at"].is_string() && first.get("agents").is_some(), "{first}");
    let (status, v) = operation(&node, &one, &json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"}));
    assert!(status == 200 || status == 202, "{v}");
    node.tick();
    let (_, index) = get(&node, "/fleets", "view=console");
    let first = &index["items"][0];
    assert_eq!(first["phase"], "stopped", "{first}");
    if first["stop"]["at"].as_str().is_some_and(|s| !s.is_empty()) {
        assert!(first.get("usage").is_none(), "{first}");
    }
}

#[test]
fn agents_are_paged_and_filtered_and_events_are_bounded() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, _) = running(&node, 1, 2);
    let agents = format!("/fleets/{id}/agents");
    let (status, all) = get(&node, &agents, "");
    assert_eq!(status, 200, "{all}");
    let names: Vec<&str> = all["items"].as_array().unwrap().iter().map(|a| a["agent_id"].as_str().unwrap()).collect();
    assert_eq!(names, ["a-0000", "a-0001"], "{all}");
    let (_, first) = get(&node, &agents, "limit=1");
    assert_eq!((&first["items"][0]["agent_id"], &first["next_cursor"]), (&json!("a-0000"), &json!("1")), "{first}");
    let (_, second) = get(&node, &agents, "limit=1&cursor=1");
    assert_eq!((&second["items"][0]["agent_id"], &second["next_cursor"]), (&json!("a-0001"), &Value::Null), "{second}");
    // The light view filters by text without reading transcripts.
    let (status, light) = get(&node, &agents, "light=1&q=0001&limit=50");
    assert_eq!((status, &light["filtered_count"], &light["items"][0]["agent_id"]), (200, &json!(1), &json!("a-0001")), "{light}");
    for q in ["limit=101", "limit=0", "bogus=1"] {
        assert_eq!(get(&node, &agents, q).0, 400, "{q}");
    }
    let events = format!("/fleets/{id}/events");
    let (status, log) = get(&node, &events, "limit=500");
    assert_eq!(status, 200, "{log}");
    assert!(!log["items"].as_array().unwrap().is_empty() && log["next_after"].as_i64() > Some(0), "{log}");
    let after = log["next_after"].as_i64().unwrap();
    let (_, none) = get(&node, &events, &format!("after={after}"));
    assert_eq!((&none["items"], &none["next_after"]), (&json!([]), &json!(after)), "{none}");
    assert_eq!(get(&node, &events, "limit=501").0, 400);
    assert_eq!(get(&node, "/fleets/0190aaaa-0000-7000-8000-0000000000ff/agents", "").0, 404);
}

#[test]
fn metrics_summarize_the_resource_samples_in_the_window_and_vms_their_utilization() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, 2);
    let metrics = format!("/fleets/{id}/metrics");
    let (status, empty) = get(&node, &metrics, "window_s=300");
    assert_eq!(status, 200, "{empty}");
    assert!(empty["vms"]["utilization"].is_null(), "{empty}");

    // Resource samples as the host records them: a stale tick outside the window and two recent ones.
    {
        use multiplet_meter::effects::{capture, ingest, log, schema::{Effect, VmResourceSample}};
        let path = capture::log_path(&multiplet_meter::execution_meter::root_of(&work));
        let now = kernel::clock::wall_time();
        let at = std::sync::Arc::new(std::sync::Mutex::new(0.0f64));
        let (clock, wall) = (at.clone(), at.clone());
        log::use_clock(&path, "boot-t", std::sync::Arc::new(move || (*clock.lock().unwrap() * 1e9) as i128));
        log::use_wall(&path, std::sync::Arc::new(move || *wall.lock().unwrap()));
        for (age, mib, cpu) in [(1000.0, 900u64, None), (20.0, 100, Some(1_000_000_000u64)), (10.0, 300, Some(6_000_000_000))] {
            *at.lock().unwrap() = now - age;
            let vm = |id: &str, cpu| VmResourceSample { fleet: ".".into(), vm: id.into(), cpu_usage_ns: cpu, memory_rss_bytes: Some(mib << 20),
                memory_limit_bytes: None, guaranteed_mib: None, granted_mib: None, ..VmResourceSample::new("", "") };
            ingest::append(&work, &[Effect::ResourceSampleBatch { samples: vec![vm("a-0000", cpu), vm("a-0001", None)], ticks: Vec::new() }]).unwrap();
        }
    }
    // Utilization samples as the observer writes them, every 15 s: one VM at 10% CPU and 100 MiB,
    // the other at 90% and 480 MiB.
    std::fs::create_dir_all(work.join("telemetry/utilization")).unwrap();
    let now = kernel::clock::wall_time();
    let series: String = (0..=20).map(|i| {
        let at = now - 300.0 + 15.0 * i as f64;
        format!("{}\n", json!({"at": at, "v": {"a-0000": [i * 1_500_000_i64, 0, 0, 0, 100.0, null],
                                                "a-0001": [i * 13_500_000_i64, 0, 0, 0, 480.0, null]}}))
    }).collect();
    std::fs::write(work.join("telemetry/utilization/current.jsonl"), series).unwrap();
    forget(&node, &id);
    let (status, m) = get(&node, &metrics, "window_s=300");
    assert_eq!(status, 200, "{m}");
    let util = &m["vms"]["utilization"];
    assert_eq!((&util["vms_measured"], &util["stale"], &util["cpu"]["vms_under_20pct"]), (&json!(2), &json!(false), &json!(1)), "{m}");
    assert_eq!(util["memory"]["resident_mib"], 580.0, "{m}");
    assert_eq!(util["cpu"]["used_mean"], 1.0, "{m}");
    let (status, vms) = get(&node, &format!("/fleets/{id}/vms"), "limit=1&cursor=1&window_s=60");
    assert_eq!(status, 200, "{vms}");
    assert_eq!(vms["items"][0]["vm_id"], "a-0001", "{vms}");
    assert_eq!(vms["items"][0]["utilization"]["memory"]["resident_mib"], 480.0, "{vms}");
    for q in ["window_s=5", "window_s=999999", "bogus=1"] {
        assert_eq!(get(&node, &metrics, q).0, 400, "{q}");
    }
    assert_eq!(get(&node, &format!("/fleets/{id}/vms"), "window_s=5").0, 400);
}

/// The fleet's uid (its usage epoch is `u:<uid>`).
fn uid(node: &TestNode, id: &str) -> String {
    node.get(&format!("/fleets/{id}")).1["usage"]["epoch"].as_str().unwrap().trim_start_matches("u:").to_owned()
}

/// The metrics cache of a fleet is per process: start each read afresh.
fn forget(node: &TestNode, id: &str) {
    node::handlers::forget_metrics(&uid(node, id)).unwrap();
}

#[test]
fn a_fleet_that_ran_reports_its_counted_usage_and_an_unreadable_log_reports_none() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, _) = running(&node, 1, 1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let (status, v) = operation(&node, &id, &json!({"op": "stop", "args": {"reason": "requested"}, "request_id": "0190cccc-0000-7000-8000-000000000001"}));
    assert!(status == 200 || status == 202, "{v}");
    node.tick();
    let (_, fleet) = node.get(&format!("/fleets/{id}"));
    assert_eq!((&fleet["phase"], &fleet["usage"]["quality"], &fleet["usage"]["running"]), (&json!("stopped"), &json!("exact"), &json!(false)), "{fleet}");
    assert!(fleet["usage"]["sequence"].as_u64() > Some(0), "a fleet that ran never reports the zero counter: {fleet}");

    // An effects log that cannot be read (a directory in its place) is doubt: no usage at all.
    let other = TestNode::new().with_fleet_host();
    let idle = other.create_fleet(2, 1);
    let effects = multiplet_meter::effects::capture::log_path(&other.root);
    let _ = std::fs::remove_file(&effects);
    std::fs::create_dir_all(&effects).unwrap();
    let (status, fleet) = other.get(&format!("/fleets/{idle}"));
    assert_eq!(status, 200, "{fleet}");
    assert!(fleet.get("usage").is_none(), "{fleet}");
}

#[test]
fn an_oom_killed_vm_shows_its_agent_failed_with_the_reason() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, 2);
    // The harness saw both agents stop; the host recorded VM a-0000 killed at its memory limit.
    let now = kernel::clock::wall_time();
    std::fs::create_dir_all(work.join("agents")).unwrap();
    std::fs::write(work.join("agents/observed.json"), json!({"at": now, "agents": [
        {"id": "a-0000", "state": "stopped", "healthy": true, "last_activity_ms": now * 1000.0},
        {"id": "a-0001", "state": "stopped", "healthy": true, "last_activity_ms": now * 1000.0}]}).to_string()).unwrap();
    use nodecore::memory_failures as mf;
    let incarnation = mf::Incarnation { at: Some(now - 60.0), cgroup: None, memory_events_at_start: None };
    let hit = mf::Kill { oom_kills: 1, limit: "vm".into(), group: None };
    let vm = mf::Vm { id: "a-0000".into(), memory_mib: Some(512), memory_limit_mib: None };
    mf::record(&node::host_observe::HostLedger, &work, &uid(&node, &id), &vm, &incarnation, &hit, &["a-0000".into()], now).unwrap();

    let (_, agents) = get(&node, &format!("/fleets/{id}/agents"), "");
    let states: Vec<(&str, &str)> = agents["items"].as_array().unwrap().iter()
        .map(|a| (a["agent_id"].as_str().unwrap(), a["state"].as_str().unwrap())).collect();
    assert_eq!(states, [("a-0000", "failed"), ("a-0001", "stopped")], "{agents}");
    assert_eq!(agents["summary"]["attention"], 1, "{agents}");
    forget(&node, &id);
    let (_, metrics) = get(&node, &format!("/fleets/{id}/metrics"), "");
    assert_eq!((&metrics["agents"]["failed"], &metrics["agents"]["stopped"]), (&json!(1), &json!(1)), "{metrics}");
    let (_, fleet) = node.get(&format!("/fleets/{id}"));
    let failures = &fleet["out_of_memory"];
    assert_eq!((&failures["reason"], &failures["kills"], &failures["agents"]), (&json!("agent VM out of memory"), &json!(1), &json!(["a-0000"])), "{fleet}");
}

#[test]
fn a_fleet_file_without_a_lifetime_runs_until_stopped() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let mut file = state::fleet_file(1);
    file["spec"].as_object_mut().unwrap().remove("lifetime");
    let id = "0190aaaa-0000-7000-8000-000000000001";
    let (status, v) = node.post("/fleets", &json!({"request_id": "0190bbbb-0000-7000-8000-000000000001", "fleet_id": id, "spec": file}));
    assert_eq!(status, 202, "{v}");
    let (_, fleet) = node.get(&format!("/fleets/{id}"));
    assert_eq!((&fleet["lifetime_mode"], &fleet["lifetime_s"]), (&json!("manual"), &Value::Null), "{fleet}");
    // A lifetime the request gives is the fleet's.
    let other = "0190aaaa-0000-7000-8000-000000000002";
    let (status, v) = node.post("/fleets", &json!({"request_id": "0190bbbb-0000-7000-8000-000000000002", "fleet_id": other, "lifetime_s": 120, "spec": file}));
    assert_eq!(status, 202, "{v}");
    let (_, fleet) = node.get(&format!("/fleets/{other}"));
    assert_eq!((&fleet["lifetime_mode"], &fleet["lifetime_s"]), (&json!("finite"), &json!(120)), "{fleet}");
}

#[test]
fn files_the_service_may_not_touch_answer_what_was_denied() {
    use std::os::unix::fs::PermissionsExt;
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (id, work) = running(&node, 1, 1);
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0)).unwrap();
    let readable = std::fs::read_dir(&work).is_ok();
    let (status, v) = node.get(&format!("/fleets/{id}"));
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return; // the test runs with privileges that open anything
    }
    assert_eq!((status, v["error"]["code"].as_str()), (500, Some("internal")), "{v}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("permission denied on this node: "), "{v}");
}

#[test]
fn token_output_rate_starts_unknown_and_resets_when_the_counter_drops() {
    // Token output rate: initial sample -> None, monotonic increase -> positive rate, reset -> None
    let uid = "history-rate-test";
    assert_eq!(
        node::handlers::ModelActivity::read(json!({"at": 10.0, "agents": [{"generated_tokens": 100}]})).unwrap().output_rate(uid, 60).unwrap(),
        None
    );
    assert_eq!(
        node::handlers::ModelActivity::read(json!({"at": 20.0, "agents": [{"generated_tokens": 200}]})).unwrap().output_rate(uid, 60).unwrap(),
        Some(10.0)
    );
    // Counter drop resets history
    assert_eq!(
        node::handlers::ModelActivity::read(json!({"at": 25.0, "agents": [{"generated_tokens": 50}]})).unwrap().output_rate(uid, 60).unwrap(),
        None
    );
}

#[test]
fn capacity_is_the_nodes_headroom_less_what_waits_for_a_reservation() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let (status, empty) = node.get("/capacity");
    assert_eq!(status, 200, "{empty}");
    assert_eq!((&empty["queue_depth"], &empty["pending"], &empty["held"]), (&json!(0), &json!({"cpu": 0.0, "memory_mib": 0, "vms": 0}), &json!(false)), "{empty}");
    assert!(empty["memory_mib"].as_i64() > Some(0) && empty["network_slots"].is_number(), "{empty}");
    // An accepted fleet that holds no reservation yet is subtracted as pending demand.
    node.create_fleet(1, 2);
    let (_, queued) = node.get("/capacity");
    assert_eq!((&queued["queue_depth"], &queued["pending"]["vms"]), (&json!(1), &json!(2)), "{queued}");
    assert!(queued["pending"]["memory_mib"].as_i64() >= Some(1024), "at least what its VMs are guaranteed: {queued}");
    assert_eq!(get(&node, "/capacity", "x=1").0, 400);
}

#[test]
fn a_build_is_resolved_and_read_by_its_tag_and_an_unknown_tag_is_not_found() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    let sha = "a".repeat(64);
    let (status, resolved) = node.post("/builds/resolve", &json!({"base": "golden", "setup_sha256": sha}));
    assert_eq!(status, 200, "{resolved}");
    let tag = resolved["tag"].as_str().unwrap_or_else(|| panic!("{resolved}")).to_owned();
    assert!(tag.starts_with("img-sha256-"), "{resolved}");
    assert_eq!(node.post("/builds/resolve", &json!({"base": "golden"})).0, 400);
    assert_eq!(node.get("/builds/not-a-tag").0, 404);
    assert_eq!(node.get(&format!("/builds/img-sha256-{}", "b".repeat(64))).0, 404);
}

#[test]
fn the_node_metrics_are_prometheus_text_and_a_build_log_is_each_images_tail() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let (status, metrics) = node.get("/metrics");
    assert_eq!(status, 200, "{metrics}");
    assert_eq!(metrics["content_type"], "text/plain; version=0.0.4");
    assert!(metrics["text"].as_str().unwrap().contains("# TYPE"), "{metrics}");
    assert_eq!(get(&node, "/metrics", "x=1").0, 400);

    let (id, _) = running(&node, 1, 1);
    let (status, log) = node.get(&format!("/fleets/{id}/build-log"));
    assert_eq!(status, 200, "{log}");
    assert_eq!(log["fleet_id"], json!(id));
    let image = &log["items"][0];
    assert!(image["tag"].as_str().is_some_and(|t| t.starts_with("img-sha256-")) && image.get("log").is_some(), "{log}");
    let name = image["image"].as_str().unwrap();
    assert_eq!(get(&node, &format!("/fleets/{id}/build-log"), &format!("image={name}&tail_bytes=10")).0, 200);
    assert_eq!(get(&node, &format!("/fleets/{id}/build-log"), "image=nope").0, 404);
    assert_eq!(get(&node, &format!("/fleets/{id}/build-log"), "tail_bytes=0").0, 400);
}
