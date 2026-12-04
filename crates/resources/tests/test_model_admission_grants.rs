//! Grant sharing, decay, reporting, and provider/kind separation in model admission.

use resources::{
    admission,
    system, Result,
};
use serde_json::{json, Value};
use std::path::Path;

#[test]
fn test_admission_keeps_providers_and_models_apart() {
    let models = json!({
        "default": {"kind": "sglang", "url": "http://192.0.2.10:30000", "ranks": 8},
        "claude": {"mode": "anthropic", "model": "claude-sonnet-4-5", "admission": 3},
        "haiku": {"mode": "anthropic", "model": "claude-haiku-4-5", "admission": 5},
    });
    let cfg = json!({"models": models});
    assert_eq!(
        admission::cap(&cfg, Some(&json!({"kind": "anthropic", "url": "https://api.anthropic.com", "model": "claude-sonnet-4-5"}))).unwrap(),
        3
    );
    assert_eq!(
        admission::cap(&cfg, Some(&json!({"kind": "anthropic", "url": "https://api.anthropic.com", "model": "claude-haiku-4-5"}))).unwrap(),
        5
    );
}

#[test]
fn test_one_router_url_keeps_kinds_apart_in_admission() {
    let models = json!({
        "claude": {"mode": "anthropic", "model": "m", "url": "https://gw.test", "admission": 3},
        "gpt": {"mode": "responses", "model": "m", "url": "https://gw.test", "admission": 5},
    });
    let cfg = json!({"models": models});
    assert_eq!(
        admission::cap(&cfg, Some(&json!({"kind": "anthropic", "url": "https://gw.test", "model": "m"}))).unwrap(),
        3
    );
    assert_eq!(
        admission::cap(&cfg, Some(&json!({"kind": "responses", "url": "https://gw.test", "model": "m"}))).unwrap(),
        5
    );
}

#[test]
fn test_the_managed_endpoint_share_plus_hosted_slots() {
    let d = tempfile::tempdir().unwrap();
    let models = json!({
        "default": {"kind": "sglang", "url": "http://192.0.2.10:30000", "ranks": 8},
        "glm": {"mode": "openai-chat", "url": "https://openrouter.ai/api/v1", "model": "z-ai/glm-4.6", "admission": 2},
    });
    let config = json!({"models": models, "hostRoot": d.path().join("host"), "controlRoot": d.path().join("control")});
    let applied = json!({
        "model": {"kind": "sglang", "url": "http://192.0.2.10:30000", "ranks": 8},
        "models": {"profile:glm": {"url": "https://openrouter.ai/api/v1", "model": "z-ai/glm-4.6", "kind": "chat"}},
        "instances": [
            {"id": "a0", "model": "profile:glm"},
            {"id": "a1", "model": "profile:glm"},
            {"id": "a2", "model": "profile:glm"},
            {"id": "a3"},
            {"id": "a4"},
        ],
        "model_threads": 5,
    });
    let work = d.path().join("projects/fleet");
    assert_eq!(
        admission::prepare("uid-1", &work, &config, &applied, None, None).unwrap(),
        Some(json!(4))
    );
    assert_eq!(multiplet_kernel::fs::read::<serde_json::Value>(&work.join("agents/model_inflight")).unwrap(), Some(json!(4)));
    let endpoint = admission::endpoint_root(&config, &applied["model"]).unwrap().unwrap();
    let member = &multiplet_kernel::fs::read::<serde_json::Value>(&endpoint.join("registry.json")).unwrap().unwrap()["members"]["uid-1"];
    assert_eq!((&member["agents"], &member["static"]), (&json!(2), &json!(2)));
}

/// A member process: runs until the test ends it.
struct Member(std::process::Child);

impl Member {
    fn start() -> Member {
        Member(std::process::Command::new("sleep").arg("60").spawn().unwrap())
    }
    fn identity(&self) -> Value {
        system::identity_value(self.0.id().into())
    }
    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        self.end();
    }
}

/// The admission daemon on `root` in a thread, passing every 0.2 s; its state.json is
/// read as it changes until it exits (when no member is left).
fn daemon(root: &Path) -> std::thread::JoinHandle<Result<()>> {
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let mut config = (*multiplet_config::get()).clone();
        config.admission.period_s = 0.2;
        config.admission.grant_poll_s = 0.1;
        multiplet_config::set_thread(std::sync::Arc::new(config));
        admission::serve(&root)
    })
}

fn state(root: &Path) -> Option<Value> {
    multiplet_kernel::fs::read::<serde_json::Value>(&root.join("state.json")).ok().flatten()
}

/// Wait until the daemon's state satisfies `done`; the minute is a hang guard (the daemon
/// passes every 0.2 s, as often as a loaded machine lets it).
fn until(root: &Path, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Some(state) = state(root).filter(|state| done(state)) {
            return state;
        }
        assert!(std::time::Instant::now() < deadline, "the daemon never got there: {:?}", state(root));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn grant_doc(admission: i64, cache: f64, floor: i64, hold_s: f64, half_life_s: f64, received_at: f64, seq: i64) -> Value {
    json!({
        "grants": {
            "http://127.0.0.1:1": {
                "admission": admission,
                "cacheShare": cache,
                "floor": {"admission": floor, "cacheShare": 0.04},
                "half_life_s": half_life_s,
                "hold_s": hold_s,
                "issued_at": 1000.0,
                "received_at": received_at,
                "seq": seq,
                "server": "gpu-node",
                "total": {"admission": 2560, "cacheShare": 1.0},
                "url": "http://127.0.0.1:1"
            }
        }
    })
}

#[test]
fn test_an_idle_endpoint_shows_its_grant_not_its_last_busy_frame() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let mut member = Member::start();
    let now = multiplet_kernel::clock::wall_time();
    multiplet_kernel::fs::atomic_json(&root.join("model-grants.json"), &grant_doc(900, 0.4, 128, 120.0, 60.0, now, 1)).unwrap();
    multiplet_kernel::fs::atomic_json(
        &root.join("registry.json"),
        &json!({"url": "http://127.0.0.1:1", "cap": 512, "ranks": 8, "control_root": root,
                "members": {"a": {"agents": 256, "model_threads": 256, "cap": root.join("cap"), "work": root, "process": member.identity()}}}),
    )
    .unwrap();
    let serving = daemon(root);
    let busy = until(root, |state| state["assigned"] == json!(256));
    assert_eq!((&busy["reason"], &busy["limit"]), (&json!("grant"), &json!(900)));
    let keys: Vec<_> = busy["grant"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["server","admission","cacheShare","state","floor","total"]);
    let registry = multiplet_kernel::fs::read::<Value>(&root.join("registry.json")).unwrap().unwrap();
    assert_eq!(registry["grant"].to_string(), busy["grant"].to_string());
    member.end();
    serving.join().unwrap().unwrap();
    let state = state(root).unwrap();
    assert_eq!(state["idle"], json!(true));
    assert_eq!(state["assigned"], json!(0));
    assert_eq!(state["limit"], json!(900));
    assert_eq!(state["grant"]["state"], json!("granted"));
    assert!(admission::started(root, now, 0.3).unwrap_err().is(resources::Kind::Control));
}

#[test]
fn test_a_grant_cut_off_from_the_control_plane_decays_in_the_daemon() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let mut member = Member::start();
    let grants = root.join("model-grants.json");
    // Held for an hour: the daemon's first pass sees it in full however late it comes.
    multiplet_kernel::fs::atomic_json(&grants, &grant_doc(900, 0.4, 100, 3600.0, 1.0, multiplet_kernel::clock::wall_time(), 1)).unwrap();
    multiplet_kernel::fs::atomic_json(
        &root.join("registry.json"),
        &json!({"url": "http://127.0.0.1:1", "cap": 512, "ranks": 8, "control_root": root,
                "members": {"a": {"agents": 1024, "model_threads": 1024, "cap": root.join("cap"), "work": root, "process": member.identity()}}}),
    )
    .unwrap();
    let serving = daemon(root);
    let granted = until(root, |state| state["assigned"].as_i64().is_some_and(|n| n > 0));
    assert_eq!((&granted["limit"], &granted["grant"]["state"]), (&json!(900), &json!("granted")), "{granted}");
    // Then nothing more from the control plane: the same lease, received now, is held for 1 s
    // and then halves every second toward its floor, which it reaches about 10.6 s from now.
    // The daemon passes every 0.2 s and needs no new lease to follow it down.
    multiplet_kernel::fs::atomic_json(&grants, &grant_doc(900, 0.4, 100, 1.0, 1.0, multiplet_kernel::clock::wall_time(), 1)).unwrap();
    let decaying = until(root, |state| state["grant"]["state"] == json!("decaying"));
    let limit = decaying["limit"].as_i64().unwrap();
    assert!(100 < limit && limit < 900, "{decaying}");
    let floor = until(root, |state| state["grant"]["state"] == json!("floor"));
    assert_eq!(floor["limit"], json!(100));
    assert_eq!(multiplet_kernel::fs::read::<serde_json::Value>(&root.join("cap")).unwrap(), Some(json!(100)));
    member.end();
    serving.join().unwrap().unwrap();
}

#[test]
fn test_the_report_counts_running_starting_and_queued_agents() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let url = "http://127.0.0.1:1";
    let config = json!({
        "models": {"default": {"kind": "sglang", "url": url, "ranks": 8, "admission": 512}},
        "controlRoot": root,
        "hostRoot": root.join("host")
    });
    let registry = admission::url_root(&root.join("host"), url).join("registry.json");
    let current = system::identity_value(std::process::id() as i64);
    multiplet_kernel::fs::atomic_json(
        &registry,
        &json!({"url": url, "cap": 512, "members": {"a": {"process": current, "agents": 256, "model_threads": 256}}}),
    )
    .unwrap();

    let without_grant = admission::report(&config, Some(&json!({url: 64})), Some(1000.0)).unwrap();
    assert_eq!(without_grant.len(), 1);
    assert_eq!(without_grant[0]["demand"], json!({"agents": 320, "running": 256, "starting": 0, "queued": 64}));
    assert_eq!(without_grant[0]["in_effect"]["admission"], json!(512));
    assert!(without_grant[0]["grant"].is_null());

    multiplet_kernel::fs::atomic_json(&root.join("model-grants.json"), &grant_doc(700, 0.25, 128, 120.0, 60.0, 1000.0, 1)).unwrap();
    let with_grant = admission::report(&config, None, Some(1000.0)).unwrap();
    assert_eq!(with_grant[0]["demand"], json!({"agents": 256, "running": 256, "starting": 0, "queued": 0}));
    assert_eq!(with_grant[0]["in_effect"]["admission"], json!(700));
    assert_eq!(with_grant[0]["grant"]["state"], json!("granted"));
}

#[test]
fn test_fleets_share_the_grant_in_the_same_proportions() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let now = multiplet_kernel::clock::wall_time();
    let leases = [grant_doc(800, 0.3, 128, 120.0, 60.0, now, 1), grant_doc(400, 0.15, 128, 120.0, 60.0, now, 2)];
    let grants = root.join("model-grants.json");
    let config = json!({"hostRoot": root.join("host"), "controlRoot": root, "harnessAdmission": 512});
    let model = json!({"kind": "sglang", "url": "http://127.0.0.1:1", "ranks": 8});
    let endpoint = admission::endpoint_root(&config, &model).unwrap().unwrap();

    let gates = |ids: &[&str]| -> Vec<i64> {
        ids.iter()
            .map(|id| multiplet_kernel::fs::read::<serde_json::Value>(&root.join("projects").join(id).join("agents/model_inflight")).unwrap().unwrap().as_i64().unwrap())
            .collect()
    };
    let mut names = Vec::new();
    let mut members = Vec::new();
    for (uid, count, expected) in [
        ("a", 256usize, vec![256]),
        ("b", 768, vec![128, 384]),
        ("c", 256, vec![160, 480, 160]),
    ] {
        if uid == "c" {
            multiplet_kernel::fs::atomic_json(&grants, &leases[0]).unwrap();
        }
        let member = Member::start();
        let applied = json!({"model": model, "instances": vec![json!({}); count], "model_threads": count});
        admission::prepare(uid, &root.join("projects").join(uid), &config, &applied, Some(&member.identity()), None).unwrap();
        members.push(member);
        names.push(uid);
        assert_eq!(gates(&names), expected);
    }

    let serving = daemon(&endpoint);
    until(&endpoint, |state| state["limit"] == json!(800));
    multiplet_kernel::fs::atomic_json(&grants, &leases[1]).unwrap(); // the control plane halves the grant
    let busy = until(&endpoint, |state| state["limit"] == json!(400));
    assert_eq!(busy["assignments"], json!({"a": 80, "b": 240, "c": 80}));
    assert_eq!(gates(&names), vec![80, 240, 80]);
    members.iter_mut().for_each(Member::end);
    serving.join().unwrap().unwrap();
}

#[test]
fn managed_selection_defers_rank_use_to_registration() {
    let dir = tempfile::tempdir().unwrap();
    let config = json!({"hostRoot":dir.path()});
    let mut applied = json!({"model":{"kind":"sglang","url":"http://example.test"},
                             "instances":[{"id":"one"}], "model_threads":1});
    for rank in [json!(0), json!("bad")] {
        applied["model"]["ranks"] = rank;
        let endpoint = admission::endpoint_root(&config, &applied["model"]).unwrap().unwrap();
        admission::prepare("fleet", &dir.path().join("projects/fleet"), &config, &applied, None, None).unwrap();
        let registry = multiplet_kernel::fs::read::<Value>(&endpoint.join("registry.json")).unwrap().unwrap();
        assert_eq!(registry["ranks"], 1);
        assert_eq!(registry["members"]["fleet"]["agents"], 1);
    }
}

#[test]
fn observe_members_returns_registration_and_rank_tokens_by_fleet() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("runtime")).unwrap();
    std::fs::write(dir.path().join("runtime/affordance.json"), "{}").unwrap();
    let registry = json!({"url":"http://example.test","ranks":2,"members":{"fleet":{
        "work":dir.path(), "registration":{"revision":3}, "process":system::identity_value(std::process::id() as i64)
    }}});
    let observed: serde_json::Map<String, Value> = admission::observe_members(&registry).unwrap();
    assert_eq!(Value::Object(observed), json!({"fleet":[{"revision":3},[0,0]]}));
}

#[test]
fn grant_lookup_uses_the_last_valid_normalized_key() {
    let dir = tempfile::tempdir().unwrap();
    let url = "http://127.0.0.1:1";
    let mut doc = grant_doc(700, 0.25, 128, 120.0, 60.0, 1000.0, 1);
    let mut last = doc["grants"][url].clone();
    last["admission"] = json!(800);
    doc["grants"][format!("{url}/")] = last.clone();
    doc["grants"][format!("{url}//")] = json!({"broken":true});
    std::fs::write(dir.path().join("model-grants.json"), doc.to_string()).unwrap();
    let control = json!(dir.path());
    let stored = resources::grants::read_all(Some(&control)).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[url]["admission"], 800);
    let view = resources::runtime::grants_current(&control, &json!(format!("{url}///")), Some(1001.0)).unwrap().unwrap();
    assert_eq!(view.to_string(), multiplet_spec::grants::effective(&last, 1001.0).unwrap().to_string());

    // A registry URL that normalizes to the empty key still selects a stored lease.
    doc["grants"][""] = last;
    std::fs::write(dir.path().join("model-grants.json"), doc.to_string()).unwrap();
    let registry = json!({"control_root":dir.path(), "url":17, "cap":64});
    std::fs::write(dir.path().join("registry.json"), registry.to_string()).unwrap();
    admission::serve(dir.path()).unwrap();
    assert_eq!(state(dir.path()).unwrap()["reason"], "grant");
}

#[test]
fn unmanaged_fleets_skip_cap_validation_and_registration() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"harnessAdmission":"bad","hostRoot":dir.path()});
    let applied = json!({"instances":[{"model":"hosted"}],"models":{"hosted":{"kind":"chat","url":"https://example.test"}}});
    assert!(admission::prepare("fleet", dir.path(), &cfg, &applied, None, None).unwrap().is_none());
    admission::activate("fleet", dir.path(), &cfg, &applied, None, None).unwrap();
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}
