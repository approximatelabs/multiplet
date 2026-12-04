//! The L1 intent log: an insert-only table of accepted requests per scope (`fleet:<uid>`
//! or `node`), and each scope's fold (its head): a fleet's in its row (`fleets.intent`), the
//! node's own in `intent_heads`.
//!
//! Rows written by older nodes still decode: a float field stored as an integer, the
//! removed `stop_mode` intent and `mode` fields, and unknown fields are read and ignored.
use crate::storage::{Database, Store};
use kernel::{Error, Result};
use rusqlite::OptionalExtension;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS intents(seq INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT UNIQUE,
  scope TEXT NOT NULL, body TEXT NOT NULL, at REAL NOT NULL, follows TEXT);
CREATE INDEX IF NOT EXISTS intents_by_scope ON intents(scope, seq);
CREATE TRIGGER IF NOT EXISTS intents_insert_only_update BEFORE UPDATE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
CREATE TRIGGER IF NOT EXISTS intents_insert_only_delete BEFORE DELETE ON intents
  BEGIN SELECT RAISE(ABORT, 'intents are insert-only'); END;
-- The node's own head (scope `node`). A fleet's head is in its row (`fleets.intent`).
CREATE TABLE IF NOT EXISTS intent_heads(scope TEXT PRIMARY KEY, seq INTEGER NOT NULL, state TEXT NOT NULL);
";

fn sql(e: rusqlite::Error) -> Error {
    Error::new(kernel::Kind::Io, format!("intent log: {e}"))
}

/// What a fleet's owner asked for, and what the fold decided (`effective`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Requested {
    Running,
    #[default]
    Stopped,
}

impl Requested {
    pub fn as_str(self) -> &'static str {
        match self { Requested::Running => "running", Requested::Stopped => "stopped" }
    }
}

/// The node scope's fold.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeIntent {
    pub hold: bool,
    pub maintenance: bool,
    pub seq: i64,
}

impl NodeIntent {
    /// Admission is held: by an operator, or by maintenance.
    pub fn queue_held(&self) -> bool {
        self.hold || self.maintenance
    }
}

/// A constraint as the fold keeps it (also the body of a `constraint_set` intent).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Constraint {
    pub key: String,
    pub owner: String,
    pub cause: String,
    #[serde(default = "fleet_scope")]
    pub scope: String,
    #[serde(default)]
    pub latched: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub created_at: Option<f64>,
    #[serde(default)]
    pub request_id: Option<String>,
}

fn fleet_scope() -> String {
    "fleet".into()
}

/// One intent of a row; JSON-tagged by `t`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "t")]
pub enum Intent {
    #[serde(rename = "create")]
    Created { name: String, generation: i64, requested: Requested, lifetime_s: Option<f64> },
    #[serde(rename = "update")]
    Updated { generation: i64, lifetime_s: Option<f64> },
    #[serde(rename = "stop")]
    Stopped { reason: String },
    /// Written by older nodes; keeps its log position, changes nothing.
    #[serde(rename = "stop_mode")]
    StopMode,
    #[serde(rename = "resume")]
    Resumed,
    #[serde(rename = "fund")]
    Funded { ceiling_s: Option<f64> },
    #[serde(rename = "constraint_set")]
    ConstraintSet(Constraint),
    #[serde(rename = "constraint_cleared")]
    ConstraintCleared { key: String },
    #[serde(rename = "adopt")]
    Adopted { epoch: i64 },
    /// Written by older nodes (the retired host guard); keeps its log position, changes nothing.
    #[serde(rename = "host_stop_seen")]
    HostStopSeen,
    #[serde(rename = "hold")]
    Hold { enabled: bool },
    #[serde(rename = "maintenance")]
    Maintenance { on: bool },
}

/// Every field any intent has; the tag says which apply. (A plain struct: an
/// internally tagged enum cannot read numbers under arbitrary_precision.)
#[derive(Deserialize)]
struct AnyIntent {
    t: String,
    name: Option<String>,
    generation: Option<i64>,
    requested: Option<Requested>,
    lifetime_s: Option<f64>,
    reason: Option<String>,
    ceiling_s: Option<f64>,
    key: Option<String>,
    owner: Option<String>,
    cause: Option<String>,
    scope: Option<String>,
    latched: Option<bool>,
    created_at: Option<f64>,
    request_id: Option<String>,
    epoch: Option<i64>,
    enabled: Option<bool>,
    on: Option<bool>,
}

impl<'de> Deserialize<'de> for Intent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let a = AnyIntent::deserialize(d)?;
        fn need<T, E: serde::de::Error>(v: Option<T>, field: &'static str) -> std::result::Result<T, E> {
            v.ok_or_else(|| E::missing_field(field))
        }
        Ok(match a.t.as_str() {
            "create" => Intent::Created { name: need(a.name, "name")?, generation: need(a.generation, "generation")?,
                                          requested: need(a.requested, "requested")?, lifetime_s: a.lifetime_s },
            "update" => Intent::Updated { generation: need(a.generation, "generation")?, lifetime_s: a.lifetime_s },
            "stop" => Intent::Stopped { reason: need(a.reason, "reason")? },
            "stop_mode" => Intent::StopMode,
            "resume" => Intent::Resumed,
            "fund" => Intent::Funded { ceiling_s: a.ceiling_s },
            "constraint_set" => Intent::ConstraintSet(Constraint {
                key: need(a.key, "key")?, owner: need(a.owner, "owner")?, cause: need(a.cause, "cause")?,
                scope: a.scope.unwrap_or_else(fleet_scope), latched: a.latched.unwrap_or(false), reason: a.reason,
                created_at: a.created_at, request_id: a.request_id,
            }),
            "constraint_cleared" => Intent::ConstraintCleared { key: need(a.key, "key")? },
            "adopt" => Intent::Adopted { epoch: need(a.epoch, "epoch")? },
            "host_stop_seen" => Intent::HostStopSeen,
            "hold" => Intent::Hold { enabled: need(a.enabled, "enabled")? },
            "maintenance" => Intent::Maintenance { on: need(a.on, "on")? },
            other => return Err(D::Error::custom(format!("unknown intent {other:?}"))),
        })
    }
}

/// One accepted request (or controller decision) for one scope.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub seq: i64,
    pub scope: String,
    pub request_id: Option<String>,
    pub at: f64,
    pub intents: Vec<Intent>,
}

/// A fleet scope's fold.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetIntent {
    pub name: String,
    pub generation: i64,
    pub requested: Requested,
    pub stop_reason: Option<String>,
    pub stopped_at: Option<f64>,
    pub lifetime_s: Option<f64>,
    pub ceiling_s: Option<f64>,
    /// Each stored as its `constraint_set` intent.
    #[serde(serialize_with = "constraints_json")]
    pub constraints: BTreeMap<String, Constraint>,
    pub effective: Requested,
    pub flips: i64,
    pub epoch_seq: i64,
    pub seq: i64,
    pub epoch: i64,
}

impl Default for FleetIntent {
    fn default() -> Self {
        FleetIntent { name: String::new(), generation: 0, requested: Requested::Stopped, stop_reason: None, stopped_at: None,
                      lifetime_s: None, ceiling_s: None, constraints: BTreeMap::new(), effective: Requested::Stopped,
                      flips: 0, epoch_seq: 0, seq: 0, epoch: 1 }
    }
}

fn constraints_json<S: Serializer>(constraints: &BTreeMap<String, Constraint>, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(constraints.len()))?;
    for (key, constraint) in constraints {
        map.serialize_entry(key, &Intent::ConstraintSet(constraint.clone()))?;
    }
    map.end()
}

fn corrupt(what: &str, e: serde_json::Error) -> Error {
    Error::new(kernel::Kind::Corrupt, format!("{what}: {e}"))
}

/// A row body: a JSON array of tagged intents.
pub fn decode_body(body: &str) -> Result<Vec<Intent>> {
    serde_json::from_str(body).map_err(|e| corrupt("intent row", e))
}

pub fn encode_body(intents: &[Intent]) -> String {
    serde_json::to_string(intents).expect("intents serialize")
}

/// A stored fleet head.
pub fn decode_fleet(state: &str) -> Result<FleetIntent> {
    serde_json::from_str(state).map_err(|e| corrupt("fleet intent head", e))
}

pub fn encode_fleet(f: &FleetIntent) -> String {
    serde_json::to_string(f).expect("a fleet head serializes")
}

/// A stored node head.
pub fn decode(state: &str) -> Result<NodeIntent> {
    serde_json::from_str(state).map_err(|e| corrupt("node intent head", e))
}

pub fn encode_node(n: &NodeIntent) -> String {
    serde_json::to_string(n).expect("a node head serializes")
}

/// Stopped when requested stopped or any fleet-scope constraint holds.
pub fn decide(f: &FleetIntent) -> Requested {
    if f.requested == Requested::Stopped || f.constraints.values().any(|c| c.scope == "fleet") {
        Requested::Stopped
    } else {
        Requested::Running
    }
}

pub fn apply_fleet(f: &mut FleetIntent, row: &Row) {
    let opening = f.name.is_empty();
    for i in &row.intents {
        match i {
            Intent::Created { name, generation, requested, lifetime_s } => {
                f.name = name.clone();
                f.generation = *generation;
                f.requested = *requested;
                f.lifetime_s = *lifetime_s;
                if *requested == Requested::Stopped {
                    f.stop_reason = Some("requested".into());
                    f.stopped_at = Some(row.at);
                }
            }
            Intent::Updated { generation, lifetime_s } => {
                f.generation = *generation;
                f.lifetime_s = *lifetime_s;
            }
            Intent::Stopped { reason } => {
                if f.requested != Requested::Stopped {
                    f.stop_reason = Some(reason.clone());
                    f.stopped_at = Some(row.at);
                }
                f.requested = Requested::Stopped;
            }
            Intent::StopMode => {}
            Intent::Resumed => {
                f.requested = Requested::Running;
                f.stop_reason = None;
                f.stopped_at = None;
            }
            Intent::Funded { ceiling_s } => f.ceiling_s = *ceiling_s,
            Intent::ConstraintSet(c) => {
                let (created_at, request_id) = match f.constraints.get(&c.key) {
                    Some(old) => (old.created_at, old.request_id.clone()),
                    None => (Some(row.at), row.request_id.clone()),
                };
                f.constraints.insert(c.key.clone(), Constraint { created_at, request_id, ..c.clone() });
            }
            Intent::ConstraintCleared { key } => {
                f.constraints.remove(key);
            }
            Intent::Adopted { epoch } => f.epoch = *epoch,
            Intent::HostStopSeen | Intent::Hold { .. } | Intent::Maintenance { .. } => {}
        }
    }
    let effective = decide(f);
    if effective != f.effective {
        f.effective = effective;
        f.flips += 1;
        f.epoch_seq = row.seq;
        if !opening && !row.intents.iter().any(|i| matches!(i, Intent::Adopted { .. })) {
            f.epoch += 1;
        }
    }
    f.seq = row.seq;
}

pub fn apply_node(n: &mut NodeIntent, row: &Row) {
    for i in &row.intents {
        match i {
            Intent::Hold { enabled } => n.hold = *enabled,
            Intent::Maintenance { on } => n.maintenance = *on,
            _ => {}
        }
    }
    n.seq = row.seq;
}

/// The rows after `after` (of `scope`), in seq order.
pub fn rows(db: &Database, after: i64, scope: Option<&str>) -> Result<Vec<Row>> {
    let mut statement = db.connection().prepare(
        "SELECT seq,scope,request_id,at,body FROM intents WHERE seq>?1 AND (?2 IS NULL OR scope=?2) ORDER BY seq").map_err(sql)?;
    let mut rows = statement.query(rusqlite::params![after, scope]).map_err(sql)?;
    let mut decoded = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? { decoded.push(read(row)?); }
    Ok(decoded)
}

pub fn read(row: &rusqlite::Row<'_>) -> Result<Row> {
    let body: String = row.get("body").map_err(sql)?;
    Ok(Row {
        seq: row.get("seq").map_err(sql)?, scope: row.get("scope").map_err(sql)?,
        request_id: row.get("request_id").map_err(sql)?, at: row.get("at").map_err(sql)?,
        intents: decode_body(&body)?,
    })
}

/// A scope's head state, if it has one: a fleet's is in its row (`fleets.intent`), the
/// node's own in the head table.
fn head_state(db: &Database, scope: &str) -> Result<Option<String>> {
    match scope.strip_prefix("fleet:") {
        Some(uid) => db.connection().query_row("SELECT intent FROM fleets WHERE uid=?", [uid], |r| r.get::<_, Option<String>>(0))
            .optional().map(Option::flatten).map_err(sql),
        None => db.connection().query_row("SELECT state FROM intent_heads WHERE scope=?", [scope], |r| r.get(0)).optional().map_err(sql),
    }
}

/// Keep a scope's head. Whether there was a place for it: a fleet's head has one only
/// while the fleet has its row.
fn set_head(db: &Database, scope: &str, seq: i64, state: &str) -> Result<bool> {
    let kept = match scope.strip_prefix("fleet:") {
        Some(uid) => db.writing()?.execute("UPDATE fleets SET intent=? WHERE uid=?", [state, uid]),
        None => db.writing()?.execute(
            "INSERT INTO intent_heads VALUES(?,?,?) ON CONFLICT(scope) DO UPDATE SET seq=excluded.seq,state=excluded.state",
            rusqlite::params![scope, seq, state]),
    };
    Ok(kept.map_err(sql)? > 0)
}

/// One row in the caller's transaction, and its seq. A request id already accepted is
/// a Conflict with cause `duplicate_request`.
pub fn append(db: &Database, scope: &str, intents: &[Intent], request_id: Option<&str>, at: f64, follows: Option<&str>) -> Result<i64> {
    let inserted = db.writing()?.execute(
        "INSERT INTO intents(request_id,scope,body,at,follows) VALUES(?,?,?,?,?)",
        rusqlite::params![request_id, scope, encode_body(intents), at, follows]);
    match inserted {
        Ok(_) => Ok(db.connection().last_insert_rowid()),
        Err(rusqlite::Error::SqliteFailure(e, Some(text)))
            if e.code == rusqlite::ErrorCode::ConstraintViolation && text.contains("request_id") =>
            Err(Error::conflict(format!("request {} was already recorded", request_id.unwrap_or_default()))
                .with_cause("duplicate_request")),
        Err(e) => Err(sql(e)),
    }
}

/// The node's fold, or the empty fold before its first row.
pub fn node(store: &Store) -> Result<NodeIntent> {
    Ok(store.connect(|db| Ok(node_in(db)?))?)
}

/// The node's fold inside the caller's transaction.
pub fn node_in(db: &Database) -> Result<NodeIntent> {
    head_state(db, "node")?.map_or(Ok(NodeIntent::default()), |s| decode(&s))
}

/// One node-scope row in the caller's transaction, and the fold after it.
pub fn record_node(db: &Database, intents: &[Intent], at: f64, request_id: Option<&str>) -> Result<NodeIntent> {
    let mut head = node_in(db)?;
    if intents.is_empty() {
        return Ok(head);
    }
    let seq = append(db, "node", intents, request_id, at, None)?;
    let row = Row { seq, scope: "node".into(), request_id: request_id.map(str::to_owned), at, intents: intents.to_vec() };
    apply_node(&mut head, &row);
    set_head(db, "node", seq, &encode_node(&head))?;
    Ok(head)
}

fn missing_state() -> Error {
    Error::control("fleet is missing its current control state")
}

fn fleet_scope_of(db: &Database, name: &str) -> Result<String> {
    if name.starts_with("fleet:") {
        return Ok(name.to_owned());
    }
    let uid: Option<String> = db.connection().query_row("SELECT uid FROM fleets WHERE name=?", [name], |r| r.get(0))
        .optional().map_err(sql)?;
    Ok(format!("fleet:{}", uid.ok_or_else(missing_state)?))
}

/// The fleet's head; a Control error when the fleet or its head is missing.
pub fn head(db: &Database, name: &str) -> Result<FleetIntent> {
    let state = head_state(db, &fleet_scope_of(db, name)?)?.ok_or_else(missing_state)?;
    decode_fleet(&state)
}

/// One fleet-scope row (`name` a fleet name or a `fleet:<uid>` scope) in the caller's
/// transaction, and the fold after it.
pub fn record(db: &Database, name: &str, intents: &[Intent], at: f64, request_id: Option<&str>, follows: Option<&str>) -> Result<FleetIntent> {
    let scope = fleet_scope_of(db, name)?;
    let mut f = head_state(db, &scope)?.map_or(Ok(FleetIntent::default()), |s| decode_fleet(&s))?;
    if intents.is_empty() {
        return Ok(f);
    }
    let seq = append(db, &scope, intents, request_id, at, follows)?;
    let row = Row { seq, scope: scope.clone(), request_id: request_id.map(str::to_owned), at, intents: intents.to_vec() };
    let epoch = f.epoch;
    apply_fleet(&mut f, &row);
    if f.epoch != epoch { // a new epoch ends the old one's start job (phases)
        db.writing()?.execute("UPDATE fleets SET job=NULL WHERE job='start' AND uid=?", [scope.trim_start_matches("fleet:")]).map_err(sql)?;
    }
    if !set_head(db, &scope, seq, &encode_fleet(&f))? {
        return Err(missing_state());
    }
    Ok(f)
}

/// The heads are a cache of the insert-only log (SR-01). With rows and no heads (lost:
/// no fleet's row has one, and the node has none), every scope's head is folded again, in
/// the caller's transaction. A fleet that has no row any more gets none.
pub fn rebuild_heads(db: &Database) -> Result<bool> {
    let any = |q: &str| db.connection().query_row(q, [], |_| Ok(())).optional().map_err(sql).map(|r| r.is_some());
    if any("SELECT 1 FROM intent_heads LIMIT 1")? || any("SELECT 1 FROM fleets WHERE intent IS NOT NULL LIMIT 1")? || !any("SELECT 1 FROM intents LIMIT 1")? {
        return Ok(false);
    }
    let mut fleets = BTreeMap::<String, FleetIntent>::new();
    let mut node = NodeIntent::default();
    for row in rows(db, 0, None)? {
        if row.scope == "node" {
            apply_node(&mut node, &row);
        } else {
            apply_fleet(fleets.entry(row.scope.clone()).or_default(), &row);
        }
    }
    for (scope, f) in &fleets {
        set_head(db, scope, f.seq, &encode_fleet(f))?;
    }
    if node.seq > 0 {
        set_head(db, "node", node.seq, &encode_node(&node))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows and heads older nodes wrote still decode; the writer reads back the same.
    #[test]
    fn old_rows_and_heads_still_decode() {
        let body = concat!(
            r#"[{"t":"create","name":"running","generation":1,"requested":"running","lifetime_s":3600},"#,
            r#"{"t":"fund","ceiling_s":1e-6},"#,
            r#"{"t":"constraint_set","key":"disk","owner":"node","cause":"disk_full","scope":"fleet","latched":true,"reason":"say \"hi\"","created_at":30,"request_id":null},"#,
            r#"{"t":"stop","mode":"graceful","reason":"requested"},"#,
            r#"{"t":"stop_mode","mode":"graceful"}]"#,
        );
        let got = decode_body(body).unwrap();
        assert!(matches!(&got[0], Intent::Created { lifetime_s: Some(n), .. } if *n == 3600.0));
        assert!(matches!(&got[1], Intent::Funded { ceiling_s: Some(n) } if *n == 1e-6));
        let Intent::ConstraintSet(c) = &got[2] else { panic!("{:?}", got[2]) };
        assert_eq!((c.reason.as_deref(), c.created_at), (Some("say \"hi\""), Some(30.0)));
        assert_eq!(got[3], Intent::Stopped { reason: "requested".into() });
        assert_eq!(got[4], Intent::StopMode);
        assert_eq!(decode_body(&encode_body(&got)).unwrap(), got);

        let head = concat!(
            r#"{"name":"running","generation":1,"requested":"stopped","mode":"graceful","stop_reason":null,"#,
            r#""stopped_at":1710000000,"lifetime_s":3600,"ceiling_s":null,"constraints":{"b":{"t":"constraint_set","#,
            r#""key":"b","owner":"node","cause":"disk_full","scope":"fleet","latched":true,"reason":null,"created_at":30,"#,
            r#""request_id":null}},"effective":"stopped","flips":1,"epoch_seq":2,"seq":2,"epoch":2}"#,
        );
        let fleet = decode_fleet(head).unwrap();
        assert_eq!((fleet.stopped_at, fleet.lifetime_s), (Some(1_710_000_000.0), Some(3600.0)));
        assert_eq!(fleet.constraints["b"].created_at, Some(30.0));
        assert_eq!(decode_fleet(&encode_fleet(&fleet)).unwrap(), fleet);

        let node = NodeIntent { hold: true, maintenance: false, seq: 4 };
        assert_eq!(decode(r#"{"hold":true,"maintenance":false,"seq":4}"#).unwrap(), node);
        assert_eq!(encode_node(&node), r#"{"hold":true,"maintenance":false,"seq":4}"#);
        // A non-finite amount is stored as null.
        let nan = encode_body(&[Intent::Funded { ceiling_s: Some(f64::NAN) }]);
        assert_eq!(decode_body(&nan).unwrap(), vec![Intent::Funded { ceiling_s: None }]);
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), SCHEMA).unwrap();
        (dir, store)
    }

    /// Stop, a fleet-scope constraint and resume move the effective state and the epoch;
    /// a repeated request id is refused; deleted heads fold again from the log.
    #[test]
    fn the_fold_decides_the_effective_state_and_survives_lost_heads() {
        let (_dir, store) = store();
        store.connect(|db| {
            db.execute("INSERT INTO fleets(seq,name,uid,generation,workspace,created,updated) VALUES(1,'f','u1',1,'projects/f',0,0)", &[])?;
            let create = Intent::Created { name: "f".into(), generation: 1, requested: Requested::Running, lifetime_s: Some(60.0) };
            let f = record(db, "f", &[create], 1.0, Some("r1"), None)?;
            assert_eq!((f.effective, f.epoch, f.flips), (Requested::Running, 1, 1));
            let disk = Constraint { key: "disk".into(), owner: "node".into(), cause: "disk_full".into(), scope: "fleet".into(),
                                    latched: true, reason: None, created_at: None, request_id: None };
            let f = record(db, "f", &[Intent::ConstraintSet(disk)], 2.0, Some("r2"), None)?;
            assert_eq!((f.effective, f.epoch), (Requested::Stopped, 2));
            assert_eq!(f.constraints["disk"].created_at, Some(2.0));
            let again = record(db, "f", &[Intent::Resumed], 3.0, Some("r2"), None).unwrap_err();
            assert_eq!((again.kind, again.cause.as_deref()), (kernel::Kind::Conflict, Some("duplicate_request")));
            let f = record(db, "f", &[Intent::ConstraintCleared { key: "disk".into() }], 3.0, None, Some("r2"))?;
            assert_eq!((f.effective, f.epoch), (Requested::Running, 3));
            record_node(db, &[Intent::Hold { enabled: true }], 4.0, None)?;
            db.execute("DELETE FROM intent_heads", &[])?;
            db.execute("UPDATE fleets SET intent=NULL", &[])?;
            assert!(rebuild_heads(db)?);
            assert_eq!(head(db, "f")?, f);
            assert!(node_in(db)?.hold);
            assert!(head(db, "nope").is_err());
            Ok(())
        }).unwrap();
    }
}
