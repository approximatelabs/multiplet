//! Stored fleet documents in the current vocabulary.
//!
//! `spec.coordination` (legacy, now removed) mixed fleet network settings with the session
//! app's channels. A fleet file that still uses it fails validation (`moved_message` says
//! where each key went). Specs already stored by a node (the fleets it created, stopped ones
//! included) are read through `upgrade`, which moves the keys in code each time the spec is
//! loaded. Stored rows are never rewritten; the next revision a lifecycle change records
//! (stop, resume, resize) is stored in the current shape.
//!
//! ```text
//!     coordination.messaging    -> network.messaging
//!     coordination.shared       -> network.shared
//!     coordination.peerNetwork  -> network.peerNetwork
//!     coordination.channels     -> apps.session.config.channels
//!     channels.fleet            -> channels.fullFleetChannel   (legacy alias)
//! ```
//!
//! New fleet files get no alias for the old channel name; only stored specs are read
//! through this.
use serde_json::{json, Map, Value};

const NETWORK_KEYS: [&str; 3] = ["peerNetwork", "shared", "messaging"];
const MOVES: [(&str, &str); 4] = [
    ("peerNetwork", "spec.network.peerNetwork"),
    ("shared", "spec.network.shared"),
    ("messaging", "spec.network.messaging"),
    ("channels", "spec.apps.session.config.channels"),
];

fn network_default(key: &str, value: &Value) -> bool {
    if key == "shared" { value.as_str() == Some("fleet") } else { value.as_bool() == Some(true) }
}

/// The validation error for a document that still has `spec.coordination`.
pub fn moved_message(block: &Value) -> String {
    let mut keys: Vec<_> = MOVES.iter().filter(|(k, _)| block.get(k).is_some()).collect();
    if keys.is_empty() {
        keys = MOVES.iter().collect();
    }
    let moves: Vec<_> = keys.iter().map(|(k, to)| format!("coordination.{k} -> {to}")).collect();
    format!("spec.coordination was removed; move its settings (same names and values): {}", moves.join("; "))
}

/// A spec body in the current vocabulary: a legacy `coordination` block moved to `network`
/// and `apps.session.config.channels`, and a channels block's old `fleet` named
/// `fullFleetChannel`. A block that is not an object is left for validation to report, and
/// so is a body that also has `network`.
pub fn upgrade_spec(spec: &Value) -> Value {
    let mut out = spec.clone();
    upgrade_body(&mut out);
    out
}

fn upgrade_body(spec: &mut Value) {
    if let Some(body) = spec.as_object_mut() { move_coordination(body); }
    let channels = spec.pointer_mut("/apps/session/config/channels").and_then(Value::as_object_mut);
    if let Some(block) = channels {
        if block.contains_key("fleet") && !block.contains_key("fullFleetChannel") {
            let fleet = block.shift_remove("fleet").unwrap();
            block.insert("fullFleetChannel".into(), fleet);
        }
    }
}

fn move_coordination(body: &mut Map<String, Value>) {
    let Some(block) = body.get("coordination").and_then(Value::as_object) else { return };
    if body.contains_key("network") {
        return;
    }
    if block.contains_key("channels") {
        let session = body.get("apps").map(|apps| apps.get("session"));
        let ok = match session {
            None => true,
            Some(None) => body["apps"].is_object(),
            Some(Some(session)) => session.is_object() && !session.get("config").is_some_and(|c| c.get("channels").is_some()),
        };
        if !ok {
            return;
        }
    }
    let Some(Value::Object(mut block)) = body.shift_remove("coordination") else { return };
    let mut network: Map<String, Value> =
        NETWORK_KEYS.iter().filter_map(|k| block.shift_remove(*k).map(|v| (k.to_string(), v))).collect();
    if network.get("shared").is_some_and(|v| network_default("shared", v)) {
        network.shift_remove("shared");
    }
    if network.iter().any(|(k, v)| !network_default(k, v)) {
        // Filled in, as normalize stores it; all-default switches store no block.
        let mut filled = Map::from_iter([("peerNetwork".into(), json!(true)), ("messaging".into(), json!(true))]);
        filled.extend(network);
        body.insert("network".into(), Value::Object(filled));
    }
    if let Some(channels) = block.shift_remove("channels") {
        let apps = body.entry("apps").or_insert_with(|| json!({}));
        let session = apps.as_object_mut().unwrap().entry("session").or_insert_with(|| json!({}));
        let config = session.as_object_mut().unwrap().entry("config").or_insert_with(|| json!({}));
        if let Some(config) = config.as_object_mut() {
            config.insert("channels".into(), channels);
        }
    }
}

/// `upgrade_spec` on a whole fleet document (`{apiVersion, kind, metadata, spec}`).
pub fn upgrade(mut document: Value) -> Value {
    if let Some(spec) = document.get_mut("spec").filter(|s| s.is_object()) {
        upgrade_body(spec);
    }
    document
}

/// `shared_to_volume` on a whole internal fleet document, or None when there is nothing to
/// rewrite (a `fleet/v1` document is never rewritten).
pub fn shared_to_volume_document(document: &Value) -> Option<Value> {
    let spec = document.get("spec").filter(|s| s.is_object())?;
    if document.get("apiVersion") == Some(&json!("fleet/v1")) {
        return None;
    }
    let body = shared_to_volume(spec);
    if body == *spec {
        return None;
    }
    let mut out = document.clone();
    out["spec"] = body;
    Some(out)
}

/// The `{asset}` seed of a body `shared_to_volume` rewrote, or None.
pub fn tar_seed(spec: &Value) -> Option<&Value> {
    let seed = spec.get("volumes")?.get("shared")?.get("seed")?;
    seed.as_object().is_some_and(|s| s.len() == 1 && s.contains_key("asset")).then_some(seed)
}

/// `spec` with its `{asset}` seed of `volumes.shared` dropped (a copy).
pub fn without_tar_seed(spec: &Value) -> Value {
    let mut out = spec.clone();
    if tar_seed(spec).is_some() {
        out["volumes"]["shared"].as_object_mut().expect("a seeded volume").shift_remove("seed");
    }
    out
}

/// A stored internal spec body with `spec.shared` (and the switch `network.shared`)
/// rewritten as the volume `volumes.shared`. Used only by the migrations of stored specs,
/// never when a spec is read: the internal form has no `shared` key. Idempotent.
///
/// - `shared: {seed?}` becomes `volumes.shared: {mount: /shared, readOnly: false,
///   archive: true, scope}` with the same dataset seed; `scope` is `vm` when the switch
///   `network.shared` was `private`.
/// - Every other volume gets its explicit `scope: fleet`.
pub fn shared_to_volume(spec: &Value) -> Value {
    let mut out = upgrade_spec(spec);
    let Some(body) = out.as_object_mut() else { return out };
    let scoped = |v: &Value| v.get("scope").is_some();
    if !body.contains_key("shared")
        && !body.get("network").is_some_and(|n| n.get("shared").is_some())
        && body.get("volumes").and_then(Value::as_object).is_none_or(|v| v.values().all(scoped))
    {
        return out;
    }
    let block = body.shift_remove("shared");
    let mut private = false;
    if let Some(net) = body.get_mut("network").and_then(Value::as_object_mut) {
        private = net.shift_remove("shared").is_some_and(|v| v.as_str() == Some("private"));
        if net.iter().all(|(k, v)| network_default(k, v)) {
            body.shift_remove("network");
        }
    }
    if let Some(volumes) = body.get_mut("volumes").and_then(Value::as_object_mut) {
        for volume in volumes.values_mut().filter_map(Value::as_object_mut) {
            volume.entry("scope").or_insert_with(|| json!("fleet"));
        }
    }
    if block.is_some() || private {
        let mut volume = json!({"mount": "/shared", "readOnly": false, "archive": true, "scope": if private { "vm" } else { "fleet" }});
        if let Some(seed) = block.and_then(|mut b| b.as_object_mut()?.shift_remove("seed")).filter(Value::is_object) {
            volume["seed"] = seed;
        }
        let named = body.entry("volumes").or_insert_with(|| json!({}));
        if !named.is_object() { *named = json!({}); }
        if let Some(volumes) = named.as_object_mut() {
            volumes.insert("shared".into(), volume);
            volumes.sort_keys();
        }
    }
    out
}
