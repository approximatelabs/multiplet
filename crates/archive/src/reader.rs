//! Read a run version (list, read, search) without unpacking it. Entries and
//! bytes come from the version's manifest through the spec crate's `Reader`;
//! search and decoded calls come from its index (`.multiplet/index.sqlite`),
//! opened only when queried.
use crate::{calls, layout, store};
use multiplet_spec::datasets as fmt;
use multiplet_spec::{Error, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// An archived index row and the capture already read when searching its text.
pub struct IndexedCall {
    pub row: Value,
    pub record: Option<Value>,
    pub search_text: String,
}

impl IndexedCall {
    pub fn load<B: fmt::OpenBlob>(&mut self, archive: &Archive<B>) -> Result<&Value> {
        if let Some(ref record) = self.record { return Ok(record); }
        let path = crate::text(&self.row["path"]);
        let line = self.row["line"].as_u64().and_then(|n| n.try_into().ok()).unwrap_or(0);
        Ok(self.record.insert(archive.record_at(path, line, multiplet_spec::json::parse)?))
    }
}

pub const MAX_TRIGRAMS: usize = 24;
/// Decoded call files kept in memory (also bounded by `LINE_CACHE_BYTES`).
pub const LINE_CACHE: usize = 32;
pub const LINE_CACHE_BYTES: usize = 256 << 20;

/// One archived calls JSONL file stored as a single UTF-8 buffer plus line byte ranges.
struct LineFile {
    data: String,
    lines: Vec<(usize, usize)>,
}

impl LineFile {
    fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        let data = String::from_utf8(bytes).map_err(|e| Error::new("InvalidUtf8", e.to_string()))?;
        let mut lines = Vec::new();
        let mut start = 0;
        for (i, b) in data.bytes().enumerate() {
            if b == b'\n' {
                lines.push((start, i));
                start = i + 1;
            }
        }
        lines.push((start, data.len()));
        Ok(Self { data, lines })
    }

    fn get(&self, zero_based: usize) -> Option<&[u8]> {
        let &(lo, hi) = self.lines.get(zero_based)?;
        Some(&self.data.as_bytes()[lo..hi])
    }

    fn byte_len(&self) -> usize {
        self.data.len() + self.lines.len() * std::mem::size_of::<(usize, usize)>()
    }
}

/// Construct an archive data error.
fn archive_error(message: String) -> Error {
    Error::new("DataError", message)
}

fn missing_path(path: &str) -> Error {
    let path = fmt::norm(path);
    archive_error(format!("no such path in the archive: {}", if path.is_empty() { "/" } else { &path }))
}

/// SQL condition and parameters for ``path`` at or below ``prefix``.
pub fn under(prefix: &str) -> (String, Vec<String>) {
    if prefix.is_empty() {
        return ("1".into(), vec![]);
    }
    // '0' is the character after '/', so this range is exactly prefix/...
    ("(path = ? OR (path >= ? AND path < ?))".into(), vec![prefix.into(), format!("{prefix}/"), format!("{prefix}0")])
}

/// Literal runs (three or more characters) every
/// match must contain. A prefilter only: a pattern this cannot read with certainty
/// (alternation, inline flags, lookaround) gives none, and the search reads every text
/// file, with the same matches.
pub fn required_literals(pattern: &str) -> Vec<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let (mut runs, mut current, mut depth) = (vec![], String::new(), 0i32);
    let mut k = 0;
    while k < chars.len() {
        let c = chars[k];
        match c {
            '|' => return vec![],
            '(' => {
                if chars.get(k + 1) == Some(&'?') {
                    return vec![];
                }
                runs.push(std::mem::take(&mut current));
                depth += 1;
            }
            ')' => {
                runs.push(std::mem::take(&mut current));
                depth -= 1;
                // A quantified group: what it holds may not be required.
                if matches!(chars.get(k + 1), Some('?' | '*' | '{')) {
                    return vec![];
                }
            }
            '[' => {
                runs.push(std::mem::take(&mut current));
                while k < chars.len() && chars[k] != ']' {
                    if chars[k] == '\\' { k += 1; }
                    k += 1;
                }
            }
            '.' | '^' | '$' => runs.push(std::mem::take(&mut current)),
            '?' | '*' => {
                current.pop();
                runs.push(std::mem::take(&mut current));
            }
            '{' => {
                let close = chars[k..].iter().position(|c| *c == '}').map(|p| k + p);
                let min_zero = close.is_some_and(|e| chars[k + 1..e].iter().collect::<String>().split(',').next() == Some("0"));
                if min_zero {
                    current.pop();
                }
                runs.push(std::mem::take(&mut current));
                k = close.unwrap_or(k);
            }
            '+' => runs.push(std::mem::take(&mut current)),
            '\\' => {
                k += 1;
                match chars.get(k) {
                    Some(e) if "\\.^$|?*+()[]{}/-".contains(*e) => current.push(*e),
                    Some('n') => current.push('\n'),
                    Some('t') => current.push('\t'),
                    _ => runs.push(std::mem::take(&mut current)),
                }
            }
            other => current.push(other),
        }
        k += 1;
    }
    runs.push(current);
    if depth != 0 {
        return vec![];
    }
    runs.into_iter().filter(|r| r.chars().count() >= 3).collect()
}

/// An FTS5 query every literal's trigrams must match.
pub fn trigram_query(literals: &[String]) -> String {
    let mut grams: Vec<String> = vec![];
    for literal in literals {
        let chars: Vec<char> = literal.chars().collect();
        let mut found: Vec<String> = vec![];
        for k in 0..chars.len().saturating_sub(2) {
            let g: String = chars[k..k + 3].iter().collect();
            if !found.contains(&g) {
                found.push(g);
            }
        }
        let step = (found.len() / MAX_TRIGRAMS).max(1);
        grams.extend(found.into_iter().step_by(step));
    }
    let mut unique: Vec<String> = vec![];
    for g in grams {
        if !unique.contains(&g) {
            unique.push(g);
        }
    }
    unique.iter().map(|g| format!("\"{}\"", g.replace('"', "\"\""))).collect::<Vec<_>>().join(" AND ")
}

/// An entry as the archive tools show it: ``kind`` always, ``name``, and
/// ``mtime`` in seconds.
fn view(entry: Value) -> Value {
    let mut out = match entry { Value::Object(fields) => fields, _ => Default::default() };
    let dir = out.entry("kind").or_insert_with(|| "file".into()) == "dir";
    if !out.get("name").is_some_and(crate::truthy) {
        let path = out.get("path").and_then(Value::as_str).unwrap_or_default();
        out.insert("name".into(), path.rsplit('/').next().unwrap_or_default().into());
    }
    if let Some(Value::Number(n)) = out.get("mtime") {
        if !dir && !n.as_str().contains(['.', 'e', 'E']) {
            out.insert("mtime".into(), (n.as_str().parse::<f64>().unwrap_or(0.0) / 1e9).into());
        }
    }
    for (k, default) in [("size", 0.into()), ("target", Value::Null), ("mode", Value::Null)] {
        out.entry(k).or_insert(default);
    }
    Value::Object(out)
}

pub enum CallWindow {
    Time { start: f64, end: f64, limit: i64 },
    Sequence { first: i64, last: i64 },
}

fn stored_path(raw: rusqlite::types::ValueRef<'_>) -> String {
    use rusqlite::types::ValueRef;
    match raw {
        ValueRef::Text(s) | ValueRef::Blob(s) => String::from_utf8_lossy(s).into_owned(),
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(n) if n.is_finite() => format!("{n:?}"),
        _ => "None".into(),
    }
}

fn call_sites(db: &rusqlite::Connection, condition: &str, args: &[&dyn rusqlite::ToSql], sites: &mut Vec<(String, usize)>) -> Result<rusqlite::types::Value> {
    use rusqlite::types::{Value as Sql, ValueRef};
    let mut stmt = db.prepare(&format!("SELECT path,line,seq FROM calls WHERE {condition}")).map_err(store::sql_error)?;
    let mut rows = stmt.query(args).map_err(store::sql_error)?;
    let mut last = Sql::Integer(1 << 62);
    while let Some(row) = rows.next().map_err(store::sql_error)? {
        let path = stored_path(row.get_ref(0).map_err(store::sql_error)?);
        let line = row.get_ref(1).map_err(store::sql_error)?.as_i64().ok().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
        sites.push((path, line));
        last = match row.get_ref(2).map_err(store::sql_error)? {
            ValueRef::Text(s) | ValueRef::Blob(s) => Sql::Text(String::from_utf8_lossy(s).into_owned()),
            ValueRef::Real(n) if !n.is_finite() => Sql::Null,
            value => value.into(),
        };
    }
    Ok(last)
}

fn column(raw: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef;
    match raw {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(n) => n.into(),
        ValueRef::Text(t) | ValueRef::Blob(t) => String::from_utf8_lossy(t).into_owned().into(),
    }
}

/// Every row of a query, as an object of its columns.
pub fn rows(db: &rusqlite::Connection, sql: &str, params: &[rusqlite::types::Value]) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(sql).map_err(store::sql_error)?;
    let names: Vec<String> = stmt.column_names().iter().map(|n| n.to_string()).collect();
    let mut out = vec![];
    let mut q = stmt.query(rusqlite::params_from_iter(params.iter())).map_err(store::sql_error)?;
    while let Some(row) = q.next().map_err(store::sql_error)? {
        let mut d = serde_json::Map::new();
        for (k, name) in names.iter().enumerate() {
            let value = column(row.get_ref(k).map_err(store::sql_error)?);
            d.insert(name.clone(), value);
        }
        out.push(Value::Object(d));
    }
    Ok(out)
}

const DB_POOL_MAX: usize = 8;
const GREP_BATCH: usize = 64;

#[derive(Default)]
struct DbState {
    path: Option<PathBuf>,
    pool: Vec<rusqlite::Connection>,
}

/// ``Archive``: a run version, a version folder or a checked manifest whose blobs the
/// reader opens; ``index`` answers a local path of the version's index when it is
/// fetched elsewhere.
pub struct Archive<B: fmt::OpenBlob> {
    pub root: Option<PathBuf>,
    pub digest: Option<String>,
    pub reader: fmt::Reader<B>,
    index: Option<Box<dyn Fn() -> Result<PathBuf> + Send + Sync>>,
    db: Mutex<DbState>,
    db_loading: Mutex<()>,
    run: Mutex<Option<Value>>,
    run_loading: Mutex<()>,
    lines: Mutex<Vec<(String, Arc<LineFile>)>>,
    lines_loading: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    scratch: Mutex<Option<tempfile::TempPath>>,
}

impl Archive<fmt::LocalBlobs> {
    /// A version folder (``manifest.json`` and ``blobs/<sha256>``).
    pub fn open_local(folder: &Path) -> Result<Self> {
        let (digest, reader) = fmt::open_local(folder)?;
        Ok(Self::new(Some(folder.to_path_buf()), Some(digest), reader, None))
    }
}

impl<B: fmt::OpenBlob> Archive<B> {
    pub fn new(root: Option<PathBuf>, digest: Option<String>, reader: fmt::Reader<B>,
               index: Option<Box<dyn Fn() -> Result<PathBuf> + Send + Sync>>) -> Self {
        Archive {
            root, digest, reader, index,
            db: Mutex::new(DbState::default()),
            db_loading: Mutex::new(()),
            run: Mutex::new(None),
            run_loading: Mutex::new(()),
            lines: Mutex::new(vec![]),
            lines_loading: Mutex::new(HashMap::new()),
            scratch: Mutex::new(None),
        }
    }

    /// ``manifest``: the run record (``.multiplet/run.json``).
    pub fn manifest(&self) -> Result<Value> {
        if let Some(found) = self.run.lock().unwrap().as_ref() {
            return Ok(found.clone());
        }
        let _loading = self.run_loading.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = self.run.lock().unwrap().as_ref() {
            return Ok(found.clone());
        }
        let loaded = match self.reader.entry(layout::RUN)? {
            Some(entry) => multiplet_spec::json::parse(&self.reader.read(&entry, None)?)?,
            None => Value::Object(Default::default()),
        };
        *self.run.lock().unwrap() = Some(loaded.clone());
        Ok(loaded)
    }

    /// ``db``: the index, open read-only (fetched or assembled on first use), for ``f``.
    pub fn with_db<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> Result<T>) -> Result<T> {
        let (path, pooled) = {
            let mut db = self.db.lock().unwrap();
            match &db.path {
                Some(path) => (Some(path.clone()), db.pool.pop()),
                None => (None, None),
            }
        };
        let (path, conn) = match (path, pooled) {
            (Some(path), Some(conn)) => (path, conn),
            (Some(path), None) => {
                let conn = rusqlite::Connection::open_with_flags(
                    &path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                )
                .map_err(store::sql_error)?;
                (path, conn)
            }
            (None, _) => {
                let path = {
                    let _loading = self.db_loading.lock().unwrap_or_else(|e| e.into_inner());
                    let existing = self.db.lock().unwrap().path.clone();
                    match existing {
                        Some(path) => path,
                        None => {
                            let path = match &self.index {
                                Some(index) => index()?,
                                None => self.index_path()?,
                            };
                            self.db.lock().unwrap().path = Some(path.clone());
                            path
                        }
                    }
                };
                let pooled = self.db.lock().unwrap().pool.pop();
                let conn = match pooled {
                    Some(conn) => conn,
                    None => rusqlite::Connection::open_with_flags(
                        &path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                    )
                    .map_err(store::sql_error)?,
                };
                (path, conn)
            }
        };
        struct ReturnConn<'a> {
            db: &'a Mutex<DbState>,
            expected: PathBuf,
            conn: Option<rusqlite::Connection>,
        }
        impl Drop for ReturnConn<'_> {
            fn drop(&mut self) {
                if let Some(conn) = self.conn.take() {
                    let mut db = self.db.lock().unwrap();
                    if db.path.as_ref() == Some(&self.expected) && db.pool.len() < DB_POOL_MAX {
                        db.pool.push(conn);
                    }
                }
            }
        }
        let guard = ReturnConn { db: &self.db, expected: path, conn: Some(conn) };
        f(guard.conn.as_ref().unwrap())
    }

    fn index_path(&self) -> Result<PathBuf> {
        let Some(entry) = self.reader.entry(layout::INDEX)? else {
            return Err(archive_error("the version has no index".into()));
        };
        let data = entry["data"].as_array().map_or(&[][..], Vec::as_slice);
        if let Some(root) = &self.root {
            if data.len() == 1 {
                let piece = data[0].as_array().map_or(&[][..], Vec::as_slice);
                if piece.len() == 3 && piece[1].as_u64() == Some(0) {
                    if let Some(blob) = piece[0].as_u64().and_then(|index| self.reader.blobs.get(index as usize)) {
                        if blob.byte_len().is_some_and(|size| piece[2].as_u64() == Some(size)) {
                            return Ok(root.join("blobs").join(&blob.sha256));
                        }
                    }
                }
            }
        }
        // In pieces, or remote: assembled once into a file of its own.
        let mut out = tempfile::Builder::new().prefix("multiplet-index-").suffix(".sqlite")
            .tempfile().map_err(Error::from_io)?;
        self.reader.copy(&entry, out.as_file_mut())?;
        let path = out.path().to_owned();
        *self.scratch.lock().unwrap() = Some(out.into_temp_path());
        Ok(path)
    }

    /// The index let go and any assembled copy removed.
    pub fn close(&self) {
        {
            let mut db = self.db.lock().unwrap();
            db.path = None;
            db.pool.clear();
        }
        *self.scratch.lock().unwrap() = None;
    }

    pub fn require(&self, path: &str) -> Result<Value> {
        self.reader.stat(path)?.map(view).ok_or_else(|| missing_path(path))
    }

    pub fn children(&self, path: &str) -> Result<Vec<Value>> {
        let entries = self.reader.children(path)?;
        if entries.is_empty() && !fmt::norm(path).is_empty() && self.reader.entry(path)?.is_none() {
            return Err(missing_path(path));
        }
        Ok(entries.into_iter().map(view).collect())
    }

    pub fn read_optional(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.reader.entry(path)? else { return Ok(None) };
        match entry.get("kind").and_then(Value::as_str).unwrap_or("file") {
            "file" => self.reader.read(&entry, None).map(Some),
            "sparse" => Err(archive_error(format!("{} is a sparse file of {} bytes: pull it (holes stay holes)", crate::text(&entry["path"]), entry["size"]))),
            kind => Err(archive_error(format!("{} is a {kind}, not a file", crate::text(&entry["path"])))),
        }
    }

    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        self.read_optional(path)?.ok_or_else(|| missing_path(path))
    }

    /// Read many optional files in batched coalesced range reads (`Reader::contents`).
    /// Missing paths are omitted from the returned map.
    pub fn read_many_optional(&self, paths: &[String]) -> Result<HashMap<String, Vec<u8>>> {
        let mut entries = Vec::with_capacity(paths.len());
        let mut seen = std::collections::HashSet::with_capacity(paths.len());
        for path in paths {
            let norm = fmt::norm(path);
            if norm.is_empty() || !seen.insert(norm) {
                continue;
            }
            if let Some(entry) = self.reader.entry(path)? {
                let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("file");
                if kind == "file" {
                    entries.push(entry);
                }
            }
        }
        let mut out = HashMap::with_capacity(entries.len());
        for item in self.reader.contents(entries) {
            let (entry, bytes) = item?;
            let path = entry.get("path").and_then(Value::as_str).unwrap_or_default().to_owned();
            let bytes = match bytes {
                Some(b) => b,
                None => self.reader.read(&entry, None)?,
            };
            out.insert(path, bytes);
        }
        Ok(out)
    }

    /// ``(path, line number, line)`` for
    /// every matching line of every text file.
    pub fn grep(&self, pattern: &str, prefix: &str, ignore_case: bool, fixed: bool) -> Result<Vec<(String, usize, String)>> {
        self.grep_filtered(pattern, prefix, ignore_case, fixed, None, |_| true)
    }

    /// ``(path, line number, line)`` for matching lines of text files whose path satisfies
    /// `include`, stopping once `limit` hits have been collected. Blob reads are batched in
    /// bounded chunks via `Reader::contents`.
    pub fn grep_filtered(
        &self,
        pattern: &str,
        prefix: &str,
        ignore_case: bool,
        fixed: bool,
        limit: Option<usize>,
        mut include: impl FnMut(&str) -> bool,
    ) -> Result<Vec<(String, usize, String)>> {
        let source = if fixed { fancy_regex::escape(pattern).into_owned() } else { pattern.to_string() };
        let source = if ignore_case { format!("(?i){source}") } else { source };
        let regex = fancy_regex::Regex::new(&source).map_err(|e| Error::new("error", e.to_string()))?;
        let literals = if fixed && pattern.chars().count() >= 3 { vec![pattern.to_string()] } else { required_literals(pattern) };
        let (where_, mut params) = under(&fmt::norm(prefix));
        let mut sql = format!("SELECT path, object FROM files WHERE kind='file' AND {where_} AND object IN ");
        let found = self.with_db(|db| {
            if !literals.is_empty() {
                let tables = store::search_tables(db, "text")?;
                sql += &format!("({})", tables.iter().map(|t| format!("SELECT rowid FROM {t} WHERE {t} MATCH ?")).collect::<Vec<_>>().join(" UNION ALL "));
                let query = trigram_query(&literals);
                params.extend(std::iter::repeat_n(query, tables.len()));
            } else {
                sql += "(SELECT id FROM objects WHERE text=1)";
            }
            sql += " ORDER BY path";
            let mut stmt = db.prepare(&sql).map_err(store::sql_error)?;
            let hits = stmt.query_map(rusqlite::params_from_iter(params), |row| Ok((stored_path(row.get_ref(0)?), column(row.get_ref(1)?)))).map_err(store::sql_error)?;
            hits.collect::<rusqlite::Result<Vec<_>>>().map_err(store::sql_error)
        })?;
        if limit == Some(0) {
            return Ok(vec![]);
        }
        let found: Vec<(String, Value)> = found.into_iter().filter(|(path, _)| include(path)).collect();
        let mut matches: HashMap<Value, Vec<(usize, String)>> = HashMap::new();
        let mut out = vec![];
        for chunk in found.chunks(GREP_BATCH) {
            let mut to_read: Vec<Value> = Vec::new();
            let mut path_objects: HashMap<String, Vec<Value>> = HashMap::new();
            let mut queued: std::collections::HashSet<Value> = std::collections::HashSet::new();
            for (path, object) in chunk {
                if matches.contains_key(object) || !queued.insert(object.clone()) {
                    continue;
                }
                match self.reader.entry(path)? {
                    Some(entry) => {
                        let key = entry.get("path").and_then(Value::as_str).unwrap_or_default().to_owned();
                        let need_entry = !path_objects.contains_key(&key);
                        path_objects.entry(key).or_default().push(object.clone());
                        if need_entry {
                            to_read.push(entry);
                        }
                    }
                    None => {
                        matches.insert(object.clone(), vec![]);
                    }
                }
            }
            if !to_read.is_empty() {
                for item in self.reader.contents(to_read) {
                    let (entry, bytes) = item?;
                    let key = entry.get("path").and_then(Value::as_str).unwrap_or_default().to_owned();
                    let bytes = match bytes {
                        Some(b) => b,
                        None => self.reader.read(&entry, None)?,
                    };
                    let text = String::from_utf8_lossy(&bytes);
                    let mut hits = vec![];
                    for (n, line) in text.split('\n').enumerate() {
                        if regex.is_match(line).map_err(|e| Error::new("error", e.to_string()))? {
                            hits.push((n + 1, line.to_string()));
                        }
                    }
                    if let Some(objects) = path_objects.remove(&key) {
                        for object in objects {
                            matches.insert(object, hits.clone());
                        }
                    }
                }
            }
            for (path, object) in chunk {
                if let Some(hits) = matches.get(object) {
                    for (n, line) in hits {
                        out.push((path.clone(), *n, line.clone()));
                        if limit.is_some_and(|max| out.len() >= max) {
                            return Ok(out);
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// The index's call rows, in time order.
    pub fn calls<T>(&self, agent: Option<&str>, text: Option<&str>, limit: Option<usize>, mut select: impl FnMut(IndexedCall) -> T) -> Result<Vec<T>> {
        let mut sql = "SELECT * FROM calls WHERE 1".to_string();
        let mut params: Vec<rusqlite::types::Value> = vec![];
        if let Some(agent) = agent.filter(|a| !a.is_empty()) {
            sql += " AND agent=?";
            params.push(agent.to_string().into());
        }
        let found = self.with_db(|db| {
            if let Some(text) = text.filter(|t| t.chars().count() >= 3) {
                let tables = store::search_tables(db, "calls_text")?;
                sql += &format!(" AND id IN ({})", tables.iter().map(|t| format!("SELECT rowid FROM {t} WHERE {t} MATCH ?")).collect::<Vec<_>>().join(" UNION ALL "));
                params.extend(std::iter::repeat_n(rusqlite::types::Value::from(trigram_query(&[text.to_string()])), tables.len()));
            }
            sql += " ORDER BY at, agent, seq";
            rows(db, &sql, &params)
        })?;
        let mut out = vec![];
        let needle = text.filter(|s| !s.is_empty()).map(str::to_lowercase);
        for row in found {
            let mut hit = IndexedCall { row, record: None, search_text: String::new() };
            if let Some(needle) = &needle {
                hit.search_text = calls::searchable(hit.load(self)?);
                if !hit.search_text.to_lowercase().contains(needle) { continue; }
            }
            out.push(select(hit));
            if Some(out.len()) == limit { break; }
        }
        Ok(out)
    }

    pub fn transcript<T>(&self, agent: &str, window: CallWindow, decode: impl Fn(&[u8]) -> Result<T>) -> Result<Vec<T>> {
        let mut sites = Vec::new();
        self.with_db(|db| {
            match window {
                CallWindow::Time { start, end, limit } => {
                    let last = call_sites(db, "agent=? AND at >= ? AND at < ? ORDER BY seq LIMIT ?", &[&agent, &start, &end, &limit], &mut sites)?;
                    call_sites(db, "agent=? AND seq > ? ORDER BY seq LIMIT 1", &[&agent, &last], &mut sites)?;
                }
                CallWindow::Sequence { first, last } => {
                    call_sites(db, "agent=? AND seq BETWEEN ? AND ? ORDER BY seq", &[&agent, &first, &last], &mut sites)?;
                }
            }
            Ok(())
        })?;
        let mut loaded: Option<(String, Arc<LineFile>)> = None;
        let mut out = Vec::with_capacity(sites.len());
        for (path, line) in sites {
            let file = match &loaded {
                Some((p, f)) if p == &path => f,
                _ => {
                    let f = self.load_lines(&path)?;
                    loaded = Some((path, f));
                    &loaded.as_ref().unwrap().1
                }
            };
            let raw = file.get(line.wrapping_sub(1)).ok_or_else(|| Error::new("OutOfBounds", "index out of bounds"))?;
            out.push(decode(raw)?);
        }
        Ok(out)
    }

    /// A call by global id or agent and sequence.
    pub fn call(&self, reference: &str) -> Result<Value> {
        let mut sites = Vec::new();
        self.with_db(|db| {
            let integer = |s: &str| s.parse::<i64>().map_err(|_| Error::new("InvalidValue", format!("invalid call number {s:?}")));
            if let Some((agent, seq)) = reference.split_once('#') {
                call_sites(db, "agent=? AND seq=? LIMIT 1", &[&agent, &integer(seq)?], &mut sites)
            } else {
                call_sites(db, "id=? LIMIT 1", &[&integer(reference)?], &mut sites)
            }
        })?;
        let (path, line) = sites.pop().ok_or_else(|| archive_error(format!("no call {reference}")))?;
        self.record_at(path, line, multiplet_spec::json::parse)
    }

    /// Load and index a calls JSONL file, keeping `self.lines` unlocked during I/O
    /// while deduplicating concurrent fetches for the same path.
    fn load_lines(&self, path: &str) -> Result<Arc<LineFile>> {
        {
            let mut cache = self.lines.lock().unwrap();
            if let Some(k) = cache.iter().position(|(p, _)| p == path) {
                let entry = cache.remove(k);
                let file = Arc::clone(&entry.1);
                cache.push(entry);
                return Ok(file);
            }
        }
        let path_lock = {
            let mut loading = self.lines_loading.lock().unwrap();
            Arc::clone(loading.entry(path.to_owned()).or_insert_with(|| Arc::new(Mutex::new(()))))
        };
        struct LoadingGuard<'a>(&'a Mutex<HashMap<String, Arc<Mutex<()>>>>, String, Arc<Mutex<()>>);
        impl Drop for LoadingGuard<'_> {
            fn drop(&mut self) {
                let mut loading = self.0.lock().unwrap();
                if loading.get(&self.1).is_some_and(|e| Arc::ptr_eq(e, &self.2) && Arc::strong_count(e) <= 2) {
                    loading.remove(&self.1);
                }
            }
        }
        let guard = LoadingGuard(&self.lines_loading, path.to_owned(), path_lock);
        let _one = guard.2.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut cache = self.lines.lock().unwrap();
            if let Some(k) = cache.iter().position(|(p, _)| p == path) {
                let entry = cache.remove(k);
                let file = Arc::clone(&entry.1);
                cache.push(entry);
                return Ok(file);
            }
        }
        let file = Arc::new(LineFile::from_bytes(self.read(path)?)?);
        {
            let mut cache = self.lines.lock().unwrap();
            if let Some(k) = cache.iter().position(|(p, _)| p == path) {
                cache.remove(k);
            }
            cache.push((path.to_owned(), Arc::clone(&file)));
            let mut total: usize = cache.iter().map(|(_, f)| f.byte_len()).sum();
            while cache.len() > LINE_CACHE || (cache.len() > 1 && total > LINE_CACHE_BYTES) {
                let (_, removed) = cache.remove(0);
                total = total.saturating_sub(removed.byte_len());
            }
        }
        Ok(file)
    }

    /// The capture stored at a one-based line in an archived calls file.
    fn record_at<T>(&self, path: String, line: usize, decode: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
        let file = self.load_lines(&path)?;
        let raw = file.get(line.wrapping_sub(1)).ok_or_else(|| Error::new("OutOfBounds", "index out of bounds"))?;
        decode(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    struct CountingBlobs {
        inner: fmt::LocalBlobs,
        opens: Arc<AtomicUsize>,
    }

    impl fmt::OpenBlob for CountingBlobs {
        fn open_blob(&self, sha: &str) -> Result<Box<dyn fmt::SeekRead>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.inner.open_blob(sha)
        }
    }

    #[test]
    fn with_db_runs_concurrent_queries_in_parallel_and_close_clears_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let db_file = tmp.path().join("idx.sqlite");
        {
            let conn = rusqlite::Connection::open(&db_file).unwrap();
            conn.execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (42);").unwrap();
        }
        let manifest = serde_json::json!({"format": "multiplet-dataset/v2", "blobs": [], "files": []});
        let reader = fmt::Reader::new(manifest, fmt::local_blobs(tmp.path()), true).unwrap();
        let resolves = Arc::new(AtomicUsize::new(0));
        let resolves_cb = Arc::clone(&resolves);
        let db_path = db_file.clone();
        let archive = Arc::new(Archive::new(
            None,
            None,
            reader,
            Some(Box::new(move || {
                resolves_cb.fetch_add(1, Ordering::SeqCst);
                Ok(db_path.clone())
            })),
        ));

        let barrier = Arc::new(Barrier::new(2));
        let a1 = Arc::clone(&archive);
        let b1 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            a1.with_db(|db| {
                b1.wait();
                db.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0))
                    .map_err(store::sql_error)
            })
            .unwrap()
        });
        let v2 = archive
            .with_db(|db| {
                barrier.wait();
                db.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0))
                    .map_err(store::sql_error)
            })
            .unwrap();
        let v1 = t1.join().unwrap();
        assert_eq!((v1, v2), (42, 42));
        assert_eq!(resolves.load(Ordering::SeqCst), 1);
        assert_eq!(archive.db.lock().unwrap().pool.len(), 2);

        archive.close();
        assert!(archive.db.lock().unwrap().path.is_none());
        assert!(archive.db.lock().unwrap().pool.is_empty());
        assert!(archive.scratch.lock().unwrap().is_none());
    }

    #[test]
    fn grep_filtered_excludes_paths_before_blob_reads_and_respects_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        std::fs::create_dir_all(run.join("agents")).unwrap();
        std::fs::create_dir_all(run.join("requests/a")).unwrap();
        std::fs::create_dir_all(run.join("volumes/shared")).unwrap();
        std::fs::write(run.join("requests/a/001.txt"), "needle in requests\n").unwrap();
        std::fs::write(run.join("volumes/shared/a.txt"), "needle one\nneedle two\n").unwrap();
        std::fs::write(run.join("volumes/shared/b.txt"), "needle three\n").unwrap();

        let packed = tmp.path().join("packed");
        crate::runpack::pack(&run, &packed, &Default::default(), &|| {}, |_, _, _, _, _| {
            Ok(crate::runpack::Analysis {
                tokenizers: serde_json::json!({}),
                models: serde_json::json!({}),
            })
        })
        .unwrap();

        let (digest, reader) = fmt::open_local(&packed).unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let reader = reader.map_open_blob(|inner| CountingBlobs { inner, opens: Arc::clone(&opens) });
        let archive = Archive::new(Some(packed), Some(digest), reader, None);

        // Excluded prefix causes zero blob opens for excluded files.
        let hits = archive
            .grep_filtered("needle", "requests", true, true, Some(10), |p| !p.starts_with("requests/"))
            .unwrap();
        assert!(hits.is_empty());
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        // Limit stops at 2 hits in path order.
        let hits = archive
            .grep_filtered("needle", "", true, true, Some(2), |p| !p.starts_with("requests/"))
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "volumes/shared/a.txt");
        assert_eq!(hits[0].1, 1);
        assert_eq!(hits[1].0, "volumes/shared/a.txt");
        assert_eq!(hits[1].1, 2);
    }
}
