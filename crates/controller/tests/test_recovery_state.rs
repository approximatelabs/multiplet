//! A fleet's recovery state as it is written to the store (`recovery:<uid>`) and to the
//! host's gates file, pinned byte for byte: a fleet running across a release swap reads it.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::Controller;
use quiet::Quiet;
use serde_json::json;

/// As the controller writes it: components in the order they failed, fields in record order.
const STATE: &str = r#"{"vm:a":{"kind":"vm","vm":"a","status":"failed","operation_id":"op-vm","attempts":1,"error":"out of memory","failed_at":101.0},"runtime":{"kind":"runtime","status":"failed","operation_id":"op-runtime","attempts":3,"error":"harness gone","failed_at":100.5}}"#;

/// A running fleet `f` with agent `ag` on VM `a`, its recovery state STATE and the
/// failed recover operations it names.
fn node(dir: &std::path::Path) -> Controller<Quiet> {
    let store = store::node(dir);
    store
        .connect(|db| {
            let spec = json!({"spec": {"vms": [{"id": "a"}], "agents": [{"id": "ag", "vm": "a"}]}});
            quiet::fleet(db.connection(), dir, "f", "running", "live", &spec);
            db.connection().execute("INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',1,?1,0)", [spec.to_string()]).unwrap();
            db.connection().execute("UPDATE fleets SET recovery=?1 WHERE uid='u-f'", [STATE]).unwrap();
            for id in ["op-runtime", "op-vm"] {
                db.connection().execute(
                    "INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,attempts,context,created,updated) VALUES(?1,'x','f','recover','{}','failed',3,'{\"generation\":1}',0,0)",
                    [id],
                ).unwrap();
            }
            Ok(())
        })
        .unwrap();
    Controller::new(store, Quiet)
}

fn stored(c: &Controller<Quiet>) -> String {
    c.connect(|db| Ok(db.connection().query_row("SELECT recovery FROM fleets WHERE uid='u-f'", [], |r| r.get(0)).unwrap()))
        .unwrap()
}

fn status(c: &Controller<Quiet>, id: &str) -> (String, Option<String>) {
    c.connect(|db| Ok(db.connection().query_row("SELECT status,result FROM operations WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()))
        .unwrap()
}

#[test]
fn a_resume_rearms_the_fleet_wide_breaker_and_keeps_the_vm_breaker() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let fleet = c.fleet("f").unwrap();
    assert!(c.connect(|db| c.rearm_recovery(db, &fleet)).unwrap());
    assert_eq!(
        stored(&c),
        r#"{"vm:a":{"kind":"vm","vm":"a","status":"failed","operation_id":"op-vm","attempts":1,"error":"out of memory","failed_at":101.0}}"#
    );
    assert_eq!(status(&c, "op-runtime"), ("superseded".into(), Some(r#"{"rearmed_by_resume":true}"#.into())));
    assert_eq!(status(&c, "op-vm").0, "failed");
    assert!(!c.connect(|db| c.rearm_recovery(db, &fleet)).unwrap(), "nothing fleet-wide is left");
}

#[test]
fn the_gates_file_blocks_the_failed_vm_and_its_agent() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let fleet = c.fleet("f").unwrap();
    c.sync_recovery(&fleet, None).unwrap();
    let path = nodecore::recovery::gates_path(&c.work(&fleet)).unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        r#"{"blocked_agents":["ag"],"blocked_egress":false,"blocked_runtime":true,"blocked_vms":["a"],"retry_at":{}}
"#
    );
}

#[test]
fn a_failed_runtime_parks_the_fleet_with_the_attempts_and_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let parked = c.park_failed_recovery(&c.fleet("f").unwrap()).unwrap();
    assert!(parked.constraint("recovery-failed").is_some());
    let body: String = c
        .connect(|db| Ok(db.connection().query_row("SELECT body FROM events WHERE kind='recovery.parked'", [], |r| r.get(0)).unwrap()))
        .unwrap();
    assert_eq!(body, r#"{"reason":"the fleet's runtime could not be recovered after 3 attempts: harness gone","resume":"starts it again"}"#);
    assert_eq!(stored(&c), STATE, "parking leaves the record to the resume");
}

#[test]
fn a_retried_recovery_is_marked_retrying_under_the_same_operation() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    c.connect(|db| {
        db.connection().execute("INSERT INTO control_outbox(scope,workspace,sequence,body) VALUES('f','projects/f',1,'{\"epoch\":1}')", []).unwrap();
        Ok(())
    })
    .unwrap();
    let answer = c.cmd_retry(::controller::request(&json!({"operation": "op-vm"})).unwrap()).unwrap();
    assert_eq!(serde_json::to_string(&answer).unwrap(), r#"{"operation":"op-vm","status":"pending"}"#);
    let state: serde_json::Value = serde_json::from_str(&stored(&c)).unwrap();
    let retry_at = state["vm:a"]["retry_at"].as_f64().unwrap();
    assert_eq!(
        stored(&c),
        STATE.replace(r#""vm":"a","status":"failed","operation_id":"op-vm","attempts":1,"error":"out of memory","failed_at":101.0"#, &format!(r#""vm":"a","status":"retrying","operation_id":"op-vm","attempts":1,"error":"out of memory","failed_at":101.0,"retry_at":{retry_at:?}"#))
    );
    assert_eq!(status(&c, "op-vm").0, "pending");
}

#[test]
fn an_exhausted_recovery_reports_the_failed_components_and_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let fleet = c.fleet("f").unwrap();
    let state = serde_json::from_str(STATE).unwrap();
    c.exhausted_recovery(&fleet, "op-runtime", &controller::Error::control("harness gone"), &state).unwrap();
    let body: String = c
        .connect(|db| Ok(db.connection().query_row("SELECT body FROM events WHERE kind='incident.recovery_exhausted'", [], |r| r.get(0)).unwrap()))
        .unwrap();
    assert_eq!(body, r#"{"error":"harness gone","operation":"op-runtime","recovery":{"components":[{"attempts":3,"error":"harness gone","failed_at":100.5,"kind":"runtime","operation_id":"op-runtime","status":"failed"},{"attempts":1,"error":"out of memory","failed_at":101.0,"kind":"vm","operation_id":"op-vm","status":"failed","vm":"a"}],"failed_vms":["a"],"retry_operations":["op-runtime","op-vm"],"status":"degraded"},"severity":"critical","stopped":true}"#);
}

#[test]
fn staging_keeps_binding_values_and_requires_the_vm_field() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    c.connect(|db| {
        let fleet = ::store::fleets::accounted(db, "f")?.unwrap();
        let stage = |spec: serde_json::Value| nodecore::control::stage(db, &fleet, dir.path(), &spec, Default::default(), 2.0);
        assert_eq!(stage(json!({"agents":[{"id":"a"}]})).unwrap_err().to_string(), "fleet f: missing field `vm`");
        let snapshot = stage(json!({"agents":[{"id":1,"vm":2},{"id":"a","vm":null}]})).unwrap();
        assert_eq!(json!(snapshot.bindings), json!({"1":2,"a":null}));
        Ok(())
    }).unwrap();
}

#[test]
fn staging_reports_stored_json_syntax_before_layout_validation() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    c.connect(|db| {
        db.connection().execute("UPDATE revisions SET spec='{' WHERE fleet='f' AND generation=1", []).unwrap();
        Ok(())
    }).unwrap();
    let error = c.connect(|db| c.stage_control(db, "f", None)).unwrap_err();
    let expected = driver::doc::loads("{").unwrap_err();
    assert_eq!(error.to_string(), controller::Error::from(expected).to_string());
}

#[test]
fn delivery_reports_the_shape_of_a_missing_revision_body() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let op = c.connect(|db| {
        db.connection().execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES('f',2,'{}',0)", []).unwrap();
        db.connection().execute("UPDATE fleets SET observed_generation=2 WHERE name='f'", []).unwrap();
        Ok(::store::operations::get(db, "op-vm")?.unwrap())
    }).unwrap();
    let error = c.deliver_batch(vec![op]).unwrap_err();
    assert_eq!(error.class, "InvalidValue");
    assert_eq!(error.text, "invalid type: null, expected struct Shape");
}

#[test]
fn typed_fleet_views_report_the_same_invalid_mode_and_constraints() {
    use controller::fleet::Fleet;
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let mut view = c.view("f").unwrap();
    view.lifetime_mode = "unlimited".into();
    for mode in ["unlimited", "finite"] {
        view.lifetime_mode = mode.into();
        view.control.get_or_insert_with(Default::default).constraints = json!([{"key":42}]);
        let wire = driver::doc::try_dumps(&serde_json::to_value(&view).unwrap()).unwrap();
        let expected = kernel::Error::invalid(format!("a fleet view: {}", serde_json::from_str::<Fleet>(&wire).unwrap_err()));
        let found = Fleet::from_view(view.clone()).unwrap_err();
        assert_eq!(found.to_string(), expected.to_string());
        assert_eq!(found.kind, expected.kind);
        view.control.as_mut().unwrap().constraints = json!([]);
    }
    view.lifetime_mode = "unlimited".into();
    assert!(Fleet::from_view(view).unwrap_err().to_string().contains("unknown variant `unlimited`"));
}

#[test]
fn typed_and_stored_fleets_preserve_the_view_funding() {
    use controller::fleet::Fleet;
    use nodecore::fleet_view::Funding;
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path());
    let mut view = c.view("f").unwrap();
    for funding in [None, Some(Funding { ceiling_seconds: 42.5, remaining_seconds: 0.25 })] {
        view.funding = funding;
        let stored: Fleet = serde_json::from_value(serde_json::to_value(&view).unwrap()).unwrap();
        assert_eq!(stored.funding, funding);
        assert_eq!(Fleet::from_view(view.clone()).unwrap().funding, funding);
    }
}
