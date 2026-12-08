//! Bulk transfers on the node (node/api/SPEC.md "Bulk transfers"): bytes too big for
//! the node link move between this node and object storage by presigned URL; the
//! node holds no object-store credentials.
//!
//! **Pulls** (``POST /assets/{sha256}/pull``): fetch an asset from a presigned GET
//! into ``<state>/assets``, resuming a partial download (``.<sha256>.partial``), and
//! keep it only if its sha256 matches. One pull per digest runs at a time; a second
//! caller waits for it.
//!
//! **Exports**: pack a subtree of one of a fleet's writable volumes, or one of its saved run archives,
//! into one uncompressed tar (one file: the file itself) staged under ``<state>/exports/<export_id>/`` (the
//! sources are only read, never changed), then upload it part by part to the URLs
//! the control plane sends (``.../upload``). ``export.json`` records the state, the
//! bundle's size and sha256 and the ETag of every part sent, so after a restart the
//! control plane offers only the missing parts. The staged copy is removed when the
//! control plane says the object is complete and verified (``DELETE``), or after
//! ``STAGE_TTL_S``. A fleet has at most ``MAX_STAGED_PER_FLEET`` staged: a new one first
//! removes its oldest that no thread works on (a removed export is packed again when
//! asked for), so one tenant's exports never fill the node's state disk.
//!
//! A bundle is as large as its files' lengths, holes included: a guest's sparse file of
//! 500 GB uses none of its fleet's disk limit and would stage 500 GB of zeros on the node's
//! state disk, outside every quota. So an export of a volume has a size bound
//! (``limit``, from the fleet's disk limit: what its files can hold without holes) and
//! fails once the bundle passes it; the bundle is removed.
//!
//! Agent-written trees are read through the host service (guest_files: listed there,
//! and files opened there and passed back, up to guest_files::MAX_OPEN in one call), walked
//! without following links: symlinks, devices and FIFOs are left out (counted in
//! ``skipped``), and a file that
//! shrinks while it is read is padded so the tar stays well formed. Every file is 0644 in
//! the tar, except in a snapshot export, where a file with an executable bit is 0755 (a
//! dataset version records it).
//!
//! **Snapshots** (``snapshot``: a running fleet's results registered as a
//! dataset version). Packing a large tree takes minutes while agents keep writing, so the
//! tree is first cloned into the export's staging folder, file by file with ``FICLONE``
//! (XFS shares the blocks: nothing is copied and it takes seconds), and the clone is
//! packed and then removed. Each file is as it was at one instant (a clone is atomic
//! against writes to it); the files are taken one after another in one quick pass. Where
//! the filesystem cannot clone, the export packs the live tree as before and reports
//! ``snapshot: false``.

pub const STAGE_TTL_S: i64 = 604800;

pub const MAX_STAGED_PER_FLEET: i64 = 4;

pub const UPLOAD_WORKERS: i64 = 4;

// linux/fs.h: _IOW(0x94, 9, int)
pub const FICLONE: i64 = 1074041865;

use crate::{Error, Result};
use crate::guest_files::{FileTree, Opened};
use hostbase::filetree::{walk_entries, Entry};
use hostbase::system;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};
pub const MAX_PULL: i64 = 1024 * 1024 * 1024;
pub static EXPORT_ID: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\A[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\z").unwrap()
});
type Key = (OsString, String);
#[derive(Default)]
struct State {
    pulls: HashMap<Key, Arc<Mutex<()>>>,
    active: HashMap<Key, Activity>,
}
static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
pub fn transfer_error(msg: impl Into<String>) -> Error {
    Error::new("TransferError", msg.into())
}
pub fn pull_asset(root: &Path, sha: &str, url: &str, size: i64) -> kernel::Result<u64> {
    pull(&root.join("assets"), sha, url, size)
}

pub fn pull(target: &Path, sha: &str, url: &str, size: i64) -> kernel::Result<u64> {
    use kernel::Error;
    if !(0..=MAX_PULL).contains(&size) {
        return Err(Error::invalid(format!("size must be 0..{MAX_PULL}")));
    }
    if !crate::digest_hex(sha) {
        return Err(Error::invalid("the asset needs a lowercase SHA-256 digest"));
    }
    kernel::fs::mkdirs(target)?;
    let path = target.join(sha);
    let lock = STATE.lock().unwrap().pulls
        .entry((kernel::fs::normalize(target).into_os_string(), sha.into()))
        .or_default().clone();
    let _guard = lock.lock().unwrap();
    if path.is_file() {
        return fs::metadata(&path)
            .map(|stat| stat.len())
            .map_err(|err| Error::os(&err, Some(&path)));
    }
    let partial = target.join(format!(".{sha}.partial"));
    if size == 0 && !partial.exists() {
        File::create_new(&partial).map_err(|err| Error::os(&err, Some(&partial)))?;
    }
    let mut hash = Sha256::new();
    let got = crate::presigned::download(url, &partial, Some(size), crate::presigned::TIMEOUT_S,
        Some(&mut |bytes| Ok(hash.update(bytes)))).map_err(|err| {
        if crate::presigned::url_refused(&err) {
            err.context("the object store refused the download")
        } else if crate::presigned::is_store_error(&err) {
            err.context("download interrupted (resumable)")
        } else {
            err
        }
    })?;
    if got != size || format!("{:x}", hash.finalize()) != sha {
        match fs::remove_file(&partial) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(Error::os(&err, Some(&partial))),
        }
        return Err(Error::invalid("the downloaded bytes do not match their sha256"));
    }
    fs::rename(&partial, &path).map_err(|err| Error::os(&err, Some(&partial)))?;
    Ok(size as u64)
}
pub fn _dir(root: &Path, id: &str) -> Result<PathBuf> {
    if !EXPORT_ID.is_match(id) {
        return Err(transfer_error("export_id must be a lower-case UUID"));
    }
    Ok(kernel::fs::normalize(root.join("exports").join(id)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportState {
    Packing,
    Packed,
    Failed,
    Uploading,
    Interrupted,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ExportKind {
    Tar,
    File,
}

#[derive(Deserialize, Serialize)]
pub struct ExportRecord {
    pub export_id: String,
    pub fleet: String,
    pub state: ExportState,
    #[serde(default)]
    label: String,
    #[serde(default)]
    created_at: f64,
    #[serde(default)]
    parts: BTreeMap<u64, String>,
    #[serde(default, deserialize_with = "snapshot_value", skip_serializing_if = "Option::is_none")]
    snapshot: Option<Option<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<ExportKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    packed_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    part_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upload_error: Option<String>,
}

fn snapshot_value<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Option<bool>>, D::Error> {
    Option::<bool>::deserialize(d).map(Some)
}

#[derive(Serialize)]
pub struct ExportView {
    export_id: String,
    pub state: ExportState,
    kind: Option<ExportKind>,
    size: Option<u64>,
    sha256: Option<String>,
    pub error: Option<String>,
    skipped: Option<u64>,
    upload_error: Option<String>,
    parts: BTreeMap<u64, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<Option<bool>>,
}

pub fn _save(root: &Path, id: &str, record: &ExportRecord) -> Result<()> {
    Ok(kernel::fs::atomic_json(&_dir(root, id)?.join("export.json"), record)?)
}

fn record(root: &Path, id: &str) -> Result<Option<ExportRecord>> {
        match kernel::fs::read(&_dir(root, id)?.join("export.json")) {
            Err(err) if matches!(err.kind, kernel::Kind::Invalid | kernel::Kind::Io) => Ok(None),
            result => Ok(result?),
        }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Packing,
    Uploading,
    Removing,
}

struct Claim(Key);
impl Drop for Claim {
    fn drop(&mut self) {
        STATE.lock().unwrap_or_else(|p| p.into_inner()).active.remove(&self.0);
    }
}

fn key(root: &Path, id: &str) -> Key {
    (kernel::fs::normalize(root).into_os_string(), id.into())
}

pub fn status(root: &Path, id: &str, fleet: &str) -> Result<Option<ExportView>> {
    let active = STATE.lock().unwrap().active.get(&key(root, id)).copied();
    if active == Some(Activity::Removing) {
        return Ok(None);
    }
    let Some(record) = record(root, id)?.filter(|record| record.fleet == fleet) else {
        return Ok(None);
    };
    let state = match (record.state, active) {
        (_, Some(Activity::Packing)) => ExportState::Packing,
        (ExportState::Packed, Some(Activity::Uploading)) => ExportState::Uploading,
        (ExportState::Packing, None) => ExportState::Interrupted,
        (state, _) => state,
    };
    Ok(Some(ExportView {
        export_id: record.export_id,
        state,
        kind: record.kind,
        size: record.size,
        sha256: record.sha256,
        error: record.error,
        skipped: record.skipped,
        upload_error: record.upload_error,
        parts: record.parts,
        snapshot: record.snapshot,
    }))
}

fn directories(base: &Path) -> Result<impl Iterator<Item = Result<PathBuf>>> {
    Ok(fs::read_dir(base)
        .map_err(|e| Error::io(e, Some(base)))?
        .map(|e| e.map(|v| v.path()).map_err(|e| Error::io(e, None))))
}

fn folder_id(folder: &Path) -> Option<&str> {
    folder.file_name()?.to_str().filter(|name| EXPORT_ID.is_match(name))
}

/// Select oldest idle staged exports to evict so `fleet` stays within `MAX_STAGED_PER_FLEET`,
/// marking each chosen export `Activity::Removing` under `STATE.lock()` and returning their
/// `(Claim, PathBuf)` pairs so the caller deletes them AFTER dropping `STATE.lock()`.
fn plan_evictions(root: &Path, id: &str, fleet: &str, active: &mut HashMap<Key, Activity>) -> Result<Vec<(Claim, PathBuf)>> {
    let base = root.join("exports");
    let mut staged = Vec::new();
    if base.is_dir() {
        for folder in directories(&base)? {
            let folder = folder?;
            let Some(other) = folder_id(&folder).filter(|other| *other != id) else {
                continue;
            };
            let k = key(root, other);
            let activity = active.get(&k).copied();
            if activity == Some(Activity::Removing) {
                continue;
            }
            if let Some(record) = record(root, other)?.filter(|record| record.fleet == fleet) {
                staged.push((record.created_at, activity.is_some(), k, folder));
            }
        }
    }
    staged.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut evict = Vec::new();
    while staged.len() >= MAX_STAGED_PER_FLEET as usize {
        let Some(i) = staged.iter().position(|(_, is_active, _, _)| !is_active) else {
            return Err(transfer_error(format!("this fleet has {} exports being packed or uploaded", staged.len())));
        };
        let (_, _, k, folder) = staged.remove(i);
        active.insert(k.clone(), Activity::Removing);
        evict.push((Claim(k), folder));
    }
    Ok(evict)
}

pub fn remove(root: &Path, id: &str, fleet: &str) -> Result<bool> {
    let k = key(root, id);
    let folder = _dir(root, id)?;
    let _claim = {
        let mut state = STATE.lock().unwrap();
        if let Some(act) = state.active.get(&k).copied() {
            if act == Activity::Removing {
                return Ok(false);
            }
            return Err(transfer_error("the export is still being packed or uploaded"));
        }
        if record(root, id)?.is_none_or(|record| record.fleet != fleet) {
            return Ok(false);
        }
        state.active.insert(k.clone(), Activity::Removing);
        Claim(k)
    };
    rmtree(&folder);
    Ok(true)
}

pub fn sweep(root: &Path, now: f64) -> Result<()> {
    let base = root.join("exports");
    if !base.is_dir() {
        return Ok(());
    }
    let oldest = now - STAGE_TTL_S as f64;
    for folder in directories(&base)? {
        let folder = folder?;
        let claim = {
            let mut state = STATE.lock().unwrap();
            if let Some(id) = folder_id(&folder) {
                let k = key(root, id);
                if state.active.contains_key(&k) {
                    continue;
                }
                if record(root, id)?.is_some_and(|record| record.created_at >= oldest) {
                    continue;
                }
                state.active.insert(k.clone(), Activity::Removing);
                Some(Claim(k))
            } else {
                None
            }
        };
        rmtree(&folder);
        drop(claim);
    }
    Ok(())
}

struct Exact<'a> {
    fd: std::os::fd::BorrowedFd<'a>,
    left: u64,
}
impl Read for Exact<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        let len = self.left.min(data.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let n = unsafe { libc::read(self.fd.as_raw_fd(), data.as_mut_ptr().cast(), len) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = if n == 0 {
            // A live file may shrink after its size is captured.
            data[..len].fill(0);
            len
        } else {
            n as usize
        };
        self.left -= n as u64;
        Ok(n)
    }
}
pub struct _Hashing<W> {
    pub stream: W,
    pub digest: Sha256,
    pub size: u64,
    pub limit: Option<u64>,
}
impl<W: Write> _Hashing<W> {
    pub fn new(stream: W, limit: Option<u64>) -> Self {
        Self {
            stream,
            digest: Sha256::new(),
            size: 0,
            limit,
        }
    }
}

impl<W: Write> Write for _Hashing<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let size = self.size.saturating_add(data.len() as u64);
        if let Some(limit) = self.limit.filter(|limit| size > *limit) {
            return Err(io::Error::other(transfer_error(format!("the export is larger than its fleet's disk limit allows ({limit} bytes): files with holes are exported at their full length; export a smaller path"))));
        }
        let n = self.stream.write(data)?;
        self.size += n as u64;
        self.digest.update(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn bundle_error(err: io::Error) -> Error {
    if let Some(e) = err.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
        return e.clone();
    }
    Error::io(err, None)
}
fn fstat(fd: std::os::fd::BorrowedFd<'_>) -> Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let mut st = std::mem::MaybeUninit::uninit();
    if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } < 0 {
        return Err(Error::last_os(None));
    }
    Ok(unsafe { st.assume_init() })
}
fn copy_file(out: &mut impl Write, files: &dyn FileTree, parts: &[String]) -> Result<()> {
    use std::os::fd::AsFd;
    let file = files.open_file(parts)?;
    let fd = file.as_fd();
    let mut source = Exact { fd, left: fstat(fd)?.st_size as u64 };
    io::copy(&mut source, out).map_err(bundle_error)?;
    Ok(())
}

type Entries<'a> = Box<dyn Iterator<Item = kernel::Result<Entry>> + 'a>;
type Item = (Entry, Option<kernel::Result<Opened>>);
/// A directory's entries with its regular files opened in batches (up to MAX_OPEN at once).
struct Runs<'a> {
    entries: Entries<'a>,
    pending: std::collections::VecDeque<Item>,
}
impl<'a> Runs<'a> {
    fn new(entries: Entries<'a>) -> Self {
        Self { entries, pending: Default::default() }
    }
    fn next(&mut self, files: &dyn FileTree, parts: &[String]) -> Result<Option<Item>> {
        if let Some(x) = self.pending.pop_front() {
            return Ok(Some(x));
        }
        let mut run = vec![];
        let mut other = None;
        for entry in self.entries.by_ref() {
            let e = entry?;
            if e.file_type() != libc::S_IFREG {
                other = Some(e);
                break;
            }
            run.push(e);
            if run.len() >= crate::guest_files::MAX_OPEN {
                break;
            }
        }
        if !run.is_empty() {
            let paths: Vec<Vec<String>> = run.iter().map(|e| [parts, &[e.name.clone()]].concat()).collect();
            let opened = files.open(&paths)?;
            self.pending.extend(run.into_iter().zip(opened).map(|(e, fd)| (e, Some(fd))));
        }
        if let Some(e) = other {
            self.pending.push_back((e, None))
        }
        Ok(self.pending.pop_front())
    }
}
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub files: u64,
    pub skipped: u64,
}

fn joined(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}
/// Every entry below directory `parts`, depth first, each with its opened file and the
/// relative path of its directory (`prefix` at the top). A directory that cannot be listed
/// is skipped (counted).
fn tree_runs(
    files: &dyn FileTree,
    parts: &[String],
    prefix: &str,
    counts: &mut Counts,
    mut yield_item: impl FnMut(Entry, Option<Result<Opened>>, &str, &mut Counts) -> Result<()>,
) -> Result<()> {
    let mut stack = vec![(prefix.to_owned(), Runs::new(walk_entries(files, parts)))];
    let mut path = parts.to_vec();
    while let Some((prefix, runs)) = stack.last_mut() {
        let Some((entry, file)) = runs.next(files, &path)? else {
            stack.pop();
            path.pop();
            continue;
        };
        let file = file.map(|r| r.map_err(Error::from));
        if entry.file_type() == libc::S_IFDIR {
            path.push(entry.name.clone());
            let listed = walk_entries(files, &path).collect::<kernel::Result<Vec<_>>>();
            path.pop();
            let children = match listed {
                Err(e) => {
                    let e: Error = e.into();
                    if e.kind() != kernel::Kind::Unavailable && e.is_os() {
                        counts.skipped += 1;
                        continue;
                    }
                    return Err(e);
                }
                Ok(v) => v,
            };
            let rel = joined(prefix, &entry.name);
            path.push(entry.name.clone());
            yield_item(entry, file, prefix, counts)?;
            stack.push((rel, Runs::new(Box::new(children.into_iter().map(Ok)))));
        } else {
            yield_item(entry, file, prefix, counts)?;
        }
    }
    Ok(())
}
pub fn _add_tree(
    archive: &mut tar::Builder<impl Write>,
    files: &dyn FileTree,
    parts: &[String],
    prefix: &str,
    counts: &mut Counts,
    modes: bool,
) -> Result<()> {
    use std::os::fd::AsFd;
    tree_runs(files, parts, prefix, counts, |entry, file, prefix, counts| {
        let path = joined(prefix, &entry.name);
        let mut header = tar::Header::new_gnu();
        header.set_uid(0);
        header.set_gid(0);
        if entry.file_type() == libc::S_IFDIR {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
            header.set_size(0);
            let seconds = entry.mtime_ns.unwrap_or(0).div_euclid(1_000_000_000);
            if let Some(time) = crate::archives::tar_mtime(&mut header, seconds, 0) {
                archive.append_pax_extensions([("mtime", time.as_bytes())]).map_err(bundle_error)?;
            }
            archive.append_data(&mut header, path, io::empty()).map_err(bundle_error)?;
        } else if let Some(Ok(file)) = file {
            let fd = file.as_fd();
            let opened = fstat(fd)?;
            let size = opened.st_size as u64;
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(if modes && opened.st_mode & 0o111 != 0 { 0o755 } else { 0o644 });
            header.set_size(size);
            if let Some(time) = crate::archives::tar_mtime(&mut header, opened.st_mtime, 0) {
                archive.append_pax_extensions([("mtime", time.as_bytes())]).map_err(bundle_error)?;
            }
            archive.append_data(&mut header, path, Exact { fd, left: size }).map_err(bundle_error)?;
            counts.files += 1;
        } else {
            counts.skipped += 1
        }
        Ok(())
    })
}
fn ficlone(out: &File, source: std::os::fd::BorrowedFd<'_>) -> Result<()> {
        use std::os::fd::AsRawFd;
        if unsafe {
            libc::ioctl(
                out.as_raw_fd(),
                FICLONE as libc::c_ulong,
                source.as_raw_fd(),
            )
        } < 0
        {
            Err(Error::last_os(None))
        } else {
            Ok(())
        }
}
fn timestamp(ns: i64) -> libc::timespec {
    libc::timespec { tv_sec: ns.div_euclid(1_000_000_000), tv_nsec: ns.rem_euclid(1_000_000_000) }
}
pub fn _clone_tree(
    files: &dyn FileTree,
    parts: &[String],
    target: &Path,
    counts: &mut Counts,
) -> Result<()> {
    use std::os::{
        fd::{AsFd, AsRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, OpenOptionsExt},
        },
    };
    let mut made = vec![];
    tree_runs(files, parts, "", counts, |entry, file, rel, counts| {
        let here = target.join(rel);
        if entry.file_type() == libc::S_IFDIR {
            let p = here.join(&entry.name);
            fs::DirBuilder::new()
                .mode(0o755)
                .create(&p)
                .map_err(|e| Error::io(e, Some(&p)))?;
            made.push((p, entry.mtime_ns.unwrap_or(0)));
        } else if let Some(Ok(file)) = file {
            let fd = file.as_fd();
            let st = fstat(fd)?;
            let p = here.join(&entry.name);
            let out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if st.st_mode & 0o111 != 0 { 0o755 } else { 0o644 })
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&p)
                .map_err(|e| Error::io(e, Some(&p)))?;
            let copied = ficlone(&out, fd).and_then(|_| {
                let times = [
                    libc::timespec { tv_sec: st.st_atime, tv_nsec: st.st_atime_nsec },
                    libc::timespec { tv_sec: st.st_mtime, tv_nsec: st.st_mtime_nsec },
                ];
                if unsafe { libc::futimens(out.as_raw_fd(), times.as_ptr()) } < 0 {
                    Err(Error::last_os(None))
                } else {
                    Ok(())
                }
            });
            if let Err(e) = copied {
                if matches!(e.errno, Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOTTY | libc::ENOSYS)) {
                    return Err(Error::new("NoClone", e.to_string()));
                }
                return Err(e);
            }
        } else {
            counts.skipped += 1
        }
        Ok(())
    })?;
    for (p, mtime) in made.into_iter().rev() {
        let t = timestamp(mtime);
        let times = [t, t];
        let name = std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| Error::value("embedded null byte"))?;
        if unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) } < 0 {
            return Err(Error::last_os(Some(&p)));
        }
    }
    Ok(())
}

fn rmtree(path: &Path) {
    // Only remove real directories, never follow or delete a symlink.
    if fs::symlink_metadata(path).is_ok_and(|s| s.is_dir()) {
        let _ = fs::remove_dir_all(path);
    }
}
/// Run ``run`` on a thread of its own named ``name``; its error is printed.
pub fn spawn(name: String, run: Box<dyn FnOnce() -> Result<()> + Send>) -> Result<()> {
        std::thread::Builder::new()
            .name(name.clone())
            .spawn(move || {
                if let Err(e) = run() {
                    eprintln!("Exception in thread {name}: {}: {e}", e.class)
                }
            })
            .map(|_| ())
            .map_err(|_| Error::new("Runtime", "can't start new thread"))
}
fn snapshot(
    folder: &Path,
    files: &dyn FileTree,
    parts: &[String],
) -> Result<(Box<dyn FileTree + Send>, u64)> {
    use std::os::unix::fs::DirBuilderExt;
    let target = folder.join("snapshot");
    rmtree(&target);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&target)
        .map_err(|e| Error::io(e, Some(&target)))?;
    let mut counts = Counts::default();
    _clone_tree(files, parts, &target, &mut counts)?;
    Ok((Box::new(hostbase::filetree::LocalTree { root: target }), counts.skipped))
}

#[allow(clippy::too_many_arguments)]
pub fn start(
    root: &Path,
    id: &str,
    fleet: &str,
    files: Box<dyn FileTree + Send>,
    parts: &[String],
    name: Option<&str>,
    label: &str,
    snapshot: bool,
    limit: Option<u64>,
) -> Result<()> {
    start_with_hold(root, id, fleet, files, parts, name, label, snapshot, limit, None)
}

#[allow(clippy::too_many_arguments)]
pub fn start_with_hold(
    root: &Path,
    id: &str,
    fleet: &str,
    files: Box<dyn FileTree + Send>,
    parts: &[String],
    name: Option<&str>,
    label: &str,
    snapshot: bool,
    limit: Option<u64>,
    hold: Option<crate::run_storage::Reading>,
) -> Result<()> {
    let folder = _dir(root, id)?;
    let key = key(root, id);
    let evicted = {
        let mut state = STATE.lock().unwrap();
        if let Some(act) = state.active.get(&key).copied() {
            if act == Activity::Removing {
                return Err(transfer_error("export_id is being removed"));
            }
            return Ok(());
        }
        let previous = record(root, id)?;
        if previous.as_ref().is_some_and(|record| record.fleet != fleet) {
            return Err(transfer_error("export_id is in use"));
        }
        if previous.is_some_and(|record| record.state != ExportState::Packing) {
            return Ok(());
        }
        let evicted = plan_evictions(root, id, fleet, &mut state.active)?;
        state.active.insert(key.clone(), Activity::Packing);
        evicted
    };
    let claim = Claim(key);
    for (evict_claim, old_folder) in evicted {
        rmtree(&old_folder);
        drop(evict_claim);
    }
    kernel::fs::mkdirs(&folder)?;
    let record = ExportRecord {
        export_id: id.into(),
        fleet: fleet.into(),
        state: ExportState::Packing,
        label: label.into(),
        created_at: kernel::clock::wall_time(),
        parts: BTreeMap::new(),
        snapshot: (snapshot && name.is_none()).then_some(None),
        kind: None,
        size: None,
        sha256: None,
        error: None,
        skipped: None,
        files: None,
        packed_at: None,
        part_size: None,
        upload_error: None,
    };
    _save(root, id, &record)?;
    let worker = format!("export-pack-{}", &id[..8]);
    let (root, name) = (root.to_owned(), name.map(str::to_owned));
    let parts = parts.to_vec();
    spawn(worker, Box::new(move || {
        let _claim = claim;
        let _hold = hold;
        pack(&root, folder, record, files, parts, name.as_deref(), limit)
    }))
}

fn pack(
    root: &Path,
    folder: PathBuf,
    mut record: ExportRecord,
    mut files: Box<dyn FileTree + Send>,
    mut parts: Vec<String>,
    name: Option<&str>,
    limit: Option<u64>,
) -> Result<()> {
    let bundle = folder.join("bundle.tar");
    let mut counts = Counts::default();
    let result: Result<_> = (|| {
        if record.snapshot.is_some() {
            match snapshot(&folder, files.as_ref(), &parts) {
                Err(e) if e.class == "NoClone" => record.snapshot = Some(Some(false)),
                Err(e) => return Err(e),
                Ok((clone, skipped)) => {
                    files = clone;
                    parts.clear();
                    counts.skipped = skipped;
                    record.snapshot = Some(Some(true));
                }
            }
        }
        let raw = File::create(&bundle).map_err(|e| Error::io(e, Some(&bundle)))?;
        let mut out = _Hashing::new(std::io::BufWriter::new(&raw), limit);
        let kind = if let Some(name) = name {
            parts.push(name.into());
            copy_file(&mut out, files.as_ref(), &parts)?;
            counts.files = 1;
            ExportKind::File
        } else {
            let mut tar = tar::Builder::new(&mut out);
            _add_tree(&mut tar, files.as_ref(), &parts, "", &mut counts, record.snapshot.is_some())?;
            tar.finish().map_err(bundle_error)?;
            ExportKind::Tar
        };
        out.flush().map_err(bundle_error)?;
        kernel::fs::sync(&raw, false)?;
        Ok((out.size, format!("{:x}", out.digest.finalize()), kind))
    })();
    rmtree(&folder.join("snapshot"));
    let cleanup = match result {
        Ok((size, digest, kind)) => {
            record.state = ExportState::Packed;
            record.size = Some(size);
            record.sha256 = Some(digest);
            record.skipped = Some(counts.skipped);
            record.files = Some(counts.files);
            record.kind = Some(kind);
            record.packed_at = Some(kernel::clock::wall_time());
            Ok(())
        }
        Err(err) => {
            record.state = ExportState::Failed;
            record.error = Some(format!("packing failed: {err}"));
            system::unlink_missing_ok(&bundle)
        }
    };
    _save(root, &record.export_id, &record)?;
    cleanup
}

#[derive(Deserialize)]
pub struct UploadPart {
    pub part_number: u64,
    pub url: String,
}


pub fn upload(
    root: &Path,
    id: &str,
    fleet: &str,
    part_size: u64,
    parts: Vec<UploadPart>,
) -> Result<()> {
    let key = key(root, id);
    let (mut record, size) = {
        let mut state = STATE.lock().unwrap();
        let record = record(root, id)?.filter(|record| record.fleet == fleet)
            .ok_or_else(|| Error::from(kernel::Error::not_found("unknown export")))?;
        let size = record.size.filter(|_| record.state == ExportState::Packed)
            .ok_or_else(|| transfer_error("only a packed export can be uploaded"))?;
        if part_size == 0 || (part_size < crate::presigned::MIN_PART as u64 && part_size < size) {
            return Err(transfer_error("part_size is too small"));
        }
        let count = size.div_ceil(part_size).max(1);
        if parts.iter().any(|part| !(1..=count).contains(&part.part_number)) {
            return Err(transfer_error(format!("parts must be [{{part_number 1..{count}, url}}]")));
        }
        if let Some(act) = state.active.get(&key).copied() {
            if act == Activity::Removing {
                return Err(Error::from(kernel::Error::not_found("unknown export")));
            }
            return Ok(());
        }
        state.active.insert(key.clone(), Activity::Uploading);
        (record, size)
    };
    let claim = Claim(key);
    if record.part_size != Some(part_size) {
        record.part_size = Some(part_size);
        record.parts.clear();
        _save(root, id, &record)?;
    }
    let worker = format!("export-upload-{}", &id[..8]);
    let (root, id) = (root.to_owned(), id.to_owned());
    spawn(worker, Box::new(move || {
        let _claim = claim;
        upload_parts(&root, &id, size, part_size, &parts)
    }))
}

fn upload_parts(
    root: &Path,
    id: &str,
    size: u64,
    part_size: u64,
    parts: &[UploadPart],
) -> Result<()> {
    let bundle = _dir(root, id)?.join("bundle.tar");
    let save = Mutex::new(());
    let mut error = None;
    let result = crate::pool::ordered(
        parts,
        UPLOAD_WORKERS as usize,
        |part| {
            let offset = (part.part_number - 1) * part_size;
            let length = (size - offset).min(part_size);
            let (offset, length) = (offset as i64, length as i64);
            let etag = crate::presigned::put_part(&part.url, &bundle, offset, length, 300.0, None, None)?;
            let _guard = save.lock().unwrap();
            let mut record = record(root, id)?
                .ok_or_else(|| transfer_error("the export record is missing"))?;
            record.parts.insert(part.part_number, etag);
            _save(root, id, &record)
        },
        |result| {
            if let Err(err) = result {
                error = Some(err.to_string());
            }
        },
    );
    let mut record = record(root, id)?
        .ok_or_else(|| transfer_error("the export record is missing"))?;
    record.upload_error = error;
    _save(root, id, &record)?;
    result
}
