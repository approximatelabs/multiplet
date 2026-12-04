//! Run with REHEARSAL_DB pointing to a copy of control.sqlite and --ignored --nocapture.
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use controller::admission;
use rusqlite::{types::ValueRef, Connection, Row};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use store::storage::{Database, Store};

// Only labels from the compiled schema and fixed error kinds reach the report.
// SQLite, serde and domain errors can all contain verbatim row data.
type Failure = (String, String);
type Check<T = ()> = Result<T, Failure>;

fn at<T, E>(column: &str, kind: &str, result: Result<T, E>) -> Check<T> {
    result.map_err(|_| (column.to_owned(), kind.to_owned()))
}

fn json<T: DeserializeOwned>(column: &str, text: &str) -> Check<T> {
    serde_json::from_str(text).map_err(|error| {
        use serde_json::error::Category::*;
        let kind = match error.classify() {
            Eof => "incomplete JSON", Syntax => "invalid JSON syntax",
            Data => "unexpected JSON type or field", Io => "JSON read failure",
        };
        (column.into(), kind.into())
    })
}

fn setting(db: &Database, key: &str) -> Check {
    fn get<T: DeserializeOwned>(db: &Database, key: &str) -> Check {
        at("value", "invalid setting document", store::settings::get::<T>(db, key)).map(drop)
    }
    match key {
        "capacity" => get::<admission::Capacity>(db, key),
        "start_concurrency" => get::<admission::StartBound>(db, key),
        "run_next" => get::<String>(db, key),
        "resource_queue_waits" => get::<BTreeMap<String, admission::Wait>>(db, key),
        "inference_admission" => get::<BTreeMap<String, Option<admission::InferencePolicy>>>(db, key),
        "overhead_growth" => get::<BTreeMap<String, i128>>(db, key),
        "cold_growth" => get::<BTreeMap<String, controller::DiskSample>>(db, key),
        nodecore::retention::REPORT => get::<nodecore::retention::Totals>(db, key),
        nodecore::retention::CURSOR => get::<i64>(db, key),
        nodecore::retention::CHECKED | "image_store_retry_at" | "image_store_checked_at" => get::<f64>(db, key),
        _ if key.starts_with("forget:") => get::<node::forget::Job>(db, key),
        _ if key.starts_with("memory_seq:") => get::<i64>(db, key),
        _ if key.starts_with("observation:") => get::<f64>(db, key),
        _ if key.starts_with("inference_sample:") => get::<admission::InferenceSample>(db, key),
        _ if key.starts_with("agent_replacements:") => get::<controller::AgentReplacements>(db, key),
        _ if key.starts_with("build-authorization:") => get::<node::builds::Allowance>(db, key),
        _ => get::<Value>(db, key),
    }
}

fn found<T, E>(column: &str, result: Result<Option<T>, E>) -> Check<T> {
    at(column, "row reader rejected record", result)?.ok_or_else(|| (column.into(), "row missing from typed read".into()))
}

fn text<'a>(row: &'a Row<'_>, column: &str) -> Check<&'a str> {
    let value = at(column, "missing column", row.get_ref(column))?;
    at(column, "expected text", value.as_str())
}

// Only a column named by the compiled reader may be reported from a SQLite error.
fn sql<T>(column: &str, fields: &[&str], result: rusqlite::Result<T>) -> Check<T> {
    result.map_err(|error| match error {
        rusqlite::Error::InvalidColumnType(_, name, class) if fields.contains(&name.as_str()) =>
            (name, format!("unexpected SQLite type {}", class.to_string().to_ascii_lowercase())),
        _ => (column.into(), "invalid stored row".into()),
    })
}

fn operation(db: &Database, op: store::operations::Operation) -> Check {
    use store::operations::{OperationStatus::*, UNFINISHED};
    let payload = json::<Value>("payload", &op.payload)?;
    let context = op.context.as_deref().map(|text| {
        json::<Value>("context", text)?;
        at("context", "invalid frozen revision", controller::orchestration::operations::resolved(db, op.fleet.as_deref(), text))
    }).transpose()?;
    // operation_state ignores an empty result. perform replays even an empty stored result
    // for a completed or superseded operation. Both readers decode open JSON.
    if let Some(text) = op.result.as_deref().filter(|s| !s.is_empty() || matches!(op.status, Done | Superseded)) {
        json::<Value>("result", text)?;
    }
    // error is the optional text already read by operations::read.
    match op.kind.as_str() {
        "clone" if op.status == Done => { json::<controller::ClonedAgent>("payload", &op.payload)?; }
        "message" => { json::<controller::Message>("payload", &op.payload)?; }
        _ => (),
    }
    if UNFINISHED.contains(&op.status.as_str())
        && matches!(op.kind.as_str(), "start" | "stop" | "reconcile" | "recover" | "message" | "messages" | "build") {
        at("payload", "invalid operation arguments", hostbase::hostops::Lifecycle::of(&op.kind, payload))?;
        at("context", "invalid frozen operation", hostbase::hostops::Operation::from_row(
            &op.id, &op.kind, context.as_deref().unwrap_or_default(), &op.payload))?;
    }
    if let Some(name) = op.fleet.as_deref().filter(|_| op.status == Failed &&
        matches!(op.kind.as_str(), "recover" | "start" | "reconcile")) {
        let rows = at("fleet", "invalid fleet row", store::views::joined(db, store::views::Which::Named(name), true))?;
        if let Some(fleet) = rows.first() {
            let phase = fleet.phase.as_deref();
            if op.kind != "recover" && matches!(phase, Some("starting" | "running")) {
                json::<controller::orchestration::reservations::OperationContext>("context", context.as_deref().unwrap_or("null"))?;
            }
            if op.kind == "recover" && phase == Some("running") {
                let active = store::operations::Filter { fleet: Some(name), not_kinds: &["message"],
                    statuses: &["pending", "running", "retry"], ..Default::default() };
                if let Some(body) = fleet.control_document.as_deref() {
                    let control = json::<nodecore::fleet_view::ControlView>("context", body)?;
                    let desired = match control.effective {
                        Some(state) => state == store::intents::Requested::Running,
                        None => json::<Value>("spec", fleet.spec.as_deref().unwrap_or("null"))?["spec"]["state"] != "stopped",
                    };
                    if desired && !at("fleet", "invalid lifecycle record", store::operations::any(db, &active))? {
                        let frozen = json::<controller::FrozenContext>("context", context.as_deref().unwrap_or("null"))?;
                        if frozen.replaced(fleet.generation, control.epoch) {
                            json::<controller::RecoverPayload>("payload", &op.payload)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn typed(db: &Database, table: &str, row: &Row<'_>) -> Check {
    use store::intents;
    let field = |name| text(row, name);
    let integer = |name: &str| at(name, "expected integer", row.get::<_, i64>(name));
    let optional = |name: &str| at(name, "expected nullable text", row.get::<_, Option<String>>(name));
    match table {
        "settings" => setting(db, field("key")?)?,
        "fleets" => {
            let name = field("name")?;
            if let Some(s) = optional("intent")? {
                at("intent", "invalid fleet intent", intents::decode_fleet(&s))?;
            }
            use store::kept::{get, Kept};
            let uid = field("uid")?;
            at("recovery", "invalid recovery state", get::<nodecore::recovery::RecoveryState>(db, Kept::Recovery(uid)))?;
            at("stages", "invalid stage times", get::<BTreeMap<String, f64>>(db, Kept::Stages(name)))?;
            at("placement", "invalid placement", get::<serde_json::Number>(db, Kept::Placement(name)))?;
            at("start_cancels", "invalid backoff record", get::<admission::StartCancels>(db, Kept::StartCancels(uid)))?;
            at("name", "invalid accounted fleet", store::fleets::accounted(db, name))?;
            let views = at("observed", "invalid fleet view", store::views::joined(db, store::views::Which::Named(name), true))?;
            for view in views {
                if let Some(state) = view.recovery_state.as_deref() {
                    json::<nodecore::recovery::RecoveryState>("recovery", state)?;
                }
                if let Some(doc) = view.spec.as_deref() {
                    let doc = at("spec", "invalid current revision", controller::orchestration::views::upgrade_spec_text(doc))?;
                    at("spec", "invalid fleet specification", controller::fleet::Shape::deserialize(&doc["spec"]))?;
                }
                at("observed", "invalid lifecycle phase", store::phases::Phase::of(name, view.phase.as_deref()))?;
            }
        }
        "builds" => {
            let build = found("phase", store::builds::get(db, field("tag")?))?;
            if let Some(seed) = build.seed.as_deref().filter(|s| !s.is_empty()) {
                json::<Option<controller::orchestration::builds::Seeds>>("seed", seed)?;
            }
            json::<Value>("config", &build.config)?;
        }
        "revisions" => {
            let spec = found("spec", store::revisions::document(db, field("fleet")?, integer("generation")?))?;
            let doc = json::<Value>("spec", &spec)?;
            let observed: bool = at("generation", "unreadable observed generation", db.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM fleets WHERE name=?1 AND observed_generation=?2 AND observed_generation<>0)",
                rusqlite::params![field("fleet")?, integer("generation")?], |r| r.get(0)))?;
            if observed { at("spec", "invalid observed specification", controller::fleet::Shape::deserialize(&doc["spec"]))?; }
        }
        "events" => {
            let event = sql("body", &["seq","fleet","kind","body","at"], store::events::read(row))?;
            if event.kind == "incident.agent_lost" { json::<controller::observe::LossFields>("body", &event.body)?; }
            else { json::<Value>("body", &event.body)?; }
        }
        "operations" => operation(db, sql("id", &["id","request_key","fingerprint","fleet","kind","payload","status","attempts","result","error","context","created","updated"], store::operations::read(row))?)?,
        "identities" => {
            at("name", "invalid identity", store::identities::known(db, field("fleet")?, field("kind")?, field("name")?))?;
        }
        "project_changes" => {
            let change = sql("record", &["seq","stream","record"], store::journal::read(row))?;
            at("record", "invalid journal record", nodecore::project::history_line(change.seq, &change.stream, &change.record, &mut HashMap::new()))?;
        }
        "node_requests" => {
            let request = found("request_id", store::requests::get(db, field("request_id")?))?;
            use store::requests::RequestStatus::{Applying, Withdrawn};
            let target = at("target", "invalid operation target", node::handlers::request_target(&request))?;
            if let Some(s) = request.response {
                let response: Value = json("response", &s)?;
                if request.kind == "build" && request.status != Withdrawn &&
                    (if request.status == Applying { target.accepted } else { response.get("phase").is_some() }) {
                    at("response", "invalid anchored build", node::handlers::anchored_build_view(&response))?;
                }
            }
        }
        "control_outbox" => {
            let scope = field("scope")?;
            let staged = found("body", store::outbox::staged(db, scope))?;
            let document = json::<Value>("body", &staged.body)?;
            at("body", "invalid authority projection", nodecore::authority::projection(&document))?;
            if scope.starts_with("build:") { json::<controller::orchestration::builds::BuildSnapshot>("body", &staged.body)?; }
            else {
                at("body", "invalid authority grant", nodecore::control::managed_permission(&staged.body))?;
                json::<nodecore::fleet_view::ControlView>("body", &staged.body)?;
            }
        }
        "intents" => { at("body", "invalid intent", intents::read(row))?; }
        "intent_heads" => {
            if field("scope")? == "node" { at("state", "invalid node head", intents::decode(field("state")?))?; }
            else { json::<Value>("state", field("state")?)?; }
        }
        "retired_records" => { found("fleet", store::retired::get(db, field("fleet")?))?; }
        "fleet_console_specs" => { json::<controller::orchestration::views::Summary>("summary", field("summary")?)?; }
        "provider_answers" => {
            at("at", "invalid provider time", row.get::<_, f64>("at"))?;
            at("since", "invalid provider time", row.get::<_, Option<f64>>("since"))?;
            if row.get_ref("status").is_ok_and(|v| v != ValueRef::Null) {
                at("status", "invalid provider incident", store::providers::incident(row))?;
            }
        }
        // These contain scalar bookkeeping. The node has no document reader for them.
        "provider_affected" | "sqlite_sequence" | "sqlite_stat1" | "sqlite_stat4" => {
            for index in 0..row.as_ref().column_count() { at("schema", "unreadable scalar", row.get_ref(index))?; }
        }
        _ => return Err(("schema".into(), "unrecognized table".into())),
    }
    Ok(())
}

fn tables(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")?;
    let names = stmt.query_map([], |row| row.get(0))?;
    names.collect()
}

#[derive(Default)]
struct Report { read: usize, failed: usize, examples: Vec<Failure> }

fn scan(db: &Database, name: &str, known: bool, report: &mut Report) -> Check {
    let quoted = name.replace('"', "\"\"");
    let mut stmt = at("schema", "unreadable table", db.connection().prepare(&format!("SELECT * FROM main.\"{quoted}\"")))?;
    let mut rows = at("schema", "query failure", stmt.query([]))?;
    while let Some(row) = at("schema", "scan failure", rows.next())? {
        report.read += 1;
        let check = || -> Check {
            if !known { return Err(("schema".into(), "unrecognized table".into())); }
            typed(db, name, row)
        };
        if let Err(failure) = check() {
            report.failed += 1;
            if report.examples.len() < 3 && !report.examples.contains(&failure) { report.examples.push(failure); }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires REHEARSAL_DB, a copy of a node control database"]
fn rehearse_stored() -> Result<(), &'static str> {
    let Some(path) = std::env::var_os("REHEARSAL_DB") else { return Ok(()) };
    let fixture = tempfile::tempdir().map_err(|_| "creating fixture")?;
    let store = Store::create(fixture.path()).map_err(|_| "creating fixture schema")?;
    store.connect(|db| db.executescript(
        "INSERT INTO events(kind,body,at) VALUES('fixture','{}',0),('fixture','{secret',1);
         INSERT INTO intents(scope,body,at) VALUES('node','[]',0),('node','[\"private text\"]',1);
         INSERT INTO operations(id,fingerprint,kind,payload,status,result,error,created,updated) VALUES
          ('1','1','clone','{\"id\":\"member\"}','done','null',NULL,0,0),
          ('2','2','stop','{}','done','{\"host_retirement\":true}',NULL,0,0),
          ('3','3','clone','[]','pending',NULL,NULL,0,0),
          ('4','4','future','null','failed','[]','plain text',0,0),
          ('5','5','clone','{\"id\":7}','done',NULL,NULL,0,0),
          ('6','6','stop','{}','done','{private',NULL,0,0);
         ANALYZE;"
    )).map_err(|_| "seeding fixture")?;
    let reference = Database::read_only(&fixture.path().join("control.sqlite")).map_err(|_| "opening fixture")?;
    let schema = tables(reference.connection()).map_err(|_| "listing fixture tables")?;
    let mut events = Report::default();
    scan(&reference, "events", true, &mut events).map_err(|_| "fixture scan")?;
    assert_eq!((events.read, events.failed), (2, 1));
    assert_eq!(events.examples, [("body".into(), "invalid JSON syntax".into())]);

    let mut intents = Report::default();
    scan(&reference, "intents", true, &mut intents).map_err(|_| "fixture intent scan")?;
    assert_eq!((intents.read, intents.failed), (2, 1));
    assert_eq!(intents.examples, [("body".into(), "invalid intent".into())]);

    let mut ops = Report::default();
    scan(&reference, "operations", true, &mut ops).map_err(|_| "fixture operation scan")?;
    assert_eq!((ops.read, ops.failed), (6, 2));
    assert!(ops.examples.contains(&("payload".into(), "unexpected JSON type or field".into())));
    assert!(ops.examples.contains(&("result".into(), "invalid JSON syntax".into())));

    let db = Database::read_only(Path::new(&path)).map_err(|_| "opening rehearsal database read-only")?;
    db.connection().execute_batch("PRAGMA query_only=ON; BEGIN").map_err(|_| "starting read snapshot")?;
    let names = tables(db.connection()).map_err(|_| "listing rehearsal tables")?;
    if names.is_empty() { return Err("no tables in rehearsal database"); }
    let mut passed = true;
    for table in names {
        let known = schema.contains(&table);
        let label = if known { table.as_str() } else { "<unknown table>" };
        let mut report = Report::default();
        let scanned = scan(&db, &table, known, &mut report);
        eprintln!("{label}: rows read {}, rows failed {}", report.read, report.failed);
        for (column, kind) in report.examples { eprintln!("  {column}: {kind}"); }
        passed &= report.failed == 0 && known && scanned.is_ok();
        if let Err((column, kind)) = scanned { eprintln!("  incomplete scan: {column}: {kind}"); }
    }
    if passed { Ok(()) } else { Err("stored data rehearsal failed") }
}
