//! Golden fleet views: the documents `FleetViews` gives the controller and the node API
//! for a corpus of stored fleets (control snapshots, intent folds, recovery state,
//! funding, lifetimes, status notes, start operations, an old spec). Recorded before
//! the typed fleet record; any change to a view shows here. `GOLDEN_UPDATE=1` rewrites.

use nodecore::phases::Phase;
use nodecore::storage::Store;
use controller::orchestration::views::{FleetRow, FleetViews};
use rusqlite::types::Value as Sql;

const SPEC: &str = r#"{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{"name":"NAME"},"spec":{"state":"running","lifetime":LIFE,"agents":[{"name":"a","vm":"w"}],"vms":[{"name":"w","vcpu":2,"memoryMiB":1024}]}}"#;

struct Fleet {
    name: &'static str,
    life: &'static str,
    error: Option<&'static str>,
    note: Option<&'static str>,
    control: Option<&'static str>,
    applied: i64,
    intent: Option<&'static str>,
    recovery: Option<&'static str>,
    start: Option<(&'static str, Option<&'static str>)>,
    prepared: i64,
    active: f64,
}

const BASE: Fleet = Fleet {
    name: "",
    life: r#"{"mode":"finite","seconds":3600}"#,
    error: None,
    note: None,
    control: None,
    applied: 0,
    intent: None,
    recovery: None,
    start: None,
    prepared: 0,
    active: 0.0,
};

fn corpus() -> Vec<Fleet> {
    let intent = |requested: &str, effective: &str, ceiling: &str, stop: &str| -> &'static str {
        Box::leak(format!(
            r#"{{"name":"x","generation":1,"requested":"{requested}","stop_reason":{stop},"stopped_at":{stopped},"lifetime_s":3600,"ceiling_s":{ceiling},"constraints":{{}},"effective":"{effective}","flips":1,"epoch_seq":2,"seq":2,"epoch":2,"host_stop_epoch":0}}"#,
            stopped = if requested == "stopped" { "1710000000.5" } else { "null" },
        ).into_boxed_str())
    };
    vec![
        Fleet { name: "plain", intent: Some(intent("running", "running", "null", "null")), ..BASE },
        Fleet { name: "manual", intent: Some(intent("running", "running", "null", "null")), life: r#"{"mode":"manual"}"#, error: Some("start in progress"), note: Some("progress"), ..BASE },
        Fleet { name: "waiting", intent: Some(intent("running", "running", "null", "null")), error: Some("capacity: waiting for a VM"), note: Some("waiting"), active: 12.5, ..BASE },
        Fleet {
            name: "controlled",
            control: Some(r#"{"version":1,"mode":"local","epoch":3,"sequence":7,"requested":"running","effective":"running","constraints":{"disk":{"reason":"full"}},"budget":{"ceiling_seconds":7200}}"#),
            applied: 6,
            intent: Some(intent("running", "running", "7200.0", "null")),
            start: Some(("done", None)),
            prepared: 1,
            active: 100.0,
            ..BASE
        },
        Fleet {
            name: "stopped",
            control: Some(r#"{"version":1,"mode":"local","epoch":2,"sequence":3,"requested":"stopped","effective":"stopped","constraints":{}}"#),
            applied: 3,
            intent: Some(intent("stopped", "stopped", "1.5", r#""lifetime""#)),
            start: Some(("superseded", Some(r#"{"holds_nothing":true}"#))),
            active: 3600.0,
            ..BASE
        },
        Fleet {
            name: "recovering",
            intent: Some(intent("running", "running", "null", "null")),
            recovery: Some(r#"{"vm:w-1":{"kind":"vm","vm":"w-1","status":"failed","operation_id":"op-2"},"agent:a":{"kind":"agent","vm":"w-1","status":"retrying","operation_id":"op-1"}}"#),
            start: Some(("failed", Some(r#"{"error":"boot"}"#))),
            error: Some("memory: VM failed to boot"),
            note: Some("failure"),
            ..BASE
        },
        Fleet { name: "over", intent: Some(intent("running", "running", "null", "null")), life: r#"{"mode":"finite","seconds":10}"#, active: 25.0, ..BASE },
    ]
}

fn store(dir: &std::path::Path) -> Store {
    let store = Store::new(dir, controller::orchestration::intents::SCHEMA).unwrap();
    store
        .connect(|db| {
            for (seq, f) in corpus().iter().enumerate() {
                let uid = format!("uid-{}", f.name);
                let spec = SPEC.replace("NAME", f.name).replace("LIFE", f.life);
                let text = |v: Option<&str>| v.map_or(Sql::Null, |t| Sql::Text(t.into()));
                db.execute(
                    "INSERT OR REPLACE INTO revisions(fleet,generation,spec,at) VALUES(?,2,?,1000.0)",
                    &[Sql::Text(f.name.into()), Sql::Text(spec)],
                )?;
                db.execute(
                    "INSERT INTO fleets(seq,name,uid,generation,observed_generation,active_seconds,accounted_at,prepared,error,created,updated,workspace,status_note)
                     VALUES(?,?,?,2,1,?,NULL,?,?,1000.0,1001.5,?,?)",
                    &[
                        Sql::Integer(seq as i64 + 1), Sql::Text(f.name.into()), Sql::Text(uid.clone()),
                        Sql::Real(f.active), Sql::Integer(f.prepared), text(f.error),
                        Sql::Text(format!("projects/{}", f.name)), text(f.note),
                    ],
                )?;
                if let Some(body) = f.control {
                    db.execute(
                        "INSERT INTO control_outbox(scope,workspace,sequence,body,applied_sequence) VALUES(?,?,1,?,?)",
                        &[Sql::Text(f.name.into()), Sql::Text(format!("projects/{}", f.name)), Sql::Text(body.into()), Sql::Integer(f.applied)],
                    )?;
                }
                if let Some(state) = f.intent {
                    db.execute("UPDATE fleets SET intent=?2 WHERE uid=?1",
                               &[Sql::Text(uid.to_string()), Sql::Text(state.into())])?;
                }
                if let Some(state) = f.recovery {
                    db.execute("UPDATE fleets SET recovery=?2 WHERE uid=?1",
                               &[Sql::Text(uid.to_string()), Sql::Text(state.into())])?;
                }
                if let Some((status, result)) = f.start {
                    db.execute(
                        "INSERT INTO operations(id,request_key,fingerprint,fleet,kind,payload,status,result,created,updated)
                         VALUES(?,?,'fp',?,'start','{}',?,?,1000.0,1000.0)",
                        &[Sql::Text(format!("op-{}", f.name)), Sql::Text(format!("converge:{uid}:c2:start")),
                          Sql::Text(f.name.into()), Sql::Text(status.into()), text(result)],
                    )?;
                }
            }
            db.connection().execute_batch(FILL).unwrap(); // each fleet's lifecycle record, as its operations give it
            Ok(())
        })
        .unwrap();
    store
}

/// A view as canonical JSON (keys sorted, numbers as floats, the store root as
/// `<root>`), one line.
fn canonical(v: &impl serde::Serialize) -> String {
    fn sort(v: serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(m) => {
                let mut keys: Vec<_> = m.into_iter().collect();
                keys.sort_by(|a, b| a.0.cmp(&b.0));
                serde_json::Value::Object(keys.into_iter().map(|(k, v)| (k, sort(v))).collect())
            }
            serde_json::Value::Array(a) => serde_json::Value::Array(a.into_iter().map(sort).collect()),
            // A number by its value: 0 and 0.0 are the same count of seconds.
            serde_json::Value::Number(n) => serde_json::json!(n.as_f64().unwrap()),
            other => other,
        }
    }
    let root = ROOT.with(|r| r.borrow().clone());
    sort(serde_json::to_value(v).unwrap()).to_string().replace(&root, "<root>")
}

thread_local! { static ROOT: std::cell::RefCell<String> = Default::default(); }

#[test]
fn fleet_views_match_the_golden_corpus() {
    let dir = std::env::temp_dir().join(format!("views-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = store(&dir);
    ROOT.with(|r| *r.borrow_mut() = dir.to_string_lossy().into_owned());
    let views = FleetViews { store: &store, backend_kind: Some("host".into()), meter: None };
    let mut out = String::new();
    for f in corpus() {
        out += &format!("get {}\t{}\n", f.name, canonical(&views.get(f.name).unwrap()));
    }
    for v in views.list().unwrap() {
        out += &format!("list\t{}\n", canonical(&v));
    }
    for v in views.list_live(false).unwrap() {
        out += &format!("live\t{}\n", canonical(&v));
    }
    for v in views.list_in(&[Phase::Running, Phase::Stopped], false).unwrap() {
        out += &format!("phases\t{}\n", canonical(&v));
    }
    let (entries, cursor) = views.index_page(0, 100).unwrap();
    assert!(cursor.is_none());
    for (fleet, counts) in entries {
        out += &format!("index\t{}\t{}\n", canonical(&fleet), canonical(&counts));
    }
    let row = FleetRow {
        seq: 9, name: "dict".into(), uid: "uid-dict".into(), phase: Some("starting".into()), workspace: "projects/dict".into(),
        spec: Some(SPEC.replace("NAME", "dict").replace("LIFE", r#"{"mode":"finite","seconds":60}"#)), ..FleetRow::default()
    };
    out += &format!("dict\t{}\n", canonical(&views.decode(row, false).unwrap()));
    let err = views.get("missing").unwrap_err();
    out += &format!("missing\t{:?} {}\n", err.kind, err.message);
    let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/views.txt");
    if std::env::var_os("GOLDEN_UPDATE").is_some() {
        std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
        std::fs::write(&golden, &out).unwrap();
    }
    let want = std::fs::read_to_string(&golden).expect("the golden views (GOLDEN_UPDATE=1 records them)");
    for (i, (got, want)) in out.lines().zip(want.lines()).enumerate() {
        assert_eq!(got, want, "line {}", i + 1);
    }
    assert_eq!(out.lines().count(), want.lines().count());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `page_rows_unsettled`: every fleet while none is settled; later, only those not
/// settled (the listing a caller looking for running fleets asks for).
#[test]
fn an_active_page_leaves_out_settled_fleets() {
    let dir = std::env::temp_dir().join(format!("views-active-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = store(&dir);
    let views = FleetViews { store: &store, backend_kind: Some("host".into()), meter: None };
    let names = |rows: Vec<FleetRow>| rows.into_iter().map(|r| r.name).collect::<Vec<_>>();
    let all = names(views.page_rows(0, 100).unwrap().0);
    assert_eq!(names(views.page_rows_unsettled(0, 100, Some(0.0)).unwrap().0), all);
    let later = names(views.page_rows_unsettled(0, 100, Some(1e12)).unwrap().0);
    assert!(later.len() < all.len(), "{later:?} of {all:?}");
    for name in &later {
        let phase = views.get(name).unwrap();
        let phase = serde_json::to_value(&phase).unwrap();
        assert!(phase["phase"] != "stopped" || phase["desired"] != "stopped", "{name}: {phase}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// SQL: every fixture fleet's lifecycle record (`observed`, `job`) as its operations give it.
const FILL: &str = "
WITH s AS (SELECT f.name, o.rowid AS r, o.status AS st,
  coalesce(instr(o.request_key,'converge:'||f.uid||':c'||json_extract(f.intent,'$.epoch')||':')=1,0) AS cur,
  json_type(f.intent,'$.constraints.\"runtime-incompatible\"') IS NOT NULL OR json_type(o.result,'$.holds_nothing') IS NOT NULL OR (o.status='superseded' AND (json_type(o.result,'$.gate_refused') IS NOT NULL OR json_type(o.result,'$.capacity') IS NOT NULL)) AS freed
 FROM fleets f
 LEFT JOIN operations o ON o.rowid=(SELECT max(rowid) FROM operations WHERE fleet=f.name AND kind='start')),
t AS (SELECT name, st, cur, st='done' AS done, st IN ('pending','running','retry') OR (st IN ('failed','superseded') AND NOT freed) AS waits,
  EXISTS(SELECT 1 FROM operations WHERE fleet=s.name AND kind='stop' AND status='done' AND rowid>s.r) AS stopped,
  EXISTS(SELECT 1 FROM operations WHERE fleet=s.name AND kind IN ('start','reconcile','recover') AND status='done' AND rowid>s.r) AS ran,
  EXISTS(SELECT 1 FROM operations WHERE fleet=s.name AND kind='stop' AND status IN ('pending','running','retry')) AS stopping FROM s)
UPDATE fleets SET
 observed=(SELECT CASE WHEN st IS NULL OR stopped THEN 'stopped' WHEN done OR (cur AND ran) THEN 'live' WHEN waits THEN 'held' ELSE 'stopped' END FROM t WHERE t.name=fleets.name),
 job=(SELECT CASE WHEN stopping THEN 'stop' WHEN cur AND waits AND NOT stopped THEN 'start' END FROM t WHERE t.name=fleets.name);";
