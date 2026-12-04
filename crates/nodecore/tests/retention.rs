use hostbase::doc::{DocMapExt as _, DocExt as _};
use nodecore::{
    authority::GateGuard,
    doc,
    retention::{self, Controller},
    storage::{self, sql_value, Store},
    JsonMap, Value, Result,
};
use std::{fs, io::Write, path::PathBuf};

const FLEET_ID: &str = "01900000-0000-7000-8000-00000000d0e5";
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

fn json(s: &str) -> Value {
    doc::loads(s).unwrap()
}

fn default_fleet() -> Value {
    json(&format!(
        r#"{{"name":"{FLEET_ID}","uid":"u","phase":"stopped","workspace":"projects/done","seq":1}}"#
    ))
}

fn default_config() -> Value {
    json(r#"{"storage":{"database":{"afterHours":0,"checkSeconds":0,"batchRows":7,"budgetSeconds":30}}}"#)
}

/// The fixture's storage.database knobs are config store keys: this thread reads them.
fn store_knobs(config: &Value) {
    let platform = serde_json::from_value(config.clone()).unwrap();
    multiplet_config::set_thread(multiplet_config::from_platform(&platform).0);
}

struct Node {
    _dir: Option<tempfile::TempDir>,
    batch_writes: std::cell::RefCell<Vec<retention::BatchWrite>>,
    after_write: Box<dyn Fn(usize, retention::BatchWrite) -> Result<()>>,
    store: Store,
    events_jsonl: String,
    requests_jsonl: String,
    fleet: Value,
}

impl Controller for Node {
    fn store(&self) -> &Store {
        &self.store
    }
    fn batch_written(&self, write: retention::BatchWrite) -> kernel::Result<()> {
        let mut seq = self.batch_writes.borrow_mut();
        seq.push(write);
        Ok((self.after_write)(seq.len(), write)?)
    }
    fn fleet_lock(&self, _: &str) -> kernel::Result<Box<dyn GateGuard + '_>> {
        Ok(Box::new(()))
    }
    fn window(&self, after: i64, _: usize) -> kernel::Result<Vec<(i64, retention::Fleet)>> {
        Ok(if after < 1 { vec![(1, serde_json::from_value(self.fleet.clone()).map_err(kernel::Error::from)?)] } else { vec![] })
    }
    fn workspace(&self, fleet: &retention::Fleet) -> kernel::Result<PathBuf> {
        Ok(self.store.root.join(&fleet.workspace))
    }
    fn event(&self, name: &str, kind: &str, body: &retention::Completion) -> kernel::Result<()> {
        Ok(self.append_event(&name.into(), kind, &serde_json::to_value(body).map_err(kernel::Error::from)?)?)
    }
    fn log(&self, _: &str) -> kernel::Result<()> {
        Ok(())
    }
}

impl Node {
    fn new() -> Self {
        store_knobs(&default_config());
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path(), INTENTS_SCHEMA).unwrap();
        let mut events_jsonl = String::new();
        let mut requests_jsonl = String::new();
        s.connect(|db| {
            for i in 0..50_i64 {
                let req_id = format!("r{i:03}");
                let payload = format!(r#"{{"i": {i}}}"#);
                let at = i as f64;
                db.execute(
                    // A second journaled stream beside the events: a revision for each.
                    "INSERT INTO revisions(fleet,generation,spec,at) VALUES(?,?,?,?)",
                    &[FLEET_ID.to_owned().into(), (i + 1).into(), payload.clone().into(), at.into()],
                )?;
                db.execute(
                    "INSERT INTO events VALUES(?,?,?,?,?)",
                    &[
                        (i + 1).into(),
                        FLEET_ID.to_owned().into(),
                        "e".to_owned().into(),
                        payload.clone().into(),
                        at.into(),
                    ],
                )?;
                let req_line = JsonMap::from_pairs(vec![
                    ("sequence", serde_json::json!(2 * i + 1)),
                    ("fleet", FLEET_ID.into()),
                    ("request_id", req_id.into()),
                    ("agent", "a".into()),
                    ("data", payload.clone().into()),
                    ("at", at.into()),
                ]);
                let ev_line = JsonMap::from_pairs(vec![
                    ("sequence", serde_json::json!(2 * i + 2)),
                    ("seq", (i + 1).into()),
                    ("fleet", FLEET_ID.into()),
                    ("kind", "e".into()),
                    ("body", payload.into()),
                    ("at", at.into()),
                ]);
                requests_jsonl.push_str(&doc::dumps(&req_line.into()));
                requests_jsonl.push('\n');
                events_jsonl.push_str(&doc::dumps(&ev_line.into()));
                events_jsonl.push('\n');
            }
            db.execute(
                "INSERT INTO revisions(fleet,generation,spec,at) VALUES(?,?,?,?)",
                &["other".to_owned().into(), 1_i64.into(), "{}".to_owned().into(), 0.0_f64.into()],
            )?;
            Ok(())
        })
        .unwrap();

        let write_rel = |rel: &str, content: &str| {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        };
        write_rel("projects/done/history/events.jsonl", &events_jsonl);
        write_rel("projects/done/history/revisions.jsonl", &requests_jsonl);
        write_rel(
            "projects/done/history/projection.json",
            &format!(
                "{{\"cursor\":100,\"lengths\":{{\"events.jsonl\":{},\"revisions.jsonl\":{}}}}}\n",
                events_jsonl.len(),
                requests_jsonl.len()
            ),
        );
        write_rel(
            "projects/done/runtime/run-storage.json",
            r#"{"local":{"state":"released","revision":1},"saved":{"revision":1,"archive":1,"verified_remote":true}}"#,
        );

        Self {
            _dir: Some(dir),
            batch_writes: Default::default(),
            after_write: Box::new(|_, _| Ok(())),
            store: s,
            events_jsonl,
            requests_jsonl,
            fleet: default_fleet(),
        }
    }
    fn step(&self) -> retention::Report {
        retention::step(self, 900.0, || Ok(1.0)).unwrap().unwrap()
    }
    fn retired(&self) -> Option<retention::Retired> {
        retention::retired(&self.store, self.name().as_str().unwrap()).unwrap()
    }
    fn append_event(&self, name: &Value, kind: &str, body: &Value) -> Result<()> {
        self.store.event(sql_value(name)?, kind.to_owned().into(), body, 900.0.into())
    }
    fn name(&self) -> &Value {
        self.fleet.item("name").unwrap()
    }
    fn work(&self) -> PathBuf {
        self.workspace(&serde_json::from_value(self.fleet.clone()).unwrap()).unwrap()
    }
    fn plan(&self, fleet: &Value, cfg: &multiplet_config::Database) -> (Option<retention::Plan>, String) {
        let fleet = serde_json::from_value(fleet.clone()).unwrap();
        match retention::plan(&self.store, &fleet, &self.work(), 900.0, cfg).unwrap() {
            retention::Eligibility::Ready(plan) => (Some(plan), String::new()),
            retention::Eligibility::Waiting(reason) => (None, reason),
        }
    }
    fn exec(&self, sql: &str, v: Vec<Value>) {
        self.store
            .connect(|db| db.execute(sql, &v.iter().map(sql_value).collect::<Result<Vec<_>>>()?))
            .unwrap();
    }
}

#[test]
fn test_settings_follow_the_platform_and_are_bounded() {
    // The store owns storage.database: a platform's values are imported once, and one out
    // of its key's range (or unknown) is refused at import, the default staying.
    let defaults = multiplet_config::with(multiplet_config::config_with(serde_json::json!({})), || retention::settings());
    let (config, refused) = multiplet_config::from_platform(&serde_json::json!(
        {"storage":{"database":{"enabled":false,"batchRows":1000000000,"unknown":1}}}));
    assert_eq!(refused.len(), 2, "{refused:?}");
    let cfg = multiplet_config::with(config, || retention::settings());
    assert!(!cfg.retention_enabled);
    assert_eq!(cfg.batch_rows, defaults.batch_rows);
    for bad in [serde_json::json!(0), serde_json::json!("many")] {
        let platform = serde_json::json!({"storage":{"database":{"batchRows": bad}}});
        assert!(!multiplet_config::from_platform(&platform).1.is_empty(), "{platform}");
    }
}

#[test]
fn test_the_predicate_names_why_a_fleet_waits() {
    let n = Node::new();
    let mut cfg = retention::settings();
    let why = || n.plan(&n.fleet, &retention::settings());
    let (found, _) = why();
    let found = found.unwrap();
    assert_eq!(found.source, "1");
    assert!(found.through > 0);

    let mut f = n.fleet.clone();
    *f.item_mut("phase").unwrap() = "running".into();
    assert_eq!(n.plan(&f, &cfg).1, "not stopped");

    n.exec(
        "INSERT INTO operations(id,fleet,kind,payload,status,fingerprint,created,updated) VALUES('op',?,'message','{}','running','f',0,0)",
        vec![n.name().clone()],
    );
    assert_eq!(why().1, "an operation is in flight");
    n.exec("UPDATE operations SET status='done'", vec![]);

    cfg.retention_after_s = 3600;
    assert_eq!(
        n.plan(&n.fleet, &cfg).1,
        "released less than afterHours ago"
    );

    n.append_event(n.name(), "late", &Value::dict()).unwrap();
    assert!(why().1.contains("history not projected"));

    fs::write(
        n.work().join("runtime/run-storage.json"),
        r#"{"local":{"state":"released","revision":1},"saved":{"revision":1,"archive":1,"verified_remote":false}}"#,
    )
    .unwrap();
    assert_eq!(
        why().1,
        "archive not verified in object storage (archive 1)"
    );

    fs::write(n.work().join("runtime/run-storage.json"), r#"{"local":{"state":"present","revision":1}}"#).unwrap();
    assert_eq!(why().1, "run data not released (tier hot)");
}

#[test]
fn test_a_history_file_that_is_not_its_recorded_length_holds_retirement() {
    let n = Node::new();
    let w = n.work();
    fs::OpenOptions::new()
        .append(true)
        .open(w.join("history/events.jsonl"))
        .unwrap()
        .write_all(b"{")
        .unwrap();
    assert!(retention::checkpoint(&w).unwrap().is_none());
    assert_eq!(
        n.plan(&n.fleet, &retention::settings()).1,
        "history projection missing or not intact"
    );
}

#[test]
fn test_full_retirement_purges_verified_fleet_and_preserves_others() {
    let n = Node::new();
    let report = n.step();
    assert_eq!(report.fleets_done, 1);
    assert_eq!(report.rows, 100);
    assert_eq!(counts(&n), (1, 0));

    let record = n.retired().unwrap();
    assert_eq!(record.work.changes, 100);
    assert_eq!(record.work.requests, 0);
    assert!(!record.done.is_none());

    let other_requests = n
        .store
        .rows("SELECT count(*) AS n FROM revisions WHERE fleet='other'", &[])
        .unwrap()[0]
        .as_dict()
        .item("n")
        .unwrap()
        .as_i64()
        .unwrap();
    assert_eq!(other_requests, 1);

    let totals = n.store.setting(retention::REPORT, Value::Null).unwrap();
    assert_eq!(totals.item("fleets").unwrap(), &serde_json::Value::from(1));
    assert_eq!(totals.item("rows").unwrap(), &serde_json::Value::from(100));
    assert_eq!(totals.item("pending").unwrap(), &serde_json::Value::from(0));
}

#[test]
fn test_a_retired_fleets_history_is_kept_when_its_checkpoint_is_lost() {
    let n = Node::new();
    n.step();
    let dir = n.work().join("history");
    n.append_event(n.name(), "later", &json(r#"{"n":2}"#)).unwrap();
    fs::remove_file(dir.join("projection.json")).unwrap();
    assert!(n.retired().is_some());
    let logs: std::collections::BTreeMap<_, _> = retention::complete_logs(&dir).unwrap().into_iter().collect();
    assert_eq!(logs.len(), 2);
    assert_eq!(logs["events.jsonl"].0, n.events_jsonl.len() as u64);
    assert_eq!(logs["revisions.jsonl"], (n.requests_jsonl.len() as u64, 99));

    let events = dir.join("events.jsonl");
    let len = events.metadata().unwrap().len();
    assert_eq!(retention::last_complete(&events).unwrap().0, len);
    fs::OpenOptions::new()
        .append(true)
        .open(&events)
        .unwrap()
        .write_all(br#"{"sequence": 7"#)
        .unwrap();
    assert_eq!(retention::last_complete(&events).unwrap().0, len);
}


fn counts(n: &Node) -> (i64, i64) {
    let count = |table| {
        n.store
            .rows(
                &format!("SELECT count(*) AS n FROM {table} WHERE fleet=?"),
                &[sql_value(n.name()).unwrap()],
            )
            .unwrap()[0]
            .as_dict()
            .item("n")
            .unwrap()
            .as_i64()
            .unwrap()
    };
    (count("project_changes"), 0)
}

#[test]
fn test_an_error_in_the_middle_of_a_batch_loses_nothing() {
    let mut n = Node::new();
    n.after_write = Box::new(|i, write| {
        if write == retention::BatchWrite::Removed && i == 3 {
            return Err(nodecore::Error::new(
                "Runtime",
                "the node stopped in the middle of a batch",
            ));
        }
        Ok(())
    });
    assert!(retention::step(&n, 900.0, || Ok(1.)).is_err());
    let calls = n
        .batch_writes
        .borrow()
        .iter()
        .filter(|write| **write == retention::BatchWrite::Removed)
        .count() as i64;
    assert_eq!(calls, 2);
    let record = n.retired().unwrap();
    assert_eq!(
        record.work.changes
            + record.work.requests,
        7 * (calls - 1)
    );
    let (c, r) = counts(&n);
    assert_eq!(c + r, 100 - 7 * (calls - 1));
    n.after_write = Box::new(|_, _| Ok(()));
    n.step();
    let r = n.retired().unwrap();
    assert_eq!(
        (
            r.work.changes,
            r.work.requests,
            r.done.is_some()
        ),
        (100, 0, true)
    );
}

#[test]
fn test_a_process_killed_holding_a_batch_resumes_where_it_stopped() {
    use std::{os::unix::net::UnixDatagram, process::Command, time::Duration};
    let env = "NODECORE_RETIREMENT_TEST_ROOT";
    if let Some(root) = std::env::var_os(env) {
        let root = PathBuf::from(root);
        store_knobs(&default_config());
        let n = Node {
            _dir: None,
            store: Store::new(&root, "").unwrap(),
            fleet: default_fleet(),
            events_jsonl: String::new(),
            requests_jsonl: String::new(),
            batch_writes: Default::default(),
            after_write: Box::new(move |i, write| {
                if i == 6 {
                    assert_eq!(write, retention::BatchWrite::Counted);
                    let peer = UnixDatagram::unbound().unwrap();
                    peer.send_to(b"14", root.join("ready")).unwrap();
                    let mut buf = [0];
                    peer.recv(&mut buf).unwrap();
                }
                Ok(())
            }),
        };
        n.step();
        panic!("child unexpectedly committed the held batch")
    }
    let mut n = Node::new();
    let socket = UnixDatagram::bind(n.store.root.join("ready")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("test_a_process_killed_holding_a_batch_resumes_where_it_stopped")
        .env(env, &n.store.root)
        .spawn()
        .unwrap();
    let mut buf = [0u8; 16];
    let signalled = socket.recv(&mut buf);
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success());
    let before = std::str::from_utf8(&buf[..signalled.unwrap()])
        .unwrap()
        .parse::<i64>()
        .unwrap();
    n.store = Store::new(&n.store.root, "").unwrap();
    let r = n.retired().unwrap();
    assert_eq!(
        r.work.changes
            + r.work.requests,
        before
    );
    let (c, requests) = counts(&n);
    assert_eq!(c + requests, 100 - before);
    assert!(r.done.is_none());
    n.step();
    let r = n.retired().unwrap();
    assert_eq!(
        (
            r.work.changes,
            r.work.requests,
            r.done.is_some()
        ),
        (100, 0, true)
    );
    let (c, requests) = counts(&n);
    assert_eq!(c + requests, 1);
}

#[test]
fn test_retirement_deletes_only_up_to_the_cursor_and_records_it() {
    let n = Node::new();
    let through = n
        .store
        .rows("SELECT max(seq) AS m FROM project_changes", &[])
        .unwrap()[0]
        .as_dict()
        .item("m")
        .unwrap()
        .as_i64()
        .unwrap();
    n.append_event(n.name(), "after", &Value::dict()).unwrap();
    n.step();
    assert!(n.retired().is_none());

    let rows = n
        .store
        .rows(
            "SELECT * FROM project_changes WHERE fleet=? ORDER BY seq",
            &[sql_value(n.name()).unwrap()],
        )
        .unwrap();
    let history = n.work().join("history");
    let mut cursor = Value::Null;
    for r in rows {
        let r = r.as_dict();
        cursor = r.item("seq").unwrap().clone();
        let mut line = JsonMap::from_pairs(vec![("sequence", cursor.clone())]);
        line.update(
            json(r.item("record").unwrap().as_str().unwrap())
                .mapping()
                .unwrap(),
        );
        let stream = r.item("stream").unwrap().str();
        let mut out = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(history.join(format!("{stream}.jsonl")))
            .unwrap();
        writeln!(out, "{}", doc::dumps(&line.into())).unwrap();
    }
    let mut sizes = JsonMap::new();
    for entry in fs::read_dir(&history).unwrap() {
        let entry = entry.unwrap();
        let key = entry.file_name();
        if key.to_str().unwrap().ends_with(".jsonl") {
            sizes.set(
                key.to_str().unwrap(),
                Value::int(entry.metadata().unwrap().len().into()),
            );
        }
    }
    storage::atomic_json(
        &history.join("projection.json"),
        &JsonMap::from_pairs(vec![("cursor", cursor), ("lengths", sizes.into())]).into(),
    )
    .unwrap();
    n.step();
    let record = n.retired().unwrap();
    assert_eq!(record.work.changes, 101);
    assert_eq!(record.work.requests, 0);
    assert!(!record.done.is_none());
    for row in n
        .store
        .rows(
            "SELECT seq FROM project_changes WHERE fleet=? ORDER BY seq",
            &[sql_value(n.name()).unwrap()],
        )
        .unwrap()
    {
        assert!(row.as_dict().item("seq").unwrap().as_i64().unwrap() > through);
    }
    assert_eq!(
        n.store
            .rows("SELECT count(*) AS n FROM revisions WHERE fleet='other'", &[])
            .unwrap()[0]
            .as_dict()
            .item("n")
            .unwrap(),
        &serde_json::Value::from(1)
    );
    let totals = n.store.setting(retention::REPORT, Value::Null).unwrap();
    for (k, v) in [("rows", 101), ("fleets", 1), ("pending", 0)] {
        assert_eq!(totals.item(k).unwrap(), &serde_json::Value::from(v));
    }
}
