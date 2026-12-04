use nodecore::{
    authority::{self, Host, UsageView},
    control::{Permission, Snapshot},
    Result,
};
use serde_json::{json, Value};
use std::path::Path;

struct Local;
impl Host for Local {
    fn meter_view(&self, _: &Path, _: bool) -> Result<Option<UsageView>> {
        Ok(None)
    }
    fn request_pause(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    fn time(&self) -> Result<f64> {
        Ok(12.5)
    }
}

fn snapshot(work: &Path, seq: i64, stopped: bool) -> Value {
    let state = if stopped { "stopped" } else { "running" };
    json!({"version":1,"mode":"managed","uid":"fleet-1","workspace":work,"generation":1,"epoch":2,"sequence":seq,
           "requested":state,"effective":state,"constraints":[],"layout_digest":"a".repeat(64),
           "vms":["v"],"bindings":{"a":"v"},"budget":{"deadline":12}})
}

fn typed(value: &Value) -> Snapshot {
    serde_json::from_value(value.clone()).unwrap()
}

#[test]
fn test_snapshot_permission_and_constraint_validation() {
    let snap = typed(&snapshot(Path::new("projects/f"), 3, false));
    assert!(snap.validate().is_ok());

    let perm = snap.permission();
    assert!(perm.validate().is_ok());
    assert_eq!(perm.uid, "fleet-1");
    assert_eq!(perm.epoch, 2);
    assert!(Permission::of(&json!({})).unwrap().unwrap().validate().unwrap_err().is_control());
    assert_eq!(Permission::of(&Value::Null).unwrap(), None);

    let with = |constraint: Value| {
        let mut value = snapshot(Path::new("projects/f"), 3, false);
        value["constraints"] = json!([constraint]);
        value["effective"] = "stopped".into();
        serde_json::from_value::<Snapshot>(value).map_err(|_| ()).and_then(|s| s.validate().map_err(|_| ()))
    };
    assert!(with(json!({"key":"recovery:vm:v","owner":"recovery","cause":"bad","scope":"fleet","latched":true})).is_ok());
    assert!(with(json!({"key":"recovery:vm:v","owner":"recovery","cause":"bad","scope":"fleet","latched":true,"extra":1})).is_err());
    assert!(with(json!({"key":"","owner":"recovery","cause":"bad","scope":"fleet","latched":true})).is_err());
}

/// The permission a snapshot grants, as operations freeze it: field order and all.
#[test]
fn test_permission_wire_form() {
    let perm = typed(&snapshot(Path::new("projects/f"), 3, false)).permission();
    assert_eq!(
        serde_json::to_string(&perm).unwrap(),
        format!(r#"{{"version":1,"epoch":2,"uid":"fleet-1","workspace":"projects/f","generation":1,"layout_digest":"{}"}}"#, "a".repeat(64))
    );
}

#[test]
fn test_home_is_beside_projects_under_the_control_root() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    assert_eq!(
        authority::home(&r.join("projects/f")).unwrap(),
        r.join("fleet-control/f")
    );
    assert_eq!(
        authority::home(&r.join("projects/f/preparations/image")).unwrap(),
        r.join("fleet-control/f/preparations/image")
    );
    assert!(authority::home(&r.join("elsewhere"))
        .unwrap_err()
        .is_control());
}

#[test]
fn test_receipt_input_binding_is_separate_from_permission() {
    let request = json!({"operation_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","operation":"start","fleet_uid":"f","spec":{"x":1}});
    let effect = json!({"status":"running"});
    let receipt = authority::receipt(&Local, &request, effect.as_object().unwrap()).unwrap();
    // The receipt as the host sends it, byte for byte.
    assert_eq!(
        serde_json::to_string(&receipt).unwrap(),
        r#"{"version":1,"operation_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","action":"start","uid":"f","input_digest":"84715d08d861ad00b5655fcceea728847b70d5a54e7e59e62df5148c9a90a076","permission":null,"effect":{"status":"running"},"at":12.5}"#
    );
    let receipt = serde_json::to_value(receipt).unwrap();
    let mut renewed = request.clone();
    renewed["permission"] = json!({"epoch":2});
    authority::validate_receipt(&renewed, &receipt).unwrap();
    let mut changed = request;
    changed["spec"] = json!({"x":2});
    assert!(authority::validate_receipt(&changed, &receipt)
        .unwrap_err()
        .is_control());
}

#[test]
fn test_cleanup_permission_cannot_cross_scope() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("projects/tiny");
    let snap = snapshot(&work, 3, false);
    authority::publish(&Local, &snap.to_string()).unwrap();
    let permission = Permission { uid: "different-owner".into(), ..typed(&snap).permission() };
    for action in ["stop", "clone", "build"] {
        let err = authority::check(&Local, &work, action, Some(&permission), &Default::default()).unwrap_err();
        assert!(err.is_preempted());
        assert_eq!(err.class, "PermissionStale");
        assert_eq!(
            err.to_string(),
            "execution permission belongs to another scope"
        );
    }
}

#[test]
fn test_no_permission_means_no_new_work_but_orphan_cleanup_is_allowed() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    let check = |verb: &str| authority::check(&Local, &work, verb, None, &Default::default());
    let err = check("start").unwrap_err();
    assert!(err.is_preempted());
    assert_eq!(err.class, "GateRefused");
    assert_eq!(
        err.attrs.get("cause").unwrap(),
        &serde_json::Value::from("authority_unavailable")
    );
    assert_eq!(check("retire").unwrap(), None);
}

#[test]
fn test_the_authority_lives_outside_the_workspace() {
    let root = tempfile::tempdir().unwrap();
    for name in ["full", "ok"] {
        let work = root.path().join("projects").join(name);
        authority::publish(&Local, &snapshot(&work, 1, false).to_string()).unwrap();
        assert_eq!(
            authority::home(&work).unwrap(),
            root.path().join("fleet-control").join(name)
        );
        assert!(authority::path(&work).unwrap().is_file());
        for file in [authority::NAME, authority::LOCK] {
            assert!(!work.join(file).exists());
        }
    }
}

/// The published file is the outbox body in the stored encoding (keys sorted, no spaces),
/// fields the snapshot does not read included; a reused sequence must repeat it exactly.
#[test]
fn test_publish_writes_the_body_as_stored() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/build");
    let mut body = snapshot(&work, 4, false);
    body["kind"] = "build".into();
    body["owner"] = "someone".into();
    body["usage_start_seconds"] = 7.into();
    assert_eq!(authority::publish(&Local, &body.to_string()).unwrap(), 4);
    let written = std::fs::read_to_string(authority::path(&work).unwrap()).unwrap();
    assert_eq!(
        written.trim_end(),
        format!(
            r#"{{"bindings":{{"a":"v"}},"budget":{{"deadline":12}},"constraints":[],"effective":"running","epoch":2,"generation":1,"kind":"build","layout_digest":"{}","mode":"managed","owner":"someone","requested":"running","sequence":4,"uid":"fleet-1","usage_start_seconds":7,"version":1,"vms":["v"],"workspace":"{}"}}"#,
            "a".repeat(64),
            work.display()
        )
    );
    assert_eq!(authority::read(&work).unwrap().unwrap().kind.as_deref(), Some("build"));
    body["owner"] = "another".into();
    assert!(authority::publish(&Local, &body.to_string()).unwrap_err().is_control());
    assert_eq!(authority::publish(&Local, &snapshot(&work, 3, false).to_string()).unwrap(), 4);
    authority::disown(&work, "someone").unwrap();
    let disowned: Value = serde_json::from_str(&std::fs::read_to_string(authority::path(&work).unwrap()).unwrap()).unwrap();
    assert_eq!(disowned["owner"], Value::Null);
    assert_eq!(disowned["usage_start_seconds"], 7);
}
