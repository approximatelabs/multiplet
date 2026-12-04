//! The retry command pinned byte for byte: its answers and refusals, the recover
//! operation it queues when the failed one was frozen for another revision, the
//! superseded result and the recovery state it records.
#[path = "support/store.rs"]
mod store;
#[path = "support/quiet.rs"]
mod quiet;
use ::controller::{request, Controller};
use quiet::Quiet;
use serde_json::{json, Value};
use std::path::Path;

const OBSERVATION: &str = r#"{"healthy":false,"issues":[{"kind":"vm-down","vm":"a"},{"kind":"vm-down","vm":"gone"},{"kind":"agent-crashed","agent":"ag"},{"kind":"agent-crashed","agent":"old"},{"kind":"harness-exited"}],"failed_agents":["ag","old"],"at":5.0}"#;

/// A running fleet `f` (agent `ag` on VM `a`, generation 2) whose recover operation
/// `op-r` (frozen for generation `frozen`) and stop `op-s` failed, and a pending clone
/// `op-c` of another fleet.
fn node(dir: &Path, frozen: i64) -> Controller<Quiet> {
    let store = store::node(dir);
    store
        .connect(|db| {
            let spec = json!({"spec": {"vms": [{"id": "a"}], "agents": [{"id": "ag", "vm": "a"}]}});
            quiet::fleet(db.connection(), dir, "f", "running", "live", &spec);
            let sql = db.connection();
            sql.execute("UPDATE fleets SET generation=2", []).unwrap();
            for g in [1, 2] {
                sql.execute("INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES('f',?1,?2,0)", rusqlite::params![g, spec.to_string()]).unwrap();
            }
            sql.execute("INSERT INTO control_outbox(scope,workspace,sequence,body) VALUES('f','projects/f',1,'{\"epoch\":1}')", []).unwrap();
            sql.execute(
                "UPDATE fleets SET recovery='{\"runtime\":{\"kind\":\"runtime\",\"status\":\"failed\",\"operation_id\":\"op-r\",\"attempts\":3,\"error\":\"boom\",\"failed_at\":4.0}}' WHERE uid='u-f'",
                [],
            )
            .unwrap();
            let ops = [
                ("op-r", "recover", format!(r#"{{"observation":{OBSERVATION}}}"#), format!(r#"{{"generation":{frozen}}}"#)),
                ("op-s", "stop", "{}".into(), "{}".into()),
                ("op-d", "start", "{}".into(), "{}".into()),
            ];
            for (id, kind, payload, context) in ops {
                sql.execute(
                    "INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,attempts,error,context,created,updated) VALUES(?1,'x','f',?2,?3,'failed',3,'boom',?4,0,0)",
                    [id, kind, &payload, &context],
                )
                .unwrap();
            }
            Ok(())
        })
        .unwrap();
    Controller::new(store, Quiet)
}

fn retry(c: &Controller<Quiet>, payload: Value) -> String {
    match request(&payload).and_then(|r| c.cmd_retry(r)) {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(e) => format!("{} {}", e.class, e.text),
    }
}

fn rows(c: &Controller<Quiet>) -> Vec<String> {
    c.connect(|db| {
        let mut rows = db
            .connection()
            .prepare("SELECT json_array(id,kind,status,attempts,error,result,payload) FROM operations ORDER BY created,rowid")
            .unwrap();
        Ok(rows.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect())
    })
    .unwrap()
}

fn recovery(c: &Controller<Quiet>) -> String {
    c.connect(|db| Ok(db.connection().query_row("SELECT recovery FROM fleets WHERE uid='u-f'", [], |r| r.get(0)).unwrap())).unwrap()
}

#[test]
fn retry_refuses_what_is_not_a_failed_stop_or_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), 2);
    assert_eq!(retry(&c, json!({"operation": "nope"})), "Conflict no operation 'nope': retry takes the operation id of a failed recovery (`operations FLEET` lists them)");
    // The node passes the id of a recovery it looked up: one that is not text is refused.
    assert!(retry(&c, json!({"operation": 7})).starts_with("ControlError "));
    assert_eq!(retry(&c, json!({"operation": "op-d"})), "Conflict only a failed stop or recovery is retried; resume continues a stopped fleet");
    assert_eq!(retry(&c, json!({"operation": "op-s"})), r#"{"operation":"op-s","status":"pending"}"#);
    assert_eq!(retry(&c, json!({"operation": "op-s"})), "Conflict operation op-s is pending: only failed operations can be retried");
    assert_eq!(
        rows(&c),
        [
            r#"["op-r","recover","failed",3,"boom",null,"{\"observation\":{\"healthy\":false,\"issues\":[{\"kind\":\"vm-down\",\"vm\":\"a\"},{\"kind\":\"vm-down\",\"vm\":\"gone\"},{\"kind\":\"agent-crashed\",\"agent\":\"ag\"},{\"kind\":\"agent-crashed\",\"agent\":\"old\"},{\"kind\":\"harness-exited\"}],\"failed_agents\":[\"ag\",\"old\"],\"at\":5.0}}"]"#,
            r#"["op-s","stop","pending",0,null,null,"{}"]"#,
            r#"["op-d","start","failed",3,"boom",null,"{}"]"#,
        ]
    );
}

#[test]
fn retry_of_a_recovery_for_this_revision_rearms_the_same_operation() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), 2);
    let answer = retry(&c, json!({"operation": "op-r"}));
    assert_eq!(answer, r#"{"operation":"op-r","status":"pending"}"#);
    assert_eq!(
        rows(&c),
        [
            r#"["op-r","recover","pending",0,null,null,"{\"observation\":{\"healthy\":false,\"issues\":[{\"kind\":\"vm-down\",\"vm\":\"a\"},{\"kind\":\"vm-down\",\"vm\":\"gone\"},{\"kind\":\"agent-crashed\",\"agent\":\"ag\"},{\"kind\":\"agent-crashed\",\"agent\":\"old\"},{\"kind\":\"harness-exited\"}],\"failed_agents\":[\"ag\",\"old\"],\"at\":5.0}}"]"#,
            r#"["op-s","stop","failed",3,"boom",null,"{}"]"#,
            r#"["op-d","start","failed",3,"boom",null,"{}"]"#,
        ]
    );
    assert_eq!(recovery(&c).split(",\"retry_at\":").next().unwrap(), r#"{"runtime":{"kind":"runtime","status":"retrying","operation_id":"op-r","attempts":3,"error":"boom","failed_at":4.0"#);
}

#[test]
fn retry_of_a_recovery_for_an_older_revision_queues_one_for_the_current_members() {
    let dir = tempfile::tempdir().unwrap();
    let c = node(dir.path(), 1);
    let answer: Value = serde_json::from_str(&retry(&c, json!({"operation": "op-r"}))).unwrap();
    let new = answer["operation"].as_str().unwrap().to_owned();
    assert_eq!(answer.to_string().replace(&new, "NEW"), r#"{"operation":"NEW","status":"pending"}"#);
    assert_eq!(
        rows(&c).join("\n").replace(&new, "NEW"),
        [
            r#"["op-r","recover","superseded",3,"boom","{\"retried_as\":\"NEW\"}","{\"observation\":{\"healthy\":false,\"issues\":[{\"kind\":\"vm-down\",\"vm\":\"a\"},{\"kind\":\"vm-down\",\"vm\":\"gone\"},{\"kind\":\"agent-crashed\",\"agent\":\"ag\"},{\"kind\":\"agent-crashed\",\"agent\":\"old\"},{\"kind\":\"harness-exited\"}],\"failed_agents\":[\"ag\",\"old\"],\"at\":5.0}}"]"#,
            r#"["op-s","stop","failed",3,"boom",null,"{}"]"#,
            r#"["op-d","start","failed",3,"boom",null,"{}"]"#,
            r#"["NEW","recover","pending",0,null,null,"{\"observation\":{\"at\":5.0,\"failed_agents\":[\"ag\"],\"healthy\":false,\"issues\":[{\"kind\":\"vm-down\",\"vm\":\"a\"},{\"agent\":\"ag\",\"kind\":\"agent-crashed\"},{\"kind\":\"harness-exited\"}]}}"]"#,
        ]
        .join("\n")
    );
    assert_eq!(recovery(&c).replace(&new, "NEW").split(",\"retry_at\":").next().unwrap(), r#"{"runtime":{"kind":"runtime","status":"retrying","operation_id":"NEW","attempts":3,"error":"boom","failed_at":4.0"#);
    assert_eq!(retry(&c, json!({"operation": "op-r"})), "Conflict operation op-r is superseded: only failed operations can be retried");
}
