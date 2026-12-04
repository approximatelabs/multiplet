use crate::dataset::path_of;
use crate::{
    client::{quote, Client},
    terminal::progress,
    *,
};
use multiplet_spec::datasets as fmt;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
/// 0o755 when any execute bit is set, else 0o644.
pub(crate) fn plain_mode(mode: u32) -> u32 {
    if mode & 0o111 != 0 { 0o755 } else { 0o644 }
}

#[derive(serde::Deserialize)]
struct DownloadPage {
    origin: Option<String>, state: Option<String>, detail: Option<String>, why: Option<String>,
    archive: Option<Value>, prefix: Option<String>, digest: Option<String>, manifest: Option<BlobLocation>,
    #[serde(default, deserialize_with = "dataset::links")] blobs: HashMap<String, dataset::DownloadLink>,
    total: Option<DownloadTotals>,
}

#[derive(serde::Deserialize)]
struct DownloadTotals { files: Option<u64>, bytes: Option<u64> }

fn first_page(c: &Client, id: &str, source: Option<&str>, path: &str, wait: f64) -> Result<Option<DownloadPage>> {
    let deadline = multiplet_kernel::clock::monotonic() + wait;
    let mut last = None;
    loop {
        let res = c.send::<DownloadPage>(
            "GET",
            &format!("/fleets/{}/download", quote(id)),
            None,
            &[("source", source.map(str::to_owned)), ("path", Some(path.to_owned()))],
        );
        let page = match res {
            Err(x)
                if x.class == "ClientError"
                    && (x.message.contains("unknown endpoint")
                        || x.message.contains("no such endpoint")) =>
            {
                return Ok(None)
            }
            r => r?,
        };
        if page.origin.as_deref() != Some("archive") {
            if let Some(why) = page.why.filter(|s| !s.is_empty()) {
                progress(&format!("{why}; registering them as a dataset version"))?;
            }
            return Ok(None);
        }
        let state = match page.state.as_deref() {
            Some("ready") => return Ok(Some(page)),
            Some(state) => state,
            None => return Err(Error::new("InvalidType", "expected archive state text")),
        };
        let detail = page.detail.as_deref().unwrap_or_default();
        if multiplet_kernel::clock::monotonic() > deadline {
            return Err(Error::client(format!("the fleet's run version is still {state} ({detail}); run the command again to wait"), 1));
        }
        if last.as_ref().is_none_or(|(s, d)| s != state || d != detail) {
            let suffix = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
            progress(&format!("waiting for the fleet's run version: {state}{suffix}"))?;
            last = Some((state.to_owned(), detail.to_owned()));
        }
        sleep(POLL_SECONDS)?
    }
}
/// Tries of one range read of a blob before the download fails.
const RANGE_ATTEMPTS: usize = 4;
#[derive(serde::Deserialize)]
pub struct BlobLocation {
    pub url: String,
    pub size: u64,
}

pub struct UrlFile {
    blob: BlobLocation,
    position: u64,
    start: u64,
    buffer: Vec<u8>,
    fetched: Arc<AtomicUsize>,
}

impl UrlFile {
    pub fn new(blob: BlobLocation, fetched: Arc<AtomicUsize>) -> Self {
        Self { blob, position: 0, start: 0, buffer: Vec::new(), fetched }
    }

    pub fn read_bytes(&mut self, count: Option<u64>) -> Result<Vec<u8>> {
        let available = self.blob.size.saturating_sub(self.position);
        let length = count.unwrap_or(available).min(available);
        if length == 0 { return Ok(Vec::new()); }
        let end = self.position + length;
        if self.position < self.start || end - self.start > self.buffer.len() as u64 {
            self.buffer = self.get(self.position, length.max(4 << 20).min(available))?;
            self.start = self.position;
        }
        let range = (self.position - self.start) as usize..(end - self.start) as usize;
        let data = self.buffer[range].to_vec();
        self.position = end;
        Ok(data)
    }

    fn get(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let mut req = transfer::request(&self.blob.url)?;
        req.headers.insert(
            "Range".into(),
            format!("bytes={offset}-{}", offset + length - 1),
        );
        for attempt in 0..RANGE_ATTEMPTS {
            let res = (|| -> Result<Vec<u8>> {
                let mut r = transfer::open(&req)?;
                if r.status != 206 && (offset != 0 || length != self.blob.size) {
                    return Err(Error::client("the store ignored a range request", 1));
                }
                client::read(&mut r, None)
            })();
            match res {
                Ok(data) if data.len() as u64 == length => {
                    self.fetched.fetch_add(data.len(), Ordering::Relaxed);
                    return Ok(data);
                }
                Ok(_) => {}
                Err(e) if e.class == "HttpError" => return Err(Error::client(format!("reading the fleet's run version: HTTP {} (run the command again to resume)", e.code), 1)),
                Err(e) if ["UrlError", "ConnectionError", "Timeout", "HttpProtocol"].iter().any(|class| multiplet_spec::errors::matches_category(&e.class, class)) => {
                    if attempt + 1 == RANGE_ATTEMPTS {
                        return Err(Error::client(format!("download interrupted: {} (run the command again to resume)", e.message), 1));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::client(
            "the store answered a short range (run the command again to resume)",
            1,
        ))
    }
}
impl Read for UrlFile {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let v = self
            .read_bytes(Some(out.len() as u64))
            .map_err(std::io::Error::other)?;
        out[..v.len()].copy_from_slice(&v);
        Ok(v.len())
    }
}
impl Seek for UrlFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let at = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
            SeekFrom::End(n) => self.blob.size.checked_add_signed(n),
        }.ok_or_else(|| std::io::Error::other(Error::new("Overflow", "position does not fit in u64")))?;
        self.position = at;
        Ok(at)
    }
}
// Reader passes its open file back to the provider for bounded reads and explicit
// close. Preserve the range count and typed failures across the std::io adapter,
// even when two handles read the same blob concurrently.
struct RemoteHandle {
    file: Arc<std::sync::Mutex<UrlFile>>,
    failure: Arc<std::sync::Mutex<Option<Error>>>,
}
impl RemoteHandle {
    fn preserve<T>(&self, result: std::io::Result<T>) -> std::io::Result<T> {
        if let Err(err) = &result {
            if let Some(cause) = err.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
                *self.failure.lock().unwrap() = Some(cause.clone());
            }
        }
        result
    }
}
impl Read for RemoteHandle {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.preserve(self.file.lock().unwrap().read(buf))
    }
}
impl Seek for RemoteHandle {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.preserve(self.file.lock().unwrap().seek(pos))
    }
}
pub struct Blobs {
    handles: std::sync::Mutex<std::collections::HashMap<usize, RemoteHandle>>,
    location: Location,
    fetched: Arc<AtomicUsize>,
}
enum Location {
    Local(PathBuf),
    Remote(HashMap<String, dataset::DownloadLink>),
}
pub type Reader = fmt::Reader<Blobs>;
impl fmt::OpenBlob for Blobs {
    fn open_blob(&self, sha: &str) -> multiplet_spec::Result<Box<dyn fmt::SeekRead>> {
        let short: String = sha.chars().take(12).collect();
        match &self.location {
            Location::Local(root) => {
                let path = root.join("blobs").join(sha);
                Ok(Box::new(fs::File::open(&path).map_err(
                    |x| multiplet_spec::inputs::file_error(x, &path),
                )?))
            }
            Location::Remote(blobs) => {
                let Some(blob) = blobs.get(sha) else {
                    return Err(multiplet_spec::Error::new(
                        "ClientError",
                        format!("the download plan names blob {short} without a URL"),
                    ));
                };
                let file = Arc::new(std::sync::Mutex::new(UrlFile::new(
                    BlobLocation {
                        url: blob.url.clone().ok_or_else(|| multiplet_spec::Error::new("InvalidType", "invalid blob URL"))?,
                        size: blob.size.as_ref().and_then(serde_json::Number::as_u64)
                            .ok_or_else(|| multiplet_spec::Error::new("InvalidValue", "invalid download byte count"))?,
                    },
                    self.fetched.clone(),
                )));
                let failure = Arc::new(std::sync::Mutex::new(None));
                let handle = Box::new(RemoteHandle {
                    file: file.clone(),
                    failure: failure.clone(),
                });
                self.handles.lock().unwrap().insert(
                    (&*handle as *const RemoteHandle) as usize,
                    RemoteHandle { file, failure },
                );
                Ok(handle)
            }
        }
    }
    fn read_blob(&self, file: &mut dyn fmt::SeekRead, size: u64) -> std::io::Result<Vec<u8>> {
        let key = file as *mut dyn fmt::SeekRead as *mut () as usize;
        let handle = self
            .handles
            .lock()
            .unwrap()
            .get(&key)
            .map(|h| (h.file.clone(), h.failure.clone()));
        if let Some((stream, failure)) = handle {
            return stream
                .lock()
                .unwrap()
                .read_bytes(Some(size))
                .map_err(|err| {
                    *failure.lock().unwrap() = Some(err.clone());
                    std::io::Error::other(err)
                });
        }
        let mut bytes = Vec::new();
        file.take(size)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    fn close_blob(&self, file: Box<dyn fmt::SeekRead>) -> multiplet_spec::Result<()> {
        let key = (&*file as *const dyn fmt::SeekRead) as *const () as usize;
        if let Some(handle) = self.handles.lock().unwrap().remove(&key) {
            if let Some(err) = handle.failure.lock().unwrap().take() {
                let kind = [
                    "ClientError",
                    "HttpError",
                    "InvalidValue",
                    "InvalidType",
                    "MissingKey",
                    "Overflow",
                    "UrlError",
                    "Timeout",
                    "ConnectionReset",
                    "IncompleteRead",
                    "BadHttpStatus",
                    "EncodingError",
                ]
                .into_iter()
                .find(|k| *k == err.class)
                .unwrap_or("IoError");
                return Err(multiplet_spec::Error::new(kind, err.message));
            }
        }
        Ok(())
    }
}
pub fn local_reader(root: &Path, manifest: Value) -> Result<Reader> {
    Ok(Reader::new(
        manifest,
        Blobs {
            handles: Default::default(),
            location: Location::Local(root.into()),
            fetched: Default::default(),
        },
        true,
    )?)
}
/// A reader of a run version's files, read by ranges from the store.
fn reader_of(blob: BlobLocation, digest: &str, blobs: HashMap<String, dataset::DownloadLink>, fetched: Arc<AtomicUsize>) -> Result<Reader> {
    let mut file = UrlFile::new(blob, Default::default());
    let data = file.read_bytes(None)?;
    let checked = (|| -> Result<Option<Value>> {
        let m = json::parse(&data)?;
        if digest != fmt::digest(&m) {
            return Ok(None);
        }
        Ok(Some(multiplet_spec::datasets::check(&m, false, None, None)?))
    })();
    let m = match checked {
        Ok(v) => v,
        Err(x)
            if matches!(
                x.class.as_str(),
                "InvalidValue" | "InvalidJson" | "SpecError" | "InvalidUtf8"
            ) =>
        {
            None
        }
        Err(x) => return Err(x),
    };
    let Some(m) = m else {
        return Err(Error::client(
            "the run version's manifest does not match its digest (run the command again)",
            1,
        ));
    };
    Ok(Reader::new(
        m,
        Blobs {
            handles: Default::default(),
            location: Location::Remote(blobs),
            fetched,
        },
        true,
    )?)
}
fn target(root: &Path, path: &Path) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut target = root.to_path_buf();
    for part in path.as_os_str().as_bytes().split(|&c| c == b'/') {
        if matches!(part, b"" | b"." | b"..") || part.contains(&0) {
            return Err(Error::client(
                format!("refusing unsafe file name {} in the run version", text::repr(path)),
                1,
            ));
        }
    }
    for part in path.components() {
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
// Registered fleet results can omit mtimes. Group just the newly written
// manifest entries by parent and best-effort restore their timestamps from `/files`.
fn restore_fleet_times(
    c: &Client,
    base: &str,
    source: Option<&str>,
    path: &str,
    root: &Path,
    missing: &[Value],
) -> Result<()> {
    let mut dirs = BTreeMap::<String, HashMap<String, (PathBuf, u64)>>::new();
    for entry in missing {
        if entry.get("kind").is_some_and(|kind| kind != "file") || !entry["mtime"].is_null() {
            continue;
        }
        let name = path_of(entry)?;
        let local = target(root, &multiplet_archive::restore::run_path(name))?;
        let size = json::key(entry, "size")?;
        let Some(size) = size.as_u64().or_else(|| size.as_bool().map(u64::from)) else {
            continue;
        };
        let remote = format!("{}/{name}", path.trim_end_matches('/'));
        let (dir, name) = remote.rsplit_once('/').unwrap();
        dirs.entry(dir.into())
            .or_default()
            .insert(name.into(), (local, size));
    }
    let single_target = path.rsplit_once('/');
    for (dir, mut files) in dirs {
        let visit = |files: &mut HashMap<String, (PathBuf, u64)>, item: transfer::RemoteEntry<'_>| -> Result<bool> {
            let Some((local, size)) = item.name.and_then(|name| files.remove(name)) else {
                return Ok(true);
            };
            if let Some(time) = item.file_mtime(size) {
                let _ = multiplet_archive::restore::utime(&local, &local, time, false);
            }
            Ok(!files.is_empty())
        };
        let list = |dir: &str, files: &mut _| {
            transfer::entries(
                c,
                base,
                if dir.is_empty() { "/" } else { dir },
                source,
                |item| visit(files, item),
            )
        };
        // For a single-file download the requested path is the file itself,
        // while a directory download has its manifest paths relative to it.
        if list(&dir, &mut files).is_err() {
            if let Some((parent, name)) = single_target {
                if dir == path && files.len() == 1 && files.contains_key(name) {
                    let _ = list(parent, &mut files);
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn cached_digest_matches(row: Option<&Value>, size: u64, time: i128, entry: &Value) -> Result<Option<bool>> {
    let Some([bytes, modified, digest, ..]) = row.and_then(Value::as_array).map(Vec::as_slice) else { return Ok(None) };
    if !dataset::matches_measurement(bytes, i128::from(size)) || !dataset::matches_measurement(modified, time) { return Ok(None); }
    Ok(Some(digest == json::key(entry, "sha256")?))
}

/// Download the files under a run version's prefix into `root`.
fn pull(
    id: &str,
    root: &Path,
    plan: DownloadPage,
    workers: usize,
) -> Result<Value> {
    let start = multiplet_kernel::clock::monotonic();
    config::mkdir(root, None)?;
    let fetched = Arc::new(AtomicUsize::new(0));
    let archive = plan.archive.ok_or_else(|| Error::new("MissingKey", "'archive'"))?;
    let prefix = plan.prefix.as_deref().ok_or_else(|| Error::new("MissingKey", "'prefix'"))?;
    let reader = reader_of(plan.manifest.ok_or_else(|| Error::new("MissingKey", "'manifest'"))?,
        plan.digest.as_deref().ok_or_else(|| Error::new("MissingKey", "'digest'"))?, plan.blobs, fetched.clone())?;
    let mut message = format!("downloading from the run version of the fleet's stop {}", json::display(&archive));
    if let Some(total) = plan.total {
        let count = |n: Option<u64>| n.map_or_else(|| "null".into(), |n| n.to_string());
        message.push_str(&format!(": {} file(s), {} bytes", count(total.files), count(total.bytes)));
    }
    progress(&message)?;
    let single = reader.entry(prefix)?;
    let entries = match &single {
        Some(single) => vec![single.clone()],
        None => reader.entries(prefix).collect::<multiplet_spec::Result<Vec<_>>>()?,
    };
    let mut files = vec![];
    let mut skipped = 0;
    for entry in entries {
        if entry.get("kind").is_some_and(|kind| !kind.as_str().is_some_and(|k| fmt::DATA_KINDS.contains(&k))) {
            skipped += 1;
            continue;
        }
        let path = path_of(&entry)?;
        let name = if single.is_some() {
            path.rsplit('/').next().unwrap().to_owned()
        } else {
            path.chars().skip(prefix.chars().count() + 1).collect()
        };
        let local = multiplet_archive::restore::run_path(&name);
        files.push((entry, local))
    }
    let mut cache = dataset::HashCache::open(root)?;
    // A name that is not UTF-8 has no key in the cache: it is hashed every time.
    let known = std::sync::Mutex::new(cache.section("files")?);
    let same_content = dataset::parallel(&files, dataset::HASH_WORKERS, |(entry, name)| {
        let path = target(root, name)?;
        let Ok(info) = fs::symlink_metadata(&path) else {
            return Ok(false);
        };
        if !info.is_file() || !dataset::matches_measurement(json::key(entry, "size")?, i128::from(info.len())) {
            return Ok(false);
        }
        let time = dataset::mtime(&info);
        if entry["kind"] == "sparse" {
            return Ok(dataset::matches_measurement(&entry["mtime"], time));
        }
        let name = name.to_str();
        if let Some(name) = name {
            let known = known.lock().unwrap();
            if let Some(matched) = cached_digest_matches(known.get(name), info.len(), time, entry)? {
                return Ok(matched);
            }
        }
        let hash = fmt::hash_file(&path, info.len() as usize)?;
        if let Some(name) = name {
            known.lock().unwrap().insert(name.to_owned(), json!([info.len(), time, hash.sha256, hash.pieces]));
        }
        Ok(*json::key(entry, "sha256")? == *hash.sha256)
    })?;
    let known = known.into_inner().unwrap();
    let total = files.iter().try_fold(0u64, |sum, (entry, _)| {
        let size = &entry["size"];
        let bytes = size.as_u64().or_else(|| (size.as_i64() == Some(0)).then_some(0))
            .ok_or_else(|| Error::new("InvalidValue", "archive file size exceeds u64"))?;
        sum.checked_add(bytes)
            .ok_or_else(|| Error::new("Overflow", "download byte count exceeds u64"))
    });
    let rename = single.as_ref().zip(files.first()).map(|(entry, (_, name))| -> Result<_> {
        Ok((path_of(entry)?.to_owned(), text::name(name)?.to_owned()))
    });
    let mut missing = Vec::new();
    let mut names = Vec::new();
    for ((entry, name), kept) in files.iter_mut().zip(same_content) {
        if !kept {
            missing.push(entry.take());
            names.push(name.as_path());
            continue;
        }
        if entry["kind"] != "sparse" {
            let p = target(root, name)?;
            let mode = plain_mode(dataset::mode_of(entry)?);
            if fs::symlink_metadata(&p)?.permissions().mode() & 0o777 != mode {
                dataset::chmod(&p, mode)?
            }
        }
    }
    let res = (|| {
        for name in &names {
            target(root, name)?;
        }
        let strip = if single.is_none() {
            prefix
        } else {
            prefix.rsplit_once('/').map_or("", |(p, _)| p)
        };
        let rename = rename.transpose()?.into_iter().collect();
        restore::materialize(&reader, root, &missing, strip, &rename, true, false, workers.max(1))?;
        for (entry, name) in missing.iter().zip(names) {
            if entry["kind"] == "sparse" || dataset::download_size(entry["size"].as_number())? > fmt::MAX_BLOB as u64 {
                continue;
            }
            let p = target(root, name)?;
            let info = fs::symlink_metadata(&p).map_err(|x| Error::io(x, &p))?;
            if let Some(name) = name.to_str() {
                known.insert(
                    name.to_owned(),
                    json!([info.len(), dataset::mtime(&info), json::key(entry, "sha256")?, Value::Null]),
                );
            }
        }
        Ok(())
    })();
    cache.save()?;
    res.map_err(|x: Error| {
        if x.class == "DataError" {
            Error::client(format!("{} (run the command again)", x.message), 1)
        } else {
            x
        }
    })?;
    if skipped > 0 {
        progress(&format!("{skipped} symlink(s) or special file(s) were not downloaded"),
        )?
    }
    let bytes = total?;
    Ok(json!({
        "fleet_id": id,
        "origin": "archive",
        "archive": archive,
        "files": files.len(),
        "bytes": bytes,
        "unchanged": files.len() - missing.len(),
        "written": missing.len(),
        "skipped": skipped,
        "downloaded_bytes": fetched.load(Ordering::Relaxed),
        "out": root.to_string_lossy(),
        "seconds": dataset::elapsed(start),
    }))
}
// A stopped fleet can be read from its run version. Older endpoints without
// registration support still provide a single export bundle.
pub(crate) fn download(
    c: &Client,
    id: String,
    path: Option<&str>,
    volume: Option<&str>,
    tar: bool,
    out: Option<PathBuf>,
    workers: usize,
) -> Result<Value> {
    let source = volume;
    let path = format!("/{}", path.unwrap_or("/").trim_matches('/'));
    let name = path.rsplit('/').next().unwrap();
    let default = if name.is_empty() {
        volume.filter(|name| !name.is_empty()).unwrap_or("files")
    } else {
        name
    };
    let out = out.as_deref().filter(|path| !path.as_os_str().is_empty());
    if tar {
        let default = format!("{default}.tar");
        let out = out.unwrap_or(Path::new(&default));
        let out = Path::new(text::utf8(out.as_os_str())?);
        return transfer::download(c, &id, out, source, Some(&path), true, true);
    }
    let out = out.unwrap_or(Path::new(default));
    let out = Path::new(text::utf8(out.as_os_str())?);
    if let Some(plan) = first_page(c, &id, source, &path, 21600.)? {
        return pull(&id, out, plan, workers);
    }
    let sidecar = out.join(".multiplet-pull/download.json");
    let rid = transfer::resume_request(&sidecar, &id, source, Some(&path), None)?;
    let view = match dataset::from_fleet(
        c,
        &id,
        source,
        (path != "/").then_some(path.as_str()),
        None,
        None,
        rid,
        21600.,
    ) {
        Err(x)
            if x.class == "ClientError"
                && (x.message.contains("body is {request_id, source?, path?}")
                    || x.message.contains("unexpected fields: dataset")) =>
        {
            progress("this endpoint cannot register a fleet's files as a dataset; downloading one bundle instead")?;
            config::unlink(&sidecar, true)?;
            for p in [sidecar.parent().unwrap(), out] {
                let _ = fs::remove_dir(p);
            }
            return transfer::download(c, &id, out, source, Some(&path), false, true);
        }
        v => v?,
    };
    let version = dataset::version_of(
        c,
        &format!("{}@{}", json::display(json::key(&view, "dataset")?), json::display(json::key(&view, "digest")?)),
    )?;
    let base = format!("/fleets/{}", quote(&id));
    let mut result = dataset::pull_version(c, version, out, workers, |entries| {
        restore_fleet_times(c, &base, source, &path, out, entries)
    })?;
    result["fleet_id"] = id.into();
    Ok(result)
}
