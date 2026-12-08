//! Metrics agents report about their own work (`multiplet-metrics/v2`),
//! read from an archive's index or its fleet outbox, and the questions the viewer asks.
use multiplet_kernel::{Error, Result};
use crate::json::{self as codec, Json, Map};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

pub const FORMAT: &str = "multiplet-metrics/v2";
pub const KIND: &str = "metric";
pub const LOG: &str = "outbox/log.jsonl";
const NAME: usize = 120;
const NOTE: usize = 500;
const LABELS: usize = 16;
static LOWER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"loss|err|latency|lat_|time|_ms$|_s$|secs?$|seconds|duration|cost|size|bytes|mem|regress|fail|wrong|miss|perplexity|ppl|rmse|mse|mae|wait|penalty").unwrap());
static HIGHER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"throughput|speed|score|acc|ratio|pass|success|reward|rate|qps|ops|gain|improv|f1|auc|bleu|tps|per_s|tok_s|mb_s|gb_s|hits|solved|done|correct|win|best").unwrap());

#[derive(Clone, Serialize)]
#[serde(rename_all = "lowercase")]
enum Direction { Higher, Lower, #[serde(untagged)] Other(String) }

impl Direction {
    fn stored(s: String) -> Self {
        match s.as_str() { "higher" => Self::Higher, "lower" => Self::Lower, _ => Self::Other(s) }
    }
    fn text(&self) -> &str {
        match self { Self::Higher => "higher", Self::Lower => "lower", Self::Other(s) => s }
    }
    fn better(&self, a: f64, b: f64) -> bool {
        match self { Self::Higher => a > b, _ => a < b }
    }
}

fn direction(text: &str) -> Option<Direction> {
    match text {
        "higher" | "max" | "up" | "maximize" | "more" => Some(Direction::Higher),
        "lower" | "min" | "down" | "minimize" | "less" => Some(Direction::Lower),
        _ => None,
    }
}

/// "higher", "lower" or None, from a metric's name.
fn guess(name: &str) -> Option<Direction> {
    let lowered = name.to_lowercase();
    if HIGHER.is_match(&lowered) { Some(Direction::Higher) } else if LOWER.is_match(&lowered) { Some(Direction::Lower) } else { None }
}

fn number(value: &Json) -> Option<f64> {
    let v = match value {
        Json::Bool(b) => return Some(if *b { 1.0 } else { 0.0 }),
        Json::Number(n) => n.as_f64()?,
        Json::String(s) => s.trim().trim_end_matches('%').parse::<f64>().ok()?,
        _ => return None,
    };
    v.is_finite().then_some(v)
}

fn time(value: &Json) -> Option<f64> {
    let t = if let Some(text) = value.as_str() {
        let text = text.trim();
        if let Ok(f) = text.parse::<f64>() { f } else {
            let text = text.replace('Z', "+00:00");
            return chrono::DateTime::parse_from_rfc3339(&text).map(|d| d.timestamp_micros() as f64 / 1e6).ok()
                .or_else(|| chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|d| d.and_utc().timestamp_micros() as f64 / 1e6))
                .or_else(|| chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0).map(|d| d.and_utc().timestamp() as f64));
        }
    } else { number(value)? };
    (t.is_finite() && t > 0.0).then_some(if t > 1e11 { t / 1000.0 } else { t })
}

fn clipped(raw: &str, limit: usize) -> Option<String> {
    let cut: String = raw.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(limit).collect();
    (!cut.is_empty()).then_some(cut)
}

/// One outbox entry as the harness writes it (``outbox::log_line``).
#[derive(Deserialize)]
struct Entry { kind: Option<String>, agent: Option<String>, at: Option<f64>, seq: Option<i64>, #[serde(default)] data: Json }

/// Names consumed by the metric format. Other numeric fields in an unnamed entry each publish a metric.
const FIELDS: &[&str] = &["metric", "name", "value", "v", "t", "time", "ts", "at", "labels", "note", "msg", "unit",
    "better", "direction", "description", "reference", "baseline", "target", "reference_label", "agent", "by"];

/// One record, as the index's ``metrics`` table holds it.
struct Row { t: Option<f64>, agent: Option<String>, metric: String, value: f64, labels: Option<Map<String, Json>>, note: Option<String>, path: String, line: i64 }

/// A metric's declaration, as ``metric_defs`` holds it.
#[derive(Clone, Default)]
struct Definition {
    better: Option<Direction>,
    unit: Option<String>,
    description: Option<String>,
    reference: Option<f64>,
    reference_label: Option<String>,
}

/// What a reader is told of a metric: its declaration, else what its records said, else
/// a direction guessed from its name.
#[derive(Serialize)]
struct Defined { better: Option<Direction>, guessed: bool, unit: Option<String>, description: Option<String>, reference: Option<f64>, reference_label: Option<String> }

/// A named run whose metrics are displayed alongside the current run.
pub struct Comparison {
    pub name: String,
    pub start: f64,
    pub store: MetricStore,
}

#[derive(Serialize)]
pub(super) struct Series<'a> {
    name: &'a str,
    #[serde(flatten)] def: Defined,
    t: Vec<Option<f64>>,
    agent: Vec<Option<&'a str>>,
    value: Vec<f64>,
    labels: Vec<Option<&'a Map<String, Json>>>,
    note: Vec<Option<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")] run: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")] compare: Option<[(); 0]>,
}

/// ``MetricStore``: every record in arrival order.
#[derive(Default, Serialize)]
pub struct MetricCounts { records: usize, names: usize }

#[derive(Default)]
pub struct MetricStore {
    rows: Vec<Row>,
    defs: BTreeMap<String, Definition>,
    declared: BTreeMap<String, (Option<Direction>, Option<String>)>,
    pub rejected: i128,
    files: BTreeSet<String>,
}

fn rel(t: Option<f64>, t0: f64) -> Option<f64> {
    t.map(|t| ((t - t0) * 100.0).round() / 100.0)
}

impl MetricStore {
    pub fn from_run(run: &Path) -> Result<Self> {
        let mut store = Self::default();
        if let Ok(Some(file)) = crate::archive_analysis::run_file(run, LOG) {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).map_err(|e| Error::os(&e, None))? != 0 {
                store.add_log(&line);
                line.clear();
            }
        }
        Ok(store)
    }

    /// The records of one outbox line; a declaration adds none.
    pub fn add_entry(&mut self, line: &[u8]) {
        if !line.windows(15).any(|w| w == b"\"kind\":\"metric\"") {
            return;
        }
        let Some(entry) = codec::record::<Entry>(line).ok().flatten() else { return };
        if entry.kind.as_deref() != Some(KIND) {
            return;
        }
        let Some(data) = entry.data.as_object() else { self.rejected += 1; return };
        let field = |keys: &[&str]| keys.iter().find_map(|k| data.get(*k).filter(|v| !v.is_null()));
        let text = |keys: &[&str], limit| field(keys).and_then(|v| clipped(&codec::display(v), limit));
        let dir = |keys: &[&str]| field(keys).and_then(|v| direction(&codec::display(v).trim().to_lowercase()));
        let name = field(&["metric", "name"]);
        let value = field(&["value", "v"]);
        let unit = text(&["unit"], 24);
        let found: Vec<(String, f64)> = if let Some(raw) = name {
            let name = clipped(&codec::display(raw), NAME);
            if let (Some(name), None) = (name.as_ref(), value) {
                let def = self.defs.entry(name.clone()).or_default();
                if let Some(better) = dir(&["better", "direction"]) { def.better = Some(better); }
                if unit.is_some() { def.unit = unit; }
                if let Some(s) = text(&["description"], 300) { def.description = Some(s); }
                if let Some(n) = field(&["reference", "baseline", "target"]).and_then(number) { def.reference = Some(n); }
                if let Some(s) = text(&["reference_label"], 60) { def.reference_label = Some(s); }
                return;
            }
            name.zip(value.and_then(number)).into_iter().collect()
        } else {
            data.iter().filter(|(k,v)| !FIELDS.contains(&k.as_str()) && (v.is_number() || v.is_boolean()))
                .filter_map(|(k,v)| Some((clipped(k, NAME)?, number(v)?))).collect()
        };
        if found.is_empty() { self.rejected += 1; return; }
        let t = field(&["t", "time", "ts", "at"]).and_then(time).or(entry.at);
        let labels: Option<Map<String, Json>> = data.get("labels").and_then(|v| v.as_object()).filter(|l| !l.is_empty()).map(|l| {
            l.iter().take(LABELS).map(|(k,v)| (k.chars().take(40).collect(), Json::String(if v.is_null() { String::new() }
                else { clipped(&codec::display(v), 80).unwrap_or_default() }))).collect()
        });
        let note = text(&["note", "msg"], NOTE);
        let better = dir(&["better"]);
        for (metric, value) in found {
            if better.is_some() || unit.is_some() {
                let d = self.declared.entry(metric.clone()).or_default();
                if better.is_some() { d.0 = better.clone(); }
                if let Some(u) = &unit { d.1 = Some(u.clone()); }
            }
            self.files.insert(LOG.to_string());
            // the agent is the runtime-stamped author, never the data's claim
            self.rows.push(Row { t, agent: entry.agent.clone(), metric, value, labels: labels.clone(), note: note.clone(),
                                 path: LOG.to_string(), line: entry.seq.unwrap_or(0) });
        }
    }

    /// Every metric entry of an outbox log.
    pub fn add_log(&mut self, data: &[u8]) {
        for line in data.split(|b| *b == b'\n') {
            self.add_entry(line);
        }
    }

    fn define(&self, metric: &str) -> Defined {
        let d = self.defs.get(metric).cloned().unwrap_or_default();
        let own = self.declared.get(metric).cloned().unwrap_or_default();
        let declared = d.better.or(own.0);
        let guessed = guess(metric);
        Defined { guessed: declared.is_none() && guessed.is_some(), better: declared.or(guessed),
                  unit: d.unit.or(own.1), description: d.description, reference: d.reference, reference_label: d.reference_label }
    }

    /// Per metric, how many records and agents, its best and latest value.
    pub fn summary(&self, t0: f64) -> Json {
        serde_json::to_value(self.report(t0, false)).unwrap_or_default()
    }

    pub(super) fn report<'a>(&'a self, t0: f64, comparisons: bool) -> impl Serialize + 'a {
        #[derive(Serialize)]
        struct Out<'a> { name: &'a str, #[serde(flatten)] def: Defined, records: usize, agents: usize, first: Option<f64>, last: Option<f64>, best: Option<Point<'a>>, latest: Option<Point<'a>> }
        struct M<'a> { def: Defined, records: usize, agents: BTreeSet<&'a str>, first: Option<f64>, last: Option<f64>, best: Option<&'a Row>, latest: Option<&'a Row> }
        #[derive(Serialize)]
        struct Point<'a> { value: f64, agent: Option<&'a str>, t: Option<f64>, note: Option<&'a str> }
        let point = |r: &'a Row| Point { value: r.value, agent: r.agent.as_deref(), t: rel(r.t, t0), note: r.note.as_deref() };
        let mut by: BTreeMap<&str, M> = BTreeMap::new();
        for r in &self.rows {
            let m = by.entry(&r.metric).or_insert_with(|| {
                M { def: self.define(&r.metric), records: 0, agents: BTreeSet::new(), first: r.t, last: r.t, best: None, latest: None }
            });
            m.records += 1;
            m.agents.extend(r.agent.as_deref().filter(|a| !a.is_empty()));
            if let Some(t) = r.t {
                m.first = Some(m.first.map_or(t, |f| f.min(t)));
                m.last = Some(m.last.map_or(t, |l| l.max(t)));
            }
            if m.latest.is_none_or(|old| r.t.unwrap_or(0.0) >= old.t.unwrap_or(0.0)) { m.latest = Some(r); }
            if let Some(dir) = &m.def.better {
                if m.best.is_none_or(|old| dir.better(r.value, old.value)) { m.best = Some(r); }
            }
        }
        let mut out: Vec<_> = by.into_iter().map(|(name, m)| Out { name, def: m.def, records: m.records,
            agents: m.agents.len(), first: rel(m.first, t0), last: rel(m.last, t0),
            best: m.best.map(point), latest: m.latest.map(point) }).collect();
        out.sort_by(|a, b| (b.records, a.name).cmp(&(a.records, b.name)));
        #[derive(Serialize)]
        struct Summary<'a> {
            format: &'static str, records: usize, rejected: i64, metrics: Vec<Out<'a>>, files: &'a BTreeSet<String>, #[serde(skip_serializing_if = "Option::is_none")] compare: Option<[(); 0]>,
        }
        Summary { format: FORMAT, records: self.rows.len(), rejected: self.rejected as i64, metrics: out, files: &self.files, compare: comparisons.then_some([]) }
    }

    /// One metric's records in time order, as columns.
    pub(super) fn series<'a>(&'a self, metric: &'a str, t0: f64, run: Option<&'a str>) -> Series<'a> {
        let mut rows: Vec<&Row> = self.rows.iter().filter(|r| r.metric == metric).collect();
        rows.sort_by(|a, b| (a.t.is_none(), a.t.unwrap_or(0.0)).partial_cmp(&(b.t.is_none(), b.t.unwrap_or(0.0))).unwrap_or(std::cmp::Ordering::Equal));
        let rows = &rows[rows.len().saturating_sub(200_000)..];
        Series { name: metric, def: self.define(metric), t: rows.iter().map(|r| rel(r.t, t0)).collect(), agent: rows.iter().map(|r| r.agent.as_deref()).collect(),
                    value: rows.iter().map(|r| r.value).collect(), labels: rows.iter().map(|r| r.labels.as_ref()).collect(), note: rows.iter().map(|r| r.note.as_deref()).collect(), run, compare: run.is_none().then_some([]) }
    }

    /// The newest records, newest first.
    pub(super) fn recent(&self, t0: f64, limit: usize) -> impl Serialize + '_ {
        let mut rows: Vec<&Row> = self.rows.iter().collect();
        rows.sort_by(|a, b| a.t.unwrap_or(0.0).partial_cmp(&b.t.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
        let skip = rows.len().saturating_sub(limit);
        rows[skip..].iter().rev().map(|r| (rel(r.t, t0), &r.agent, &r.metric, r.value, &r.note, &r.labels)).collect::<Vec<_>>()
    }

    /// Time of the first timestamped observation.
    pub fn first_time(&self) -> Option<f64> {
        self.rows.iter().filter_map(|r| r.t).min_by(f64::total_cmp)
    }

    /// Metric markers after the last observation the map consumed.
    pub(crate) fn markers(&self, from: usize) -> impl Iterator<Item = (Option<f64>, &str, String)> {
        self.rows.iter().skip(from).map(|r| {
            let unit = self.defs.get(&r.metric).and_then(|d| d.unit.as_deref())
                .or_else(|| self.declared.get(&r.metric)?.1.as_deref());
            (r.t, r.agent.as_deref().unwrap_or_default(), super::mapbuilder::metric_label(&r.metric, r.value, unit, r.note.as_deref()))
        })
    }

    /// How many records.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Records, and distinct metric names.
    pub fn counts(&self) -> MetricCounts {
        MetricCounts { records: self.rows.len(), names: self.rows.iter().map(|r| &r.metric).collect::<BTreeSet<_>>().len() }
    }

    pub fn write_index(&self, db: &rusqlite::Connection) -> multiplet_spec::Result<()> {
        use multiplet_archive::store::sql_error;
        use rusqlite::params;
        let mut insert = db.prepare_cached(
            "INSERT INTO metrics(metric,agent,t,value,labels,note,path,line) VALUES(?,?,?,?,?,?,?,?)",
        ).map_err(sql_error)?;
        for r in &self.rows {
            let labels = r.labels.as_ref().map(serde_json::to_string).transpose().map_err(|e| multiplet_spec::Error::new("InvalidValue", e.to_string()))?;
            insert.execute(params![r.metric, r.agent, r.t, r.value, labels, r.note, r.path, r.line]).map_err(sql_error)?;
        }
        let names: BTreeSet<_> = self.defs.keys().chain(self.declared.keys()).collect();
        let mut define = db.prepare_cached("INSERT INTO metric_defs VALUES(?,?,?,?,?,?)").map_err(sql_error)?;
        for name in names {
            let definition = self.defs.get(name).cloned().unwrap_or_default();
            let given = self.declared.get(name).cloned().unwrap_or_default();
            define.execute(params![name, definition.better.or(given.0).as_ref().map(Direction::text), definition.unit.or(given.1),
                definition.description, definition.reference, definition.reference_label]).map_err(sql_error)?;
        }
        db.execute("INSERT INTO meta VALUES('metrics_rejected',?)", [self.rejected.to_string()])
            .map_err(sql_error)?;
        Ok(())
    }

    /// The archive's metrics index table (written at pack
    /// time), else its fleet outbox's metric entries read now.
    pub fn from_archive<B: multiplet_spec::datasets::OpenBlob>(archive: &multiplet_archive::reader::Archive<B>) -> Result<MetricStore> {
        use multiplet_archive::store::sql_error;
        use rusqlite::OptionalExtension;
        let spec = crate::spec_error;
        let mut store = MetricStore::default();
        let indexed = archive.with_db(|db| {
            let all = |sql: &str| db.prepare(sql).map_err(sql_error);
            let tables = all("SELECT 1 FROM sqlite_master WHERE type='table' AND name='metrics'")?.exists([]).map_err(sql_error)?;
            if !tables {
                return Ok(false);
            }
            store.rows = all("SELECT t, agent, metric, value, labels, note, path, line FROM metrics ORDER BY id")?
                .query_map([], |r| Ok(Row { t: r.get(0)?, agent: r.get(1)?, metric: r.get(2)?, value: r.get(3)?,
                    labels: r.get::<_, Option<String>>(4)?.filter(|l| !l.is_empty()).and_then(|l| serde_json::from_str(&l).ok()),
                    note: r.get(5)?, path: r.get(6)?, line: r.get(7)? })).map_err(sql_error)?
                .collect::<rusqlite::Result<_>>().map_err(sql_error)?;
            store.defs = all("SELECT metric, better, unit, description, reference, reference_label FROM metric_defs")?
                .query_map([], |r| Ok((r.get(0)?, Definition { better: r.get::<_,Option<String>>(1)?.map(Direction::stored), unit: r.get(2)?, description: r.get(3)?,
                    reference: r.get(4)?, reference_label: r.get(5)? }))).map_err(sql_error)?
                .collect::<rusqlite::Result<_>>().map_err(sql_error)?;
            let rejected: Option<String> = db.query_row("SELECT value FROM meta WHERE key='metrics_rejected'", [], |r| r.get(0))
                .optional().map_err(sql_error)?;
            store.rejected = rejected.and_then(|r| r.parse().ok()).unwrap_or(0);
            Ok(true)
        }).map_err(spec)?;
        if indexed {
            store.files = store.rows.iter().map(|r| r.path.clone()).collect();
            return Ok(store);
        }
        let mut store = MetricStore::default();
        if let Some(entry) = archive.reader.entry(LOG).map_err(spec)?.filter(|e| e.get("kind").is_none_or(|kind| kind == "file")) {
            store.add_log(&archive.reader.read(&entry, None).map_err(spec)?);
        }
        Ok(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingBlobs {
        inner: multiplet_spec::datasets::LocalBlobs,
        opens: Arc<AtomicUsize>,
    }

    impl multiplet_spec::datasets::OpenBlob for CountingBlobs {
        fn open_blob(&self, sha: &str) -> multiplet_spec::Result<Box<dyn multiplet_spec::datasets::SeekRead>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.inner.open_blob(sha)
        }
    }

    #[test]
    fn from_archive_treats_empty_metrics_table_as_authoritative() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("run");
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::create_dir_all(root.join("outbox")).unwrap();
        // Put a metric line in outbox/log.jsonl, then pack with an empty metrics table (0 rows).
        std::fs::write(
            root.join(LOG),
            b"{\"kind\":\"metric\",\"agent\":\"a0\",\"seq\":1,\"at\":1000,\"data\":{\"metric\":\"loss\",\"value\":1.5}}\n",
        )
        .unwrap();
        let packed = tmp.path().join("packed");
        multiplet_archive::runpack::pack(&root, &packed, &Default::default(), &|| {}, |_, _, _, _, _| {
            Ok(multiplet_archive::runpack::Analysis {
                tokenizers: serde_json::json!({}),
                models: serde_json::json!({}),
            })
        })
        .unwrap();

        let (digest, reader) = multiplet_spec::datasets::open_local(&packed).unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let reader = reader.map_open_blob(|inner| CountingBlobs { inner, opens: Arc::clone(&opens) });
        let archive = multiplet_archive::reader::Archive::new(Some(packed), Some(digest), reader, None);

        let store = MetricStore::from_archive(&archive).unwrap();
        assert_eq!(store.len(), 0);
        // Should not have fallen through to read outbox/log.jsonl from blobs.
        assert_eq!(opens.load(Ordering::SeqCst), 0);
    }
}
