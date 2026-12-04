//! Durable host resource authority.
use multiplet_kernel::{fs as kfs, clock::wall_time};
use std::io::Write as _;
use multiplet_meter::effects::schema::Reserved;
use crate::edge; use crate::error::{Error, Result}; use rusqlite::{params, Connection}; use serde_json::{json, Map, Value}; use std::path::{Path, PathBuf};
/// Demands keyed with this prefix ask for RAM grants back (a shortfall of the workload pool); any other key asks for host headroom (a reclaimer floor).
pub const GRANT_DEMAND: &str = "grants:";
/// Every transaction here is a few rows, but VM lifecycle jobs, the reclaimer and the host service all write this file from separate processes. Under memory pressure a commit's fsync can take seconds, so waiting is bounded by `resources.ledger_busy_timeout_s`; anything over `TRANSACTION_BUDGET` (seconds) is logged with its caller.
pub const TRANSACTION_BUDGET: f64 = 1.0;
/// Reservation fields, read from the ledger's rows by SQLite (no JSON decode of every allocation on each replacement).
pub const LEDGER_SUMMARY: &str = "SELECT uid, json_extract(data,'$.resourceGeneration'), json_extract(data,'$.slot'), \
json_extract(data,'$.resources.cpu'), json_extract(data,'$.resources.memoryMiB'), \
json_array_length(data,'$.vms'), json_extract(data,'$.work') FROM allocations";
pub const SCHEMA: &str = "
                CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS allocations(uid TEXT PRIMARY KEY,data TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS transitions(
                  id TEXT PRIMARY KEY,uid TEXT NOT NULL,phase TEXT NOT NULL,
                  data TEXT NOT NULL,at REAL NOT NULL);
                CREATE TABLE IF NOT EXISTS grants(
                  uid TEXT NOT NULL,vm TEXT NOT NULL,amount INTEGER NOT NULL,
                  state TEXT NOT NULL,generation INTEGER NOT NULL,data TEXT NOT NULL,
                  PRIMARY KEY(uid,vm));
                CREATE TABLE IF NOT EXISTS demands(
                  uid TEXT PRIMARY KEY,amount INTEGER NOT NULL,expires REAL NOT NULL);
                -- A fleet waiting for RAM grants to come back (Manager.compile): the
                -- pool MiB its allocation needs backed. The reclaimer computes the
                -- shortfall of every waiting fleet together from the live ledger
                -- (Manager.pool); demands.amount is that shortfall as
                -- it was when the fleet asked. Separate table: a release without it
                -- ignores it.
                CREATE TABLE IF NOT EXISTS waiters(
                  uid TEXT PRIMARY KEY,backing INTEGER NOT NULL,expires REAL NOT NULL);
                -- Transitions are never pruned; open ones are few. pending() and
                -- complete() use exactly this WHERE term, so they seek this index
                -- instead of scanning every applied transition.
                CREATE INDEX IF NOT EXISTS transitions_open ON transitions(uid)
                  WHERE phase NOT IN ('applied','superseded');
                CREATE INDEX IF NOT EXISTS transitions_by_uid ON transitions(uid);
            ";
/// Clocks and the shadow a caller replaces.
#[derive(Clone)]
pub struct Ledger { pub root: PathBuf, pub path: PathBuf, }
fn decode_text<'a>(row: &rusqlite::Row, index: usize, bytes: &'a [u8]) -> Result<&'a str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(_) => { let name = row.as_ref().column_name(index).unwrap_or(""); let shown = bytes.split(|byte| *byte == 0).next().unwrap_or_default(); Err(Error::invalid(format!("Could not decode to UTF-8 column '{name}' with text '{}'", String::from_utf8_lossy(shown)))) }
    }
}
fn column(row: &rusqlite::Row, index: usize) -> Result<Value> {
    use rusqlite::types::ValueRef; Ok(match row.get_ref(index)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(number) => json!(number),
        ValueRef::Text(bytes) => decode_text(row, index, bytes)?.into(),
        ValueRef::Blob(_) => return Err(Error::invalid("Unexpected SQLite BLOB")),
    })
}
fn json_column(row: &rusqlite::Row, index: usize) -> Result<Value> {
    use rusqlite::types::ValueRef::*; match row.get_ref(index)? {
        Text(raw) => Ok(serde_json::from_str(decode_text(row, index, raw)?)?),
        Blob(raw) => serde_json::from_slice(raw).map_err(Error::from),
        other => {
            let ty = match other {
                Integer(_) => "int",
                Real(_) => "float",
                _ => "null",
            }; Err(Error::invalid(format!("ledger JSON column is {ty}, expected text")))
        }
    }
}
impl Ledger {
    pub fn new(root: &Path) -> Result<Ledger> {
        kfs::mkdirs(root)?; let ledger = Ledger { root: root.to_path_buf(), path: root.join("resources.sqlite") }; ledger.connect("__init__", |db| {
            db.execute_batch(SCHEMA)?; Ok(())
        })?; Ok(ledger)
    }
    /// Open (WAL, synchronous FULL), run `body`, commit; roll back when it fails; close; log a slow one with its caller. `immediate` bodies begin with `BEGIN IMMEDIATE` themselves. Any other write is one transaction, committed here.
    pub fn connect<T>(&self, caller: &str, body: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let started = crate::host::monotonic(); let db = Connection::open(&self.path)?; db.busy_timeout(std::time::Duration::from_secs(multiplet_config::get().resources.ledger_busy_timeout_s))?; let outcome = (|| -> Result<T> {
            db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?; db.execute_batch("PRAGMA synchronous=FULL; PRAGMA secure_delete=ON")?; let value = body(&db)?; if !db.is_autocommit() { db.execute_batch("COMMIT")?; }
            Ok(value)
        })(); let outcome = if outcome.is_err() && !db.is_autocommit() { db.execute_batch("ROLLBACK").map_err(Error::from).and(outcome) } else { outcome }; db.close().map_err(|(_, error)| Error::from(error))?; let took = crate::host::monotonic() - started; if took > TRANSACTION_BUDGET {
            let thread = std::thread::current(); let name = if unsafe { libc::syscall(libc::SYS_gettid) } == std::process::id() as libc::c_long { "MainThread" } else { thread.name().unwrap_or("?") };
            std::io::stderr().write_all(format!("resources.sqlite: {name} (pid {}) took {took:.1}s in {caller}\n", std::process::id()).as_bytes())?;
        }
        outcome
    }
    /// A write that is not already inside `BEGIN IMMEDIATE` starts one transaction.
    fn begin(db: &Connection) -> Result<()> { if db.is_autocommit() { db.execute_batch("BEGIN")?; } Ok(()) }
    pub fn snapshot(&self) -> Result<Map<String, Value>> {
        self.connect("snapshot", |db| {
            let mut out = Map::new(); let mut statement = db.prepare("SELECT uid,data FROM allocations")?; let mut rows = statement.query([])?; while let Some(row) = rows.next()? { let uid = column(row, 0)?.as_str().unwrap_or("").to_owned(); out.insert(uid, json_column(row, 1)?); }
            Ok(out)
        })
    }
    /// Count a fleet's records for the receipt, including both demand keys.
    pub fn forget_preview(&self, uid: &str) -> Result<Vec<(&'static str, i64, i64)>> {
        let grant = format!("{GRANT_DEMAND}{uid}"); self.connect("forget preview", |db| {
            ["allocations", "transitions", "grants", "demands", "waiters"]
                .into_iter()
                .map(|table| {
                    let mut columns = db.prepare(&format!("PRAGMA table_info({table})"))?; let sizes = columns.query_map([], |row| row.get::<_, String>(1))?.map(|column| column.map(|name| format!("coalesce(length(cast(\"{name}\" AS blob)),0)"))).collect::<rusqlite::Result<Vec<_>>>()?.join("+");
                    let (count, bytes) = db.query_row(&format!("SELECT count(*), coalesce(sum({sizes}),0) FROM {table} WHERE uid IN (?1,?2)"), params![uid, grant], |row| Ok((row.get(0)?, row.get(1)?)))?; Ok((table, count, bytes))
                })
                .collect()
        })
    }
    /// Erase the historical rows after the fleet's current allocation was released. Short transactions let other fleets keep writing.
    pub fn forget_history(&self, uid: &str) -> Result<()> {
        let grant = format!("{GRANT_DEMAND}{uid}"); for table in ["transitions", "grants", "demands", "waiters"] {
            let mut last = i64::MIN; loop {
                let next = self.connect("forget history", |db| {
                    let mut select = db.prepare(&format!("SELECT rowid FROM {table} WHERE uid IN (?1,?2) AND rowid > ?3 ORDER BY rowid LIMIT 64"))?; let rows = select.query_map(params![uid, grant, last], |row| row.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                    if rows.is_empty() { return Ok(None); }
                    db.execute_batch("BEGIN IMMEDIATE")?; let mut erase = db.prepare(&format!("DELETE FROM {table} WHERE rowid=?1 AND uid IN (?2,?3)"))?; let deadline = std::time::Instant::now() + std::time::Duration::from_millis(25); let mut last = last;
                    for row in rows { erase.execute(params![row, uid, grant])?; last = row; if std::time::Instant::now() >= deadline { break; } }
                    Ok(Some(last))
                })?; match next { Some(next) => last = next, None => break, }
            }
        }
        Ok(())
    }
    /// Caller holds allocation.lock, owned by the resource manager.
    pub fn replace(&self, allocations: &Map<String, Value>) -> Result<()> {
        let before = self.connect("replace", |db| {
            db.execute_batch("BEGIN IMMEDIATE")?;
            let before = self.reservations(db)?;
            let mut existing = std::collections::HashMap::<String, String>::new();
            {
                let mut select = db.prepare("SELECT uid,data FROM allocations")?;
                let mut rows = select.query([])?;
                while let Some(row) = rows.next()? {
                    let uid: String = row.get(0)?;
                    let data: String = row.get(1)?;
                    existing.insert(uid, data);
                }
            }
            let mut delete = db.prepare("DELETE FROM allocations WHERE uid=?")?;
            for uid in existing.keys() {
                if !allocations.contains_key(uid) {
                    delete.execute(params![uid])?;
                }
            }
            let mut upsert = db.prepare("INSERT OR REPLACE INTO allocations VALUES(?,?)")?;
            for (uid, record) in allocations {
                let text = edge::canonical_text(record)?;
                if existing.get(uid).map(String::as_str) != Some(text.as_str()) {
                    upsert.execute(params![uid, text])?;
                }
            }
            Ok(before)
        })?; if let Some(before) = before { crate::runtime::guarded_shadow(&before, allocations)?; }
        Ok(())
    }
    /// Rows a replacement drops, summarized for the shadow, or None.
    fn reservations(&self, db: &Connection) -> Result<Option<Vec<Reserved>>> {
        let read = (|| -> Result<Vec<Reserved>> {
            let mut statement = db.prepare(LEDGER_SUMMARY)?; let mut rows = statement.query([])?; let mut out = Vec::new(); while let Some(row) = rows.next()? {
                out.push(Reserved {
                    uid: column(row, 0)?.as_str().unwrap_or("").to_owned(),
                    generation: edge::whole(&column(row, 1)?).unwrap_or_default().into(),
                    slot: edge::whole(&column(row, 2)?).ok().map(Into::into),
                    cpu: edge::finite(&column(row, 3)?).unwrap_or_default(),
                    memory_mib: edge::whole(&column(row, 4)?).unwrap_or_default().into(),
                    vms: edge::whole(&column(row, 5)?).unwrap_or_default().into(),
                    work: column(row, 6)?.as_str().map(str::to_owned),
                });
            }
            Ok(out)
        })(); match read { Ok(rows) => Ok(Some(rows)), Err(error) => { std::io::stderr().write_all(format!("effects: reservation shadow unavailable ({error})\n").as_bytes())?; Ok(None) } }
    }
    /// Reserve an operation or verify that it belongs to the same fleet and intent.
    pub fn begin_retirement(&self, op: &str, uid: &str, groups: &[String], residue_bytes: i64,
                            pool_before_mib: f64, pool_bound_mib: i64) -> Result<()> {
        self.connect("begin", |db| {
            db.execute_batch("BEGIN IMMEDIATE")?;
            let mut statement = db.prepare("SELECT uid,phase,data FROM transitions WHERE id=?")?;
            let mut rows = statement.query(params![op])?;
            let intent = json!({"retire": groups});
            if let Some(row) = rows.next()? {
                if column(row, 0)?.as_str() != Some(uid) { return Err(Error::control("resource operation identity reused with different intent")); }
                column(row, 1)?;
                let stored = json_column(row, 2)?;
                if !stored.is_object() { return Err(Error::invalid("operation record is not an object")); }
                if stored.get("intent") != Some(&intent) {
                    return Err(Error::control("resource operation identity reused with different intent"));
                }
            } else {
                let data = json!({"intent": intent, "residue_bytes": residue_bytes, "pool_before_mib": pool_before_mib,
                    "pool_bound_mib": pool_bound_mib, "proof": "empty; stranded residue within the pool bound, clean cache and kernel metadata transferred"});
                db.execute("INSERT INTO transitions VALUES(?,?,?,?,?)", params![op, uid, "reserved", edge::canonical_text(&data)?, wall_time()])?;
            }
            Ok(())
        })
    }
    pub fn applied(&self, op: &str) -> Result<()> {
        self.connect("phase", |db| {
            let at = wall_time(); let mut update = db.prepare("UPDATE transitions SET phase='applied',at=? WHERE id=?")?; Self::begin(db)?; update.execute(params![at, op])?; Ok(())
        })
    }
    pub fn pending(&self, owner: Option<&str>) -> Result<Vec<Value>> {
        self.connect("pending", |db| {
            let mut statement = db.prepare("SELECT id,uid,phase,data FROM transitions WHERE phase NOT IN ('applied','superseded')")?; let mut rows = statement.query([])?; let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let id = column(row, 0)?;
                let uid = column(row, 1)?;
                let phase = column(row, 2)?;
                let Value::Object(mut data) = json_column(row, 3)? else { return Err(Error::invalid("expected an object")); };
                if owner.is_some_and(|wanted| data.get("uid").unwrap_or(&uid).as_str() != Some(wanted)) { continue; }
                out.push(Value::Object(Map::from_iter([
                    ("id".into(), data.shift_remove("id").unwrap_or(id)),
                    ("phase".into(), data.shift_remove("phase").unwrap_or(phase)),
                ])));
            }
            Ok(out)
        })
    }
    /// Verified full-fleet enforcement supersedes earlier partial intents.
    pub fn complete(&self, uid: &str, op: Option<&str>) -> Result<()> {
        self.connect("complete", |db| {
            db.execute_batch("BEGIN IMMEDIATE")?; db.execute("UPDATE transitions SET phase='superseded',at=? WHERE uid=? AND phase NOT IN ('applied','superseded')", params![wall_time(), uid])?;
            if let Some(op) = op { db.execute("UPDATE transitions SET phase='applied',at=? WHERE id=? AND uid=?", params![wall_time(), op, uid])?; }
            Ok(())
        })
    }
    /// Record a live demand of `amount` MiB. `backing`: the demand is a fleet waiting for grants (key GRANT_DEMAND + its uid) whose allocation needs that many pool MiB backed (`waiters`).
    pub fn demand(&self, uid: &str, amount: i64, ttl: f64, backing: Option<i64>) -> Result<()> {
        let expires = wall_time() + ttl; self.connect("demand", |db| {
            Self::begin(db)?; db.execute("INSERT OR REPLACE INTO demands VALUES(?,?,?)", params![uid, amount, expires])?; if let Some(backing) = backing { db.execute("INSERT OR REPLACE INTO waiters VALUES(?,?,?)", params![uid, backing, expires])?; }
            Ok(())
        })
    }
    /// The largest live demand (MiB). `kind` "grants": RAM granted to VMs that must be handed back (keys GRANT_DEMAND + ...), a pool shortfall; "headroom": host MemAvailable the reclaimer must restore (every other key); None: any. `exclude`: keys left out (waiting fleets whose need is computed live).
    pub fn demanded(&self, kind: Option<&str>, exclude: &[String]) -> Result<i64> {
        let rows = self.connect("demanded", |db| {
            let mut statement = db.prepare("SELECT uid,amount FROM demands WHERE expires>?")?; let mut rows = statement.query(params![wall_time()])?; let mut out = Vec::new(); while let Some(row) = rows.next()? { out.push((column(row, 0)?, row.get::<_, i64>(1)?)); }
            Ok(out)
        })?; let mut best = 0i64; for (uid, amount) in rows {
            if let Some(kind) = kind { let key = uid.as_str().ok_or_else(|| Error::invalid("Demand ID must be text"))?; if key.starts_with(GRANT_DEMAND) != (kind == "grants") { continue; } }
            if uid.as_str().is_some_and(|key| exclude.iter().any(|item| item == key)) { continue; }
            if amount > best { best = amount; }
        }
        Ok(best)
    }
    /// {demand key: pool MiB its allocation needs backed} of the fleets waiting for grants now.
    pub fn waiters(&self) -> Result<std::collections::BTreeMap<String, i64>> {
        self.connect("waiters", |db| {
            let mut statement = db.prepare("SELECT uid,backing FROM waiters WHERE expires>?")?; let mut rows = statement.query(params![wall_time()])?; let mut out = std::collections::BTreeMap::new();
            while let Some(row) = rows.next()? { let uid = column(row, 0)?.as_str().unwrap_or("").to_owned(); let backing: i64 = row.get(1)?; out.insert(uid, backing); }
            Ok(out)
        })
    }
    pub fn clear_demand(&self, uid: &str) -> Result<()> {
        self.connect("clear_demand", |db| {
            Self::begin(db)?; db.execute("DELETE FROM demands WHERE uid=?", params![uid])?; db.execute("DELETE FROM waiters WHERE uid=?", params![uid])?; Ok(())
        })
    }
    pub fn grants(&self) -> Result<Vec<Value>> {
        self.connect("grants", |db| {
            let mut statement = db.prepare("SELECT uid,vm,amount,state,generation,data FROM grants")?; let mut rows = statement.query([])?; let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let mut entry = Map::new();
                for (index, key) in ["uid", "vm", "amount", "state", "generation"].iter().enumerate() {
                    entry.insert((*key).to_string(), column(row, index)?);
                }
                let data = json_column(row, 5)?;
                match data {
                    Value::Object(extra) => entry.extend(extra),
                    _ => return Err(Error::invalid("expected an object")),
                }
                out.push(Value::Object(entry));
            }
            Ok(out)
        })
    }
    /// The grant's new generation.
    pub fn put_grant(&self, uid: &str, vm: &str, amount: i64, state: &str, target: Option<i64>, identity: Option<&multiplet_kernel::process::Identity>) -> Result<i64> {
        let mut data = Map::new();
        if let Some(identity) = identity { data.insert("identity".into(), serde_json::to_value(identity)?); }
        if let Some(target) = target { data.insert("target".into(), target.into()); }
        self.connect("put_grant", |db| {
            db.execute_batch("BEGIN IMMEDIATE")?; let known: Option<i64> = {
                let mut statement = db.prepare("SELECT generation FROM grants WHERE uid=? AND vm=?")?; let mut rows = statement.query(params![uid, vm])?; match rows.next()? { Some(row) => Some(row.get(0)?), None => None, }
            }; let generation = known.unwrap_or(0).checked_add(1).ok_or_else(|| Error::invalid("grant generation is out of range"))?; db.execute("INSERT OR REPLACE INTO grants VALUES(?,?,?,?,?,?)", params![uid, vm, amount, state, generation, edge::canonical_text(&Value::Object(data))?])?; Ok(generation)
        })
    }
    pub fn drop_grants(&self, uid: &str, vms: Option<&[String]>) -> Result<()> {
        self.connect("drop_grants", |db| {
            match vms { None => { Self::begin(db)?; db.execute("DELETE FROM grants WHERE uid=?", params![uid])?; } Some(vms) => { let mut delete = db.prepare("DELETE FROM grants WHERE uid=? AND vm=?")?; Self::begin(db)?; for vm in vms { delete.execute(params![uid, vm])?; } } }
            Ok(())
        })
    }
}
/// The snapshot, or {} when the node has no ledger yet.
pub fn allocations(root: &Path) -> Result<Map<String, Value>> { if root.join("resources.sqlite").exists() { Ledger::new(root)?.snapshot() } else { Ok(Map::new()) } }

/// Workspaces of all currently allocated fleets directly from SQLite (`$.work`), avoiding
/// full-directory scans over stopped fleets. Returns `Ok(None)` if no ledger exists yet.
pub fn active_workspaces(root: &Path) -> Result<Option<Vec<PathBuf>>> {
    if !root.join("resources.sqlite").exists() {
        return Ok(None);
    }
    let ledger = Ledger::new(root)?;
    let paths = ledger.connect("active_workspaces", |db| {
        let mut stmt = db.prepare("SELECT json_extract(data, '$.work') FROM allocations")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            if let Ok(Some(work)) = row.get::<_, Option<String>>(0) {
                if !work.is_empty() {
                    out.push(PathBuf::from(work));
                }
            }
        }
        Ok(out)
    })?;
    Ok(Some(paths))
}
