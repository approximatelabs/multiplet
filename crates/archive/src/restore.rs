//! Materialize a run version onto disk, the one way a version's entries become files
//! (a restore of a released run folder, ``multiplet archive pull``, a download, a dataset
//! seed). Files come back with their modes and modification times (a sparse entry with
//! its holes, a symlink as a link). What the archive adds (``.multiplet/``) is never
//! written unless asked. Nothing is written outside the destination, and a path is never
//! followed through a symlink. Work runs in threads: one blob's small files per task, or
//! one large file.
use crate::{layout, runfolder};
use multiplet_spec::datasets as fmt;
use crate::{is_int, key, truthy};
use multiplet_spec::{Error, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub const WORKERS: usize = 32;

/// Where a restore's file operations go. The real filesystem by default; test fakes map
/// paths into a sandbox and record each filesystem operation for assertions.
pub trait Host: Sync {
    /// The path the filesystem is asked for, for ``path``.
    fn path(&self, path: &Path) -> PathBuf {
        path.into()
    }
    /// Create `root` and any missing parent directories, succeeding if it already exists.
    fn mkdir(&self, root: &Path) -> Result<()> {
        fs::create_dir_all(self.path(root)).map_err(|e| os_error(e, root))
    }
    /// A file operation about to run (`open`, `chmod`, `symlink`), for a recorder.
    fn call(&self, _op: &str, _target: &Path, _args: &[&str]) -> Result<()> {
        Ok(())
    }
}

/// The real filesystem.
pub struct Direct;
impl Host for Direct {}

/// Intern an error class name as `&'static str` from a small, bounded set of known names.
pub fn class(name: &str) -> &'static str {
    use std::collections::HashSet;
    static NAMES: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let mut names = NAMES.lock().unwrap();
    let names = names.get_or_insert_with(HashSet::new);
    match names.get(name) {
        Some(known) => known,
        None => {
            let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
            names.insert(leaked);
            leaked
        }
    }
}

/// Build an archive data error (`DataError`).
fn archive_error(message: String) -> Error {
    Error::new("DataError", message)
}

/// Format an I/O error with its errno, message, and affected path.
pub(crate) fn os_error(e: std::io::Error, path: &Path) -> Error {
    let class = match e.kind() {
        std::io::ErrorKind::NotFound => "NotFound",
        std::io::ErrorKind::AlreadyExists => "AlreadyExists",
        std::io::ErrorKind::PermissionDenied => "PermissionDenied",
        std::io::ErrorKind::IsADirectory => "IsDirectory",
        std::io::ErrorKind::NotADirectory => "NotDirectory",
        _ => "IoError",
    };
    let errno = e.raw_os_error().unwrap_or(libc::EIO);
    let text = std::io::Error::from_raw_os_error(errno).to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    Error::new(class, format!("[Errno {errno}] {text}: {}", repr(path)))
}

/// Quote a path for display in error messages, escaping non-UTF-8 bytes safely.
fn repr(path: &Path) -> String {
    match path.to_str() {
        Some(t) => format!("'{}'", t.escape_debug()),
        None => format!("{:?}", path.as_os_str()),
    }
}

/// The filesystem path of a version path (packing writes a byte that
/// is not UTF-8 as ``\xHH``; this undoes it).
pub fn run_path(name: &str) -> PathBuf {
    use std::sync::LazyLock;
    static ESCAPED: LazyLock<regex::bytes::Regex> =
        LazyLock::new(|| regex::bytes::Regex::new(r"\\x([0-9a-f]{2})").unwrap());
    if !name.contains("\\x") {
        return name.into();
    }
    let bytes = ESCAPED.replace_all(name.as_bytes(), |m: &regex::bytes::Captures| {
        vec![u8::from_str_radix(std::str::from_utf8(&m[1]).unwrap(), 16).unwrap()]
    });
    std::ffi::OsString::from_vec(bytes.into_owned()).into()
}

/// ``root / rel`` with every parent a real directory inside
/// ``root`` (made as needed); refuses ``..``, absolute paths and a parent that is a symlink.
fn safe_target(host: &dyn Host, root: &Path, rel: &Path) -> Result<PathBuf> {
    let parts: Vec<Component> = rel.components().filter(|c| *c != Component::CurDir).collect();
    let bad = rel.as_os_str().as_bytes().starts_with(b"/")
        || parts.is_empty()
        || parts.iter().any(|p| !matches!(p, Component::Normal(_)));
    if bad {
        return Err(archive_error(format!("{}: not a relative path inside the destination", repr(rel))));
    }
    let mut folder = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        folder.push(part);
        let reachable = runfolder::short(&host.path(&folder)).map_err(|e| os_error(e, &folder))?;
        let info = match fs::symlink_metadata(&reachable.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o755).create(&reachable.path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(os_error(e, &folder)),
                }
                fs::symlink_metadata(&reachable.path)
            }
            other => other,
        }
        .map_err(|e| os_error(e, &folder))?;
        if !info.is_dir() {
            return Err(archive_error(format!("{}: {} is not a directory", repr(rel), folder.display())));
        }
    }
    folder.push(parts[parts.len() - 1]);
    Ok(folder)
}

/// A file at ``target`` removed (a directory there is an error).
fn replace(host: &dyn Host, target: &Path) -> Result<()> {
    let reachable = runfolder::short(&host.path(target)).map_err(|e| os_error(e, target))?;
    match fs::symlink_metadata(&reachable.path) {
        Ok(m) if m.is_dir() => Err(archive_error(format!("{}: a directory is in the way of a file", target.display()))),
        Ok(_) => fs::remove_file(&reachable.path).map_err(|e| os_error(e, target)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(os_error(e, target)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileTimestamp { pub secs: i64, pub nanos: u32 }

/// Nanoseconds on disk cover the full range of signed time_t seconds.
fn timestamp(value: &Value) -> Result<FileTimestamp> {
    let overflow = || Error::new("Overflow", "timestamp out of range for platform time_t");
    let nanos = match value {
        Value::Bool(b) => i128::from(*b),
        Value::Number(n) if !n.as_str().contains(['.', 'e', 'E']) => n.as_i128().ok_or_else(overflow)?,
        other => return Err(Error::new("InvalidType", format!("expected integer, got {}", crate::type_name(other)))),
    };
    Ok(FileTimestamp {
        secs: nanos.div_euclid(1_000_000_000).try_into().map_err(|_| overflow())?,
        nanos: nanos.rem_euclid(1_000_000_000) as _,
    })
}

pub fn utime(path: &Path, shown: &Path, time: FileTimestamp, follow: bool) -> Result<()> {
    let overflow = || Error::new("Overflow", "timestamp out of range for platform time_t");
    let ts = libc::timespec { tv_sec: time.secs.try_into().map_err(|_| overflow())?,
        tv_nsec: time.nanos.min(999_999_999).try_into().map_err(|_| overflow())? };
    let c = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::new("InvalidValue", "embedded null byte"))?;
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: c is a valid C string and the two timespecs outlive the call.
    if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [ts, ts].as_ptr(), flags) } != 0 {
        return Err(os_error(std::io::Error::last_os_error(), shown));
    }
    Ok(())
}

/// Options controlling how `materialize` writes entries.
pub struct Options<'a> {
    /// A folder of the version whose entries land at the root itself.
    pub strip: &'a str,
    /// ``{path: name}``: entries written under another name.
    pub rename: &'a BTreeMap<String, String>,
    /// Modification times restored.
    pub times: bool,
    /// The mode written for an entry's mode.
    pub mode: &'a (dyn Fn(&Value) -> Result<i64> + Sync),
    /// ``.multiplet/`` written too.
    pub keep_reserved: bool,
    pub workers: usize,
}

impl Default for Options<'_> {
    fn default() -> Self {
        static NONE: BTreeMap<String, String> = BTreeMap::new();
        Options { strip: "", rename: &NONE, times: true, mode: &|mode| mode.as_i64().or_else(|| mode.as_bool().map(i64::from))
            .map(|m| m & 0o1777).ok_or_else(|| Error::new("InvalidType", "invalid file mode")), keep_reserved: false, workers: WORKERS }
    }
}

/// ``{files, symlinks, bytes}`` written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub files: u64,
    pub symlinks: u64,
    pub bytes: u64,
}

/// Write ``entries`` of the version
/// ``reader`` reads into the folder ``root``: files (a sparse one with its holes) and
/// symlinks, with their modes and, with ``times``, their modification times. Whiteouts,
/// opaque folders and special files hold no data and are not written. Existing files at
/// those paths are replaced.
pub fn materialize<B: fmt::OpenBlob>(host: &dyn Host, reader: &fmt::Reader<B>, root: &Path, entries: &[Value], o: &Options) -> Result<Totals> {
    host.mkdir(root)?;
    let normalized = fmt::norm(o.strip);
    let prefix = match normalized.as_str() {
        "" => String::new(),
        p => format!("{p}/"),
    };
    let totals = Mutex::new(Totals::default());

    let target_of = |name: &str| -> Result<PathBuf> {
        if let Some(renamed) = o.rename.get(name) {
            return Ok(root.join(renamed));
        }
        safe_target(host, root, &run_path(&name[prefix.len()..]))
    };

    let mut files_by_blob: BTreeMap<usize, Vec<usize>> = Default::default();
    let (mut large, mut links) = (vec![], vec![]);
    for (index, e) in entries.iter().enumerate() {
        let name = entry_path(e)?;
        if (!o.keep_reserved && layout::reserved(name)) || (!prefix.is_empty() && !name.starts_with(&prefix)) {
            continue;
        }
        let kind = e.get("kind").and_then(Value::as_str).unwrap_or("file");
        if kind == "symlink" {
            links.push((name, e));
        } else if fmt::DATA_KINDS.contains(&kind) {
            let data = e["data"].as_array().map_or(&[][..], Vec::as_slice);
            let single = match data {
                [extent] if kind == "file" => Some(fmt::Extent::parse(extent, reader.blobs.len())?).filter(|x| x.length <= fmt::MERGE_SPAN as u64),
                _ => None,
            };
            if let Some(extent) = single {
                files_by_blob.entry(extent.blob).or_default().push(index);
            } else {
                large.push(index);
            }
        }
    }

    let write = |entry: &Value, chunks: &mut dyn Iterator<Item = Result<Vec<u8>>>| -> Result<()> {
        let path = entry_path(entry)?;
        let target = target_of(path)?;
        replace(host, &target)?;
        host.call("open", &target, &["x+b"])?;
        {
            let reachable = runfolder::short(&host.path(&target)).map_err(|err| os_error(err, &target))?;
            let mut out = fs::OpenOptions::new().read(true).write(true).create_new(true)
                .open(&reachable.path).map_err(|err| os_error(err, &target))?;
            if entry["kind"] == "sparse" {
                let mut input = fmt::ChunkReader::new(chunks);
                fmt::sparse_decode_with(|n| input.read(n), &mut out).map_err(|err| {
                    if err.kind == "SparseError" {
                        archive_error(format!("{path}: damaged sparse data: {}", err.message))
                    } else {
                        err
                    }
                })?;
            } else {
                write_chunks(chunks, &mut out, &target)?;
            }
        }
        let reachable = runfolder::short(&host.path(&target)).map_err(|err| os_error(err, &target))?;
        if let Some(mode) = entry.get("mode").filter(|m| !m.is_null()) {
            let mode = (o.mode)(mode)?;
            host.call("chmod", &target, &[&mode.to_string()])?;
            fs::set_permissions(&reachable.path, fs::Permissions::from_mode(mode as u32)).map_err(|err| os_error(err, &target))?;
        }
        if let Some(mtime) = entry.get("mtime").filter(|m| o.times && !m.is_null()) {
            utime(&reachable.path, &target, timestamp(mtime)?, true)?;
        }
        let mut t = totals.lock().unwrap();
        let size = entry["size"].as_u64().or_else(|| entry["size"].as_bool().map(u64::from)).unwrap_or(0);
        t.bytes = t.bytes.checked_add(size).ok_or_else(|| archive_error("restored byte count exceeds u64".into()))?;
        t.files += 1;
        Ok(())
    };

    enum Job {
        Blob(Vec<usize>),
        Large(usize),
    }
    let jobs: Vec<Job> = files_by_blob.into_values().map(Job::Blob).chain(large.into_iter().map(Job::Large)).collect();
    let run = |job: &Job| -> Result<()> {
        match job {
            Job::Blob(group) => {
                for pair in reader.contents(group.iter().map(|&index| entries[index].clone()).collect()) {
                    let (e, data) = pair?;
                    let mut chunks = data.filter(|d| !d.is_empty()).map(Ok).into_iter();
                    write(&e, &mut chunks)?;
                }
                Ok(())
            }
            Job::Large(index) => {
                let entry = &entries[*index];
                write(entry, &mut reader.chunks(entry, None))
            }
        }
    };
    // Every job runs to its end; the first failure in submission order is raised.
    let results: Vec<Mutex<Option<Result<()>>>> = jobs.iter().map(|_| Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..o.workers.max(1).min(jobs.len().max(1)) {
            scope.spawn(|| loop {
                let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(job) = jobs.get(n) else { break };
                *results[n].lock().unwrap() = Some(run(job));
            });
        }
    });
    for r in results {
        r.into_inner().unwrap().unwrap_or(Ok(()))?;
    }

    for (name, e) in links {
        let target = target_of(name)?;
        replace(host, &target)?;
        let reachable = runfolder::short(&host.path(&target)).map_err(|err| os_error(err, &target))?;
        let to = run_path(as_str(key(e, "target")?)?);
        host.call("symlink", &target, &[&to.to_string_lossy()])?;
        std::os::unix::fs::symlink(&to, &reachable.path).map_err(|err| os_error(err, &target))?;
        if let Some(mtime) = e.get("mtime").filter(|m| o.times && !m.is_null()) {
            utime(&reachable.path, &target, timestamp(mtime)?, false)?;
        }
        totals.lock().unwrap().symlinks += 1;
    }
    Ok(totals.into_inner().unwrap())
}

fn write_chunks(chunks: &mut dyn Iterator<Item = Result<Vec<u8>>>, out: &mut fs::File, target: &Path) -> Result<()> {
    for chunk in chunks {
        out.write_all(&chunk?).map_err(|e| os_error(e, target))?;
    }
    Ok(())
}

/// An entry's path (a MissingKey without one).
fn entry_path(e: &Value) -> Result<&str> {
    as_str(key(e, "path")?)
}

/// A text value, or the InvalidType of another.
fn as_str(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| Error::new("InvalidType", format!("expected str, got {}", crate::type_name(v))))
}

/// Sidecar tokens stand for the absolute path of the run and, when supplied,
/// the node root. A restore can leave a node token unchanged on a different machine.
struct Places {
    run: PathBuf,
    node: Option<PathBuf>,
}

impl Places {
    fn new(run: &Path, node: Option<&Path>) -> Result<Self> {
        fn absolute(path: &Path) -> Result<PathBuf> {
            let path = std::path::absolute(path).map_err(|e| os_error(e, path))?;
            let mut normalized = PathBuf::new();
            for part in path.components() {
                if part == Component::ParentDir {
                    normalized.pop();
                } else {
                    normalized.push(part.as_os_str());
                }
            }
            Ok(normalized)
        }
        Ok(Self { run: absolute(run)?, node: node.map(absolute).transpose()? })
    }

    fn path(&self, token: &str) -> Result<Option<&[u8]>> {
        let invalid = || archive_error(format!("invalid restore token {token:?}"));
        let key = token.strip_prefix('<').and_then(|s| s.strip_suffix('>')).ok_or_else(invalid)?;
        let host = match key.split_once('-') {
            Some((host, count)) if !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) => host,
            Some(_) => return Err(invalid()),
            None => key,
        };
        let path = match host {
            "run" => Some(self.run.as_path()),
            "node" => self.node.as_deref(),
            _ => return Err(invalid()),
        };
        Ok(path.map(|path| path.as_os_str().as_bytes()))
    }

    fn restored_size(&self, size: u64, tokens: Option<&Value>) -> Result<u64> {
        let mut bytes = i128::from(size);
        let invalid = || archive_error("restored file size is out of range".into());
        if let Some(tokens) = tokens.filter(|t| truthy(t)) {
            let tokens = tokens.as_object().ok_or_else(|| Error::new("MissingAttribute", "expected an object"))?;
            for (token, count) in tokens {
                if let Some(path) = self.path(token)? {
                    let count = count.as_u64().ok_or_else(invalid)?;
                    let delta = path.len() as i128 - token.len() as i128;
                    bytes = i128::from(count).checked_mul(delta).and_then(|n| bytes.checked_add(n)).ok_or_else(invalid)?;
                }
            }
        }
        bytes.try_into().map_err(|_| invalid())
    }

}

/// Files in a workspace that the node writes as control, not run data: a later write of
/// one says nothing about the run. The host's stop asks the runtime to pause by writing
/// `agents/control/pause.json`, and so may any later publication to a stopped fleet (a
/// deploy's maintenance did, to every fleet). Comparing it made every such fleet's release
/// fail forever, and its images stay mounted (thousands of loop devices on a node).
pub const NOT_RUN_DATA: &[&str] = &["agents/control/pause.json"];

/// Why `rel`, which cannot be listed (`listing`) or read, is not covered. A pack leaves
/// out what it cannot read and names it (`unreadable` of its run record), so saving again
/// is no remedy: `unreadable` tells these reasons from a change.
pub fn unreadable_reason(rel: &str, listing: bool, err: &std::io::Error) -> String {
    let detail = err.to_string();
    let detail = detail.split(" (os error").next().unwrap_or_default();
    format!("{rel}: cannot be {} to check it ({detail})", if listing { "listed" } else { "read" })
}

/// The problem `covered` gave is a path it could not list or read (`unreadable_reason`).
pub fn unreadable(problem: &str) -> bool {
    let Some(stated) = problem.strip_suffix(')').and_then(|p| p.rfind(" (").map(|at| &p[..at])) else { return false };
    stated.ends_with(": cannot be listed to check it") || stated.ends_with(": cannot be read to check it")
}

/// Compare existing run records against the version before the host removes its
/// local copy. What cannot be listed or read is not covered (`unreadable`).
pub fn covered<B: fmt::OpenBlob>(reader: &fmt::Reader<B>, root: &Path, prefixes: &[PathBuf], node_root: Option<&Path>) -> Result<(Vec<String>, Vec<PathBuf>, usize)> {
    use std::cell::RefCell;
    use std::os::unix::fs::MetadataExt;
    let restore = match reader.entry(layout::RESTORE)? {
        Some(entry) => multiplet_spec::json::parse(&reader.read(&entry, None)?)?,
        None => Value::Object(Default::default()),
    };
    let fields = |_v: &Value| Error::new("MissingAttribute", "expected an object");
    let sections = restore.as_object().ok_or_else(|| fields(&restore))?;
    let saved = |section: &str, path: &str| -> Result<Option<&Value>> {
        let Some(table) = sections.get(section).filter(|t| truthy(t)) else { return Ok(None) };
        Ok(table.as_object().ok_or_else(|| fields(table))?.get(path))
    };
    let places = Places::new(root, node_root)?;
    let problems = RefCell::new(Vec::new());
    let mut empty = Vec::new();
    let mut checked = 0;
    let relative = |path: &Path| {
        let path = path.strip_prefix(root).unwrap_or(path);
        runfolder::archive_name(if path.as_os_str().is_empty() { Path::new(".") } else { path })
    };
    let check = |path: &Path| -> Result<Option<String>> {
        let rel = relative(path);
        if NOT_RUN_DATA.contains(&rel.as_str()) {
            return Ok(None);
        }
        let stat = runfolder::short(path).and_then(|reachable| Ok((fs::symlink_metadata(&reachable.path)?, reachable)));
        let (info, reachable) = match stat {
            Ok(found) => found,
            Err(err) => return Ok(Some(unreadable_reason(&rel, false, &err))),
        };
        let entry = reader.entry(&rel)?;
        let kind = entry.as_ref().and_then(|e| e.get("kind").map_or(Some("file"), Value::as_str));
        if info.is_file() {
            let Some(entry) = &entry else {
                if let Err(err) = fs::File::open(&reachable.path) {
                    return Ok(Some(unreadable_reason(&rel, false, &err)));
                }
                return Ok(Some(format!("{rel}: not in the archive")));
            };
            let size = info.size();
            let archived_mtime = &entry["mtime"];
            let mtime = i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec());
            let in_date = archived_mtime.as_number().and_then(serde_json::Number::as_i128)
                .is_some_and(|saved| mtime.abs_diff(saved) <= 1_000_000);
            let data = kind.is_some_and(|kind| fmt::DATA_KINDS.contains(&kind));
            let same_size = data && (saved("replies", &rel)?.is_some_and(|value| is_int(value, size.into())) || {
                let archived = key(entry, "size")?.as_u64().ok_or_else(|| archive_error("invalid archive entry size".into()))?;
                size == places.restored_size(archived, saved("rewritten", &rel)?)?
            });
            if !same_size || !in_date {
                return Ok(Some(format!("{rel}: changed since the archive")));
            }
        } else if info.is_symlink() {
            let target = fs::read_link(&reachable.path).map_err(|e| os_error(e, path))?;
            if kind != Some("symlink") || run_path(as_str(key(entry.as_ref().unwrap_or(&Value::Null), "target")?)?) != target {
                return Ok(Some(format!("{rel}: symlink not in the archive")));
            }
        }
        Ok(None)
    };

    let failure = RefCell::new(None);
    let mut visit = |folder: &Path, dirs: &mut Vec<std::ffi::OsString>, names: &[std::ffi::OsString]| {
        if dirs.is_empty() && names.is_empty() {
            let rel = folder.strip_prefix(root).unwrap_or(folder);
            empty.push(if rel.as_os_str().is_empty() { PathBuf::from(".") } else { rel.to_owned() });
        }
        dirs.sort();
        let mut names: Vec<_> = names.iter().collect();
        names.sort();
        for name in names {
            checked += 1;
            match check(&folder.join(name)) {
                Ok(Some(problem)) => problems.borrow_mut().push(problem),
                Ok(None) => (),
                Err(err) => {
                    *failure.borrow_mut() = Some(err);
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
            }
            if problems.borrow().len() >= 20 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
        }
        Ok(())
    };
    let mut unlisted = |path: &Path, err: std::io::Error| {
        problems.borrow_mut().push(unreadable_reason(&relative(path), true, &err));
    };
    for prefix in prefixes {
        if prefix.components().any(|part| !matches!(part, Component::Normal(_) | Component::CurDir)) {
            return Err(archive_error(format!("{}: expected a run-relative record", prefix.display())));
        }
        let path = root.join(prefix);
        let reachable = match runfolder::short(&path) {
            Ok(reachable) => reachable,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(os_error(err, &path)),
        };
        let info = match fs::symlink_metadata(&reachable.path) {
            Ok(info) => info,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(os_error(err, &path)),
        };
        let walked = if info.is_dir() {
            runfolder::walk(&path, &mut unlisted, &mut visit)
        } else {
            let name = path.file_name().ok_or_else(|| archive_error("a record has no name".into()))?;
            visit(path.parent().unwrap_or(root), &mut Vec::new(), &[name.into()])
        };
        if let Some(err) = failure.borrow_mut().take() {
            return Err(err);
        }
        match walked {
            Ok(()) => (),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted && problems.borrow().len() >= 20 => break,
            Err(err) => return Err(os_error(err, &path)),
        }
    }
    Ok((problems.into_inner(), empty, checked))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(dir: &Path) -> fmt::Reader<fmt::LocalBlobs> {
        fmt::Reader::new(serde_json::json!({"blobs": [], "files": []}), fmt::local_blobs(dir), false).unwrap()
    }

    #[test]
    fn restore_strips_suid_and_sgid_while_preserving_permissions_and_sticky() {
        let mode = Options::default().mode;
        assert_eq!(mode(&0o104755.into()).unwrap(), 0o0755);
        assert_eq!(mode(&0o102755.into()).unwrap(), 0o0755);
        assert_eq!(mode(&0o106755.into()).unwrap(), 0o0755);
        assert_eq!(mode(&0o107755.into()).unwrap(), 0o1755);
        assert_eq!(mode(&0o101777.into()).unwrap(), 0o1777);

        let tmp = tempfile::tempdir().unwrap();
        let entries: Vec<Value> = serde_json::from_str(
            r#"[{"path": "suid-bin", "kind": "file", "mode": 3565, "size": 0, "data": []},
                {"path": "sticky-file", "kind": "file", "mode": 1005, "size": 0, "data": []}]"#,
        ).unwrap();
        let out = tmp.path().join("out");
        let totals = materialize(&Direct, &reader(tmp.path()), &out, &entries, &Options::default()).unwrap();
        assert_eq!(totals, Totals { files: 2, symlinks: 0, bytes: 0 });
        let suid_mode = fs::symlink_metadata(out.join("suid-bin")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(suid_mode, 0o0755, "SUID/SGID bits must be stripped, got {suid_mode:o}");
        let sticky_mode = fs::symlink_metadata(out.join("sticky-file")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(sticky_mode, 0o1755, "sticky bit should be preserved, got {sticky_mode:o}");
    }

    #[test]
    fn run_paths_decode_escaped_non_utf8_bytes() {
        assert_eq!(run_path(r"a\xff").as_os_str().as_bytes(), b"a\xff");
    }

    #[test]
    fn a_path_that_fails_with_eio_or_eacces_is_named_unreadable_not_changed() {
        let eio = std::io::Error::from_raw_os_error(libc::EIO);
        let reason = unreadable_reason("volumes/out/vms/rep-0006", true, &eio);
        assert_eq!(reason, "volumes/out/vms/rep-0006: cannot be listed to check it (Input/output error)");
        assert!(unreadable(&reason));
        let denied = unreadable_reason("a (b)", false, &std::io::Error::from_raw_os_error(libc::EACCES));
        assert_eq!(denied, "a (b): cannot be read to check it (Permission denied)");
        assert!(unreadable(&denied));
        // A changed file stays a change, whatever its name says.
        for problem in ["x: not in the archive", "x: cannot be read to check it: not in the archive", "x: changed since the archive"] {
            assert!(!unreadable(problem), "{problem}");
        }
    }

    #[test]
    fn every_name_comes_back_from_its_archive_name() {
        let names: [&[u8]; 9] = [
            br"a\x41", br"\x5c", b"\\\xff", br"a\x4", br"\\x41", b"a\\", br"a\xFF", b"\xff\\x41\xfe", br"plain \ name",
        ];
        for name in names {
            let path = Path::new(std::ffi::OsStr::from_bytes(name));
            let archived = runfolder::archive_name(path);
            assert_eq!(run_path(&archived).as_os_str().as_bytes(), name, "{archived}");
        }
        // A name without escape-like text is written as it is, as before.
        assert_eq!(runfolder::archive_name(Path::new(r"plain \ name")), r"plain \ name");
    }

    #[test]
    fn coverage_checks_a_file_prefix_and_an_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("record"), b"saved output").unwrap();
        fs::create_dir(tmp.path().join("empty")).unwrap();
        let (problems, empty, count) = covered(&reader(tmp.path()), tmp.path(), &["record".into(), "empty".into()], None).unwrap();
        assert_eq!(problems, ["record: not in the archive"]);
        assert_eq!(empty, [PathBuf::from("empty")]);
        assert_eq!(count, 1);
    }

    #[test]
    fn a_pause_request_written_after_the_archive_does_not_block_release() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("agents/control")).unwrap();
        fs::write(tmp.path().join("agents/control/pause.json"), b"{}").unwrap();
        fs::write(tmp.path().join("agents/log"), b"run output").unwrap();
        let (problems, _, count) = covered(&reader(tmp.path()), tmp.path(), &["agents".into()], None).unwrap();
        assert_eq!(problems, ["agents/log: not in the archive"]);
        assert_eq!(count, 2);
    }

    #[test]
    fn symlinks_are_written_with_their_times_and_reserved_paths_are_not() {
        let tmp = tempfile::tempdir().unwrap();
        let entries: Vec<Value> = serde_json::from_str(
            r#"[{"path": "vol/dir/link", "kind": "symlink", "target": "../a", "mtime": 13000000000},
                {"path": "vol/.multiplet", "kind": "symlink", "target": "x"},
                {"path": "other/link", "kind": "symlink", "target": "y"}]"#,
        ).unwrap();
        let out = tmp.path().join("out");
        let o = Options { strip: "vol", ..Options::default() };
        let totals = materialize(&Direct, &reader(tmp.path()), &out, &entries, &o).unwrap();
        assert_eq!(totals, Totals { files: 0, symlinks: 2, bytes: 0 });
        let link = out.join("dir/link");
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("../a"));
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::symlink_metadata(&link).unwrap().mtime(), 13);
        // Stripped of "vol/", ".multiplet" is at the destination root and still written
        // because the reserved-prefix check applies to the pre-strip version path "vol/.multiplet".
        assert!(fs::symlink_metadata(out.join(".multiplet")).is_ok());
        assert!(fs::symlink_metadata(out.join("other")).is_err());
    }

    #[test]
    fn a_path_out_of_the_destination_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let entries: Vec<Value> = serde_json::from_str(r#"[{"path": "../escape", "kind": "symlink", "target": "x"}]"#).unwrap();
        let e = materialize(&Direct, &reader(tmp.path()), &tmp.path().join("out"), &entries, &Options::default()).unwrap_err();
        assert_eq!(e.kind, "DataError");
        assert!(e.message.ends_with("not a relative path inside the destination"), "{}", e.message);
        assert!(fs::symlink_metadata(tmp.path().join("escape")).is_err());
    }
}
