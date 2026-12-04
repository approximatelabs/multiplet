//! `multiplet config`: this node's configuration store (US-25, SR-02).
//!
//! `list [PREFIX]`, `get KEY`, `set KEY VALUE [--dry-run] [--reason TEXT]` (VALUE is JSON,
//! or `default`), `history [KEY]`, `rollback VERSION [--dry-run]`, `import` (the platform
//! file's values over the store's). A change is recorded
//! as made by the user the operating system says ran the command; nothing on the command
//! line names the actor. A dry run asks the node's own admission and limit checks what
//! the candidate snapshot would do to every live fleet, and writes nothing.
use multiplet_config::{store::Store, Config, KeySpec, Reload, Scope, KEYS};
use serde_json::Value as Json;
use std::path::Path;
use std::sync::Arc;

use crate::env::NodeEnv;

fn show(v: &Json) -> String {
    if v.is_null() { "null".into() } else { v.to_string() }
}

/// Who ran this command, as the operating system authenticated them.
pub(crate) fn actor() -> String {
    // SAFETY: getuid cannot fail; getpwuid's record is read before any other call.
    let uid = unsafe { libc::getuid() };
    let name = unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() { None } else { Some(std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()) }
    };
    format!("{} (uid {uid}, local)", name.unwrap_or_else(|| "unknown".into()))
}

fn parse_value(text: &str) -> Json {
    if text == "default" { Json::Null } else { serde_json::from_str(text).unwrap_or_else(|_| Json::from(text)) }
}

/// A key as list and get show it (`KeySpec::describe`), and whether a change to it
/// waits for a service restart.
fn describe(k: &KeySpec, config: &Config, pending: bool) -> Json {
    let mut out = k.describe(config.value(k.name).unwrap_or(Json::Null));
    out["restart_pending"] = pending.into();
    out
}

/// Every `Restart` key changed since the oldest running service started.
fn pending(store: &Store, config: &Config) -> Vec<&'static str> {
    let Some(start) = store.oldest_start() else { return vec![] };
    let Ok(revisions) = store.revisions() else { return vec![] };
    let then = revisions.iter().filter(|r| r.version <= start).map(|r| (r.key.as_str(), r.new.clone()));
    let mut layer = serde_json::Map::new();
    for (k, v) in then {
        if v.is_null() { layer.remove(k); } else { layer.insert(k.into(), v); }
    }
    let (started, _) = Config::default().with_layer(&layer, Scope::Node);
    KEYS.iter().filter(|k| k.reload == Reload::Restart && started.value(k.name) != config.value(k.name)).map(|k| k.name).collect()
}

pub const USAGE: &str = "usage: multiplet config list [PREFIX] | get KEY | set KEY VALUE [--dry-run] [--reason TEXT] | history [KEY] | rollback VERSION [--dry-run] | import [--if-needed]";

/// The command's answer: `list` and `get` are JSON, the others a text report.
pub fn run(state: &Path, args: &[String]) -> Result<String, String> {
    Ok(match run_as(state, args, &actor())? {
        Json::String(text) => text,
        value => format!("{value:#}\n"),
    })
}

/// The node API's configuration routes, answered with the command's JSON (a text report
/// as `{"output"}`): `GET
/// /node/v1/config` lists, `GET .../config/KEY` gets, `POST .../config/KEY` sets
/// (`{"value", "reason", "dry_run"}`; a null value is the default). `actor` is how the
/// transport authenticated the caller; nothing in the request can name it.
pub fn route(state: &Path, method: &str, path: &str, body: &[u8], actor: &str) -> Option<crate::handlers::Wire> {
    let rest = path.strip_prefix(crate::handlers::PREFIX)?.strip_prefix("/config")?;
    let key = rest.strip_prefix('/').filter(|k| !k.is_empty() && !k.contains('/'));
    if !rest.is_empty() && key.is_none() {
        return None;
    }
    let request: Json = serde_json::from_slice(body).unwrap_or_default();
    let answer = match (method, key) {
        ("GET", None) => run_as(state, &["list".into()], actor),
        ("GET", Some(k)) => run_as(state, &["get".into(), k.into()], actor),
        ("POST", Some(k)) => {
            let value = request.get("value").filter(|v| !v.is_null()).map_or("default".into(), Json::to_string);
            let mut args = vec!["set".into(), k.into(), value];
            if request.get("dry_run") == Some(&Json::Bool(true)) { args.push("--dry-run".into()) }
            if let Some(reason) = request.get("reason").and_then(Json::as_str) { args.extend(["--reason".into(), reason.into()]) }
            run_as(state, &args, actor)
        }
        _ => Err(format!("{method} is not allowed on {path}")),
    };
    let (status, body) = match answer {
        Ok(Json::String(output)) => (200, serde_json::json!({"output": output})),
        Ok(value) => (200, value),
        Err(message) => (400, serde_json::json!({"error": {"code": "invalid_config", "message": message, "details": {}}})),
    };
    Some((status, crate::handlers::headers(), body.to_string().into_bytes()))
}

fn run_as(state: &Path, args: &[String], actor: &str) -> Result<Json, String> {
    // Only a dry run opens the node (its checks); nothing here imports but `import`.
    let env = || NodeEnv::open(state).map_err(|e| format!("{}: {}", e.class, e.text));
    let store = Store::of_node(state);
    let snapshot = store.snapshot().map_err(|e| e.to_string())?;
    let flag = |name: &str| args.iter().any(|a| a == name);
    let option = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let words: Vec<&str> = {
        let mut skip = false;
        args.iter()
            .filter(|a| {
                let keep = !skip && !a.starts_with("--");
                skip = a.as_str() == "--reason";
                keep
            })
            .map(String::as_str)
            .collect()
    };
    match words.as_slice() {
        ["list"] | ["list", _] | [] => {
            let pending = pending(&store, &snapshot.config);
            let prefix = words.get(1).copied().unwrap_or("");
            let keys: Vec<Json> = KEYS.iter().filter(|k| k.name.starts_with(prefix))
                .map(|k| describe(k, &snapshot.config, pending.contains(&k.name))).collect();
            let import = store.last_import().filter(|i| i.messages().next().is_some());
            Ok(serde_json::json!({
                "version": snapshot.version, "log": store.log_path(), "problems": snapshot.problems,
                "not_imported": import.map(|i| serde_json::json!({"source": i.source, "errors": i.messages().collect::<Vec<_>>()})),
                "keys": keys,
            }))
        }
        ["get", key] => {
            let k = multiplet_config::spec(key).ok_or_else(|| format!("{key}: no such key (multiplet config list)"))?;
            let mut out = describe(k, &snapshot.config, pending(&store, &snapshot.config).contains(&k.name));
            out["when"] = k.when.into();
            out["imported_from"] = k.legacy.iter().map(|(path, _)| Json::from(*path)).collect();
            out["history"] = history(&store, Some(key))?.into();
            Ok(out)
        }
        ["import"] => {
            // Explicit: the platform file's values over the store's, each a new revision.
            // --if-needed: only what the store never recorded (the store wins), as a service
            // start imports; an upgrade runs it before the new release opens the node.
            let force = !flag("--if-needed");
            let report = crate::env::import_node(state, force).map_err(|e| e.text)?.ok_or("this node names no platform file")?;
            Ok((report.imported.iter().map(|r| format!("version {}: {} {} -> {}\n", r.version, r.key, show(&r.old), show(&r.new))).collect::<String>()
                + &report.messages().map(|e| format!("not imported: {e}\n")).collect::<String>()).into())
        }
        ["history"] => history(&store, None).map(Json::from),
        ["history", key] => history(&store, Some(key)).map(Json::from),
        ["set", key, value] => {
            let changes = [(*key, parse_value(value))];
            if flag("--dry-run") {
                let candidate = store.candidate(&changes)?;
                return Ok(delta(&env()?, &snapshot.config, &candidate).into());
            }
            let reason = option("--reason").unwrap_or_default();
            let done = store.set(&changes, actor, &reason)?;
            Ok((done.iter().map(|r| format!("version {}: {} {} -> {}\n", r.version, r.key, show(&r.old), show(&r.new))).collect::<String>()
                + if done.is_empty() { "unchanged\n" } else { "" }).into())
        }
        ["rollback", version] => {
            let version = version.parse().map_err(|_| format!("{version}: not a version"))?;
            let changes = store.rollback_changes(version)?;
            let changes: Vec<(&str, Json)> = changes.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            if flag("--dry-run") {
                return Ok(delta(&env()?, &snapshot.config, &store.candidate(&changes)?).into());
            }
            let done = store.set(&changes, actor, &format!("rollback to version {version}"))?;
            Ok(format!("{} keys restored to version {version}\n", done.len()).into())
        }
        _ => Err(USAGE.into()),
    }
}

fn history(store: &Store, key: Option<&str>) -> Result<String, String> {
    let revisions = store.revisions().map_err(|e| e.to_string())?;
    Ok(revisions
        .iter()
        .filter(|r| key.is_none_or(|k| r.key == k))
        .map(|r| format!("  v{} {} {} -> {} by {}{}\n", r.version, r.key, show(&r.old), show(&r.new), r.actor,
            if r.reason.is_empty() { String::new() } else { format!(" ({})", r.reason) }))
        .collect())
}

/// What `candidate` would change: each key, then each live fleet the node's own
/// admission and limit checks treat differently under it.
pub fn delta(env: &NodeEnv, current: &Arc<Config>, candidate: &Arc<Config>) -> String {
    let mut out = String::from("dry run; nothing changed. Checked per live fleet: the node's admission reservation and its \
        fleet limits. Not checked: host-side admission (reclaim floor, burst pool, host room), which runs when a VM starts.\n");
    for k in KEYS {
        let (old, new) = (current.value(k.name), candidate.value(k.name));
        if old != new {
            let applies = match k.reload {
                Reload::Live => "now",
                Reload::NextStart => "for fleets and VMs started after it",
                Reload::Restart => "when the reading service restarts",
            };
            out += &format!("{}: {} -> {} (applies {applies})\n", k.name, show(&old.unwrap_or_default()), show(&new.unwrap_or_default()));
        }
    }
    match fleet_effects(env, current, candidate) {
        Ok(lines) if lines.is_empty() => out += "no fleet would wait, stop or be refused\n",
        Ok(lines) => lines.iter().for_each(|l| out += &format!("{l}\n")),
        Err(e) => out += &format!("fleet effects unknown: {e}\n"),
    }
    out
}

type Verdicts = Vec<(String, Option<String>, Vec<String>)>;

/// For each live fleet: whether admission would let it start (queued) or keep its
/// place (reserved), and what the node's limit checks would refuse in it.
fn verdicts(env: &NodeEnv) -> Result<Verdicts, String> {
    let e = |e: controller::Error| format!("{}: {}", e.class, e.text);
    let k = |e: kernel::Error| e.to_string();
    let api = crate::api::Node { c: crate::env::controller(NodeEnv::open(&env.store.root).map_err(e)?) };
    let reserved = api.c.reserved_fleets().map_err(k)?;
    let limits = crate::handlers::limits(&api).map_err(|e| format!("{e:?}"))?;
    let mut out = vec![];
    for fleet in api.c.live_fleets().map_err(k)? {
        let held = reserved.iter().any(|r| r.name == fleet.name);
        let others: Vec<_> = reserved.iter().filter(|r| r.name != fleet.name).cloned().collect();
        let others: Vec<_> = others.iter().map(controller::node_state::reservation_for).collect();
        let wait = env.reservations().map_err(k)?.check(&controller::node_state::reservation_for(&fleet), &others).map_err(k)?.err()
            .map(|why| format!("{}{why}", if held { "would not fit again after a stop: " } else { "would wait: " }));
        let doc = fleet.spec.clone();
        let refused = api.limit_errors(&doc, &limits, &Json::Null).map_err(|e| format!("{e:?}"))?;
        out.push((fleet.name, wait, refused));
    }
    Ok(out)
}

fn fleet_effects(env: &NodeEnv, current: &Arc<Config>, candidate: &Arc<Config>) -> Result<Vec<String>, String> {
    let before = multiplet_config::with(current.clone(), || verdicts(env))?;
    let after = multiplet_config::with(candidate.clone(), || verdicts(env))?;
    let mut lines = vec![];
    for ((fleet, wait0, refused0), (_, wait1, refused1)) in before.iter().zip(&after) {
        if wait1 != wait0 {
            lines.push(match wait1 {
                Some(why) => format!("fleet {fleet} {why}"),
                None => format!("fleet {fleet} would no longer wait"),
            });
        }
        for problem in refused1.iter().filter(|p| !refused0.contains(p)) {
            lines.push(format!("fleet {fleet} would be refused at its next resize, clone or resume: {problem}"));
        }
    }
    Ok(lines)
}
