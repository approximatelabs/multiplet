//! The fleet outbox. The log is authoritative, head.json indexes its complete prefix,
//! and a writer's recent task keys survive a retry of the same post.

use crate::doc::{OperatorRequest, Posted};
use crate::errors::{io, spec_error, Error, Result};
use crate::system;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub const OPERATOR: &str = "operator";

const RATE_TOKENS: f64 = 60.0;
const KEYS_KEPT: usize = 64;
const OPERATOR_ENTRIES: i64 = 500_000;
const OPERATOR_BYTES: i64 = 256 * 1024 * 1024;

type Owner = Option<(u32, u32)>;

impl From<Error> for PostError {
    fn from(error: Error) -> Self { Self::Failed(error) }
}

type Post<T> = std::result::Result<T, PostError>;

fn owner_of(root: &Path) -> Owner {
    let parent = root.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or_else(|| {
        if root.has_root() { root } else { Path::new(".") }
    });
    fs::metadata(parent).ok().map(|meta| (meta.uid(), meta.gid()))
}

fn own(path: &Path, owner: Owner) {
    if let Some((uid, gid)) = owner {
        if unsafe { libc::geteuid() } == 0 {
            let _ = std::os::unix::fs::chown(path, Some(uid), Some(gid));
        }
    }
}

/// Create the outbox directory and its writers directory. A root-started node
/// gives them to the workspace owner so the guest can append.
pub fn ensure(root: &Path) -> Result<PathBuf> {
    let normalized = system::normalized_path(root);
    if let Some(parent) = normalized.parent() {
        system::check_path(parent, "stat")?;
    }
    let owner = owner_of(&normalized);
    for dir in [&normalized, &normalized.join("writers")] {
        if !dir.is_dir() {
            system::mkdir_parents(dir)?;
            own(dir, owner);
        }
    }
    Ok(normalized)
}

fn utf8_json(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    let text = serde_json::to_string(value)?;
    Ok(multiplet_spec::json::rewrite(&text, false, false, true).map_err(spec_error)?.into_bytes())
}

fn matches_name(value: &str, max: usize, first: fn(u8) -> bool, rest: fn(u8) -> bool) -> bool {
    let bytes = value.strip_suffix('\n').unwrap_or(value).as_bytes();
    !bytes.is_empty() && bytes.len() <= max && first(bytes[0]) && bytes[1..].iter().copied().all(rest)
}

fn agent_name(value: &str) -> bool {
    matches_name(value, 63, |byte| byte.is_ascii_lowercase(), |byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
    })
}

fn kind_name(value: &str) -> bool {
    matches_name(value, 32, |byte| byte.is_ascii_lowercase(), |byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.-".contains(&byte)
    })
}

fn request_ref(value: &str) -> bool {
    matches_name(value, 128, |byte| byte.is_ascii_alphanumeric(), |byte| {
        byte.is_ascii_alphanumeric() || b"._:-".contains(&byte)
    })
}

fn volume_path(file: &str, mounts: &[String]) -> Post<String> {
    let places = if mounts.is_empty() { "no writable volume".to_owned() } else { mounts.join(", ") };
    if file.is_empty() || file.len() > 1024 || file.contains('\0') {
        return Err(refused(format!("files: each must be a path of at most 1024 bytes in a writable volume ({places})")));
    }
    let mut path = file.to_owned();
    if !path.starts_with('/') {
        if let Some(mount) = mounts.first() {
            path = format!("{mount}/{path}");
        }
    }
    let mut parts = Vec::new();
    let absolute = path.starts_with('/');
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|kept: &&str| *kept != "..") => { parts.pop(); }
            ".." if absolute => {}
            other => parts.push(other),
        }
    }
    let prefix = if path.starts_with("//") && !path.starts_with("///") { "//" } else if absolute { "/" } else { "" };
    let mut norm = format!("{prefix}{}", parts.join("/"));
    if norm.is_empty() { norm.push('.'); }
    let inside = mounts.iter().any(|mount| {
        let mount = mount.trim_end_matches('/');
        norm == mount || norm.starts_with(&format!("{mount}/"))
    });
    if !inside {
        return Err(refused(format!("files: {path} is not in a writable volume ({places})")));
    }
    Ok(norm)
}

#[derive(serde::Serialize)]
struct Entry<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<&'a str>,
    agent: &'a str,
    kind: &'a str,
    reply_to: Option<&'a str>,
    text: Option<&'a str>,
    data: Option<Value>,
    files: Vec<String>,
}

fn check<'a>(agent: &'a str, kind: &'a str, text: Option<&'a str>, data: Option<&Value>, files: Option<&[String]>, reply: Option<&'a str>, mounts: &[String]) -> Post<Entry<'a>> {
    let operator = agent == OPERATOR;
    if !operator && !agent_name(agent) {
        return Err(refused("agent must be an agent id"));
    }
    if !kind_name(kind) {
        return Err(refused("kind must match [a-z][a-z0-9_.-]{0,31} (e.g. result, source, progress, done)"));
    }
    if kind == "request" && !operator {
        return Err(refused("kind 'request' is reserved for operator requests"));
    }
    let text = match text {
        None => None,
        Some(text) => {
            let most = if operator { 16384 } else { 4000 };
            if text.chars().count() > most {
                return Err(refused(format!("text exceeds {most} characters; put long content in a file in a writable volume and reference it in files")));
            }
            if text.trim().is_empty() { None } else { Some(text) }
        }
    };
    let data = match data {
        None | Some(Value::Null) => None,
        Some(data) => {
            let encoded = utf8_json(data).map_err(|error| {
                if error.kind == crate::errors::Kind::Invalid { refused("data must be JSON") } else { PostError::Failed(error) }
            })?;
            let most = if operator { 512 * 1024 } else { 16384 };
            if encoded.len() > most {
                return Err(refused(format!("data exceeds {most} bytes as JSON; write it to a file in a writable volume and reference it in files")));
            }
            Some(data)
        }
    };
    if text.is_none() && data.is_none() {
        return Err(refused("an entry needs text or data"));
    }
    let files = match files {
        None => Vec::new(),
        Some(files) if files.len() <= 32 => files.iter().map(|path| volume_path(path, mounts)).collect::<Post<Vec<_>>>()?,
        Some(_) => return Err(refused("files must be a list of at most 32 paths")),
    };
    if let Some(reply) = reply {
        if !request_ref(reply) {
            return Err(refused("reply_to must be a request id (letters, digits, '.', '_', ':', '-'; at most 128)"));
        }
    }
    Ok(Entry { request_id: None, agent, kind, reply_to: reply, text, data: data.cloned(), files })
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Head {
    #[serde(default, deserialize_with = "kernel::lenient::int_or_zero")]
    seq: i64,
    #[serde(default, deserialize_with = "kernel::lenient::int_or_zero")]
    bytes: i64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct WriterFile {
    #[serde(default)]
    tokens: Option<f64>,
    #[serde(default)]
    t: Option<f64>,
    #[serde(default)]
    keys: Vec<Vec<Value>>,
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match system::read_json(path) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Ok(T::default()),
        Err(error) if matches!(error.kind, crate::errors::Kind::Io | crate::errors::Kind::Invalid) => Ok(T::default()),
        Err(error) => Err(error),
    }
}

fn scan(path: &Path, start: u64, mut seq: i64) -> Result<(i64, u64)> {
    let file = std::fs::File::open(path).map_err(|error| io(&error, path))?;
    let mut file = file;
    file.seek(SeekFrom::Start(start)).map_err(|error| io(&error, path))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut end = start;
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line).map_err(|error| io(&error, path))?;
        if count == 0 || line.last() != Some(&b'\n') { break; }
        let next = seq + 1;
        let row = serde_json::from_slice::<Value>(&line);
        if !row.is_ok_and(|row| row.get("seq").and_then(Value::as_i64) == Some(next)) { break; }
        end += count as u64;
        seq = next;
    }
    Ok((seq, end))
}

fn recover(path: &Path, head: &Head) -> Result<(i64, i64)> {
    let size = match fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(error) => return Err(io(&error, path)),
    };
    if head.bytes == size as i64 {
        return Ok((head.seq, head.bytes));
    }
    let offset = (head.bytes > 0 && (head.bytes as u64) <= size).then_some(head.bytes as u64);
    let start = offset.unwrap_or(0);
    let (mut seq, mut end) = scan(path, start, if offset.is_some() { head.seq } else { 0 })?;
    if end == start && start != 0 && end != size {
        (seq, end) = scan(path, 0, 0)?;
    }
    if end != size {
        let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| Error::invalid("embedded null byte"))?;
        if unsafe { libc::truncate(raw.as_ptr(), end as libc::off_t) } != 0 {
            return Err(io(&std::io::Error::last_os_error(), path));
        }
    }
    Ok((seq, end as i64))
}

fn append_bytes(path: &Path, line: &[u8], start: i64, sync: bool) -> Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).mode(0o664).open(path).map_err(|error| io(&error, path))?;
    let write = loop {
        match file.write(line) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => break result,
        }
    };
    let write = write.map_err(|error| io(&error, path)).and_then(|count| {
        if count == line.len() {
            return if sync { file.sync_all().map_err(|error| io(&error, path)) } else { Ok(()) };
        }
        let at = u64::try_from(start).map_err(|_| Error::invalid("outbox head is not a file offset"))?;
        file.set_len(at).map_err(|error| io(&error, path))?;
        let reason = format!("the outbox log took {count} of {} bytes", line.len());
        let mut error = Error::os(&std::io::Error::from_raw_os_error(libc::ENOSPC), None);
        error.message = format!("[Errno 28] {reason}");
        Err(error)
    });
    system::close_file(file).and(write)
}

fn log_line(seq: i64, at: f64, entry: &Entry<'_>) -> Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct LogRow<'a> {
        seq: i64,
        at: serde_json::Number,
        #[serde(flatten)]
        entry: &'a Entry<'a>,
    }
    let at = serde_json::Number::from_f64(at).unwrap_or_else(|| 0.into());
    let mut bytes = utf8_json(&LogRow { seq, at, entry })?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn key_record(fields: &[Value]) -> Result<Option<(String, i64, f64)>> {
    if fields.is_empty() { return Ok(None); }
    if fields.len() != 3 {
        return Err(Error::invalid("writer key record must be [key, seq, at]"));
    }
    let Some(key) = fields[0].as_str() else { return Err(Error::invalid("writer key must be text")) };
    let seq = fields[1].as_i64().ok_or_else(|| Error::invalid("writer key seq must be an integer"))?;
    let at = fields[2].as_f64().ok_or_else(|| Error::invalid("writer key at must be a number"))?;
    Ok(Some((key.to_owned(), seq, at)))
}

fn full_message(operator: bool, seq: i64, bytes: i64) -> String {
    let base = format!("the fleet outbox is full ({seq} entries, {bytes} bytes)");
    if operator { base } else { format!("{base}; write further results to files in a writable volume") }
}

fn limits(operator: bool) -> (i64, i64) {
    if operator { (OPERATOR_ENTRIES, OPERATOR_BYTES) } else { (OPERATOR_ENTRIES - OPERATOR_ENTRIES / 100, OPERATOR_BYTES - OPERATOR_BYTES / 100) }
}

fn append_locked(root: &Path, entry: Entry<'_>, key: Option<&str>, now: f64, owner: Owner) -> Post<Posted> {
    let agent = entry.agent;
    let writer_path = root.join("writers").join(format!("{agent}.json"));
    let mut writer = read_json::<WriterFile>(&writer_path)?;
    if let Some(key) = key {
        for record in &writer.keys {
            if let Some((found, seq, at)) = key_record(record)? {
                if found == key {
                    return Ok(Posted { seq, at, duplicate: true });
                }
            }
        }
    }
    let operator = agent == OPERATOR;
    if !operator {
        let elapsed = (now - writer.t.unwrap_or(now)).max(0.0);
        let tokens = RATE_TOKENS.min(writer.tokens.unwrap_or(RATE_TOKENS) + elapsed);
        if tokens < 1.0 {
            return Err(PostError::Refused {
                code: "rate_limited",
                message: "outbox: at most 60 posts at once, then 1 per second; batch several results into one entry's data".into(),
                retry_after_s: Some(system::rounded_seconds(1.0 - tokens, 2)),
            });
        }
        writer.tokens = Some(tokens - 1.0);
        writer.t = Some(now);
    }
    let path = root.join("log.jsonl");
    let (seq, bytes) = recover(&path, &read_json::<Head>(&root.join("head.json"))?)?;
    let (max_entries, max_bytes) = limits(operator);
    if seq >= max_entries || bytes >= max_bytes {
        return Err(PostError::Refused { code: "outbox_full", message: full_message(operator, seq, bytes), retry_after_s: None });
    }
    let seq = seq + 1;
    let at = system::rounded_seconds(now, 3);
    let line = log_line(seq, at, &entry)?;
    let created = !path.exists();
    append_bytes(&path, &line, bytes, false)?;
    if created { own(&path, owner); }
    system::atomic_json(&root.join("head.json"), &Head { seq, bytes: bytes + line.len() as i64 })?;
    own(&root.join("head.json"), owner);
    if key.is_some() {
        writer.keys.push(vec![Value::from(key.unwrap_or("")), Value::from(seq), serde_json::Number::from_f64(at).map(Value::Number).unwrap_or(Value::from(0))]);
        if writer.keys.len() > KEYS_KEPT {
            let drop_count = writer.keys.len() - KEYS_KEPT;
            writer.keys.drain(..drop_count);
        }
    }
    if key.is_some() || !operator {
        system::atomic_json(&writer_path, &writer)?;
        own(&writer_path, owner);
    }
    Ok(Posted { seq, at, duplicate: false })
}

fn locked<T>(root: &Path, owner: Owner, body: impl FnOnce() -> Post<T>) -> Post<T> {
    let path = root.join("lock");
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o664)
        .open(&path).map_err(|error| io(&error, &path))?;
    own(&path, owner);
    let result = loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 { break body(); }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted { break Err(PostError::Failed(io(&error, &path))); }
    };
    kernel::fs::unlock(&file);
    system::close_file(file)?;
    result
}

fn append(root: &Path, entry: Entry<'_>, key: Option<&str>) -> Post<Posted> {
    ensure(root)?;
    let owner = owner_of(root);
    let now = system::wall_time();
    locked(root, owner, || append_locked(root, entry, key, now, owner))
}

/// A refusal the guest sees as `{error: {code, message, retry_after_s?}}`, or a failure
/// of the outbox itself (disk, a damaged record).
#[derive(Debug)]
pub enum PostError {
    Failed(Error),
    Refused { code: &'static str, message: String, retry_after_s: Option<f64> },
}

impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(f, "{error}"),
            Self::Refused { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for PostError {}

/// Idempotency key for one `(agent, task)`. The first 32 hex characters of the canonical
/// JSON of that pair, so a retried post finds the entry already written.
fn task_key(agent: &str, task: &Value) -> Result<String> {
    let text = serde_json::to_string(&(agent, task))?;
    let dumped = multiplet_spec::json::rewrite(&text, false, true, true).map_err(spec_error)?;
    let hex = format!("{:x}", Sha256::digest(dumped.as_bytes()));
    Ok(hex[..32].to_owned())
}

fn refused(message: impl Into<String>) -> PostError {
    PostError::Refused { code: "bad_request", message: message.into(), retry_after_s: None }
}

#[derive(serde::Serialize)]
pub enum Reply {
    #[serde(rename = "error")]
    Refused {
        code: &'static str,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_after_s: Option<serde_json::Number>,
    },
    #[serde(untagged)]
    Posted(Posted),
}

impl Reply {
    fn refused(code: &'static str, message: String, retry: Option<f64>) -> Self {
        let retry_after_s = retry.map(|delay| serde_json::Number::from_f64(delay).unwrap_or_else(|| 0.into()));
        Self::Refused { code, message, retry_after_s }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default = "result_kind")]
    kind: String,
    text: Option<String>,
    data: Option<Value>,
    files: Option<Vec<String>>,
    reply_to: Option<String>,
}

fn result_kind() -> String { "result".into() }

/// Read one guest request from stdin. Storage failures leave the command with an error.
pub fn accept(root: &Path, text: &str, mounts: &[String]) -> Result<Reply> {
    let mut call: Map<String, Value> = serde_json::from_str(text)?;
    let args = call.shift_remove("args");
    let agent = call.get("client").and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or("");
    let post = || {
        let args = args.filter(Value::is_object).ok_or_else(|| refused("args must be an object"))?;
        let args: Arguments = serde_json::from_value(args).map_err(|e| refused(e.to_string()))?;
        if agent == OPERATOR {
            return Err(refused("the agent id 'operator' is the fleet operator's; an agent of that name cannot publish"));
        }
        let entry = check(agent, &args.kind, args.text.as_deref(), args.data.as_ref(), args.files.as_deref(), args.reply_to.as_deref(), mounts)?;
        let key = call.get("call").filter(|v| !v.is_null()).map(|task| task_key(agent, task)).transpose()?;
        append(root, entry, key.as_deref())
    };
    match post() {
        Ok(posted) => Ok(Reply::Posted(posted)),
        Err(PostError::Refused { code, message, retry_after_s }) => Ok(Reply::refused(code, message, retry_after_s)),
        Err(PostError::Failed(error)) => Err(error),
    }
}

/// One operator request. `data` is the meta object (typically `{"targets": [...]}`).
pub fn append_request(root: &Path, text: &str, data: &Value, request_id: &str, key: &str) -> std::result::Result<Posted, PostError> {
    if !request_ref(request_id) { return Err(refused("request_id is for operator requests")); }
    let mut entry = check(OPERATOR, "request", Some(text), Some(data), None, None, &[])?;
    entry.request_id = Some(request_id);
    append(root, entry, Some(key))
}

/// Operator requests in one locked write. A request id already in the log is not added again.
pub fn append_operator_requests(root: &Path, requests: &[OperatorRequest], sync: bool) -> std::result::Result<Vec<i64>, PostError> {
    ensure(root)?;
    let owner = owner_of(root);
    let now = system::wall_time();
    let mut entries = Vec::new();
    for request in requests {
        let data = serde_json::json!({ "targets": request.targets });
        let mut entry = check(OPERATOR, "request", Some(&request.text), Some(&data), None, None, &[])?;
        entry.request_id = Some(&request.request_id);
        entries.push(entry);
    }
    locked(root, owner, || {
        let writer_path = root.join("writers").join(format!("{OPERATOR}.json"));
        let mut writer = read_json::<WriterFile>(&writer_path)?;
        let path = root.join("log.jsonl");
        let (head_seq, bytes) = recover(&path, &read_json::<Head>(&root.join("head.json"))?)?;
        let at = system::rounded_seconds(now, 3);
        let mut seq = head_seq;
        let mut data = Vec::new();
        let mut seqs = Vec::new();
        let mut added = 0;
        for entry in entries {
            let request_id = entry.request_id.unwrap_or_default();
            let key = format!("request:{request_id}");
            if let Some(record) = writer.keys.iter().find_map(|record| {
                key_record(record).ok().flatten().filter(|(found, _, _)| found == &key)
            }) {
                seqs.push(record.1);
                continue;
            }
            seq += 1;
            data.extend(log_line(seq, at, &entry)?);
            let record = vec![
                Value::from(key),
                Value::from(seq),
                serde_json::Number::from_f64(at).map(Value::Number).unwrap_or(Value::from(0)),
            ];
            writer.keys.push(record);
            added += 1;
            seqs.push(seq);
        }
        if data.is_empty() { return Ok(seqs); }
        if head_seq >= OPERATOR_ENTRIES || bytes >= OPERATOR_BYTES {
            return Err(PostError::Refused {
                code: "outbox_full",
                message: format!("the fleet outbox is full ({head_seq} entries, {bytes} bytes)"),
                retry_after_s: None,
            });
        }
        let created = !path.exists();
        append_bytes(&path, &data, bytes, sync)?;
        if created { own(&path, owner); }
        system::atomic_json(&root.join("head.json"), &Head { seq, bytes: bytes + data.len() as i64 })?;
        own(&root.join("head.json"), owner);
        let keep = KEYS_KEPT.max(added);
        if writer.keys.len() > keep {
            let drop_count = writer.keys.len() - keep;
            writer.keys.drain(..drop_count);
        }
        system::atomic_json(&writer_path, &writer)?;
        own(&writer_path, owner);
        Ok(seqs)
    })
}

#[cfg(test)]
mod storage_contract {
    use super::*;
    #[test]
    fn recovery_uses_the_last_sequence_key_and_preserves_the_next_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let data = b"{\"seq\":0,\"seq\":1}\n{\"seq\":2}\n";
        fs::write(&log, data).unwrap();
        assert_eq!(recover(&log, &Head::default()).unwrap(), (2, data.len() as i64));
        assert_eq!(fs::read(log).unwrap(), data);
    }
    #[test]
    fn oversized_numeric_args_are_nonempty_and_nonfinite_retries_use_zero() {
        let call = r#"{"client":{"name":"a1"},"args":1e400}"#;
        let dir = tempfile::tempdir().unwrap();
        let reply = serde_json::to_value(accept(dir.path(), call, &[]).unwrap()).unwrap();
        assert_eq!(reply["error"]["code"], "bad_request");
        let reply = Reply::refused("x", "m".into(), Some(f64::NAN));
        assert_eq!(serde_json::to_value(reply).unwrap()["error"]["retry_after_s"], 0);
    }
}
