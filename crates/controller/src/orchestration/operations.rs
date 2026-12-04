//! Frozen provider work (the operation journal). The controller owns lifecycle changes
//! and the writer transaction; this journal only records immutable operation inputs,
//! and retrying delivery keeps their identity.
use kernel::{Error, Result};
use nodecore::control::Permission;
use nodecore::project::{Policy, POLICY};
use nodecore::storage::{Database, Store};

use serde::Serialize;
use serde_json::{json, Value};


/// Freeze the inputs in the caller's transaction: (id, newly created). The idempotency
/// lookup and insert share the writer lock with the revision and execution permission
/// they capture; a request key reused for another operation is a Conflict.
#[allow(clippy::too_many_arguments)]
pub fn enqueue(store: &Store, db: &Database, now: f64, name: &str, kind: &str, payload: &Value, request_key: Option<&str>,
               context: Option<String>, effect_id: Option<&str>) -> Result<(String, bool)> {
    use sha2::{Digest, Sha256};
    let fingerprint = format!("{:x}", Sha256::digest(kernel::json::canonical_text(&json!([name, kind, payload]))?.as_bytes()));
    if let Some(key) = request_key.filter(|k| !k.is_empty()) {
        if let Some(::store::operations::Operation { id, fingerprint: stored, fleet, kind: stored_kind, payload: stored_payload, .. }) =
            ::store::operations::by_key(db, key)?
        {
            if fleet.as_deref() == Some(name) && stored_kind == kind {
                if stored == fingerprint || same_payload(kind, &stored_payload, payload) {
                    return Ok((id, false));
                }
            }
            return Err(Error::conflict("idempotency key reused for a different operation"));
        }
    }
    let context = match context {
        Some(c) => c,
        None => self::context(store, db, name, effect_id)?,
    };
    let operation_id = nodecore::assets::uuid4_hex()?;
    ::store::operations::insert(db, &::store::operations::New {
        id: &operation_id,
        request_key,
        fingerprint: &fingerprint,
        fleet: name,
        kind,
        payload: &kernel::json::canonical_text(payload)?,
        context: &context,
        now,
    })?;
    Ok((operation_id, true))
}

fn same_payload(kind: &str, stored: &str, payload: &Value) -> bool {
    let Ok(stored) = serde_json::from_str::<Value>(stored) else {
        return false;
    };
    if stored == *payload {
        return true;
    }
    // A retried stop keeps its original reason. Its stored mode has no bearing on replay.
    if kind != "stop" { return false }
    let (Some(stored), Some(payload)) = (stored.as_object(), payload.as_object()) else { return false };
    let relevant = |key: &str| key != "mode" && key != "reason";
    stored.keys().filter(|k| relevant(k)).count() == payload.keys().filter(|k| relevant(k)).count()
        && stored.iter().filter(|(k, _)| relevant(k)).all(|(k, value)| payload.get(k) == Some(value))
}

/// The frozen inputs an operation carries. The fleet document is the stored revision the
/// operation names (`generation`), not a copy. (A row an earlier release froze carries the
/// document itself as `spec`, and is read as stored: `resolved`.)
#[derive(Serialize)]
struct Context {
    workspace: String,
    fleet_uid: String,
    generation: i64,
    policy: Policy,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permission: Option<Permission>,
}

/// The frozen inputs (encoded) an operation on `name` carries: its workspace,
/// revision and execution permission, read in the caller's transaction.
pub fn context(store: &Store, db: &Database, name: &str, effect_id: Option<&str>) -> Result<String> {
    let Some(::store::fleets::Frozen { uid, workspace, generation }) = ::store::fleets::frozen(db, name)? else {
        return Err(Error::control(format!("unknown fleet {name}")));
    };
    let snapshot: Option<String> = ::store::outbox::staged(db, name)?.map(|staged| staged.body);
    let context = Context {
        workspace: store.root.join(workspace).display().to_string(), fleet_uid: uid,
        generation, policy: POLICY, effect_id: effect_id.map(str::to_owned),
        permission: snapshot.map(|body| nodecore::control::managed_permission(&body)).transpose()?.flatten(),
    };
    kernel::json::canonical_text(&context)
}

/// An operation row's frozen inputs (`context`) whole, as every release has sent them to
/// the host and answered them: a row that names its revision gets that revision's document
/// back as `spec`, byte for byte the text a row carrying the copy holds; a row carrying it
/// (every row an earlier release froze, a build's) is returned as stored.
pub fn resolved(db: &Database, fleet: Option<&str>, context: &str) -> Result<String> {
    let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(context) else { return Ok(context.to_owned()) };
    let generation = fields.get("generation").and_then(Value::as_i64);
    let (Some(fleet), Some(generation), false) = (fleet, generation, fields.contains_key("spec")) else {
        return Ok(context.to_owned());
    };
    let spec: Option<String> = ::store::revisions::document(db, fleet, generation)?;
    let spec = spec.ok_or_else(|| Error::control(format!("an operation of {fleet} names revision {generation}, which is gone")))?;
    fields.insert("spec".into(), serde_json::from_str(&spec)?);
    kernel::json::canonical_text(&Value::Object(fields))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"f"},"spec":{"agents":[{"id":"a","vm":"v"}],"vms":[{"id":"v","memoryMiB":512}]}}"#;

    /// A node state with fleet `f` at generation 1, its revision holding `revision`.
    fn node(revision: &str) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), nodecore::intents::SCHEMA).unwrap();
        store.connect(|db| {
            db.execute("INSERT INTO fleets(name,uid,generation,created,updated,workspace) VALUES('f','u',1,0,0,'projects/f')", &[])?;
            db.execute("INSERT INTO revisions VALUES('f',1,?,0)", &[revision.to_owned().into()])
            .map(|_| ())
        }).unwrap();
        (dir, store)
    }

    /// What every release before this one froze: the inputs with the document copied in.
    fn copied(store: &Store, effect_id: Option<&str>) -> String {
        let mut fields = serde_json::to_value(Context {
            workspace: store.root.join("projects/f").display().to_string(), fleet_uid: "u".into(),
            generation: 1, policy: POLICY, effect_id: effect_id.map(str::to_owned), permission: None,
        }).unwrap();
        fields["spec"] = serde_json::from_str(SPEC).unwrap();
        kernel::json::canonical_text(&fields).unwrap()
    }

    #[test]
    fn an_operation_names_its_revision_and_reads_back_the_inputs_byte_for_byte() {
        let (_dir, store) = node(SPEC);
        let frozen = store.connect(|db| Ok(context(&store, db, "f", Some("e1")).unwrap())).unwrap();
        assert!(!frozen.contains("agents"), "{frozen}");
        let whole = store.connect(|db| Ok(resolved(db, Some("f"), &frozen).unwrap())).unwrap();
        assert_eq!(whole, copied(&store, Some("e1")));
    }

    #[test]
    fn a_row_an_earlier_release_froze_is_read_as_stored() {
        let (_dir, store) = node(SPEC);
        let old = copied(&store, None);
        // Even when the revision has changed since: the row's own copy is its input.
        store.connect(|db| db.execute("UPDATE revisions SET spec='{}'", &[])).unwrap();
        assert_eq!(store.connect(|db| Ok(resolved(db, Some("f"), &old).unwrap())).unwrap(), old);
    }
}
