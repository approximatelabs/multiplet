use nodecore::{
    lifecycle_authority as la,
    storage::Store,
};
use std::fs;

const INTENTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS intents(seq INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT UNIQUE,
  scope TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL, follows TEXT);
CREATE INDEX IF NOT EXISTS intents_by_scope ON intents(scope, seq);
CREATE TRIGGER IF NOT EXISTS intents_insert_only_update BEFORE UPDATE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TRIGGER IF NOT EXISTS intents_insert_only_delete BEFORE DELETE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TABLE IF NOT EXISTS intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);
";

#[test]
fn test_single_authority_gates_mutations_between_local_and_control_plane() {
    let root = tempfile::tempdir().unwrap();
    let w = root.path();
    let decide = |caller: &str, verb: &str| la::decide(w, caller, verb, Some("f"), None, None);

    // Unlinked node: local authority allows local lifecycle verbs and refuses control-plane mutations.
    assert!(decide("local", "submit").is_ok());
    assert!(decide("control-plane", "submit").is_err());

    // Linked node: control-plane authority allows control-plane lifecycle verbs and refuses local mutations.
    fs::write(la::link_path(w), r#"{"control_url":"https://plane"}"#).unwrap();
    assert!(decide("control-plane", "submit").is_ok());
    assert!(decide("local", "submit").is_err());
    // Read-only verbs remain allowed locally.
    assert!(decide("local", "list").is_ok());
}

#[test]
fn test_unclassified_verb_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let e = la::decide(root.path(), "local", "teleport", None, None, None).unwrap_err();
    assert_eq!(e.kind, kernel::Kind::NotAuthority);
}

#[test]
fn test_mode_comes_from_the_link_file_alone() {
    let root = tempfile::tempdir().unwrap();
    let w = root.path();
    assert_eq!(la::mode(w).unwrap(), "local");
    let path = la::link_path(w);
    for data in [
        r#"{"lifecycle_authority":"control-plane","control_url":"https://cp"}"#,
        r#"{"control_url":"https://cp","node_id":"n1","key_file":"/k"}"#,
    ] {
        fs::write(&path, data).unwrap();
        assert_eq!(la::mode(w).unwrap(), "control-plane");
    }
    fs::write(path, r#"{"lifecycle_authority":"local"}"#).unwrap();
    let e = la::mode(w).unwrap_err();
    assert_eq!(e.kind, kernel::Kind::Control);
    assert!(e.to_string().contains("must be 'control-plane'"));
    assert!(la::admitted(w, "local", "submit", None, None, None).is_err());
    assert!(la::admitted(w, "local", "overview", None, None, None).is_ok());
}

struct Monotonic(std::sync::Mutex<f64>);
impl kernel::clock::Clock for Monotonic {
    fn monotonic(&self) -> f64 {
        *self.0.lock().unwrap()
    }
    fn sleep(&self, dt: f64) {
        assert_eq!(dt, 0.05);
        *self.0.lock().unwrap() += dt;
    }
}

#[test]
fn test_a_move_gives_up_while_a_command_stays_admitted() {
    let root = tempfile::tempdir().unwrap();
    let w = root.path();
    fs::write(la::link_path(w), "{}").unwrap();
    let hold = la::admitted(w, "control-plane", "POST /fleets", None, Some(la::Class::Lifecycle), None).unwrap().unwrap();
    let e = la::held(&Monotonic(0.0.into()), w, libc::LOCK_EX, Some(0.2), "unlink").unwrap_err();
    assert_eq!(e.kind, kernel::Kind::Control);
    assert!(e.to_string().contains("unlink refused: fleet commands admitted"));
    drop(hold);
    assert_eq!(la::mode(w).unwrap(), "control-plane");
    let _move = la::changing(w, "unlink").unwrap();
    assert!(la::admitted(w, "local", "overview", None, None, None).unwrap().is_none());
}

#[test]
fn test_local_stop_only_for_a_fleet_the_control_plane_did_not_create() {
    let root = tempfile::tempdir().unwrap();
    let w = root.path();
    let s = Store::new(w, INTENTS_SCHEMA).unwrap();
    s.connect(|db| {
        db.execute(
            "INSERT INTO node_requests(request_id,fleet,kind,body_sha256,status,response,created,updated) VALUES('req','owned','create','x','done','{}',1,1)",
            &[],
        )
    })
    .unwrap();
    fs::write(la::link_path(w), "{}").unwrap();
    let decide = |verb: &str, name: &str| la::decide(w, "local", verb, Some(name), None, Some(&s));
    assert!(decide("stop", "owned").is_err());
    assert!(decide("stop", "backdoor").is_ok());
    for v in ["resume", "extend", "message", "retry", "restart-harness"] {
        assert!(decide(v, "backdoor").is_err());
    }
    let e = decide("resume", "owned").unwrap_err();
    assert_eq!((e.kind, e.cause.as_deref()), (kernel::Kind::NotResumable, Some("not_this_authority")));
}
