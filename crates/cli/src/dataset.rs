use crate::{
    arguments::DatasetCommand,
    client::{quote, Client},
    terminal::progress,
    *,
};
use multiplet_spec::datasets as fmt;
use serde_json::Map;
use std::collections::HashMap;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{mpsc, Condvar, Mutex};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};
#[cfg(test)]
thread_local! {
    static ON_CANCEL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
}
pub fn parallel<T: Sync, U: Send>(
    items: &[T],
    workers: usize,
    f: impl Fn(&T) -> Result<U> + Sync + Send,
) -> Result<Vec<U>> {
    if workers == 0 {
        return Err(Error::new(
            "InvalidValue",
            "max_workers must be greater than 0",
        ));
    }
    let limit = workers.min(items.len());
    struct Queue<U> {
        tasks: VecDeque<(usize, mpsc::Sender<Result<U>>)>,
        submitted: bool,
        idle: usize,
    }
    let queue = Mutex::new(Queue {
        tasks: VecDeque::new(),
        submitted: false,
        idle: 0,
    });
    let ready = Condvar::new();
    std::thread::scope(|scope| {
        let mut results = Vec::with_capacity(items.len());
        let mut threads = 0;
        for index in 0..items.len() {
            let (sender, receiver) = mpsc::channel();
            results.push(receiver);
            let mut state = queue.lock().unwrap();
            state.tasks.push_back((index, sender));
            ready.notify_one();
            if state.idle > 0 {
                state.idle -= 1;
            } else if threads < limit {
                threads += 1;
                let worker = || loop {
                    let mut state = queue.lock().unwrap();
                    while state.tasks.is_empty() && !state.submitted {
                        state = ready.wait(state).unwrap();
                    }
                    let Some((index, sender)) = state.tasks.pop_front() else {
                        break;
                    };
                    drop(state);
                    let _ = sender.send(f(&items[index]));
                    queue.lock().unwrap().idle += 1;
                };
                if let Err(err) = std::thread::Builder::new().spawn_scoped(scope, worker) {
                    state.submitted = true;
                    ready.notify_all();
                    return Err(Error::new("Runtime", err.to_string()));
                }
            }
        }
        queue.lock().unwrap().submitted = true;
        ready.notify_all();
        let mut values = Vec::with_capacity(items.len());
        for result in results {
            match result.recv().unwrap() {
                Ok(value) => values.push(value),
                Err(err) => {
                    queue.lock().unwrap().tasks.clear();
                    #[cfg(test)]
                    ON_CANCEL.with(|hook| {
                        if let Some(wake) = hook.take() {
                            wake();
                        }
                    });
                    return Err(err);
                }
            }
        }
        Ok(values)
    })
}
/// A regular file of a local folder: its name in the dataset, where it is, its size,
/// modification time and mode.
#[derive(Debug)]
pub struct LocalFile {
    pub name: PathBuf,
    pub source: PathBuf,
    pub size: u64,
    pub mtime: i128,
    pub mode: u32,
}
impl LocalFile {
    /// The name as the hash cache and the manifest key it.
    fn key(&self) -> String {
        text::escaped(self.name.as_os_str().as_encoded_bytes())
    }
}
pub fn walk(root: &Path) -> Result<Vec<LocalFile>> {
    if !root.is_dir() {
        return Err(Error::client(
            format!("{} is not a directory", root.display()),
            2,
        ));
    }
    fn sort_key(path: &Path) -> Vec<u32> {
        text::points(path.as_os_str().as_encoded_bytes())
    }
    let mut rows = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(top) = stack.pop() {
        let Ok(children) = fs::read_dir(&top) else {
            continue;
        };
        let Ok(children) = children.collect::<std::io::Result<Vec<_>>>() else {
            continue;
        };
        let (mut dirs, files): (Vec<_>, Vec<_>) = children
            .into_iter()
            .map(|entry| top.join(entry.file_name()))
            .partition(|child| child.is_dir());
        dirs.sort_by_cached_key(|p| sort_key(p));
        for child in dirs.iter().chain(&files) {
            let info = fs::symlink_metadata(child).map_err(|x| Error::io(x, child))?;
            if info.is_dir() {
                continue;
            }
            if !info.is_file() {
                return Err(Error::client(
                    format!(
                        "{} is a symlink or special file; a dataset holds regular files only",
                        child.display()
                    ),
                    2,
                ));
            }
            let name = child.strip_prefix(root).unwrap();
            rows.push((
                sort_key(name),
                LocalFile {
                    name: name.to_path_buf(),
                    source: child.clone(),
                    size: info.len(),
                    mtime: mtime(&info),
                    mode: if info.permissions().mode() & 0o111 != 0 { 0o755 } else { 0o644 },
                },
            ));
        }
        stack.extend(dirs.into_iter().rev().filter(|d| !d.is_symlink()));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if rows.len() > fmt::MAX_FILES as usize {
        return Err(Error::client(
            format!(
                "{} has {} files; a version holds at most {}",
                root.display(),
                rows.len(),
                fmt::MAX_FILES
            ),
            2,
        ));
    }
    Ok(rows.into_iter().map(|(_, v)| v).collect())
}
/// The folder's hash cache: `{"files": {name: [size, mtime, sha256, pieces]}, "packs": {...}}`.
pub(crate) struct HashCache {
    path: PathBuf,
    sections: Map<String, Value>,
}

impl HashCache {
    pub(crate) fn open(root: &Path) -> Result<Self> {
        let path = cache_path(root)?;
        let sections = config::read_text(&path).ok().and_then(|text| serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()).unwrap_or_default();
        Ok(Self { path, sections })
    }

    pub(crate) fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() { config::mkdir(parent, Some(0o700))?; }
        config::write(&self.path, &dump(&self.sections)?, None)
    }

    pub(crate) fn section(&mut self, name: &str) -> Result<&mut Map<String, Value>> {
        let section = self.sections.entry(name).or_insert_with(|| json!({}));
        section.as_object_mut().ok_or_else(|| Error::new("MissingAttribute", "expected an object"))
    }
}
/// Compare a filesystem measurement with the numeric class stored in a cache or manifest.
pub(crate) fn matches_measurement(value: &Value, measured: i128) -> bool {
    match value {
        Value::Number(n) if n.is_f64() => n.as_f64() == Some(measured as f64),
        _ => json::is_int(value, measured),
    }
}

fn file_hash(sha256: &Value, pieces: &Value) -> Result<fmt::FileHash> {
    use serde::Deserialize;
    let invalid = |e: serde_json::Error| Error::new("InvalidType", e.to_string());
    let pieces = Option::<Vec<String>>::deserialize(pieces).map_err(invalid)?;
    Ok(fmt::FileHash { sha256: String::deserialize(sha256).map_err(invalid)?, pieces })
}
// Key each cached hash by path, size and mtime. An unchanged second push
// should not read the file again.
fn hash_files(cache: &mut HashCache, files: &[LocalFile], log: bool) -> Result<HashMap<String, fmt::FileHash>> {
    let known = cache.section("files")?;
    let mut out = HashMap::new();
    let mut todo = vec![];
    let mut sum = 0u128;
    for row in files {
        let hit = known.get(&row.key());
        match hit.and_then(Value::as_array) {
            Some(hit) if hit.len() >= 4 && matches_measurement(&hit[0], i128::from(row.size)) && matches_measurement(&hit[1], row.mtime) => {
                out.insert(row.key(), file_hash(&hit[2], &hit[3])?);
            }
            _ => {
                sum += u128::from(row.size);
                todo.push(row)
            }
        }
    }
    if !todo.is_empty() {
        if log {
            progress(&format!(
                "hashing {} file(s) ({sum} bytes); {} unchanged",
                todo.len(),
                out.len()
            ))?
        }
        let hashes = parallel(&todo, HASH_WORKERS, |r| Ok(fmt::hash_file(&r.source, r.size as usize)?))?;
        for (row, hash) in todo.iter().zip(hashes) {
            known.insert(row.key(), json!([row.size, row.mtime, hash.sha256, hash.pieces]));
            out.insert(row.key(), hash);
        }
    }
    let mut filtered = Map::new();
    for row in files {
        if let Some(hit) = known.shift_remove(&row.key()) {
            filtered.insert(row.key(), hit);
        }
    }
    *known = filtered;
    Ok(out)
}
fn read_segment(path: &Path, off: u64, len: u64) -> multiplet_spec::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let spec_error = |e: Error| multiplet_spec::Error::new("IoError", e.message);
    let physical = path;
    if physical.to_str().is_some() {
        return fmt::read_file(&physical, off, len);
    }
    let io_error = |e| spec_error(Error::io(e, path));
    let mut file = fs::File::open(physical).map_err(io_error)?;
    let pos = i64::try_from(off).map_err(|_| {
        multiplet_spec::Error::new("InvalidValue", "offset out of range for i64")
    })?;
    file.seek(SeekFrom::Start(pos as u64)).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes).map_err(io_error)?;
    Ok(bytes)
}
/// The manifest and blob sources of a folder's files, with their hashes; updates the
/// cache's packs.
fn plan(files: &[LocalFile], hashes: &HashMap<String, fmt::FileHash>, cache: &mut HashCache) -> Result<fmt::Planned> {
    let mut rows = vec![];
    for f in files {
        rows.push(fmt::PlanFile { path: text::name(&f.name)?.to_owned(), source: f.source.clone(), size: f.size, mode: f.mode });
    }
    let known = cache.section("packs")?;
    let mut packs = fmt::PackCache::new();
    for (k, v) in known.iter() {
        packs.insert(k.clone(), json::display(v));
    }
    let planned = fmt::plan(&rows, hashes, &mut packs, &mut read_segment)?;
    for (k, v) in packs {
        known.insert(k, Value::from(v));
    }
    Ok(planned)
}
fn plan_tree(root: &Path, log: bool) -> Result<fmt::Planned> {
    let files = walk(root)?;
    let mut cache = HashCache::open(root)?;
    let hashes = hash_files(&mut cache, &files, log)?;
    let planned = plan(&files, &hashes, &mut cache)?;
    cache.save()?;
    Ok(planned)
}
pub fn local_name(d: &str) -> String {
    format!("local-{d}").chars().take(63).collect()
}
pub fn digest_of(root: &Path, log: bool) -> Result<String> {
    Ok(fmt::digest(&plan_tree(root, log)?.manifest))
}
#[derive(serde::Deserialize)]
pub struct MissingBlob { pub sha256: String, pub size: u64 }

pub fn upload(
    c: &Client,
    missing: &[MissingBlob],
    sources: &fmt::Planned,
    workers: usize,
) -> Result<u64> {
    let mut views = vec![];
    let mut parts = vec![];
    for blob in missing {
        let (view, urls, _) = transfer::Upload::begin(c, &blob.sha256, blob.size)?;
        parts.extend(urls.into_iter().map(|part| (&blob.sha256, part)));
        views.push(view)
    }
    let sent = parts.iter().try_fold(0u64, |sum, (_, part)| {
        sum.checked_add(part.length()?).ok_or_else(|| Error::new("Overflow", "upload byte count exceeds u64"))
    })?;
    if !parts.is_empty() {
        progress(&format!("uploading {} part(s), {sent} bytes, {workers} at a time", parts.len()))?;
        let done = AtomicUsize::new(0);
        parallel(&parts, workers, |(sha, item)| {
            let segments = sources.sources.get(*sha).ok_or_else(|| Error::new("MissingKey", format!("{sha:?}")))?;
            let offset = item.offset()?;
            let length = item.length()?;
            let data =
                fmt::read_segments(segments, offset, length, &mut |p: &Path, o, l| {
                    read_segment(p, o, l)
                })
                .map_err(Error::from)
                .map_err(|err| {
                    if err.is_io() {
                        Error::client(format!("{}; push again", err.message), 1)
                    } else {
                        err
                    }
                })?;
            transfer::put(&item.url, data)?;
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            if n % 25 == 0 || n == parts.len() {
                progress(&format!("  {n}/{} parts", parts.len()))?
            }
            Ok(())
        })?;
    }
    let deadline = multiplet_kernel::clock::monotonic() + 1800.;
    for upload in &mut views { upload.complete(c, true)?; }
    for upload in &mut views { upload.verify(c, deadline, None)?; }
    Ok(sent)
}
/// Seconds since `start`, to a tenth.
pub fn elapsed(start: f64) -> f64 {
    let seconds = multiplet_kernel::clock::monotonic() - start;
    format!("{seconds:.1}").parse().unwrap_or(seconds)
}
#[derive(serde::Deserialize)]
struct PendingVersion { digest: String, #[serde(default)] missing: Vec<MissingBlob> }

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct CompletedVersion { pub digest: String, state: String, tags: Value }

#[derive(serde::Serialize)]
pub(crate) struct PushReport<'a> {
    name: &'a str, #[serde(flatten)] pub version: CompletedVersion,
    files: u64, bytes: u64, blobs: usize, uploaded_blobs: usize, uploaded_bytes: u64,
    seconds: f64, #[serde(rename = "use")] seed: String,
}

pub(crate) fn push<'a>(
    c: &Client,
    root: &Path,
    name: &'a str,
    tag: Option<String>,
    workers: usize,
) -> Result<PushReport<'a>> {
    let tag = tag.filter(|t| !t.is_empty());
    let start = multiplet_kernel::clock::monotonic();
    let mut planned = plan_tree(root, true)?;
    let (files, bytes) = fmt::totals(&planned.manifest);
    let count = |n: Value| n.as_u64().ok_or_else(|| Error::new("Overflow", "dataset total exceeds u64"));
    let (files, bytes) = (count(files)?, count(bytes)?);
    let blobs = planned.manifest["blobs"].as_array().map_or(0, Vec::len);
    progress(&format!("{files} file(s), {bytes} bytes in {blobs} blob(s)"))?;
    c.send::<serde::de::IgnoredAny>("POST", "/datasets", Some(&json!({"name": name})), &[])?;
    let path = format!("/datasets/{}/versions", quote(name));
    let body = Value::Object(Map::from_iter([("manifest".into(), planned.manifest.take())]));
    let version: PendingVersion = c.send("POST", &path, Some(&body), &[])?;
    let short: String = version.digest.chars().take(12).collect();
    let needed = version.missing.len();
    progress(&format!("version {short}: {needed} of {blobs} blob(s) to upload"))?;
    let sent = upload(c, &version.missing, &planned, workers)?;
    let body = match &tag {
        Some(tag) => json!({"tag": tag}),
        None => json!({}),
    };
    for n in 0..60 {
        match c.send(
            "POST",
            &format!("{path}/{}/complete", quote(&version.digest)),
            Some(&body),
            &[],
        ) {
            Ok(version) => return Ok(PushReport {
                name, version, files, bytes, blobs, uploaded_blobs: needed, uploaded_bytes: sent, seconds: elapsed(start),
                seed: format!("seed: {{dataset: {name}@{}}}", tag.as_deref().unwrap_or(fmt::DEFAULT_TAG)),
            }),
            Err(x) if n < 59 && x.class == "ClientError" && x.message.contains("verifying") => {
                sleep(POLL_SECONDS)?
            }
            Err(x) => return Err(x),
        }
    }
    unreachable!()
}
fn valid_name(t: &str) -> bool {
    t.len() <= 63
        && t.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}
fn parse_ref<'a>(
    reference: &'a str,
    empty_ok: bool,
) -> Result<(&'a str, Option<&'a str>)> {
    let (name, at) = reference
        .split_once('@')
        .map_or((reference, None), |(n, a)| (n, Some(a)));
    if !valid_name(name)
        || at.is_some_and(|a| !(empty_ok && a.is_empty()) && !valid_name(a) && !multiplet_spec::seeds::is_digest(a))
    {
        return Err(Error::client(
            format!("{reference}: give NAME, NAME@TAG or NAME@<64-hex digest>"),
            2,
        ));
    }
    Ok((name, at))
}
#[derive(Clone, Default, serde::Deserialize)]
pub struct DownloadLink { pub url: Option<String>, pub size: Option<serde_json::Number> }

pub(crate) fn links<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<HashMap<String, DownloadLink>, D::Error> {
    #[derive(serde::Deserialize)]
    struct Source { sha256: String, url: Option<String>, size: Option<serde_json::Number> }
    let list: Vec<Source> = serde::Deserialize::deserialize(d)?;
    Ok(list.into_iter().map(|s| (s.sha256, DownloadLink { url: s.url, size: s.size })).collect())
}

#[derive(serde::Deserialize)]
pub struct Version {
    name: Option<String>,
    digest: String,
    manifest: Option<DownloadLink>,
    #[serde(default, deserialize_with = "links")] blobs: HashMap<String, DownloadLink>,
}

pub(crate) fn version_of(c: &Client, reference: &str) -> Result<Version> {
    let (name, at) = parse_ref(reference, true)?;
    c.send(
        "GET",
        &format!(
            "/datasets/{}/versions/{}",
            quote(name),
            quote(at.filter(|a| !a.is_empty()).unwrap_or("latest"))
        ),
        None,
        &[],
    )
}
/// Register a fleet's files as a dataset version and wait until it is ready.
pub fn from_fleet(
    c: &Client,
    id: &str,
    source: Option<&str>,
    path: Option<&str>,
    name: Option<&str>,
    tag: Option<&str>,
    rid: Value,
    wait: f64,
) -> Result<Value> {
    let rid = if json::truthy(&rid) { rid } else { multiplet_spec::ids::uuid7(None)?.into() };
    let mut body = json!({"request_id": rid, "dataset": name.filter(|n| !n.is_empty()).map_or(json!(true), Into::into)});
    for (key, value) in [("source", source), ("path", path), ("tag", tag.filter(|t| !t.is_empty()))] {
        if let Some(value) = value { body[key] = value.into(); }
    }
    let base = format!("/fleets/{}/exports", quote(id));
    transfer::Export::Registration.wait(c, &base, body, wait, true)
}
pub(crate) fn command(c: &Client, action: DatasetCommand) -> Result<i32> {
    let result: Value = match action {
        DatasetCommand::List => c.send("GET", "/datasets", None, &[]),
        DatasetCommand::Show { name } => c.send("GET", &format!("/datasets/{}", quote(&name)), None, &[]),
        DatasetCommand::Push {
            directory,
            name,
            tag,
            parallel,
        } => {
            let report = push(c, Path::new(text::utf8(directory.as_os_str())?), &name, tag, parallel)?;
            commands::emit_json(&report, &c.token)?;
            return Ok(0);
        }
        DatasetCommand::Pull {
            r#ref,
            directory,
            parallel,
        } => pull_version(
            c,
            version_of(c, &r#ref)?,
            Path::new(text::utf8(directory.as_os_str())?),
            parallel, |_| Ok(()),
        ),
        DatasetCommand::FromFleet {
            fleet,
            run,
            path,
            volume,
            name,
            tag,
        } => {
            let (id, _) = commands::fleet_of(c, &fleet)?;
            if run.is_some()
                && (path.as_deref().is_some_and(|p| !p.is_empty())
                    || volume.as_deref().is_some_and(|v| !v.is_empty()))
            {
                return Err(Error::client(
                    "give --path/--volume or --run N, not both",
                    2,
                ));
            }
            let mut v = from_fleet(
                c,
                &id,
                run.map(|n| n.to_string()).or(volume).as_deref(),
                path.map(|path| if path.is_empty() { path } else { format!("/{}", path.trim_matches('/')) }).as_deref(),
                name.as_deref(),
                tag.as_deref(),
                Value::Null,
                21600.,
            )?;
            let mut out = json!({});
            for k in [
                "dataset",
                "digest",
                "tag",
                "files",
                "bytes",
                "blobs",
                "uploaded_blobs",
                "uploaded_bytes",
                "origin",
                "snapshot",
                "skipped",
                "use",
            ] {
                if let Some(field) = v.get_mut(k).filter(|f| !f.is_null()) {
                    out[k] = field.take();
                }
            }
            out["fleet_id"] = id.into();
            Ok(out)
        }
        DatasetCommand::Rm {
            r#ref,
            tag_only,
            dry_run,
            yes,
        } => {
            let (name, at) = parse_ref(&r#ref, false)?;
            let base = format!("/datasets/{}", quote(name));
            let (path, what) = if tag_only {
                let tag = at
                    .filter(|t| !multiplet_spec::seeds::is_digest(t))
                    .ok_or_else(|| Error::client("--tag-only needs NAME@TAG", 2))?;
                (
                    format!("{base}/tags/{tag}"),
                    format!("tag {tag} of dataset {name}"),
                )
            } else if let Some(at) = at {
                (
                    format!("{base}/versions/{at}"),
                    format!("version {at} of dataset {name}"),
                )
            } else {
                (base, format!("dataset {name} and every version of it"))
            };
            if dry_run {
                let mut preview = commands::dry("DELETE", &c.path(&path));
                preview.insert("deletes".into(), what.into());
                return commands::output(c, &preview.into());
            }
            if !yes {
                return Err(Error::client(format!("rm deletes the {what}; its files go from storage once nothing else uses them. Re-run with --yes (or --dry-run to see the request)."),2));
            }
            c.send("DELETE", &path, None, &[])
        }
        DatasetCommand::Tag { name, tag, r#ref } => {
            let path = format!("/datasets/{}", quote(&name));
            let digest = if multiplet_spec::seeds::is_digest(&r#ref) {
                Value::from(r#ref)
            } else {
                let mut dataset: Value = c.send("GET", &path, None, &[])?;
                match dataset.get_mut("tags").and_then(|tags| tags.get_mut(&r#ref)) {
                    Some(digest) => digest.take(),
                    _ => return Err(Error::client(format!("dataset {name} has no tag {}; give a tag or a 64-hex version digest", r#ref),2)),
                }
            };
            c.send("POST", &format!("{path}/tags"), Some(&json!({"tag": tag, "digest": digest})), &[])
        }
    }?;
    commands::output(c, &result)
}
pub fn target(root: &Path, path: &str) -> Result<PathBuf> {
    let mut target = root.to_owned();
    for part in path.split('/') {
        target.push(part);
        if target.is_symlink() {
            return Err(Error::client(
                format!(
                    "{} is a symlink; a pull writes only regular files under {}",
                    target.display(),
                    root.display()
                ),
                2,
            ));
        }
    }
    Ok(target)
}
pub(crate) fn path_of(entry: &Value) -> Result<&str> {
    let path = json::key(entry, "path")?;
    path.as_str().ok_or_else(|| Error::new("InvalidType", format!("expected str, got {}", json::type_name(path))))
}
/// A byte count in a download plan, including integral floating-point counts.
pub(crate) fn download_size(size: Option<&serde_json::Number>) -> Result<u64> {
    if let Some(n) = size.and_then(serde_json::Number::as_u64) { return Ok(n); }
    if let Some(n) = size.filter(|n| n.is_f64()).and_then(serde_json::Number::as_f64) {
        if n.fract() == 0.0 && (0.0..u64::MAX as f64).contains(&n) { return Ok(n as u64); }
    }
    Err(Error::new("InvalidValue", "invalid download byte count"))
}
/// Fetch a blob into `folder`, resuming a partial download.
pub fn download_blob(sha: &str, initial: &DownloadLink, folder: &Path, mut refresh: impl FnMut(&str) -> Result<DownloadLink>) -> Result<u64> {
    let mut replacement;
    let mut item = initial;
    let final_path = folder.join(sha);
    let part = folder.join(format!("{sha}.part"));
    let short: String = sha.chars().take(12).collect();
    let size = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.len())
            .map_err(|x| Error::io(x, p))
    };
    let mut expected = download_size(item.size.as_ref())?;
    if final_path.is_file() && size(&final_path)? == expected {
        return Ok(0);
    }
    if part.exists() && expected < size(&part)? {
        config::unlink(&part, false)?;
    }
    for attempt in 0..3 {
        let mut hash = Sha256::new();
        let had = if part.exists() { size(&part)? } else { 0 };
        let url = item.url.as_deref().ok_or_else(|| Error::new("InvalidType", "invalid blob URL"))?;
        match transfer::fetch(url, &part, expected, &mut hash) {
            Ok(()) => {}
            Err(x) if x.class == "HttpError" => {
                if attempt < 2 && matches!(x.code, 400 | 403) {
                    replacement = refresh(sha)?;
                    item = &replacement;
                    expected = download_size(item.size.as_ref())?;
                    continue;
                }
                return Err(Error::client(
                    format!("blob {short}: HTTP {} (pull again to resume)", x.code),
                    1,
                ));
            }
            Err(x) if x.is_io() || x.class == "UrlError" => {
                if attempt < 2 {
                    continue;
                }
                return Err(Error::client(
                    format!("blob {short}: {} (pull again to resume)", x.message),
                    1,
                ));
            }
            Err(x) => return Err(x),
        }
        if size(&part)? == expected && hex::encode(hash.finalize()) == sha {
            config::replace(&part, &final_path)?;
            return Ok(expected.saturating_sub(had));
        }
        config::unlink(&part, true)?;
    }
    Err(Error::client(
        format!("blob {short} does not match its sha256 (pull again)"),
        1,
    ))
}

/// The entries already written in `root` with the content the version gives them.
fn present(root: &Path, entries: &[Value]) -> Result<std::collections::HashSet<String>> {
    let mut local = vec![];
    for f in entries {
        let name = path_of(f)?;
        let path = target(root, name)?;
        if let Ok(m) = fs::symlink_metadata(&path) {
            if m.is_file()
                && matches_measurement(json::key(f, "size")?, i128::from(m.len()))
                && f.get("kind").is_none_or(|kind| kind == "file")
            {
                local.push(LocalFile {
                    name: PathBuf::from(name),
                    source: PathBuf::from(path.to_string_lossy().into_owned()),
                    size: m.len(),
                    mtime: mtime(&m),
                    mode: 0,
                })
            }
        }
    }
    if local.is_empty() {
        return Ok(Default::default());
    }
    let mut cache = HashCache::open(root)?;
    let hashes = hash_files(&mut cache, &local, true)?;
    cache.save()?;
    let mut have = std::collections::HashSet::new();
    for f in entries {
        let path = path_of(f)?;
        if hashes.get(path).is_some_and(|h| *json::key(f, "sha256").unwrap_or(&Value::Null) == *h.sha256) {
            have.insert(path.to_owned());
        }
    }
    Ok(have)
}
/// Record the hashes of the files a pull wrote, so the next push or pull need not read them.
pub fn remember(root: &Path, written: &[Value], blobs: &[fmt::Blob]) -> Result<()> {
    if written.is_empty() {
        return Ok(());
    }
    let mut cache = HashCache::open(root)?;
    remember_files(root, written, blobs, cache.section("files")?)?;
    cache.save()
}

fn remember_files(root: &Path, written: &[Value], blobs: &[fmt::Blob], known: &mut Map<String, Value>) -> Result<()> {
    for f in written {
        if f.get("kind").is_some_and(|kind| kind != "file") {
            continue;
        }
        let mut pieces = Value::Null;
        if download_size(f["size"].as_number())? > fmt::MAX_BLOB as u64 {
            let mut list_sha = vec![];
            let mut exact = true;
            for ext in json::key(f, "data")?.as_array().ok_or_else(|| Error::new("InvalidType", "expected file extents"))? {
                let Some([index, offset, length]) = ext.as_array().map(Vec::as_slice) else { exact = false; break };
                if offset.as_u64() != Some(0) && offset.as_i64() != Some(0) {
                    exact = false;
                    break;
                }
                let blob = index.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .and_then(|n| blobs.get(n))
                    .ok_or_else(|| Error::new("OutOfBounds", "index out of bounds"))?;
                if !matches_measurement(length, i128::from(blob.byte_len().ok_or_else(|| Error::new("InvalidValue", "invalid download byte count"))?)) {
                    exact = false;
                    break;
                }
                list_sha.push(Value::from(blob.sha256.as_str()))
            }
            if !exact {
                continue;
            }
            pieces = Value::Array(list_sha)
        }
        let name = path_of(f)?;
        let p = target(root, name)?;
        let m = fs::symlink_metadata(&p).map_err(|x| Error::io(x, &p))?;
        known.insert(
            name.to_owned(),
            json!([m.len(), mtime(&m), json::key(f, "sha256")?, pieces]),
        );
    }
    Ok(())
}
pub fn chmod(p: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
        .map_err(|x| Error::io(x, p))
}
/// An entry's mode bits.
pub(crate) fn mode_of(entry: &Value) -> Result<u32> {
    let mode = json::key(entry, "mode")?;
    mode.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::new("InvalidType", format!("expected integer, got {}", json::type_name(mode))))
}
// Fetch only the blobs needed by missing or changed files. Verified partial
// work stays under .multiplet-pull until the version is materialized.
fn refreshed_url(
    fresh: &std::sync::Mutex<HashMap<String, DownloadLink>>,
    sha: &str,
    load: impl FnOnce() -> Result<HashMap<String, DownloadLink>>,
) -> Result<DownloadLink> {
    if fresh.lock().unwrap().is_empty() {
        let loaded = load()?;
        fresh.lock().unwrap().extend(loaded);
    }
    fresh
        .lock()
        .unwrap()
        .get(sha)
        .cloned()
        .ok_or_else(|| Error::new("MissingKey", format!("{sha:?}")))
}
pub(crate) fn pull_version(
    c: &Client,
    version: Version,
    root: &Path,
    workers: usize,
    restore_times: impl FnOnce(&[Value]) -> Result<()>,
) -> Result<Value> {
    let start = multiplet_kernel::clock::monotonic();
    config::mkdir(root, None)?;
    let staging = root.join(".multiplet-pull");
    let blobs = staging.join("blobs");
    config::mkdir(&blobs, None)?;
    let digest = &version.digest;
    let file = staging.join(format!("manifest-{}.json", digest));
    if !file.is_file() {
        let manifest = version.manifest.as_ref().ok_or_else(|| Error::new("MissingKey", "'manifest'"))?;
        download_blob(digest, manifest, &staging, |_| Err(Error::client("the manifest's URL expired; pull again", 1)))?;
        config::replace(&staging.join(digest), &file)?
    }
    let data = fs::read(&file).map_err(|x| Error::io(x, &file))?;
    let invalid = |x: multiplet_spec::Error| {
        Error::client(
            format!("the version's manifest is not valid: {}", x.message),
            1,
        )
    };
    let checked = json::parse(&data)
        .map_err(Error::from)
        .and_then(|v| Ok(multiplet_spec::datasets::check(&v, false, None, None)?));
    let manifest = checked.map_err(|err| {
        if multiplet_spec::errors::matches_category(&err.class, "InvalidValue")
            || err.class == "SpecError"
        {
            Error::client(
                format!("the version's manifest is not valid: {}", err.message),
                1,
            )
        } else {
            err
        }
    })?;
    let fresh = std::sync::Mutex::new(HashMap::new());
    let got = AtomicUsize::new(0);
    let url_of = |sha: &str| version.blobs.get(sha).ok_or_else(|| Error::new("MissingKey", format!("{sha:?}")));
    let fetch = |needed: &[String]| -> Result<()> {
        parallel(needed, workers.max(1), |sha| {
            let n = download_blob(sha, url_of(sha)?, &blobs, |sha| {
                refreshed_url(&fresh, sha, || {
                    let name = version.name.as_deref().unwrap_or_default();
                    Ok(version_of(c, &format!("{name}@{digest}"))?.blobs)
                })
            })?;
            got.fetch_add(n as usize, Ordering::Relaxed);
            Ok(())
        })?;
        Ok(())
    };
    let parts = manifest["parts"].as_array().into_iter().flatten()
        .filter_map(|p| p["sha256"].as_str().map(str::to_owned)).collect::<Vec<_>>();
    let (files, bytes) = fmt::totals(&manifest);
    let reader = archive_pull::local_reader(&staging, manifest)?;
    fetch(&parts)?;
    let entries = reader.entries("").collect::<multiplet_spec::Result<Vec<_>>>().map_err(|err| {
        if err.kind == "DataError" {
            invalid(err)
        } else {
            err.into()
        }
    })?;
    let have = present(root, &entries)?;
    let mut missing = vec![];
    let mut needed = std::collections::BTreeSet::new();
    let entry_count = entries.len();
    let mut unchanged = Vec::with_capacity(have.len());
    for f in entries {
        if have.contains(path_of(&f)?) {
            unchanged.push(f);
        } else {
            for extent in f["data"].as_array().into_iter().flatten() {
                let blob = extent.get(0).and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .and_then(|n| reader.blobs.get(n))
                    .ok_or_else(|| Error::new("OutOfBounds", "index out of bounds"))?;
                needed.insert(blob.sha256.clone());
            }
            missing.push(f);
        }
    }
    let needed = needed.into_iter().collect::<Vec<_>>();
    if !needed.is_empty() {
        let mut size = 0u64;
        for sha in &needed {
            let length = url_of(sha)?.size.as_ref().and_then(serde_json::Number::as_u64)
                .ok_or_else(|| Error::new("InvalidValue", "a byte offset must not be negative"))?;
            size = size.checked_add(length).ok_or_else(|| Error::new("Overflow", "download byte count exceeds u64"))?;
        }
        progress(&format!(
            "{} of {} file(s) to write: {} blob(s), {size} bytes, {workers} at a time",
            missing.len(),
            entry_count,
            needed.len()
        ))?
    }
    fetch(&needed)?;
    for f in &missing {
        target(root, path_of(f)?)?;
    }
    restore::materialize(&reader,
        root,
        &missing,
        "",
        &Default::default(),
        false,
        true,
        workers.max(1),
    )
    .map_err(|x| {
        if x.class == "DataError" {
            Error::client(format!("{} (pull again)", x.message), 1)
        } else {
            x
        }
    })?;
    restore_times(&missing)?;
    remember(root, &missing, &reader.blobs)?;
    for f in &unchanged {
        let p = target(root, path_of(f)?)?;
        let mode = mode_of(f)?;
        if fs::symlink_metadata(&p)?.permissions().mode() & 0o7777 != mode {
            chmod(&p, mode)?
        }
    }
    let _ = fs::remove_dir_all(&staging);
    Ok(json!({
        "name": version.name,
        "digest": digest,
        "files": files,
        "bytes": bytes,
        "unchanged": have.len(),
        "written": missing.len(),
        "downloaded_blobs": needed.len(),
        "downloaded_bytes": got.load(Ordering::Relaxed),
        "out": root.to_string_lossy(),
        "seconds": elapsed(start),
    }))
}

#[cfg(test)]
mod executor_tests {
    use super::*;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    #[test]
    fn ordered_failure_cancels_queued_puts() {
        let entered = AtomicUsize::new(0);
        let gate = (Mutex::new(false), Condvar::new());
        let release = std::sync::Arc::new((Mutex::new(false), Condvar::new()));
        let wake = release.clone();
        ON_CANCEL.with(|hook| {
            hook.replace(Some(Box::new(move || {
                *wake.0.lock().unwrap() = true;
                wake.1.notify_all();
            })))
        });
        let result = parallel(&(0..20).collect::<Vec<_>>(), 2, |n| {
            entered.fetch_add(1, Ordering::SeqCst);
            if *n == 0 {
                let _guard = gate
                    .1
                    .wait_timeout_while(gate.0.lock().unwrap(), Duration::from_secs(3), |second| {
                        !*second
                    })
                    .unwrap();
                return Err(Error::client("failed first PUT", 1));
            }
            *gate.0.lock().unwrap() = true;
            gate.1.notify_all();
            let _guard = release
                .1
                .wait_timeout_while(release.0.lock().unwrap(), Duration::from_secs(3), |open| {
                    !*open
                })
                .unwrap();
            Ok(())
        });
        let error = result.unwrap_err();
        assert_eq!(error.message, "failed first PUT");
        assert!(entered.load(Ordering::SeqCst) < 20);
    }

    #[test]
    fn simultaneous_expiry_refreshes() {
        let calls = (Mutex::new(0), Condvar::new());
        let fresh = Mutex::new(HashMap::new());
        parallel(&["a", "b"], 2, |sha| {
            refreshed_url(&fresh, sha, || {
                let mut count = calls.0.lock().unwrap();
                *count += 1;
                calls.1.notify_all();
                let _guard = calls
                    .1
                    .wait_timeout_while(count, Duration::from_secs(1), |n| *n < 2)
                    .unwrap();
                Ok(HashMap::from([("a".into(), DownloadLink::default()), ("b".into(), DownloadLink::default())]))
            })
        })
        .unwrap();
        assert_eq!(*calls.0.lock().unwrap(), 2);
    }
}
/// A file's modification time in nanoseconds.
pub(crate) fn mtime(m: &fs::Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128
}
/// Where the hashes of the folder `root` are cached.
fn cache_path(root: &Path) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let key = hex::encode(Sha256::digest(config::resolve_path(root, false)?.as_os_str().as_encoded_bytes()));
    Ok(config::directory()?.join("dataset-hashes").join(format!("{}.json", &key[..24])))
}
/// Files hashed at once.
pub(crate) const HASH_WORKERS: usize = 8;

#[cfg(test)]
mod download_contract {
    use super::*;

    #[test]
    fn numeric_archive_digests_survive_cache_write_and_lookup() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("f"), b"x").unwrap();
        let beyond_exact_float = 9_007_199_254_740_993;
        assert!(matches_measurement(&json!(9_007_199_254_740_992.0), beyond_exact_float));
        assert!(!matches_measurement(&json!(9_007_199_254_740_992_u64), beyond_exact_float));
        let entry = json!({"path":"f","size":1,"sha256":12345});
        let mut files = Map::new();
        remember_files(root.path(), std::slice::from_ref(&entry), &[], &mut files).unwrap();
        let row = &files["f"];
        let stamp = mtime(&fs::metadata(root.path().join("f")).unwrap());
        assert_eq!(row[2], json!(12345));
        assert_eq!(archive_pull::cached_digest_matches(Some(row), 1, stamp, &entry).unwrap(), Some(true));
        assert_eq!(archive_pull::cached_digest_matches(Some(row), 2, stamp, &Value::Null).unwrap(), None);
    }

    #[test]
    fn updating_a_cache_preserves_section_and_historical_row_order() {
        let mut cache = HashCache { path: "cache".into(), sections: serde_json::from_value(json!({
            "files":{"z":[1,2,4,null],"a":"old"},"extra":1,"packs":{"z":"old","a":"old"}
        })).unwrap() };
        let before = dump(&cache.sections).unwrap();
        plan(&[], &HashMap::new(), &mut cache).unwrap();
        assert_eq!(dump(&cache.sections).unwrap(), before);
    }

    #[test]
    fn unused_locations_and_cached_blobs_need_no_url_or_integer_size() {
        let version: Version = serde_json::from_value(json!({"digest":"d","blobs":[{"sha256":"unused"},{"sha256":"cached","size":4.0}]})).unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cached"), b"test").unwrap();
        assert_eq!(download_blob("cached", &version.blobs["cached"], dir.path(), |_| unreachable!()).unwrap(), 0);
    }

    #[test]
    fn numeric_manifest_digest_fails_before_fetch() {
        let reply = json!({"digest":123,"manifest":{"size":5,"url":"unused"}});
        assert!(serde_json::from_value::<Version>(reply).is_err());
    }

    #[test]
    fn needed_blob_sizes_are_checked_before_fetch() {
        let client = Client::new("http://127.0.0.1:1", "").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".multiplet-pull");
        fs::create_dir(&staging).unwrap();
        let sha = "a".repeat(64);
        let manifest = json!({"format": fmt::FORMAT, "blobs":[{"sha256":sha,"size":1}],
            "files":[{"path":"f","size":1,"mode":420,"sha256":sha,"data":[[0,0,1]]}]});
        fs::write(staging.join("manifest-d.json"), manifest.to_string()).unwrap();
        for size in [json!(-5), json!(u128::from(u64::MAX) + 1)] {
            let err = pull_version(&client, serde_json::from_value(json!({"digest":"d","blobs":[{"sha256":sha,"url":"unused","size":size}]})).unwrap(), dir.path(), 1, |_| Ok(())).unwrap_err();
            assert_eq!((err.class.as_str(), err.message.as_str()), ("InvalidValue", "a byte offset must not be negative"));
        }
    }
}
