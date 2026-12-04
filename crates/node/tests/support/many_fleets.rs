//! A node state holding many stopped, settled fleets, as a real node leaves them.
#![allow(dead_code)]
use driver::doc::Value;
use driver::doc::DocExt as _;
use nodecore::{authority, Result};
use std::path::{Path, PathBuf};

#[path = "../../../nodecore/tests/support/fake_host.rs"]
mod fake_host;

/// The host's clock and gates, and the meter view a stop reads.
struct Host;
impl authority::Host for Host {
    fn time(&self) -> Result<f64> {
        Ok(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64())
    }
    fn request_pause(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    fn meter_view(&self, work: &Path, _: bool) -> Result<Option<authority::UsageView>> {
        Ok(multiplet_meter::execution_meter::Meter::new().view(work, Default::default()).unwrap())
    }
}

/// The execution meter the host keeps: told of each start (ready) and stop.
fn update_meter(work: &Path, spec: Option<&Value>, running: bool, permission: &Value) -> Result<()> {
    let mut fields = serde_json::json!({"running": running, "permission": permission});
    if let Some(spec) = spec {
        fields["spec"] = spec.clone();
    }
    if running {
        fields["ready"] = true.into();
    }
    let update = multiplet_meter::execution_meter::Update::from_json(fields).unwrap();
    multiplet_meter::execution_meter::Meter::new().update(work, update).unwrap();
    Ok(())
}

/// The host: the fake host driver behind the node's host socket.
fn serve(control: PathBuf, socket: PathBuf) {
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let control = control.clone();
            let _ = nodecore::host_socket::serve_connection(client.unwrap(), &control.clone(), |_| unreachable!(), move |request| {
                if request.item("operation")?.str() == "capabilities" {
                    return Ok(fake_host::advertised(&["start", "stop", "reconcile", "recover", "message", "messages", "observe", "cold_stop", "setup_internet", "build", "connection_logging", "network_isolation"]));
                }
                fake_host::call_with(request, &Host, Some(update_meter))
            });
        }
    });
}

pub fn controller(control: &Path) -> controller::Controller<node::env::NodeEnv> {
    node::env::controller(node::env::NodeEnv::open(control).unwrap())
}

pub fn command(control: &Path, action: &str, payload: Value) -> Value {
    controller(control).command(action, Some(&payload), Some("local"))
        .unwrap_or_else(|e| panic!("{action}: {}: {}", e.error.class, e.error))
}

fn phase(control: &Path, name: &str) -> String {
    controller(control).fleet(name).unwrap().phase.as_str().to_owned()
}

fn tick_until(control: &Path, name: &str, want: &str) {
    for _ in 0..20 {
        if phase(control, name) == want {
            return;
        }
        command(control, "tick", Value::dict());
    }
    assert_eq!(phase(control, name), want);
}

pub const TEMPLATE: &str = "sfx0000000";
/// The fleets left running.
pub const LIVE: [&str; 2] = ["live-a", "live-b"];

/// One fleet created, run and stopped through the controller and the simulated host.
pub fn template(dir: &Path) -> PathBuf {
    configure();
    let control = dir.join("control");
    let host = dir.join("host");
    std::fs::create_dir_all(&host).unwrap();
    let platform = dir.join("platform.json");
    std::fs::write(&platform, serde_json::json!({"hostRoot": host, "controlRoot": control, "capacity": {"cpu": 8, "memoryMiB": 16384, "vms": 8}}).to_string()).unwrap();
    let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
    store.set("backend", &serde_json::json!({"kind" : "command", "platform" : platform.as_path()})).unwrap();
    store.set("capacity", &driver::doc::loads(r#"{"cpu": 8, "memoryMiB": 16384, "vms": 8}"#).unwrap()).unwrap();
    serve(control.clone(), host.join("control.sock"));
    command(&control, "hold", serde_json::json!({"enabled" : false}));
    // The template, and beside the stopped ones the few a node runs.
    for (name, lifetime) in [(TEMPLATE, 3600), (LIVE[0], 86400), (LIVE[1], 86400)] {
        let manifest = driver::doc::loads(&format!(r#"{{"apiVersion":"fleet/v1alpha1","kind":"Fleet","metadata":{{"name":"{name}","labels":{{}}}},
            "spec":{{"command":"Report the distribution.","state":"running","lifetime":{{"seconds":{lifetime}}},"priority":0,"images":{{"worker":{{"base":"golden"}}}},"vms":[{{"id":"vm-0","image":"worker","vcpu":1,"memoryMiB":512}}],"agents":[{{"id":"a-0","vm":"vm-0"}}]}}}}"#)).unwrap();
        command(&control, "submit", serde_json::json!({"manifest" : manifest}));
    }
    for name in [TEMPLATE, LIVE[0], LIVE[1]] {
        tick_until(&control, name, "running");
    }
    command(&control, "stop", serde_json::json!({"name" : TEMPLATE, "reason" : "requested"}));
    tick_until(&control, TEMPLATE, "stopped");
    control
}

/// How long ago the fleets stopped: settled, out of every recent-stop window.
pub const AGE_S: f64 = 30.0 * 86400.0;
/// The digits of a copy's index that replace the end of each of the template's ids.
const DIGITS: usize = 7;

/// A node state with `n` stopped, settled fleets.
pub struct Fixture {
    _dir: tempfile::TempDir,
    pub control: PathBuf,
    pub n: usize,
    /// How long building it took.
    pub built_in: std::time::Duration,
}

impl Fixture {
    pub fn name(&self, i: usize) -> String {
        copy_id(TEMPLATE, i)
    }
    pub fn uid(&self, i: usize) -> String {
        let uid: String = self.db().query_row("SELECT uid FROM fleets WHERE name=?", [TEMPLATE], |r| r.get(0)).unwrap();
        copy_id(&uid, i)
    }
    /// The fleet id of copy `i` as the node API writes it (a UUID with dashes).
    pub fn fleet_id(&self, i: usize) -> String {
        dashed(&self.uid(i))
    }
    pub fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.control.join("control.sqlite")).unwrap()
    }
}

fn copy_id(token: &str, i: usize) -> String {
    if i == 0 {
        return token.to_owned();
    }
    format!("{}{:0width$}", &token[..token.len() - DIGITS], i, width = DIGITS)
}

/// The fixtures with `small` and `large` fleets, each built once per process. Tests take
/// their turn: one test measures at a time, since the measurements are of the process.
pub fn fixtures(small: usize, large: usize) -> Turn {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static ALL: OnceLock<Mutex<HashMap<usize, &'static Fixture>>> = OnceLock::new();
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
    configure();
    let mut all = ALL.get_or_init(Default::default).lock().unwrap();
    // Built side by side: most of a build is waiting for the disk.
    let missing: Vec<usize> = [small, large].into_iter().filter(|n| !all.contains_key(n)).collect();
    let built: Vec<(usize, Fixture)> = std::thread::scope(|scope| {
        let builds: Vec<_> = missing.iter().map(|&n| scope.spawn(move || { configure(); (n, build(n)) })).collect();
        builds.into_iter().map(|b| b.join().unwrap()).collect()
    });
    for (n, fixture) in built {
        all.insert(n, Box::leak(Box::new(fixture)));
    }
    Turn { _turn: turn, small: all[&small], large: all[&large] }
}

/// Two fixtures, and the turn of the test using them.
pub struct Turn {
    _turn: std::sync::MutexGuard<'static, ()>,
    pub small: &'static Fixture,
    pub large: &'static Fixture,
}

/// Hermetic: the store lives under the build directory, whose filesystem may be past the
/// admission watermark (starts would wait "for disk space"); the config is per thread.
fn configure() {
    multiplet_config::set_thread(multiplet_config::config_with(serde_json::json!({"storage.admission_watermark_pct": 100.0})));
}

/// Build: one fleet through the controller, aged by `AGE_S`, then `n - 1` copies of its
/// rows (SQL) and files (its workspace, authority, usage log and lock files).
pub fn build(n: usize) -> Fixture {
    let started = std::time::Instant::now();
    // A fixture lives as long as its process (a static is never dropped): the next build
    // removes those of processes that have ended. In memory where there is a memory file
    // system: building one is mostly the controller's synced writes.
    let shm = Path::new("/dev/shm");
    let base = if shm.is_dir() { shm.to_owned() } else {
        std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
    }.join("multiplet-scale-fixtures");
    std::fs::create_dir_all(&base).unwrap();
    for entry in std::fs::read_dir(&base).unwrap().flatten() {
        let pid = entry.file_name().to_string_lossy().split('-').next().and_then(|p| p.parse::<u32>().ok());
        if pid.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let dir = tempfile::Builder::new().prefix(&format!("{}-", std::process::id())).tempdir_in(base).unwrap();
    remove_at_exit(dir.path());
    let t0 = kernel::clock::wall_time();
    let control = template(dir.path());
    let db = rusqlite::Connection::open(control.join("control.sqlite")).unwrap();
    // Bulk copies need no durability: the fixture lives as long as the process.
    db.execute_batch("PRAGMA synchronous=OFF").unwrap();
    let uid: String = db.query_row("SELECT uid FROM fleets WHERE name=?", [TEMPLATE], |r| r.get(0)).unwrap();
    let operations: Vec<String> = db.prepare("SELECT id FROM operations WHERE fleet=?").unwrap()
        .query_map([TEMPLATE], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    let mut tokens = vec![TEMPLATE.to_owned(), uid.clone()];
    tokens.extend(operations);
    let window = (t0 - 60.0, kernel::clock::wall_time() + 60.0);
    let triggers: Vec<String> = db.prepare("SELECT sql FROM sqlite_master WHERE type='trigger'").unwrap()
        .query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    let names: Vec<String> = db.prepare("SELECT name FROM sqlite_master WHERE type='trigger'").unwrap()
        .query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    db.execute_batch("BEGIN").unwrap();
    for name in &names {
        db.execute_batch(&format!("DROP TRIGGER \"{name}\"")).unwrap();
    }
    let tables = owned_tables(&uid);
    for (table, predicate) in &tables {
        age_rows(&db, table, predicate, window);
    }
    // The run storage record a settled stop leaves: saved, verified, released.
    let work = control.join("projects").join(TEMPLATE);
    age_files(&work, window);
    age_files(&authority::home(&work).unwrap(), window);
    let stopped_at = multiplet_meter::authority::read(&work).unwrap().unwrap().stopped_at.unwrap();
    let record = nodecore::run_storage::Record {
        local: nodecore::run_storage::Local::Released { revision: 1 },
        saved: Some(nodecore::run_storage::Saved { revision: 1, archive: 1, verified_remote: true }),
        job: None,
        jobs: 2,
        stopped_at: Some(stopped_at),
        ..Default::default()
    };
    kernel::fs::atomic_json(&work.join("runtime/run-storage.json"), &record).unwrap();
    leftovers(&control, &uid, stopped_at);
    tokens.push(dashed(&uid));
    replicate_rows(&db, &tables, &tokens, n);
    for sql in &triggers {
        db.execute_batch(sql).unwrap();
    }
    db.execute_batch("COMMIT").unwrap();
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    replicate_files(&control, &tokens, n);
    // The copies are made behind the back of this process's usage fold: read the node as a
    // process starting on it does.
    multiplet_meter::execution_meter::clear_cache(&control);
    Fixture { _dir: dir, control, n, built_in: started.elapsed() }
}

/// The dashed form of a fleet uid (the node API's fleet id, and the key of its fetches).
pub fn dashed(u: &str) -> String {
    format!("{}-{}-{}-{}-{}", &u[..8], &u[8..12], &u[12..16], &u[16..20], &u[20..])
}

/// What else a node keeps of a fleet stopped long ago, beside its workspace and usage
/// log, as its writers left it: the host's published quota view
/// (`disk_quota::Quotas::publish`, `<host>/disk-quota/fleets/<uid>.json`) and a
/// finished fetch of its saved run (`coldstore::fetch`, `archive-restores/<id>/1.json`).
fn leftovers(control: &Path, uid: &str, stopped_at: f64) {
    use serde_json::json;
    let write = |path: &Path, value: serde_json::Value| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        kernel::fs::atomic_json(path, &value).unwrap();
    };
    let host = control.parent().unwrap().join("host");
    write(&host.join("disk-quota/fleets").join(format!("{uid}.json")), json!({
        "version": 1, "at": stopped_at, "project": 1001, "state": "released", "accounting": "tenant",
        "limit_mib": 10240, "limit_inodes": 1000000, "used_bytes": 0, "used_inodes": 0, "full": false,
        "overhead": {"project": 1002, "bytes": 65536, "inodes": 40, "allowance_mib": 64, "images_bytes": 0, "growth": null},
        "released_at": stopped_at + 60.0, "final": {"bytes": 1048576, "inodes": 120}}));
    write(&control.join("archive-restores").join(dashed(uid)).join("1.json"), json!({
        "state": "fetched", "bytes": 1048576, "total": 1048576, "seconds": 2.0, "error": null, "gbit_s": 4.2,
        "source": "1", "started_at": stopped_at + 120.0, "finished_at": stopped_at + 122.0, "files": {}}));
}

/// The template's rows, as `nodecore::control_erasure::fleet_rows` names a fleet's rows.
fn owned_tables(uid: &str) -> Vec<(&'static str, String)> {
    let by_fleet = format!("fleet='{TEMPLATE}'");
    vec![
        ("fleets", format!("name='{TEMPLATE}'")),
        ("revisions", by_fleet.clone()),
        ("events", by_fleet.clone()),
        ("operations", by_fleet.clone()),
        ("identities", by_fleet.clone()),
        ("project_changes", by_fleet),
        ("control_outbox", format!("scope='{TEMPLATE}'")),
        ("settings", format!("instr(key,'{TEMPLATE}') OR instr(key,'{uid}')")),
        ("intents", format!("scope='fleet:{uid}'")),
        ("fleet_console_specs", format!("seq=(SELECT seq FROM fleets WHERE name='{TEMPLATE}')")),
    ]
}

fn shift(value: &mut serde_json::Value, window: (f64, f64)) -> bool {
    match value {
        serde_json::Value::Number(n) => match n.as_f64() {
            Some(x) if !n.is_i64() && x > window.0 && x < window.1 => {
                *value = serde_json::json!(x - AGE_S);
                true
            }
            _ => false,
        },
        serde_json::Value::Array(items) => items.iter_mut().fold(false, |any, v| shift(v, window) | any),
        serde_json::Value::Object(map) => map.values_mut().fold(false, |any, v| shift(v, window) | any),
        _ => false,
    }
}

/// Every time of the template's rows moved `AGE_S` into the past.
fn age_rows(db: &rusqlite::Connection, table: &str, predicate: &str, window: (f64, f64)) {
    use rusqlite::types::Value;
    let mut select = db.prepare(&format!("SELECT rowid, * FROM \"{table}\" WHERE {predicate}")).unwrap();
    let columns: Vec<String> = select.column_names().into_iter().map(str::to_owned).collect();
    let rows: Vec<Vec<Value>> = select.query_map([], |r| (0..columns.len()).map(|i| r.get::<_, Value>(i)).collect()).unwrap().map(|r| r.unwrap()).collect();
    for row in rows {
        for (i, value) in row.iter().enumerate().skip(1) {
            let aged = match value {
                Value::Real(x) if *x > window.0 && *x < window.1 => Some(Value::Real(x - AGE_S)),
                Value::Text(text) => serde_json::from_str::<serde_json::Value>(text).ok()
                    .and_then(|mut v| shift(&mut v, window).then(|| Value::Text(v.to_string()))),
                _ => None,
            };
            if let Some(aged) = aged {
                db.execute(&format!("UPDATE \"{table}\" SET \"{}\"=? WHERE rowid=?", columns[i]), rusqlite::params![aged, row[0]]).unwrap();
            }
        }
    }
}

/// Every time in the JSON files under `dir` (and JSON lines) moved `AGE_S` into the past.
fn age_files(dir: &Path, window: (f64, f64)) {
    for path in walk(dir).into_iter().filter(|p| p.is_file()) {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) {
            if shift(&mut v, window) {
                std::fs::write(&path, v.to_string()).unwrap();
            }
        }
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out
}

/// The SQL text of `column` with every token's end replaced by copy `n.i`'s digits.
fn renamed(column: &str, tokens: &[String]) -> String {
    tokens.iter().fold(format!("\"{column}\""), |sql, token| {
        format!("replace({sql},'{token}','{}'||printf('%0{DIGITS}d',n.i))", &token[..token.len() - DIGITS])
    })
}

/// `n - 1` copies of the template's rows: ids renamed, sequences moved past the template's.
fn replicate_rows(db: &rusqlite::Connection, tables: &[(&str, String)], tokens: &[String], n: usize) {
    if n < 2 {
        return;
    }
    for (table, predicate) in tables {
        // A stopped fleet whose run left the node has its journal retired (below).
        if *table == "project_changes" {
            continue;
        }
        let info: Vec<(String, String, i64)> = db.prepare(&format!("PRAGMA table_info(\"{table}\")")).unwrap()
            .query_map([], |r| Ok((r.get(1)?, r.get(2)?, r.get(5)?))).unwrap().map(|r| r.unwrap()).collect();
        // A sequence (an INTEGER PRIMARY KEY, or the head's position in the intents) moves
        // by the template's highest, so copy i's rows follow the template's in order.
        let step = |of: &str| -> i64 { db.query_row(&format!("SELECT coalesce(max(seq),0) FROM \"{of}\""), [], |r| r.get(0)).unwrap() };
        let mut columns = vec![];
        let mut values = vec![];
        for (name, kind, pk) in &info {
            columns.push(format!("\"{name}\""));
            values.push(match (*table, name.as_str(), kind.as_str(), pk) {
                (_, "seq", "INTEGER", 1) => format!("seq+{}*n.i", step(if *table == "fleet_console_specs" { "fleets" } else { table })),
                ("fleets", "intent", _, _) => {
                    let k = step("intents");
                    format!("json_set({}, '$.seq', json_extract(intent,'$.seq')+{k}*n.i, '$.epoch_seq', json_extract(intent,'$.epoch_seq')+{k}*n.i)", renamed("intent", tokens))
                }
                (_, _, "TEXT", _) => renamed(name, tokens),
                _ => format!("\"{name}\""),
            });
        }
        db.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{last}) \
             INSERT INTO \"{table}\"({columns}) SELECT {values} FROM \"{table}\", n WHERE {predicate} ORDER BY n.i",
            last = n - 1, columns = columns.join(","), values = values.join(","))).unwrap();
    }
    db.execute_batch("UPDATE sqlite_sequence SET seq=(SELECT max(seq) FROM fleets) WHERE name='fleets';
        UPDATE sqlite_sequence SET seq=(SELECT max(seq) FROM events) WHERE name='events';
        UPDATE sqlite_sequence SET seq=(SELECT max(seq) FROM intents) WHERE name='intents';").unwrap();
    // Retention's end state for a released run: the journal rows went, the history files
    // (copied with the workspace, checkpoint included) are the record. Odd copies are
    // never retired: retention examines them whenever its window passes them.
    db.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{last}) \
         INSERT INTO retired_records(fleet,through,source,at,done,changes,bytes) \
         SELECT '{prefix}'||printf('%0{DIGITS}d',n.i),t.through,'1',t.at,t.at,t.changes,t.bytes FROM n, \
         (SELECT max(seq) AS through,count(*) AS changes,sum(length(record)) AS bytes, \
          (SELECT json_extract(intent,'$.stopped_at') FROM fleets WHERE name='{TEMPLATE}') AS at \
          FROM project_changes WHERE fleet='{TEMPLATE}') t WHERE n.i % 2 = 0",
        last = n - 1, prefix = &TEMPLATE[..TEMPLATE.len() - DIGITS])).unwrap();
}

/// One of the template's files: where, its bytes, and where its tokens are.
struct File {
    path: String,
    bytes: Vec<u8>,
    at: Vec<usize>,
    log: bool,
}

fn token_ends(bytes: &[u8], tokens: &[String]) -> Vec<usize> {
    let mut at = vec![];
    for token in tokens {
        let t = token.as_bytes();
        let mut i = 0;
        while i + t.len() <= bytes.len() {
            if &bytes[i..i + t.len()] == t {
                at.push(i + t.len() - DIGITS);
                i += t.len();
            } else {
                i += 1;
            }
        }
    }
    at
}

/// `n - 1` copies of the template's files: its workspace, its authority home, its usage
/// log (each frame's checksum recomputed), its fetch record, its quota view and its lock
/// files. Paths are relative to the node's directory (`control` and `host` beside it).
fn replicate_files(control: &Path, tokens: &[String], n: usize) {
    use sha2::Digest as _;
    let base = control.parent().unwrap();
    let uid = &tokens[1];
    let id = tokens.last().unwrap();
    let roots = [control.join("projects").join(TEMPLATE), control.join("fleet-control").join(TEMPLATE), control.join("effects/fleets").join(TEMPLATE),
        control.join("archive-restores").join(id)];
    let mut dirs = vec![];
    let mut files = vec![];
    let mut add = |path: &Path| {
        let relative = path.strip_prefix(base).unwrap().to_str().unwrap().to_owned();
        let bytes = std::fs::read(path).unwrap();
        let at = token_ends(&bytes, tokens);
        files.push(File { log: relative.ends_with("effects.log"), path: relative, bytes, at });
    };
    add(&base.join("host/disk-quota/fleets").join(format!("{uid}.json")));
    for root in &roots {
        dirs.push(root.strip_prefix(base).unwrap().to_str().unwrap().to_owned());
        for path in walk(root) {
            if path.is_dir() {
                dirs.push(path.strip_prefix(base).unwrap().to_str().unwrap().to_owned());
            } else {
                add(&path);
            }
        }
    }
    dirs.sort_by_key(|d| d.len());
    let threads = 32.min(n.max(1));
    std::thread::scope(|scope| {
        for t in 0..threads {
            let (dirs, files) = (&dirs, &files);
            scope.spawn(move || {
                for i in (1..n).filter(|i| i % threads == t) {
                    let digits = format!("{i:0DIGITS$}");
                    let rename = |path: &str| [TEMPLATE, uid, id].iter().fold(path.to_owned(), |p, token| p.replace(token, &copy_id(token, i)));
                    for dir in dirs {
                        std::fs::create_dir(base.join(rename(dir))).unwrap();
                    }
                    for file in files {
                        let mut bytes = file.bytes.clone();
                        for &at in &file.at {
                            bytes[at..at + DIGITS].copy_from_slice(digits.as_bytes());
                        }
                        if file.log {
                            bytes = recrc(&bytes);
                        }
                        std::fs::write(base.join(rename(&file.path)), bytes).unwrap();
                    }
                    let lock = hex(&sha2::Sha256::digest(copy_id(TEMPLATE, i).as_bytes()));
                    std::fs::write(control.join("project-locks").join(&lock), b"").unwrap();
                    std::fs::write(control.join("project-locks").join(format!("{lock}.writers")), b"").unwrap();
                }
            });
        }
    });
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// An effects log with each frame's checksum computed again.
fn recrc(log: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(log.len());
    for line in log.split_inclusive(|&b| b == b'\n') {
        let payload = &line[9..line.len() - 1];
        out.extend_from_slice(format!("{:08x} ", multiplet_meter::effects::log::crc32(payload)).as_bytes());
        out.extend_from_slice(payload);
        out.push(b'\n');
    }
    out
}

/// The process's CPU time (user and system), in seconds.
pub fn cpu_s() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    s(usage.ru_utime) + s(usage.ru_stime)
}

/// The least CPU time of `runs` calls of `f`, after one call to warm it.
pub fn cost(runs: usize, mut f: impl FnMut()) -> f64 {
    f();
    (0..runs).map(|_| {
        let at = cpu_s();
        f();
        cpu_s() - at
    }).fold(f64::INFINITY, f64::min)
}

/// Remove `dir` when the process exits (a fixture is a static, never dropped).
fn remove_at_exit(dir: &Path) {
    static DIRS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    extern "C" fn remove() {
        for dir in DIRS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    let mut dirs = DIRS.lock().unwrap_or_else(|p| p.into_inner());
    if dirs.is_empty() {
        unsafe { libc::atexit(remove) };
    }
    dirs.push(dir.to_owned());
}

/// What this process opened and read: files opened (`open`, `open64`, `openat`,
/// `openat64`, counted here: this test binary defines them in front of the C library's),
/// read calls and bytes read (`/proc/self/io` `syscr` and `rchar`, every read the kernel
/// served, SQLite's page reads included). Directory listings (`opendir`) are not opens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Io {
    pub opens: u64,
    pub reads: u64,
    pub bytes: u64,
}

impl std::ops::Sub for Io {
    type Output = Io;
    fn sub(self, o: Io) -> Io {
        Io { opens: self.opens - o.opens, reads: self.reads - o.reads, bytes: self.bytes - o.bytes }
    }
}

pub fn io() -> Io {
    let text = std::fs::read_to_string("/proc/self/io").unwrap();
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)?.trim().parse::<u64>().ok()).unwrap();
    Io { opens: opens::count(), reads: field("syscr:"), bytes: field("rchar:") }
}

/// What `f` opened and read (the process's, so one test measures at a time: `fixtures`),
/// less what reading the counters costs.
pub fn measure(f: impl FnOnce()) -> Io {
    let empty = { let before = io(); io() - before };
    let before = io();
    f();
    let all = io() - before;
    Io { opens: all.opens.saturating_sub(empty.opens), reads: all.reads.saturating_sub(empty.reads), bytes: all.bytes.saturating_sub(empty.bytes) }
}

/// The opens counter: each open entry point counts, then calls the C library's.
pub mod opens {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
    static OPENS: AtomicU64 = AtomicU64::new(0);

    pub fn count() -> u64 {
        OPENS.load(Relaxed)
    }

    /// The C library's `name` (NUL-terminated), looked up once into `slot`.
    unsafe fn next(slot: &AtomicUsize, name: &[u8]) -> usize {
        let mut f = slot.load(Relaxed);
        if f == 0 {
            f = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr().cast()) } as usize;
            assert_ne!(f, 0);
            slot.store(f, Relaxed);
        }
        f
    }

    type Open = unsafe extern "C" fn(*const libc::c_char, libc::c_int, libc::c_uint) -> libc::c_int;
    type OpenAt = unsafe extern "C" fn(libc::c_int, *const libc::c_char, libc::c_int, libc::c_uint) -> libc::c_int;

    macro_rules! open {
        ($name:ident) => {
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(path: *const libc::c_char, flags: libc::c_int, mut args: ...) -> libc::c_int {
                static REAL: AtomicUsize = AtomicUsize::new(0);
                OPENS.fetch_add(1, Relaxed);
                let mode: libc::c_uint = if flags & libc::O_CREAT != 0 || flags & libc::O_TMPFILE == libc::O_TMPFILE { unsafe { args.next_arg() } } else { 0 };
                unsafe { std::mem::transmute::<usize, Open>(next(&REAL, concat!(stringify!($name), "\0").as_bytes()))(path, flags, mode) }
            }
        };
    }
    macro_rules! openat {
        ($name:ident) => {
            #[unsafe(no_mangle)]
            pub unsafe extern "C" fn $name(dir: libc::c_int, path: *const libc::c_char, flags: libc::c_int, mut args: ...) -> libc::c_int {
                static REAL: AtomicUsize = AtomicUsize::new(0);
                OPENS.fetch_add(1, Relaxed);
                let mode: libc::c_uint = if flags & libc::O_CREAT != 0 || flags & libc::O_TMPFILE == libc::O_TMPFILE { unsafe { args.next_arg() } } else { 0 };
                unsafe { std::mem::transmute::<usize, OpenAt>(next(&REAL, concat!(stringify!($name), "\0").as_bytes()))(dir, path, flags, mode) }
            }
        };
    }
    open!(open);
    open!(open64);
    openat!(openat);
    openat!(openat64);
}
