use hostbase::doc::DocExt as _;
use nodecore::{
    indexes, doc,
    storage::{self, Database, Store},
    Error,
};
use rusqlite::types::Value;
use std::{fs, path::Path};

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

fn store(root: &Path) -> Store {
    Store::new(root, INTENTS_SCHEMA).unwrap()
}

#[test]
fn test_fresh_database_creates_tables_triggers_and_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    s.connect(|db| {
        assert!(indexes::missing(db)?.is_empty());
        assert_eq!(
            db.first("PRAGMA user_version", &[])?,
            Some(storage::VERSION.into())
        );
        for table in [
            "fleets",
            "revisions",
            "events",
            "operations",
            "retired_records",
            "intents",
            "intent_heads",
        ] {
            assert!(
                db.first(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
                    &[Value::Text(table.into())],
                )?
                .is_some(),
                "missing table {table}"
            );
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn test_threshold_is_one_second() {
    assert_eq!(storage::LOCK_SLOW_S, 1.);
    assert_eq!(storage::TRANSACTION_SLOW_S, 1.);
}

#[test]
fn test_the_store_refuses_an_older_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("control.sqlite");
    for old in [storage::VERSION - 1, 12] {
        let db = Database::open(&path, false, 30., true).unwrap();
        db.execute(&format!("PRAGMA user_version={old}"), &[]).unwrap();
        db.close().unwrap();
        let err = Store::new(dir.path(), "").unwrap_err();
        assert_eq!(err.class, "Runtime");
        assert!(err.to_string().contains(&format!("schema version {old}, not the current schema version {}", storage::VERSION)), "{err}");
        assert!(err.to_string().contains("no longer supported"), "{err}");
    }
}

fn query_plans(s: &Store, q: &str, args: &[Value]) -> String {
    s.rows(&format!("EXPLAIN QUERY PLAN {q}"), args)
        .unwrap()
        .into_iter()
        .map(|r| match &r.columns[3].1 {
            Value::Text(s) => s.clone(),
            _ => unreachable!(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const TIMINGS: &str = "SELECT kind,at FROM events WHERE +fleet IS NULL AND kind IN ('build.queued','build.started') AND json_extract(body,'$.tag')=? ORDER BY seq";

#[test]
fn test_queries_under_the_writer_lock_seek_instead_of_scanning() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let f = Value::Text("f".into());
    for (q, args) in [
        (
            "SELECT context FROM operations WHERE fleet=? AND kind IN ('start','reconcile') AND status NOT IN ('done','superseded')",
            vec![f.clone()],
        ),
        (
            "SELECT id FROM operations WHERE fleet=? AND kind!='message' AND status NOT IN ('done','superseded')",
            vec![f.clone()],
        ),
        (
            "SELECT * FROM operations WHERE kind IN ('clone','message') AND status NOT IN ('done','superseded') ORDER BY created,id",
            vec![],
        ),
        (
            "SELECT seq,kind,body,at FROM events WHERE fleet=? AND seq>? ORDER BY seq LIMIT ?",
            vec![f, 0.into(), 10.into()],
        ),
        (TIMINGS, vec![Value::Text("t".into())]),
        (
            "SELECT * FROM events WHERE kind>='incident.' AND kind<'incident/' ORDER BY seq DESC LIMIT 1000",
            vec![],
        ),
    ] {
        let plan = query_plans(&s, q, &args);
        assert!(plan.contains("USING INDEX"), "{plan}");
        assert!(!plan.contains("SCAN events"));
        assert!(!plan.contains("SCAN operations"));
    }
}

#[test]
fn test_build_timings_use_the_kind_index_not_every_node_level_event() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        query_plans(&store(dir.path()), TIMINGS, &[Value::Text("t".into())])
            .contains("events_by_kind")
    )
}

#[test]
fn test_an_existing_database_gets_the_indexes_without_a_schema_change() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::open(&root.path().join("control.sqlite"), false, 30., true).unwrap();
    db.executescript(storage::SCHEMA).unwrap();
    db.execute(&format!("PRAGMA user_version={}", storage::VERSION), &[]).unwrap();
    db.close().unwrap();
    let s = store(root.path());
    // Opening does not read whole tables: the node builds missing indexes once it serves.
    assert!(!s.connect(|db| indexes::missing(db)).unwrap().is_empty());
    s.build_missing_indexes().unwrap();
    s.connect(|db| {
        assert!(indexes::missing(db)?.is_empty());
        assert_eq!(
            db.first("PRAGMA user_version", &[])?,
            Some(storage::VERSION.into())
        );
        Ok(())
    })
    .unwrap()
}

#[test]
fn transactions_rollback_and_deferred_modes_do_not_leak() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    s.deferred_durability(|| {
        assert!(storage::deferred_durability_on());
        s.set("key", &3.into()).unwrap();
        s.connect(|db| {
            assert_eq!(db.first("PRAGMA synchronous", &[])?, Some(1.into()));
            Ok(())
        })
        .unwrap()
    });
    assert!(!storage::deferred_durability_on());
    s.connect(|db| {
        assert_eq!(db.first("PRAGMA synchronous", &[])?, Some(2.into()));
        db.execute("UPDATE settings SET value='7'", &[])?;
        Err::<(), _>(Error::control("fail"))
    })
    .unwrap_err();
    assert_eq!(s.setting("key", serde_json::Value::Null).unwrap(), serde_json::Value::from(3));
}

#[test]
fn test_an_existing_database_gets_the_table_without_a_schema_change() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("control.sqlite"), false, 30., true).unwrap();
    db.executescript(storage::SCHEMA).unwrap();
    db.execute(&format!("PRAGMA user_version={}", storage::VERSION), &[]).unwrap();
    db.close().unwrap();
    let db = Database::open(&dir.path().join("control.sqlite"), false, 30., true).unwrap();
    store(dir.path());
    assert_eq!(
        db.first(
            "SELECT 1 FROM sqlite_master WHERE name='retired_records'",
            &[]
        )
        .unwrap(),
        Some(Value::Integer(1))
    );
    assert_eq!(
        db.first("PRAGMA user_version", &[]).unwrap(),
        Some(storage::VERSION.into())
    );
}

#[test]
fn test_a_deploy_adds_the_indexes_to_a_live_node_from_a_standalone_script() {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    for name in indexes::NAMES {
        s.connect(|db| db.execute(&format!("DROP INDEX {name}"), &[]))
            .unwrap();
    }
    let path = dir.path().join("control.sqlite");
    let writer = Database::open(&path, false, 30., false).unwrap();
    writer.execute("BEGIN IMMEDIATE", &[]).unwrap();
    writer
        .execute("INSERT INTO settings VALUES('live-writer','1')", &[])
        .unwrap();
    let start = Instant::now();
    indexes::prewarm(&path).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    writer.commit().unwrap();
    writer.close().unwrap();
    let child = s
        .locked(|| {
            let mut child = Command::new(env!("CARGO_BIN_EXE_indexes"))
                .arg(dir.path())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            let fds = format!("/proc/{}/fd", child.id());
            let lock = dir.path().join("writer.lock");
            loop {
                let waiting = fs::read_dir(&fds)
                    .unwrap()
                    .flatten()
                    .any(|fd| fs::read_link(fd.path()).ok().as_ref() == Some(&lock));
                assert!(child.try_wait().unwrap().is_none());
                if waiting {
                    break;
                }
                assert!(Instant::now() < until);
                std::thread::yield_now();
            }
            Ok(child)
        })
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert!(std::str::from_utf8(&result.stdout)
        .unwrap()
        .contains("lookup indexes in place"));
    s.connect(|db| {
        assert!(indexes::missing(db)?.is_empty());
        Ok(())
    })
    .unwrap();
    assert_eq!(indexes::build(dir.path()).unwrap(), 0.);
}

#[test]
fn test_database_reopens_current_schema_and_refuses_other_schema_without_conversion() {
    let root = tempfile::tempdir().unwrap();
    let first = store(root.path());
    let proof = doc::loads(r#"{"preserved":true}"#).unwrap();
    first.set("proof", &proof).unwrap();
    assert_eq!(
        store(root.path()).setting("proof", serde_json::Value::Null).unwrap(),
        proof
    );
    first
        .connect(|db| db.execute("PRAGMA user_version=1", &[]))
        .unwrap();
    let error = Store::new(root.path(), "").unwrap_err();
    assert_eq!(error.class, "Runtime");
    assert!(error.to_string().contains("current schema"));
    let db = Database::open(&root.path().join("control.sqlite"), false, 5., true).unwrap();
    assert_eq!(
        db.first("PRAGMA user_version", &[]).unwrap().unwrap(),
        1.into()
    );
    let value = db
        .first("SELECT value FROM settings WHERE key='proof'", &[])
        .unwrap()
        .unwrap();
    assert_eq!(doc::loads(&storage::from_sql(&value).str()).unwrap(), proof);
}

/// The journal row an operation's status change writes, in bytes.
fn status_change_journal(s: &Store, context: &str) -> i64 {
    s.connect(|db| {
        db.execute("DELETE FROM project_changes", &[])?;
        db.execute("DELETE FROM operations", &[])?;
        db.execute("INSERT INTO operations(id,fingerprint,fleet,kind,payload,status,context,created,updated) VALUES('o','x','f','stop','{}','pending',?,0,0)",
                   &[Value::Text(context.into())])?;
        db.execute("UPDATE operations SET status='running',attempts=1,updated=1 WHERE id='o'", &[])?;
        let journaled = db.first("SELECT length(record) FROM project_changes WHERE stream='operations' ORDER BY seq DESC LIMIT 1", &[])?;
        Ok(match journaled { Some(Value::Integer(n)) => n, other => panic!("{other:?}") })
    }).unwrap()
}

#[test]
fn an_operations_status_change_journals_what_changed_and_an_earlier_releases_triggers_are_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    // A large frozen input is journaled when the operation is queued, never again.
    let context = format!("{{\"spec\":\"{}\"}}", "x".repeat(100_000));
    let fresh = status_change_journal(&s, &context);
    assert!(fresh < 300, "a status change journaled {fresh} bytes");
    let record = s.connect(|db| db.first("SELECT record FROM project_changes ORDER BY seq DESC LIMIT 1", &[])).unwrap();
    let record: serde_json::Value = match record { Some(Value::Text(t)) => serde_json::from_str(&t).unwrap(), other => panic!("{other:?}") };
    assert_eq!((&record["id"], &record["status"], &record["attempts"], &record["kind"]), (&"o".into(), &"running".into(), &1.into(), &"stop".into()));

    // A database an earlier release created journals the whole row on every change ...
    s.connect(|db| {
        db.execute("DROP TRIGGER project_operations_update", &[])?;
        db.execute("CREATE TRIGGER project_operations_update AFTER UPDATE ON operations WHEN NEW.fleet IS NOT NULL BEGIN INSERT INTO project_changes(fleet,stream,record) VALUES(NEW.fleet,'operations',json_object('id',NEW.id,'request_key',NEW.request_key,'fingerprint',NEW.fingerprint,'fleet',NEW.fleet,'kind',NEW.kind,'payload',NEW.payload,'status',NEW.status,'attempts',NEW.attempts,'result',NEW.result,'error',NEW.error,'context',NEW.context,'created',NEW.created,'updated',NEW.updated)); END", &[])
    }).unwrap();
    assert!(status_change_journal(&s, &context) > 100_000);
    // ... until this release's node opens it (a process that has not opened it before).
    let opened_elsewhere = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "open_the_store_named_by_the_environment", "--ignored", "--nocapture"])
        .env("STORE_TO_OPEN", dir.path()).status().unwrap();
    assert!(opened_elsewhere.success());
    assert_eq!(status_change_journal(&s, &context), fresh);
    // Opening it again changes nothing.
    let schema = |s: &Store| s.connect(|db| db.rows("SELECT name, sql FROM sqlite_master WHERE type='trigger' ORDER BY name", &[])).unwrap()
        .into_iter().map(|r| format!("{:?}", r.columns)).collect::<Vec<_>>();
    let before = schema(&s);
    assert!(std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "open_the_store_named_by_the_environment", "--ignored"])
        .env("STORE_TO_OPEN", dir.path()).status().unwrap().success());
    assert_eq!(schema(&s), before);
}

/// Open the store at `STORE_TO_OPEN` as a node process does when it starts (run by the test above).
#[test]
#[ignore]
fn open_the_store_named_by_the_environment() {
    if let Some(root) = std::env::var_os("STORE_TO_OPEN") {
        store(Path::new(&root));
    }
}

#[test]
fn a_read_takes_no_write_transaction_and_no_writer_lock_and_a_write_is_one_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let writer_free = || {
        let file = fs::OpenOptions::new().append(true).create(true).open(dir.path().join("writer.lock")).unwrap();
        kernel::fs::flocked(file, libc::LOCK_EX | libc::LOCK_NB).is_ok() // released with an unlock, so no fork keeps it
    };
    s.connect(|db| {
        db.rows("SELECT * FROM fleets", &[])?;
        db.first("SELECT count(*) FROM operations", &[])?;
        assert!(db.connection().is_autocommit(), "a read began a transaction");
        assert!(writer_free(), "a read holds the writer lock");
        Ok(())
    })
    .unwrap();
    // Writes through the bare connection share the body's one transaction.
    s.connect(|db| {
        db.writing()?.execute("INSERT INTO settings VALUES('a','1')", []).unwrap();
        assert!(!db.connection().is_autocommit());
        db.writing()?.execute("INSERT INTO settings VALUES('b','1')", []).unwrap();
        Err::<(), _>(Error::control("fail after both"))
    })
    .unwrap_err();
    assert_eq!(s.setting("a", serde_json::Value::Null).unwrap(), serde_json::Value::Null);
}

/// What a stored setting reads back as, including rows an earlier release wrote: JSON text
/// or bytes are parsed (the column is text and NOT NULL).
#[test]
fn a_setting_reads_back_what_its_row_holds() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    s.connect(|db| {
        for (key, value) in [
            ("text", Value::Text(r#"{"b": 1, "a": [1.5, "x"]}"#.into())),
            ("number_text", Value::Text("5".into())),
            ("float_text", Value::Text("2.50".into())),
            ("blob", Value::Blob(br#"["y", null]"#.to_vec())),
            ("integer", Value::Integer(7)),
            ("real", Value::Real(0.5)),
            ("bad", Value::Text("{".into())),
        ] {
            db.writing()?.execute("INSERT INTO settings VALUES(?,?)", rusqlite::params![key, value]).unwrap();
        }
        Ok(())
    })
    .unwrap();
    let read = |key: &str| s.setting(key, serde_json::json!("default")).map_err(|e| format!("{}: {e}", e.class));
    assert_eq!(read("text").unwrap().to_string(), r#"{"b":1,"a":[1.5,"x"]}"#);
    assert_eq!(read("number_text").unwrap().to_string(), "5");
    assert_eq!(read("float_text").unwrap().to_string(), "2.50");
    assert_eq!(read("blob").unwrap(), serde_json::json!(["y", null]));
    assert_eq!(read("missing").unwrap(), serde_json::json!("default"));
    // The column is text: a number bound to it is stored as its text.
    assert_eq!((read("integer").unwrap(), read("real").unwrap()), (serde_json::json!(7), serde_json::json!(0.5)));
    assert_eq!(read("bad").unwrap_err(), "InvalidValue: EOF while parsing an object at line 1 column 1");
    s.set("written", &serde_json::json!({"z": 1, "a": 2.0})).unwrap();
    let stored = s.connect(|db| db.first("SELECT value FROM settings WHERE key='written'", &[])).unwrap();
    assert_eq!(stored, Some(Value::Text(r#"{"a":2.0,"z":1}"#.into())));
}

/// A JSON value as the column value it binds to.
#[test]
fn a_json_value_binds_as_its_column_value() {
    use serde_json::json;
    let bind = |v: serde_json::Value| storage::sql_value(&v).map_err(|e| format!("{}: {e}", e.class));
    assert_eq!(bind(json!(null)), Ok(Value::Null));
    assert_eq!(bind(json!(true)), Ok(Value::Integer(1)));
    assert_eq!(bind(json!(false)), Ok(Value::Integer(0)));
    assert_eq!(bind(json!(-3)), Ok(Value::Integer(-3)));
    assert_eq!(bind(json!(1.5)), Ok(Value::Real(1.5)));
    assert_eq!(bind(serde_json::from_str("1.0").unwrap()), Ok(Value::Real(1.0)));
    assert_eq!(bind(serde_json::from_str("2e3").unwrap()), Ok(Value::Real(2000.0)));
    assert_eq!(bind(json!("name")), Ok(Value::Text("name".into())));
    assert_eq!(bind(serde_json::from_str("9223372036854775808").unwrap()), Err("Overflow: integer too large to store as an SQLite INTEGER".into()));
    assert_eq!(bind(json!([1])), Err("ProgrammingError: Error binding parameter 1: type 'array' is not supported".into()));
    assert_eq!(bind(json!({})), Err("ProgrammingError: Error binding parameter 1: type 'object' is not supported".into()));
    // A row as a JSON object: the first of two same-named columns.
    let dir = tempfile::tempdir().unwrap();
    let rows = store(dir.path()).rows("SELECT 1 AS a, 'x' AS a, 2.5 AS b, NULL AS c, X'6869' AS d", &[]).unwrap();
    assert_eq!(rows[0].as_dict().to_string(), r#"{"a":1,"b":2.5,"c":null,"d":"hi"}"#);
}

/// A JSON file read with a default: missing, unreadable or not JSON gives the default.
#[test]
fn a_json_file_reads_back_or_gives_its_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let read = || storage::read_json(&path, serde_json::json!({"default": true})).unwrap();
    assert_eq!(read(), serde_json::json!({"default": true}));
    fs::write(&path, "{not json").unwrap();
    assert_eq!(read(), serde_json::json!({"default": true}));
    fs::write(&path, "").unwrap();
    assert_eq!(read(), serde_json::json!({"default": true}));
    fs::write(&path, r#"{"b": 1, "a": 10.0}"#).unwrap();
    assert_eq!(read().to_string(), r#"{"b":1,"a":10.0}"#);
    storage::atomic_json(&path, &serde_json::json!({"z": [1], "a": "x"})).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":\"x\",\"z\":[1]}\n");
}
