//! Fleets, their operations and views, the queue, limits, validation, builds, models and
//! secrets of the public API (node/api/SPEC.md "Public API").
use super::{bad, error, error_with, internal, not_found, store, Answer, Ctx, Reply};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

type R<T> = std::result::Result<T, Reply>;

/// Fleet routes answered by the node as they are.
pub const PASSTHROUGH: &[&str] =
    &["events", "build-log", "messages", "outbox", "metrics", "agents", "vms", "files", "view", "operations"];

fn str_field<'a>(b: &'a Value, k: &str) -> Option<&'a str> {
    b.get(k).and_then(Value::as_str)
}
fn fields(b: &Value, allowed: &[&str], required: &[&str]) -> R<()> {
    let o = b.as_object().ok_or_else(|| bad("the body must be an object"))?;
    if let Some(k) = o.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(format!("unexpected fields: {k}")));
    }
    if let Some(k) = required.iter().find(|k| !o.contains_key(**k)) {
        return Err(bad(format!("{k} is required")));
    }
    Ok(())
}
fn request_id(b: &Value) -> R<String> {
    match str_field(b, "request_id") {
        Some(r) if multiplet_spec::fleet::canonical_uuid(r).is_some() => Ok(r.to_string()),
        Some(_) => Err(bad("request_id must be a lower-case UUID")),
        None => Err(bad("request_id is required")),
    }
}

/// The fleet's record here, or the answer for an unknown or deleted one.
pub(super) fn known(c: &Ctx, id: &str) -> R<store::Fleet> {
    if let Some(f) = c.store.fleet(id).map_err(internal)? {
        return Ok(f);
    }
    if c.store.deleted(id).map_err(internal)?.is_some() {
        return Err(error(404, "deleted", format!("fleet {id} was deleted")));
    }
    Err(not_found(format!("no fleet {id}")))
}

/// The node's view of a fleet with this API's fields laid over it.
fn view(f: &store::Fleet, node: Option<Value>) -> Value {
    let mut v = match node {
        Some(Value::Object(o)) => o,
        _ => {
            let mut o = Map::new();
            o.insert("state".into(), "running".into());
            o.insert("phase".into(), "creating".into());
            o
        }
    };
    v.insert("fleet_id".into(), f.fleet_id.clone().into());
    v.insert("display_name".into(), f.display_name.clone().into());
    v.entry("created_at").or_insert_with(|| store::iso(f.created_at).into());
    let stopped = v.get("state").and_then(Value::as_str) == Some("stopped");
    v.entry("resumable").or_insert(false.into());
    if !stopped {
        v.insert("stopped_at".into(), Value::Null);
    } else if !v.contains_key("stopped_at") {
        let at = v.get("stop").and_then(|s| s.get("at")).cloned().unwrap_or(Value::Null);
        v.insert("stopped_at".into(), at);
    }
    Value::Object(v)
}

fn node_summaries(c: &Ctx, ids: &[&str]) -> R<Map<String, Value>> {
    let mut out = Map::new();
    for chunk in ids.chunks(100) {
        let page = c.node().get("/fleets", &format!("ids={}", chunk.join(",")))?;
        for item in page["items"].as_array().into_iter().flatten() {
            if let Some(id) = item["fleet_id"].as_str() {
                out.insert(id.to_string(), item.clone());
            }
        }
    }
    Ok(out)
}

pub fn list(c: &Ctx) -> Answer {
    c.params(&["cursor", "limit", "name", "order", "q", "state"])?;
    let limit = match c.param("limit") {
        None => 50,
        Some(n) => n.parse::<usize>().ok().filter(|n| (1..=100).contains(n)).ok_or_else(|| bad("limit must be 1 to 100"))?,
    };
    let desc = match c.param("order") {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(_) => return Err(bad("order must be asc or desc")),
    };
    let state = c.param("state");
    if state.is_some_and(|s| s != "running" && s != "stopped") {
        return Err(bad("state must be running or stopped"));
    }
    let mut rows = c.store.fleets().map_err(internal)?;
    if desc {
        rows.reverse();
    }
    if let Some(name) = c.param("name") {
        rows.retain(|f| f.display_name == name);
    }
    if let Some(q) = c.param("q") {
        rows.retain(|f| f.display_name.contains(q) || f.fleet_id.starts_with(q));
    }
    if let Some(cursor) = c.param("cursor") {
        rows.retain(|f| if desc { f.fleet_id.as_str() < cursor } else { f.fleet_id.as_str() > cursor });
    }
    let ids: Vec<&str> = rows.iter().map(|f| f.fleet_id.as_str()).collect();
    let nodes = node_summaries(c, &ids)?;
    let mut items = vec![];
    let mut next = Value::Null;
    for f in &rows {
        let v = view(f, nodes.get(&f.fleet_id).cloned());
        if state.is_some_and(|s| v["state"].as_str() != Some(s)) {
            continue;
        }
        if items.len() == limit {
            next = items.last().map(|v: &Value| v["fleet_id"].clone()).unwrap_or(Value::Null);
            break;
        }
        items.push(v);
    }
    Ok(Reply::Json(200, json!({"items": items, "next_cursor": next})))
}

pub fn get(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    let f = known(c, id)?;
    let a = c.node().call("GET", &format!("/fleets/{id}"), "", b"")?;
    let node = match a.status {
        200 => Some(a.value()),
        404 => None,
        _ => return Err(a.reply()),
    };
    Ok(Reply::Json(200, view(&f, node)))
}

pub fn wake(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    known(c, id)?;
    Ok(c.node().call("POST", &format!("/fleets/{id}/wake"), "", c.body)?.reply())
}

pub fn sleep(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    known(c, id)?;
    Ok(c.node().call("POST", &format!("/fleets/{id}/sleep"), "", c.body)?.reply())
}

pub fn passthrough(c: &Ctx, id: &str) -> Answer {
    known(c, id)?;
    let rest = c.path[2..].iter().map(|s| urlencode(s)).collect::<Vec<_>>().join("/");
    // Paths are given as in the VM, from the volume's root; the node takes them relative.
    let query = if c.path[2] == "files" {
        c.query
            .iter()
            .map(|(k, v)| {
                let v = if k == "path" { v.trim_start_matches('/') } else { v };
                format!("{}={}", urlencode(k), urlencode(v))
            })
            .collect::<Vec<_>>()
            .join("&")
    } else {
        c.raw_query.to_string()
    };
    let mut a = c.node().call("GET", &format!("/fleets/{id}/{rest}"), &query, b"")?;
    // A fleet whose node released its files: read from its saved run kept here.
    if c.path[2] == "files" && a.status == 409 && a.value().pointer("/error/code").and_then(Value::as_str) == Some("archived") {
        return super::copies::files(c, id, c.path.get(3).map(String::as_str) == Some("content"));
    }
    if c.path[2] == "view" && c.path.len() > 3 {
        a.headers.push(("Content-Security-Policy".into(), "sandbox".into()));
    }
    Ok(a.reply())
}

pub(super) fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

// ---- the fleet file on its way to the node

/// A fleet file made ready for this node: registered model names replaced by their
/// endpoints, lowered to the internal form, dataset seeds resolved to complete versions.
pub(super) struct Prepared {
    pub doc: Value,
    pub seeds: Vec<store::Seed>,
    pub secrets: BTreeSet<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

fn replace_models(c: &Ctx, spec: &mut Value) -> R<()> {
    let models: std::collections::BTreeMap<String, Value> =
        c.store.models().map_err(internal)?.into_iter().map(|(n, e, _)| (n, e)).collect();
    if models.is_empty() {
        return Ok(());
    }
    let fix = |m: &mut Value| {
        if let Some(e) = m.as_str().and_then(|n| models.get(n)) {
            *m = e.clone();
        }
    };
    if let Some(m) = spec.pointer_mut("/spec/model") {
        fix(m);
    }
    for list in ["agents", "groups"] {
        if let Some(Value::Array(items)) = spec.pointer_mut(&format!("/spec/{list}")) {
            for a in items {
                if let Some(m) = a.get_mut("model") {
                    fix(m);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn prepare(c: &Ctx, spec: &Value) -> R<Prepared> {
    if !spec.is_object() {
        return Err(bad("spec must be a fleet file object"));
    }
    if spec["apiVersion"] != "fleet/v1" || spec["kind"] != "Fleet" {
        return Err(bad("expected apiVersion: fleet/v1, kind: Fleet"));
    }
    let mut doc = spec.clone();
    if let Some(m) = doc.get_mut("metadata").and_then(Value::as_object_mut) {
        m.remove("name");
    }
    replace_models(c, &mut doc)?;
    let mut p = Prepared { doc: Value::Null, seeds: vec![], secrets: BTreeSet::new(), errors: vec![], warnings: vec![] };
    let (mut internal_doc, warnings) = match multiplet_spec::v1::lower(&doc) {
        Ok(lowered) => lowered,
        Err(e) => {
            p.errors.push(e.message);
            return Ok(p);
        }
    };
    p.warnings = warnings;
    super::datasets::resolve_seeds(c, &mut internal_doc, &mut p)?;
    for ep in internal_doc.pointer("/spec/endpoints").and_then(Value::as_object).into_iter().flatten().map(|(_, e)| e) {
        if let Some(name) = ep.pointer("/key/secret").and_then(Value::as_str) {
            if c.store.secret(name).map_err(internal)?.is_none() {
                p.errors.push(format!("model key: secret {name} is not set"));
            }
            p.secrets.insert(name.to_string());
        }
    }
    p.doc = internal_doc;
    Ok(p)
}

pub(crate) fn asset_digests(doc: &Value) -> Result<BTreeSet<String>, multiplet_spec::Error> {
    Ok(multiplet_spec::inputs::asset_refs(doc).into_iter().map(|r| r.0).filter(|sha| nodecore::digest_hex(sha)).collect())
}

/// Inline assets onto the node's asset store, and uploaded ones the spec names.
fn put_assets(c: &Ctx, digests: BTreeSet<String>, assets: &Value) -> R<Vec<String>> {
    use base64::Engine;
    for (sha, data) in assets.as_object().into_iter().flatten() {
        let bytes = data
            .as_str()
            .and_then(|t| base64::engine::general_purpose::STANDARD.decode(t).ok())
            .ok_or_else(|| bad(format!("assets.{sha} is not base64")))?;
        c.node().call("PUT", &format!("/assets/{sha}"), "", &bytes)?.check()?;
    }
    let mut pulled = vec![];
    for sha in digests {
        if assets.get(&sha).is_none() && c.store.has_blob(&sha, None) {
            let size = std::fs::metadata(c.store.blob_path(&sha)).map_or(0, |m| m.len());
            let url = c.capability_url(&format!("/cp/v1/blobs/{sha}"))?;
            c.node().json("POST", &format!("/assets/{sha}/pull"), &json!({"url": url, "size": size}))?.check()?;
            pulled.push(sha);
        }
    }
    Ok(pulled)
}

fn put_secrets(c: &Ctx, id: &str, names: &BTreeSet<String>) -> R<()> {
    if names.is_empty() {
        return Ok(());
    }
    let public = nodecore::sealed::node_public(&nodecore::fleet_secrets::node_key(c.root)).map_err(internal)?;
    for name in names {
        let value = c.store.secret(name).map_err(internal)?.ok_or_else(|| error(409, "conflict", format!("secret {name} is not set")))?;
        let sealed = multiplet_spec::sealed::seal_box(&public, &value, &format!("{id}/{name}")).map_err(internal)?;
        c.node().call("PUT", &format!("/fleets/{id}/secrets/{name}"), "", &sealed)?.check()?;
    }
    Ok(())
}

/// The fleet file of a create or validate: `spec` (an object), or `fleet_file`, its text
/// (YAML or JSON) as written, which the dashboard sends.
fn spec_of(b: &Value) -> R<Value> {
    match (b.get("spec"), b.get("fleet_file")) {
        (Some(s), None) => Ok(s.clone()),
        (None, Some(Value::String(text))) => {
            multiplet_spec::yaml::load(text).map_err(|e| bad(format!("the fleet file is not YAML: {}", e.message)))
        }
        _ => Err(bad("give spec or fleet_file")),
    }
}

fn display_name_ok(n: &str) -> bool {
    !n.is_empty() && n.chars().count() <= 100 && n.trim() == n && n.chars().all(|ch| !ch.is_control())
}

pub fn create(c: &Ctx) -> Answer {
    c.params(&[])?;
    let b = c.json()?;
    fields(&b, &["request_id", "display_name", "spec", "fleet_file", "assets", "lifetime_s"], &["request_id"])?;
    let spec = spec_of(&b)?;
    let rid = request_id(&b)?;
    if let Some(f) = c.store.fleet_by_request(&rid).map_err(internal)? {
        return get(c, &f.fleet_id).map(|r| match r {
            Reply::Json(_, v) => Reply::Json(202, json!({"fleet_id": f.fleet_id, "display_name": f.display_name, "phase": v["phase"]})),
            r => r,
        });
    }
    let name = str_field(&b, "display_name")
        .or_else(|| spec.pointer("/metadata/name").and_then(Value::as_str))
        .ok_or_else(|| bad("display_name is required"))?
        .to_string();
    if !display_name_ok(&name) {
        return Err(bad("display_name is 1 to 100 printable characters without surrounding whitespace"));
    }
    if c.store.fleet_by_name(&name).map_err(internal)?.is_some() {
        return Err(error_with(409, "conflict", format!("a fleet named {name} exists"), json!({"display_name": name})));
    }
    let assets = b.get("assets").cloned().unwrap_or(json!({}));
    if !assets.is_object() {
        return Err(bad("assets must be an object of base64 strings"));
    }
    let p = prepare(c, &spec)?;
    if !p.errors.is_empty() {
        return Err(error_with(400, "bad_request", p.errors.join("; "), json!({"errors": p.errors})));
    }
    let manual = p.doc.pointer("/spec/lifetime/mode").and_then(Value::as_str) == Some("manual");
    let lifetime = match b.get("lifetime_s") {
        Some(v) => Some(v.clone()),
        None if manual => None,
        None => Some(p.doc.pointer("/spec/lifetime/seconds").cloned().unwrap_or(json!(3600))),
    };
    let id = store::uuid7();
    let f = store::Fleet { fleet_id: id.clone(), display_name: name.clone(), request_id: rid.clone(), created_at: store::now() };
    super::datasets::pull_seeds(c, &p.seeds)?;
    put_secrets(c, &id, &p.secrets)?;
    let digests = asset_digests(&p.doc).map_err(|err| bad(err.message))?;
    let publication = store::lock_assets(c.root).map_err(internal)?;
    let pulled = put_assets(c, digests, &assets)?;
    c.store.add_fleet(&f).map_err(|e| error(409, "conflict", e))?;
    let mut body = json!({"request_id": rid, "fleet_id": id, "spec": p.doc});
    if let Some(l) = &lifetime {
        body["lifetime_s"] = l.clone();
    }
    // The name is reserved before the node creates the fleet and released unless the node
    // has it afterwards (a failed or unanswered create leaves no name without a fleet).
    let a = match c.node().json("POST", "/fleets", &body) {
        Ok(a) if a.ok() => a,
        failed => {
            // Only the node's own "no such fleet" frees the name: an unanswered read may hide
            // a fleet it has.
            let absent = c.node().call("GET", &format!("/fleets/{id}"), "", b"").is_ok_and(|g| g.status == 404);
            if absent {
                c.store.drop_fleet(&id, false).map_err(internal)?;
            }
            return Err(match failed {
                Ok(a) => a.reply(),
                Err(e) => e,
            });
        }
    };
    for sha in pulled {
        c.store.claim_asset(&sha).map_err(internal)?;
    }
    drop(publication);
    for mut s in p.seeds {
        s.fleet_id = id.clone();
        c.store.add_seed(&s).map_err(internal)?;
    }
    let v = a.value();
    Ok(Reply::Json(
        202,
        json!({"fleet_id": id, "display_name": name, "phase": v["phase"], "operation_id": v["operation_id"], "lifetime_s": lifetime}),
    ))
}

pub fn operate(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    let f = known(c, id)?;
    let b = c.json()?;
    fields(&b, &["request_id", "op", "args", "expect_display_name"], &["request_id", "op"])?;
    let rid = request_id(&b)?;
    if let Some(expect) = str_field(&b, "expect_display_name") {
        if expect != f.display_name {
            return Err(error_with(
                409,
                "conflict",
                format!("fleet {id} is named {}, not {expect}", f.display_name),
                json!({"display_name": f.display_name}),
            ));
        }
    }
    let op = str_field(&b, "op").unwrap_or("");
    let mut args = b.get("args").cloned().unwrap_or(json!({}));
    if !args.is_object() {
        return Err(bad("args must be an object"));
    }
    match op {
        "prioritize" => {
            let priority = args.get("priority").cloned().ok_or_else(|| bad("prioritize needs args.priority"))?;
            c.node().command("priority", json!({"name": id, "priority": priority}))?;
            return Ok(Reply::Json(200, json!({"fleet_id": id, "request_id": rid, "status": "done", "priority": priority})));
        }
        "resume" => {
            // A fleet whose run data the node released lost its secrets with it.
            let summary = c.node().get(&format!("/fleets/{id}"), "")?;
            let names: BTreeSet<String> =
                summary["secrets"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect();
            put_secrets(c, id, &names)?;
        }
        "message" => {
            args["reply_id"] = rid.clone().into();
        }
        "stop" | "extend" | "retry" | "restart_harness" => {}
        _ => return Err(bad(format!("unknown op {op}"))),
    }
    let a = c.node().json("POST", &format!("/fleets/{id}/operations"), &json!({"request_id": rid, "op": op, "args": args}))?;
    let status = a.status;
    let mut v = a.check()?.value();
    if let Value::Object(o) = &mut v {
        o.insert("request_id".into(), rid.into());
        if let Ok(s) = c.node().get(&format!("/fleets/{id}"), "") {
            o.insert("phase".into(), s["phase"].clone());
        }
    }
    Ok(Reply::Json(status, v))
}


pub fn delete(c: &Ctx, id: &str) -> Answer {
    c.params(&["dry_run"])?;
    if multiplet_spec::fleet::canonical_uuid(id).is_none() {
        return Err(not_found(format!("no fleet {id}")));
    }
    if let Some(at) = c.store.deleted(id).map_err(internal)? {
        let _ = std::fs::remove_file(c.store.dir.join("deleting").join(id));
        return Ok(Reply::Json(200, json!({"fleet_id": id, "state": "deleted", "complete": true, "pending": [], "deleted_at": store::iso(at)})));
    }
    let mark = c.store.dir.join("deleting").join(id);
    let in_progress = mark.is_file() || matches!(
        nodecore::deletion_fence::status(&c.root.join("projects").join(id)).map_err(internal)?.as_slice(),
        b"F" | b"V"
    );
    let fleet = match c.store.fleet(id).map_err(internal)? {
        Some(f) => Some(f),
        None if in_progress => None,
        None => return Err(not_found(format!("no fleet {id}"))),
    };
    // On the node unless it answers 404 (a deletion under way answers 409: it goes on).
    let on_node = c.node().call("GET", &format!("/fleets/{id}"), "", b"")?;
    let summary = (on_node.status != 404).then(|| on_node.value());
    if on_node.status == 200 && summary.as_ref().is_some_and(|s| s["state"] != "stopped") {
        let name = fleet.as_ref().map_or(id, |f| f.display_name.as_str());
        return Err(error(409, "conflict", format!("fleet {name} is running: stop it first")));
    }
    let dependents = super::datasets::dependents_of_fleet(c, id)?;
    if !dependents.is_empty() {
        return Err(error_with(
            409,
            "conflict",
            format!("fleets seeded from this fleet's saved runs depend on it: {}", dependents.join(", ")),
            json!({"dependents": dependents}),
        ));
    }
    let versions: Vec<String> = c.store.seeds_of(id).map_err(internal)?.into_iter().map(|s| s.digest).collect();
    let body = json!({"versions": versions});
    if c.param("dry_run").is_some() {
        let a = c.node().call("DELETE", &format!("/fleets/{id}"), "dry_run=1", body.to_string().as_bytes());
        let inventory = match a {
            Ok(a) if a.ok() => a.value(),
            Ok(a) if a.status == 404 => json!({}),
            Ok(a) => return Err(a.reply()),
            Err(e) => return Err(e),
        };
        return Ok(Reply::Json(
            200,
            json!({"fleet_id": id, "dry_run": true, "would_remove": {"node": inventory, "public": {"display_name": 1, "seeds": versions.len()}},
                   "remains": {"tombstone": ["fleet_id", "deleted_at"], "usage": "content-free usage totals"}}),
        ));
    }
    let a = c.node().call("DELETE", &format!("/fleets/{id}"), "", body.to_string().as_bytes())?;
    // The node checks its own state is gone: while that is still in progress
    // (verification_pending) the delete is pending and asked again, by the caller or by
    // the sweep, for at most api.delete_verify_wait_s; a check that failed (its causes named) is a
    // 409 at once.
    let body_v = a.value();
    let pending = a.status == 409 && body_v.pointer("/error/code").and_then(Value::as_str) == Some("verification_pending");
    if a.status == 202 || pending || (a.ok() && body_v["complete"] == false) {
        let since = std::fs::read_to_string(&mark).ok().and_then(|t| t.trim().parse::<f64>().ok());
        let reason = body_v.pointer("/error/message").and_then(Value::as_str).unwrap_or("node scoped verification in progress").to_string();
        let wait_s = multiplet_config::get().api.delete_verify_wait_s;
        if pending && since.is_some_and(|t| store::now() - t > wait_s) {
            let _ = std::fs::remove_file(&mark);
            return Err(error(409, "conflict", format!("the node's deletion did not verify within {wait_s} s: {reason}")));
        }
        if since.is_none() {
            std::fs::create_dir_all(mark.parent().unwrap()).and_then(|()| std::fs::write(&mark, store::now().to_string())).map_err(internal)?;
        }
        let mut v = if pending { json!({"state": "deleting", "pending": ["node"], "reason": reason}) } else { body_v };
        v["fleet_id"] = id.into();
        v["complete"] = false.into();
        return Ok(Reply::Json(202, v));
    }
    if a.status == 409 {
        // Terminal (the node's check failed and names what remains): nobody asks again.
        let _ = std::fs::remove_file(&mark);
    }
    let receipt = a.check()?.value();
    let _ = c.node().call("DELETE", &format!("/fleets/{id}"), "ack=1", body.to_string().as_bytes());
    let _ = std::fs::remove_file(&mark);
    Ok(Reply::Json(200, json!({"fleet_id": id, "state": "deleted", "complete": true, "pending": [], "removed": {"node": receipt}})))
}

/// Everything the public layer holds of a deleted fleet: its name and records, its cached
/// export JSON files, the saved runs and volume versions registered from it, and every blob
/// only they named. The host verifier checks the SQLite files after this commits.
pub(crate) fn erase_public_fleet(root: &std::path::Path, id: &str) -> std::result::Result<(), String> {
    let store = store::Store::open(root)?;
    let exports = store.exports_of(id)?;
    let prefix = format!("fleet-{id}.");
    for (name, _) in store.datasets()? {
        if name.starts_with(&prefix) {
            store.delete_dataset(&name)?;
        }
    }
    for eid in exports {
        for extension in ["json", "verifying"] {
            let path = store.dir.join("exports").join(format!("{eid}.{extension}"));
            match std::fs::remove_file(&path) {
                Ok(()) => (),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                Err(err) => return Err(format!("{}: {err}", path.display())),
            }
        }
    }
    if store.dir.join("exports").is_dir() {
        std::fs::File::open(store.dir.join("exports")).and_then(|dir| dir.sync_all()).map_err(|err| err.to_string())?;
    }
    store.drop_fleet(id, false)?;
    super::datasets::collect_garbage_store(&store)
}

/// Record the tombstone after the host has verified erasure.
pub(crate) fn mark_deleted(root: &std::path::Path, id: &str) -> std::result::Result<(), String> {
    store::Store::open(root)?.mark_deleted(id)
}

pub fn live(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    let f = known(c, id)?;
    let s = c.node().get(&format!("/fleets/{id}"), "")?;
    let metrics = c.node().get(&format!("/fleets/{id}/metrics"), "").unwrap_or(Value::Null);
    let (mut ids, mut states, mut cursor, mut truncated) = (vec![], vec![], String::new(), false);
    loop {
        let q = if cursor.is_empty() { "light=1&limit=500".to_string() } else { format!("light=1&limit=500&cursor={}", urlencode(&cursor)) };
        let page = match c.node().get(&format!("/fleets/{id}/agents"), &q) {
            Ok(p) => p,
            Err(_) => break,
        };
        for a in page["items"].as_array().into_iter().flatten() {
            ids.push(a.get("agent_id").or_else(|| a.get("id")).cloned().unwrap_or(Value::Null));
            states.push(a.get("state").cloned().unwrap_or(Value::Null));
        }
        match page["next_cursor"].as_str() {
            Some(n) if ids.len() < 4096 => cursor = n.to_string(),
            Some(_) => {
                truncated = true;
                break;
            }
            None => break,
        }
    }
    Ok(Reply::Json(
        200,
        json!({"fleet_id": id, "display_name": f.display_name, "as_of": store::iso(store::now()), "phase": s["phase"], "state": s["state"],
               "agents": s["agents"], "active_seconds": s["active_seconds"], "lifetime_s": s["lifetime_s"], "timings": s["timings"],
               "metrics": metrics, "agent_states": {"ids": ids, "states": states, "truncated": truncated}}),
    ))
}

pub fn queue(c: &Ctx) -> Answer {
    c.params(&[])?;
    let q = c.node().command("queue", json!({}))?;
    let mut items = vec![];
    for row in q["queued"].as_array().into_iter().flatten() {
        let name = row["name"].as_str().unwrap_or_default();
        let Some(f) = c.store.fleet(name).map_err(internal)? else { continue };
        items.push(json!({"fleet_id": f.fleet_id, "display_name": f.display_name, "position": items.len() + 1,
                          "priority": row["priority"], "phase": row["phase"], "reason": row["waiting_for"]}));
    }
    Ok(Reply::Json(200, json!({"items": items, "held": q["held"]})))
}

pub fn limits(c: &Ctx) -> Answer {
    c.params(&[])?;
    let info = c.node().get("/info", "")?;
    let registered = c.store.models().map_err(internal)?;
    let mut models: Vec<Value> = registered
        .iter()
        .map(|(n, e, _)| json!({"name": n, "model": e["model"], "source": "registered", "url": e["url"]}))
        .collect();
    for m in info["models"].as_array().into_iter().flatten() {
        if registered.iter().any(|(n, _, _)| Some(n.as_str()) == m["name"].as_str()) {
            continue;
        }
        let mut item = json!({"name": m["name"], "model": m["model"], "source": "node"});
        if m.get("adapters").is_some_and(|a| !a.is_null()) {
            item["adapters"] = m["adapters"].clone();
        }
        models.push(item);
    }
    let sizes = info.pointer("/limits/standard_sizes").cloned().unwrap_or(json!([]));
    Ok(Reply::Json(200, json!({"limits": info["limits"], "standard_sizes": sizes, "models": models, "apps": info["apps"]})))
}

pub fn validate(c: &Ctx) -> Answer {
    c.params(&[])?;
    let b = c.json()?;
    fields(&b, &["spec", "fleet_file", "lifetime_s", "assets", "request_id"], &[])?;
    let p = prepare(c, &spec_of(&b)?)?;
    let mut errors = p.errors.clone();
    let mut warnings = p.warnings.clone();
    let mut summary = Value::Null;
    if errors.is_empty() {
        let info = c.node().get("/info", "")?;
        let lifetime = b.get("lifetime_s").cloned().or_else(|| p.doc.pointer("/spec/lifetime/seconds").cloned()).unwrap_or(Value::Null);
        let mut check = p.doc.clone();
        check["metadata"] = json!({});
        if let Ok((found, out)) = multiplet_spec::limits::check(&check, &info["limits"], &lifetime) {
            errors.extend(found);
            summary = out;
        }
        let mut body = json!({"spec": p.doc});
        for k in ["lifetime_s", "assets"] {
            if let Some(v) = b.get(k) {
                body[k] = v.clone();
            }
        }
        let a = c.node().json("POST", "/validate", &body)?;
        let v = a.value();
        if a.status == 400 {
            errors.push(v.pointer("/error/message").and_then(Value::as_str).unwrap_or("invalid").to_string());
        } else {
            let v = a.check()?.value();
            for e in v["errors"].as_array().into_iter().flatten().filter_map(|e| e.as_str()) {
                if !errors.iter().any(|x| x == e) {
                    errors.push(e.to_string());
                }
            }
            warnings.extend(v["warnings"].as_array().into_iter().flatten().filter_map(|w| w.as_str().map(String::from)));
            if summary.is_object() {
                summary["demand"] = v["demand"].clone();
            }
        }
    }
    let datasets: Vec<Value> = p
        .seeds
        .iter()
        .map(|s| json!({"slot": s.volume, "dataset": format!("{}@{}", s.name, s.reference), "digest": s.digest, "copied": !s.read_only}))
        .collect();
    Ok(Reply::Json(200, json!({"valid": errors.is_empty(), "errors": errors, "warnings": warnings, "summary": summary, "datasets": datasets})))
}

pub fn build(c: &Ctx, resolve: bool) -> Answer {
    c.params(&[])?;
    let mut b = c.json()?;
    if !resolve {
        request_id(&b)?;
    }
    let assets = b.as_object_mut().and_then(|o| o.remove("assets")).unwrap_or(json!({}));
    if let Some(seeds) = b.get("seeds").cloned() {
        b["seeds"] = super::datasets::resolve_build_seeds(c, &seeds, !resolve)?;
    }
    if resolve {
        return Ok(c.node().json("POST", "/builds/resolve", &b)?.reply());
    }
    let _publication = store::lock_assets(c.root).map_err(internal)?;
    let pulled = put_assets(c, b["setup_sha256"].as_str().into_iter().filter(|sha| nodecore::digest_hex(sha)).map(str::to_owned).collect(), &assets)?;
    let answer = c.node().json("POST", "/builds", &b)?;
    if answer.ok() {
        for sha in pulled {
            c.store.claim_asset(&sha).map_err(internal)?;
        }
    }
    Ok(answer.reply())
}

// ---- models and secrets

fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && n.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn list_models(c: &Ctx) -> Answer {
    c.params(&[])?;
    let items: Vec<Value> = c
        .store
        .models()
        .map_err(internal)?
        .into_iter()
        .map(|(n, e, t)| {
            let mut v = e;
            v["name"] = n.into();
            v["updated_at"] = store::iso(t).into();
            v
        })
        .collect();
    Ok(Reply::Json(200, json!({"items": items})))
}

pub fn set_model(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    if !name_ok(name) && !name.chars().all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch)) {
        return Err(bad("a model name is letters, digits, dots, dashes and underscores"));
    }
    let mut endpoint = c.json()?;
    if let Some(o) = endpoint.as_object_mut() {
        o.remove("request_id");
    }
    // The endpoint is checked exactly as a fleet file writes it.
    let probe = json!({"apiVersion": "fleet/v1", "kind": "Fleet",
                       "spec": {"command": "check", "model": endpoint, "lifetime": {"seconds": 60}, "agents": [{"name": "a"}]}});
    if let Err(e) = multiplet_spec::v1::lower(&probe) {
        return Err(bad(e.message));
    }
    if let Some(secret) = endpoint.pointer("/key/secret").and_then(Value::as_str) {
        if c.store.secret(secret).map_err(internal)?.is_none() {
            return Err(bad(format!("model key: secret {secret} is not set")));
        }
    }
    let mut warnings = vec![];
    let info = c.node().get("/info", "").unwrap_or(Value::Null);
    if info["models"].as_array().into_iter().flatten().any(|m| m["name"] == name) {
        warnings.push(format!("a node also provides a model named {name}; fleet files naming it now use this endpoint"));
    }
    c.store.set_model(name, &endpoint).map_err(internal)?;
    let mut v = endpoint;
    v["name"] = name.into();
    Ok(Reply::Json(200, json!({"model": v, "warnings": warnings})))
}

pub fn delete_model(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    if !c.store.delete_model(name).map_err(internal)? {
        return Err(not_found(format!("no model {name}")));
    }
    Ok(Reply::Json(200, json!({"name": name, "deleted": true})))
}

pub fn list_secrets(c: &Ctx) -> Answer {
    c.params(&[])?;
    let items: Vec<Value> =
        c.store.secrets().map_err(internal)?.into_iter().map(|(n, t)| json!({"name": n, "updated_at": store::iso(t)})).collect();
    Ok(Reply::Json(200, json!({"items": items})))
}

pub fn set_secret(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    if !name_ok(name) {
        return Err(bad("a secret name is lowercase letters, digits and hyphens, starting with a letter"));
    }
    let b = c.json()?;
    fields(&b, &["value", "request_id"], &["value"])?;
    let value = str_field(&b, "value").ok_or_else(|| bad("value must be a string"))?;
    if value.is_empty() || value.len() > 8192 || !value.bytes().all(|ch| (0x21..0x7f).contains(&ch) || ch == b' ') {
        return Err(bad("a secret value is one line of up to 8192 visible ASCII characters"));
    }
    c.store.set_secret(name, value).map_err(internal)?;
    Ok(Reply::Json(200, json!({"name": name, "updated_at": store::iso(store::now())})))
}

pub fn delete_secret(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    if !c.store.delete_secret(name).map_err(internal)? {
        return Err(not_found(format!("no secret {name}")));
    }
    Ok(Reply::Json(200, json!({"name": name, "deleted": true})))
}

// ---- downloads and exports: the node packs, this listener serves the bundle

fn node_export_state(value: &Value) -> Option<nodecore::transfers::ExportState> {
    use serde::Deserialize;
    value.as_str()?;
    nodecore::transfers::ExportState::deserialize(value).ok()
}

pub(super) fn export_view(c: &Ctx, fleet: &str, export_id: &str) -> R<Value> {
    // An export of another fleet is not this one's.
    if c.store.export(export_id).map_err(internal)?.is_some_and(|(_, f, _, _)| f != fleet) {
        return Err(not_found(format!("fleet {fleet} has no export {export_id}")));
    }
    // A saved run registered at once (no node export): its record is the answer.
    if let Ok(b) = std::fs::read(c.store.dir.join("exports").join(format!("{export_id}.json"))) {
        if let Ok(v) = serde_json::from_slice::<Value>(&b) {
            if v.get("export_id").is_some() && v["fleet_id"] == fleet {
                return run_registration(c, v);
            }
        }
    }
    let a = c.node().call("GET", &format!("/fleets/{fleet}/exports/{export_id}"), "", b"")?;
    let mut v = a.check()?.value();
    use nodecore::transfers::ExportState;
    let node_state = node_export_state(&v["state"]);
    let ready = matches!(node_state, Some(ExportState::Packed | ExportState::Uploading));
    if matches!(node_state, Some(ExportState::Interrupted)) {
        // Packing stopped with the process: ask again (a repeat is a no-op otherwise).
        let _ = c.node().json("POST", &format!("/fleets/{fleet}/exports"), &json!({"export_id": export_id}));
    }
    v["state"] = if ready { "ready" } else if node_state == Some(ExportState::Failed) { "failed" } else { "packing" }.into();
    v["fleet_id"] = fleet.into();
    if ready {
        v["url"] = c.capability_url(&format!("/cp/v1/fleets/{fleet}/exports/{export_id}/content"))?.into();
    }
    if let Some((_, _, Some(dataset), tag)) = c.store.export(export_id).map_err(internal)? {
        v["dataset"] = dataset.clone().into();
        // Packed: the next request checks every file's digest as it registers them (state
        // `verifying` until then, as a control plane checking an upload).
        let exports = c.store.dir.join("exports");
        let registered = exports.join(format!("{export_id}.json")).exists();
        let checking = exports.join(format!("{export_id}.verifying"));
        if ready && !registered && !checking.exists() {
            std::fs::create_dir_all(&exports).and_then(|()| std::fs::write(&checking, b"")).map_err(internal)?;
            v["state"] = "verifying".into();
            v.as_object_mut().map(|o| o.remove("url"));
            return Ok(v);
        }
        if ready {
            let _ = std::fs::remove_file(&checking);
            match super::datasets::register_export(c, fleet, export_id, &dataset, tag.as_deref()) {
                Ok(registered) => {
                    if let (Value::Object(o), Value::Object(r)) = (&mut v, registered) {
                        o.extend(r);
                    }
                }
                Err(Reply::Json(_, e)) => {
                    v["state"] = "failed".into();
                    v["error"] = e.pointer("/error/message").cloned().unwrap_or(Value::Null);
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(v)
}

pub fn start_export(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    known(c, id)?;
    let b = c.json()?;
    fields(&b, &["request_id", "source", "path", "dataset", "tag"], &["request_id"])?;
    let rid = request_id(&b)?;
    if let Some((export_id, fleet, _, _)) = c.store.export_by_request(&rid).map_err(internal)? {
        return Ok(Reply::Json(202, export_view(c, &fleet, &export_id)?));
    }
    let source = str_field(&b, "source");
    let dataset = match b.get("dataset") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(Value::Bool(true)) => Some(multiplet_spec::datasets::fleet_dataset_name(id, source.unwrap_or(""))),
        Some(Value::String(n)) => Some(n.clone()),
        Some(_) => return Err(bad("dataset is a name or true")),
    };
    if dataset.as_deref().is_some_and(|n| !super::datasets::name_ok(n)) {
        return Err(bad("dataset is a name: lowercase letters, digits and . _ -, starting with a letter or digit"));
    }
    let export_id = store::uuid7();
    // A stop number: that saved run, registered as a version of the dataset (no tar).
    if let Some(n) = source.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).and_then(|s| s.parse::<i64>().ok()) {
        if str_field(&b, "path").is_some() {
            return Err(bad("path applies to a volume only, not to a saved run"));
        }
        let name = match b.get("dataset") {
            Some(Value::Bool(true)) => format!("fleet-{id}.run-{n}"),
            _ => dataset.clone().ok_or_else(|| bad(format!("a saved run is not exported as a tar: register it (dataset) or pull the dataset version fleet-{id}.run-{n}")))?,
        };
        let pending = json!({"export_id": export_id, "fleet_id": id, "request_id": rid, "source": n.to_string(), "dataset": name,
                             "tag": str_field(&b, "tag"), "run": n, "state": "packing", "since": store::now()});
        c.store.add_export(&export_id, id, &rid, Some(&name), str_field(&b, "tag")).map_err(internal)?;
        return Ok(Reply::Json(202, run_registration(c, pending)?));
    }
    let mut body = json!({"export_id": export_id});
    if let Some(s) = source {
        body["source"] = s.into();
    }
    if let Some(p) = str_field(&b, "path") {
        body["path"] = p.trim_start_matches('/').into();
    }
    if dataset.is_some() {
        body["snapshot"] = true.into();
    }
    c.node().json("POST", &format!("/fleets/{id}/exports"), &body)?.check()?;
    c.store.add_export(&export_id, id, &rid, dataset.as_deref(), str_field(&b, "tag")).map_err(internal)?;
    Ok(Reply::Json(202, export_view(c, id, &export_id)?))
}

pub fn list_exports(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    known(c, id)?;
    let mut items = vec![];
    for e in c.store.exports_of(id).map_err(internal)? {
        if let Ok(v) = export_view(c, id, &e) {
            items.push(v);
        }
    }
    Ok(Reply::Json(200, json!({"items": items})))
}

pub fn get_export(c: &Ctx, id: &str, export_id: &str) -> Answer {
    c.params(&[])?;
    known(c, id)?;
    match c.store.export(export_id).map_err(internal)? {
        Some((_, fleet, _, _)) if fleet == id => Ok(Reply::Json(200, export_view(c, id, export_id)?)),
        _ => Err(not_found(format!("no export {export_id}"))),
    }
}

pub fn export_content(c: &Ctx, id: &str, export_id: &str) -> Answer {
    c.capable(&format!("/cp/v1/fleets/{id}/exports/{export_id}/content"))?;
    if !matches!(c.store.export(export_id).map_err(internal)?, Some((_, fleet, _, _)) if fleet == id) {
        return Err(not_found(format!("no export {export_id}")));
    }
    super::datasets::serve_file(c, &c.root.join("exports").join(export_id).join("bundle.tar"))
}

/// A saved run's registration under a name (`source` a stop number): `ready` once the run
/// is registered, `packing` while the node has yet to save that stop, else `failed`. The
/// record (`<public>/exports/<export_id>.json`) is the export's answer from then on.
fn run_registration(c: &Ctx, mut v: Value) -> R<Value> {
    if v["state"] != "packing" {
        return Ok(v);
    }
    let (fleet, n) = (v["fleet_id"].as_str().unwrap_or_default().to_string(), v["run"].as_i64().unwrap_or(0));
    let name = v["dataset"].as_str().unwrap_or_default().to_string();
    match super::datasets::register_run_as(c, &fleet, n, &name, v["tag"].as_str()) {
        Ok(registered) => {
            if let (Value::Object(o), Value::Object(r)) = (&mut v, registered) {
                o.extend(r);
            }
            v["state"] = "ready".into();
        }
        // Right after a stop the node may not have begun its pack yet: two minutes' grace.
        Err(e) if pack_coming(c, &fleet, n) || store::now() - v["since"].as_f64().unwrap_or(0.) < 120. => drop(e),
        Err(Reply::Json(_, e)) => {
            v["state"] = "failed".into();
            v["error"] = e.pointer("/error/message").cloned().unwrap_or(Value::Null);
        }
        Err(e) => return Err(e),
    }
    let done = c.store.dir.join("exports").join(format!("{}.json", v["export_id"].as_str().unwrap_or_default()));
    std::fs::create_dir_all(done.parent().unwrap()).map_err(internal)?;
    std::fs::write(&done, v.to_string()).map_err(internal)?;
    Ok(v)
}

/// Whether the node will still save stop `n` of the fleet: it runs or stops now, or its last
/// stop is packing or due to be packed, and `n` is just past the saved ones.
fn pack_coming(c: &Ctx, fleet: &str, n: i64) -> bool {
    let a = c.node().get(&format!("/fleets/{fleet}/archives"), "").unwrap_or(Value::Null);
    let saved = a["saved"].as_array().into_iter().flatten().filter_map(|s| s.as_str()?.parse::<i64>().ok()).max().unwrap_or(0);
    let fleet_doc = c.node().get(&format!("/fleets/{fleet}"), "").unwrap_or(Value::Null);
    let stopped = fleet_doc["state"].as_str() == Some(multiplet_spec::phases::State::Stopped.as_str());
    n > saved && n <= saved + 2 && (!stopped || a["pack"]["state"] == "packing" || !a["pack_due"].is_null())
}

/// Deletions the node finished after their request answered `202`: forgotten here too.
pub(super) fn finish_deletions(c: &Ctx) {
    let Ok(marks) = std::fs::read_dir(c.store.dir.join("deleting")) else { return };
    for id in marks.flatten().map(|e| e.file_name().to_string_lossy().into_owned()) {
        let _ = delete(c, &id);
    }
}

#[test]
fn only_a_text_export_state_marks_content_ready() {
    use nodecore::transfers::ExportState;
    assert!(matches!(node_export_state(&json!("packed")), Some(ExportState::Packed)));
    assert!(node_export_state(&json!({"packed":null})).is_none());
    assert!(node_export_state(&json!("future")).is_none());
}
