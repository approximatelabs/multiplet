//! The configuration store on a real node state: platform.json values are imported, and
//! `multiplet config set` (the node binary `multiplet config` forwards to) changes what
//! the node does; a dry run asks the node's own admission code.
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The node's configuration store is one per process, bound to the state a test opens:
/// the tests of this file take turns so none reads another's binding.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn node(platform: Value) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("control");
    let file = dir.path().join("platform.json");
    let mut platform = platform;
    platform["controlRoot"] = json!(state);
    std::fs::write(&file, platform.to_string()).unwrap();
    let store = nodecore::storage::Store::new(&state, controller::orchestration::intents::SCHEMA).unwrap();
    store.set("backend", &serde_json::json!({"kind" : "simulation", "platform" : file.as_path()})).unwrap();
    store.set("capacity", &serde_json::json!({"cpu" : 8i64, "memoryMiB" : 16384i64, "vms" : 16i64})).unwrap();
    node::env::import_node(&state, false).unwrap(); // what init and every service start do
    (dir, state)
}

fn fleet(agents: u64) -> Value {
    json!({"apiVersion": "fleet/v1", "kind": "Fleet",
           "spec": {"command": "probe", "model": "default", "agents": [{"name": "agent", "count": agents}],
                    "lifetime": {"seconds": 900}}})
}

/// What the node API's validation answers (the check every create, resize and clone runs).
fn validate(state: &Path, agents: u64) -> String {
    let body = json!({"spec": fleet(agents)}).to_string();
    match node::api::handle(state, "POST", "/node/v1/validate", "", body.as_bytes(), "application/json") {
        Ok((status, _, data)) => format!("{status} {}", String::from_utf8_lossy(&data)),
        Err(e) => format!("{e:?}"),
    }
}

fn config(state: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_multiplet-node"))
        .arg("--state").arg(state).arg("config").args(args)
        .output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// `config get KEY`: the key as JSON.
fn get(state: &Path, key: &str) -> Value {
    serde_json::from_str(&config(state, &["get", key])).unwrap()
}

#[test]
fn a_platform_value_is_imported_and_config_set_then_changes_the_behaviour() {
    let _turn = serial();
    let (_dir, state) = node(json!({"limits": {"max_agents_per_fleet": 2}}));
    // platform.json says 2: a 3-agent fleet is refused, a 2-agent one is not.
    assert!(validate(&state, 3).contains("agents exceeds the limit"), "{}", validate(&state, 3));
    assert!(!validate(&state, 2).contains("agents exceeds the limit"));
    let got = get(&state, "limits.max_agents_per_fleet");
    assert!(got["value"] == 2 && got["default"] == 4096 && got["history"].as_str().unwrap().contains("by import"), "{got}");
    // The operator raises it; platform.json still says 2, and the node now accepts 3.
    let set = config(&state, &["set", "limits.max_agents_per_fleet", "4", "--reason", "bigger fleets"]);
    assert!(set.contains("2 -> 4"), "{set}");
    assert!(!validate(&state, 3).contains("agents exceeds the limit"), "{}", validate(&state, 3));
    assert!(validate(&state, 5).contains("agents exceeds the limit"));
    // The actor is who ran the command, as the OS says; the change is in the history.
    let history = config(&state, &["history", "limits.max_agents_per_fleet"]);
    assert!(history.contains("(uid ") && history.contains("bigger fleets"), "{history}");
    // Reopening the node (a restart) imports nothing again: the set value stands.
    assert!(!validate(&state, 3).contains("agents exceeds the limit"));
    assert_eq!(get(&state, "limits.max_agents_per_fleet")["value"], 4);
}

/// An upgrade from a release without the store: the new release refuses to open the node
/// until its values are imported; the installer's `config import --if-needed` (run as the
/// database owner, before anything opens the node) does that, and never overrides the store.
#[test]
fn an_upgrade_imports_if_needed_before_the_node_is_opened() {
    let _turn = serial();
    let (_dir, state) = node(json!({}));
    let file = state.parent().unwrap().join("platform.json");
    std::fs::write(&file, json!({"controlRoot": state, "hostReserveMiB": 12288, "limits": {"max_agents_per_fleet": 2}}).to_string()).unwrap();
    let refused = node::env::NodeEnv::open(&state).err().expect("refuses before the import");
    assert!(refused.text.contains("not yet imported"), "{}", refused.text);
    let out = config(&state, &["import", "--if-needed"]);
    assert!(out.contains("resources.host_reserve_mib") && out.contains("limits.max_agents_per_fleet"), "{out}");
    node::env::NodeEnv::open(&state).unwrap();
    // A value the operator set stands against a later --if-needed; a plain import overrides it.
    config(&state, &["set", "limits.max_agents_per_fleet", "4"]);
    assert!(config(&state, &["import", "--if-needed"]).contains("conflicts"));
    assert_eq!(get(&state, "limits.max_agents_per_fleet")["value"], 4);
    config(&state, &["import"]);
    assert_eq!(get(&state, "limits.max_agents_per_fleet")["value"], 2);
}

#[test]
fn a_bad_platform_value_is_reported_not_fatal() {
    let _turn = serial();
    let (_dir, state) = node(json!({"limits": {"max_vm_cpu": 99}, "hostReserveMiB": "lots"}));
    let list: Value = serde_json::from_str(&config(&state, &["list", "limits.max_vm_cpu"])).unwrap();
    let errors = list["not_imported"]["errors"].to_string();
    assert!(errors.contains("limits.max_vm_cpu") && errors.contains("hostReserveMiB"), "{list}");
    assert_eq!(list["keys"][0]["value"], 16, "{list}");
}

/// US-25: every key shows its typed value, default, range or allowed values, effect, scope
/// and when a change applies.
#[test]
fn list_shows_every_key_typed_with_its_default_range_effect_and_scope() {
    let _turn = serial();
    let (_dir, state) = node(json!({}));
    let list: Value = serde_json::from_str(&config(&state, &["list"])).unwrap();
    let keys = list["keys"].as_array().unwrap();
    assert_eq!(keys.len(), multiplet_config::KEYS.len());
    for k in keys {
        for field in ["value", "default", "type", "effect", "scope", "applies", "range", "allowed"] {
            assert!(k.get(field).is_some(), "{field} missing: {k}");
        }
        assert!(k["effect"].as_str().unwrap().len() > 20, "{k}");
    }
    let reserve = keys.iter().find(|k| k["key"] == "resources.host_reserve_mib").unwrap();
    assert_eq!((&reserve["value"], &reserve["default"], &reserve["range"]["max"]), (&json!(16384), &json!(16384), &json!(1048576)));
    assert_eq!((&reserve["scope"], &reserve["applies"]), (&json!("node"), &json!("next_start")));
    let switch = keys.iter().find(|k| k["key"] == "reclaim.enabled").unwrap();
    assert_eq!((&switch["value"], &switch["allowed"]), (&json!(true), &json!([true, false])));
}

#[test]
fn a_dry_run_asks_the_real_admission_and_limit_checks_and_changes_nothing() {
    let _turn = serial();
    let (_dir, state) = node(json!({}));
    let env = node::env::NodeEnv::open(&state).unwrap();
    // A queued fleet, as the node stores one (its launch manifest, normalized by the node).
    let mut manifest = fleet(3);
    manifest["metadata"] = json!({"name": "probe"});
    let doc = controller::manifest::normalize(&manifest, true).unwrap();
    let row = ["probe", "uid-probe", "1", "1", "0", "0", "projects/probe"];
    env.store.connect(|db| db.execute("INSERT INTO fleets(name,uid,generation,prepared,created,updated,workspace) VALUES(?,?,?,?,?,?,?)",
        &row.map(|v| rusqlite::types::Value::Text(v.into())))).unwrap();
    env.store.connect(|db| db.execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES('probe',1,?,0)",
        &[rusqlite::types::Value::Text(driver::doc::encode(&doc).unwrap())])).unwrap();
    // Queued under the phase fold: prepared, its L1 head running, no start yet.
    env.store.connect(|db| db.execute(r#"UPDATE fleets SET intent='{"requested":"running","effective":"running","epoch":1,"constraints":{}}' WHERE uid='uid-probe'"#, &[])).unwrap();
    let current = env.config_store().snapshot().unwrap().config;
    // A harness base larger than the node's memory: admission would hold the fleet.
    let candidate = env.config_store().candidate(&[("resources.harness_base_mib", json!(65536))]).unwrap();
    let delta = node::config_cmd::delta(&env, &current, &candidate);
    assert!(delta.contains("resources.harness_base_mib: 1024 -> 65536"), "{delta}");
    assert!(delta.contains("fleet probe would wait"), "{delta}");
    // A lower agent limit: the node's own check would refuse the fleet's next resize.
    let candidate = env.config_store().candidate(&[("limits.max_agents_per_fleet", json!(2))]).unwrap();
    let delta = node::config_cmd::delta(&env, &current, &candidate);
    assert!(delta.contains("would be refused") && delta.contains("3 agents exceeds the limit 2"), "{delta}");
    // Nothing was written.
    assert_eq!(env.config_store().snapshot().unwrap().version, 0);
    let out = config(&state, &["set", "limits.max_agents_per_fleet", "2", "--dry-run"]);
    assert!(out.starts_with("dry run; nothing changed") && out.contains("would be refused"), "{out}");
    assert_eq!(env.config_store().snapshot().unwrap().version, 0);
}

/// The node API's configuration routes: list, get, dry run and set, the change recorded as
/// made by whoever the transport authenticated, whatever the body says.
#[test]
fn the_api_lists_dry_runs_and_sets_as_the_authenticated_caller() {
    let _turn = serial();
    let (_dir, state) = node(json!({}));
    let call = |method: &str, path: &str, body: Value| {
        let (status, _, data) = node::api::handle_encoded(&state, method, path, "", body.to_string().as_bytes(),
            "application/json", "", "control plane (dial-in link)").unwrap();
        (status, serde_json::from_slice::<Value>(&data).unwrap())
    };
    let (status, list) = call("GET", "/node/v1/config", json!(null));
    assert_eq!(status, 200);
    let capped = list["keys"].as_array().unwrap().iter().find(|k| k["key"] == "harness.capped_wait_s").unwrap();
    assert_eq!(capped["value"], 1800, "{list}");
    let key = "/node/v1/config/limits.max_agents_per_fleet";
    let (_, dry) = call("POST", key, json!({"value": 2, "dry_run": true}));
    assert!(dry["output"].as_str().unwrap().contains("dry run; nothing changed"), "{dry}");
    assert_eq!(call("GET", key, json!(null)).1["value"], 4096);
    let (status, set) = call("POST", key, json!({"value": 2, "reason": "smaller", "actor": "mallory"}));
    assert_eq!(status, 200, "{set}");
    let got = call("GET", key, json!(null)).1;
    assert!(got["value"] == 2 && got["history"].as_str().unwrap().contains("by control plane (dial-in link) (smaller)"), "{got}");
    assert!(!got.to_string().contains("mallory"));
    let (status, bad) = call("POST", "/node/v1/config/no.such_key", json!({"value": 1}));
    assert!(status == 400 && bad["error"]["message"].as_str().unwrap().contains("no such key"), "{bad}");
}

/// Opening a node imports nothing: with platform values the store never recorded it
/// refuses (no silent defaults) until a service start or `multiplet config import`; a dry
/// run writes nothing, and a changed file value never overrides the store silently.
#[test]
fn opening_a_node_never_imports_and_refuses_unimported_values() {
    let _turn = serial();
    let (dir, state) = node(json!({}));
    let file = dir.path().join("platform.json");
    std::fs::write(&file, json!({"controlRoot": state, "hostReserveMiB": 131072}).to_string()).unwrap();
    let refused = node::env::NodeEnv::open(&state).err().expect("a refusal").text;
    assert!(refused.contains("hostReserveMiB not yet imported"), "{refused}");
    assert!(validate(&state, 1).starts_with("500"));
    let log = multiplet_config::store::Store::of_node(&state).log_path();
    let before = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(config(&state, &["import"]).contains("resources.host_reserve_mib null -> 131072"));
    assert!(node::env::NodeEnv::open(&state).is_ok());
    let after = std::fs::read_to_string(&log).unwrap();
    config(&state, &["set", "resources.host_reserve_mib", "65536", "--dry-run"]);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), after);
    assert_ne!(before, after);
    std::fs::write(&file, json!({"controlRoot": state, "hostReserveMiB": 98304}).to_string()).unwrap();
    let report = node::env::import_node(&state, false).unwrap().unwrap();
    assert!(report.conflicts[0].contains("conflicts"), "{report:?}");
    assert_eq!(get(&state, "resources.host_reserve_mib")["value"], 131072);
}
