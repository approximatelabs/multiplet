//! A tree below a trusted root read as this process: every component opened relative to
//! its parent with O_NOFOLLOW, and a file opened only once it is known to be a regular
//! file, so a link or device a guest planted is never followed or opened.
use crate::error::{Error, Kind, Result};
use serde::{Deserialize, Serialize};
use std::collections::BinaryHeap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn os_error(errno: i32, text: impl Into<String>) -> Error {
    Error { errno: Some(errno), ..Error::new(Kind::Io, text.into()) }
}

fn kind(mode: libc::mode_t) -> &'static str {
    match mode & libc::S_IFMT {
        libc::S_IFREG => "file",
        libc::S_IFDIR => "dir",
        libc::S_IFLNK => "symlink",
        _ => "other",
    }
}

fn openat(dir: RawFd, name: impl AsRef<OsStr>, flags: i32) -> Result<RawFd> {
    let name = name.as_ref();
    let c = CString::new(name.as_bytes()).map_err(|_| os_error(libc::EINVAL, "embedded null byte"))?;
    // SAFETY: dir is an open descriptor or AT_FDCWD; c is a valid C string.
    let fd = unsafe { libc::openat(dir, c.as_ptr(), flags) };
    if fd < 0 { Err(Error::last_os(Some(Path::new(name)))) } else { Ok(fd) }
}
fn close(fd: RawFd) {
    // SAFETY: fd was opened here and is closed once.
    unsafe { libc::close(fd) };
}

/// Regular file `name` of directory `dir` read-only, never following a
/// link and never opening anything else (NotRegular, EINVAL).
fn open_regular(dir: RawFd, name: impl AsRef<OsStr>) -> Result<File> {
    let name = name.as_ref();
    let path = openat(dir, name, libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)?;
    let result = (|| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: path is open; st is writable.
        if unsafe { libc::fstat(path, &mut st) } != 0 {
            return Err(Error::last_os(Some(Path::new(name))));
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Error::not_regular(kind(st.st_mode)));
        }
        let proc = format!("/proc/self/fd/{path}");
        let fd = openat(libc::AT_FDCWD, &proc, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY)?;
        // SAFETY: fd is a fresh descriptor owned by the File from here.
        Ok(unsafe { File::from_raw_fd(fd) })
    })();
    close(path);
    result
}

/// One regular file below `root`.
pub fn open_file(root: &Path, parts: &[&str]) -> Result<File> {
    if let Some(bad) = parts.iter().find(|n| matches!(**n, "" | "." | "..") || n.contains('/') || n.contains('\0')) {
        return Err(os_error(libc::EINVAL, format!("invalid path component {bad:?}")));
    }
    let Some((name, dirs)) = parts.split_last() else {
        return Err(Error::not_regular("dir"));
    };
    let root_text = root.to_str().ok_or_else(|| os_error(libc::EINVAL, "a root path is text"))?;
    let mut fd = openat(libc::AT_FDCWD, root_text, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)?;
    for dir in dirs {
        let next = openat(fd, dir, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        close(fd);
        fd = next?;
    }
    let file = open_regular(fd, name);
    close(fd);
    file
}

pub type Opened = std::sync::Arc<OwnedFd>;

/// One directory entry, `[name, mode, size, mtime_ns]` on the wire; the numbers are null
/// when the entry could not be stated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "EntryRow", into = "EntryRow")]
pub struct Entry {
    pub name: String,
    pub mode: Option<u32>,
    pub size: Option<i64>,
    pub mtime_ns: Option<i64>,
}
type EntryRow = (String, Option<u32>, Option<i64>, Option<i64>);
impl From<EntryRow> for Entry {
    fn from((name, mode, size, mtime_ns): EntryRow) -> Self {
        Self { name, mode, size, mtime_ns }
    }
}
impl From<Entry> for EntryRow {
    fn from(e: Entry) -> Self {
        (e.name, e.mode, e.size, e.mtime_ns)
    }
}
impl Entry {
    /// The file type bits of its mode (0 when it could not be stated).
    pub fn file_type(&self) -> u32 {
        self.mode.unwrap_or(0) & libc::S_IFMT
    }
}

/// A page of one directory. `entries` is None when the directory's mtime is the one the
/// caller already knew (nothing to read again).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub mtime_ns: i64,
    pub more: bool,
    pub entries: Option<Vec<Entry>>,
}

/// The lstat of one path; `target` is a symlink's text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stat {
    pub mode: u32,
    pub size: i64,
    pub mtime_ns: i64,
    #[serde(default)]
    pub target: Option<String>,
}

/// A directory to list: its path below the tree's root and the mtime the caller knows.
pub type Dir = (Vec<String>, Option<i64>);
/// One answer per directory asked; None when the page's budget left it unanswered.
pub type Listings = Vec<Result<Option<Listing>>>;

pub trait FileTree {
    fn listing(&self, dirs: &[Dir], after: Option<&str>, limit: Option<usize>) -> Result<Listings>;
    fn stat(&self, parts: &[String]) -> Result<Stat>;
    fn open(&self, paths: &[Vec<String>]) -> Result<Vec<Result<Opened>>>;
    fn open_file(&self, parts: &[String]) -> Result<Opened>;
}

// ---- LocalTree: listing, stat and open ----

/// Most entries one directory answers in one listing.
pub const MAX_ENTRIES: usize = 200_000;
const ENTRY_BYTES: i64 = 80;

/// A name as the listing shows it: bytes that are not UTF-8 appear as U+FFFD.
fn shown_name(points: &[u32]) -> String {
    points.iter().map(|&c| char::from_u32(c).unwrap_or('\u{fffd}')).collect()
}

/// A name's code points with each byte that is not UTF-8 as U+DC80..U+DCFF (surrogate
/// escapes), the order names are sorted in.
fn points(name: &[u8]) -> Vec<u32> {
    let mut out = vec![];
    for chunk in name.utf8_chunks() {
        out.extend(chunk.valid().chars().map(u32::from));
        out.extend(chunk.invalid().iter().map(|&b| 0xdc00 + u32::from(b)));
    }
    out
}

fn fstat(fd: RawFd, shown: &str) -> Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; st is writable.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(Error::last_os(Some(Path::new(shown))));
    }
    Ok(st)
}

fn lstatat(dir: RawFd, name: &[u8]) -> std::result::Result<libc::stat, i32> {
    let c = CString::new(name).map_err(|_| libc::EINVAL)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir is open, c is a valid C string, st is writable.
    if unsafe { libc::fstatat(dir, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
    }
    Ok(st)
}

fn mtime_ns(st: &libc::stat) -> i64 {
    st.st_mtime * 1_000_000_000 + st.st_mtime_nsec
}

/// A path of plain names (not empty, `.` or `..`, no `/` or NUL).
pub fn plain_names(parts: &[String]) -> Result<()> {
    match parts.iter().find(|s| matches!(s.as_str(), "" | "." | "..") || s.contains(['/', '\0'])) {
        Some(bad) => Err(Error::invalid(format!("invalid path component {bad:?}"))),
        None => Ok(()),
    }
}

/// Plain names as file names, or EINVAL for a bad component.
pub fn file_names(parts: &[String]) -> Result<Vec<OsString>> {
    plain_names(parts).map_err(|e| os_error(libc::EINVAL, e.to_string()))?;
    Ok(parts.iter().map(OsString::from).collect())
}

/// Directory descriptors below the root, reusing the common prefix of one directory's
/// path with the next.
pub struct Walker {
    root: RawFd,
    names: Vec<OsString>,
    fds: Vec<RawFd>,
}
impl Walker {
    fn dir(&mut self, parts: &[OsString]) -> Result<RawFd> {
        let common = self.names.len().min(parts.len());
        let mut keep = 0;
        while keep < common && self.names[keep] == parts[keep] {
            keep += 1;
        }
        while self.fds.len() > keep {
            close(self.fds.pop().unwrap());
            self.names.pop();
        }
        for name in &parts[keep..] {
            let parent = self.fds.last().copied().unwrap_or(self.root);
            let fd = openat(parent, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)?;
            self.fds.push(fd);
            self.names.push(name.clone());
        }
        Ok(self.fds.last().copied().unwrap_or(self.root))
    }
    fn close_all(&mut self) {
        while let Some(fd) = self.fds.pop() {
            close(fd);
        }
        self.names.clear();
    }
}

impl Drop for Walker {
    fn drop(&mut self) { self.close_all(); }
}

/// The page of directory `fd` after `after` (at most `limit` and MAX_ENTRIES), sorted by
/// code point (`points`), within `room` encoded bytes when given; and whether more follow
/// and the bytes it takes.
fn entries(fd: RawFd, after: Option<&[u32]>, limit: Option<usize>, room: Option<i64>) -> Result<(Vec<Entry>, bool, i64)> {
    let count = limit.filter(|l| *l > 0).unwrap_or(MAX_ENTRIES).min(MAX_ENTRIES);
    // Read the names through a fresh descriptor of the same directory.
    let dup = openat(fd, ".", libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)?;
    // SAFETY: dup is a fresh descriptor owned by the stream from here.
    let stream = unsafe { libc::fdopendir(dup) };
    if stream.is_null() {
        close(dup);
        return Err(Error::last_os(Some(Path::new("."))));
    }
    let mut names = BinaryHeap::new();
    let read_error = loop {
        // SAFETY: stream is a valid DIR*.
        let entry = unsafe {
            *libc::__errno_location() = 0;
            libc::readdir(stream)
        };
        if entry.is_null() {
            // readdir leaves errno clear at normal end of directory.
            break unsafe { *libc::__errno_location() };
        }
        // SAFETY: d_name is a NUL-terminated name inside the entry.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let key = points(name);
        if after.is_none_or(|a| key.as_slice() > a) {
            if names.len() <= count {
                names.push((key, name.to_vec()));
            } else if let Some(mut highest) = names.peek_mut() {
                if key < highest.0 {
                    *highest = (key, name.to_vec());
                }
            }
        }
    };
    // SAFETY: closes the stream and its descriptor once.
    unsafe { libc::closedir(stream) };
    if read_error != 0 {
        return Err(Error::errno(read_error, None));
    }
    let mut names = names.into_sorted_vec();
    let mut more = names.len() > count;
    names.truncate(count);
    let mut bytes = ENTRY_BYTES + names.iter().map(|(key, _)| ENTRY_BYTES + 2 + 12 * key.len() as i64).sum::<i64>();
    if let Some(room) = room.filter(|room| *room < bytes) {
        bytes = ENTRY_BYTES;
        let mut keep = 0;
        for (key, _) in &names {
            let quoted = serde_json::to_string(&shown_name(key)).unwrap_or_default();
            let cost = ENTRY_BYTES + quoted.len() as i64;
            if keep > 0 && bytes + cost > room { break; }
            bytes += cost;
            keep += 1;
        }
        more |= keep < names.len();
        names.truncate(keep);
    }
    let out = names.into_iter().map(|(key, name)| {
        let name_shown = shown_name(&key);
        match lstatat(fd, &name) {
            Ok(st) => Entry { name: name_shown, mode: Some(st.st_mode), size: Some(st.st_size), mtime_ns: Some(mtime_ns(&st)) },
            Err(_) => Entry { name: name_shown, mode: None, size: None, mtime_ns: None },
        }
    }).collect();
    Ok((out, more, bytes))
}

/// A tree below a trusted directory, read as this process, never following a link.
#[derive(Clone)]
pub struct LocalTree {
    pub root: std::path::PathBuf,
}

impl LocalTree {
    fn open_root(&self) -> Result<OwnedFd> {
        let fd = openat(libc::AT_FDCWD, &self.root, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)?;
        // SAFETY: this is a new descriptor, transferred to its sole owner.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

impl Walker {
    pub fn new(root: RawFd) -> Self {
        Self { root, names: vec![], fds: vec![] }
    }

    /// One answer per directory; past `budget` encoded bytes the rest are None (asked again).
    pub fn listing(
        &mut self,
        dirs: impl IntoIterator<Item = (Result<Vec<OsString>>, Option<i64>)>,
        after: Option<&str>,
        limit: Option<usize>,
        budget: Option<i64>,
    ) -> Listings {
        let after_key = after.map(|s| s.chars().map(u32::from).collect::<Vec<_>>());
        let mut used = 0;
        let mut out = vec![];
        for (parts, known) in dirs {
            if !out.is_empty() && budget.is_some_and(|budget| used >= budget) {
                out.push(Ok(None));
                continue;
            }
            let result = (|| {
                let fd = self.dir(&parts?)?;
                let mtime_ns = mtime_ns(&fstat(fd, ".")?);
                if known == Some(mtime_ns) {
                    return Ok(Some(Listing { mtime_ns, more: false, entries: None }));
                }
                let (entries, more, bytes) = entries(fd, after_key.as_deref(), limit, budget.map(|b| b - used))?;
                used += bytes;
                Ok(Some(Listing { mtime_ns, more, entries: Some(entries) }))
            })();
            if result.as_ref().is_err_and(|e: &Error| e.is_os()) {
                self.close_all();
            }
            out.push(result);
        }
        out
    }

    pub fn stat(&mut self, parts: &[OsString]) -> Result<Stat> {
        let stat = |st: &libc::stat, target| Stat { mode: st.st_mode, size: st.st_size, mtime_ns: mtime_ns(st), target };
        let Some((name, dirs)) = parts.split_last() else {
            return Ok(stat(&fstat(self.root, ".")?, None));
        };
        let fd = self.dir(dirs)?;
        let st = lstatat(fd, name.as_bytes()).map_err(|errno| Error::errno(errno, Some(Path::new(name))))?;
        let target = if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
            let c = CString::new(name.as_bytes()).map_err(|_| os_error(libc::EINVAL, "embedded null byte"))?;
            let mut buf = vec![0u8; 4096];
            // SAFETY: fd is open, c is a valid name, buf is writable for its length.
            let n = unsafe { libc::readlinkat(fd, c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 { return Err(Error::last_os(Some(Path::new(name)))); }
            Some(String::from_utf8_lossy(&buf[..n as usize]).into_owned())
        } else {
            None
        };
        Ok(stat(&st, target))
    }

    pub fn open_regular(&mut self, parts: &[OsString]) -> Result<OwnedFd> {
        let (name, dirs) = parts.split_last().ok_or_else(|| Error::not_regular("dir"))?;
        Ok(open_regular(self.dir(dirs)?, name)?.into())
    }
}

impl FileTree for LocalTree {
    fn listing(&self, dirs: &[Dir], after: Option<&str>, limit: Option<usize>) -> Result<Listings> {
        let root = self.open_root()?;
        let dirs = dirs.iter().map(|(parts, known)| (file_names(parts), *known));
        Ok(Walker::new(root.as_raw_fd()).listing(dirs, after, limit, None))
    }

    fn stat(&self, parts: &[String]) -> Result<Stat> {
        let parts = file_names(parts)?;
        let root = self.open_root()?;
        Walker::new(root.as_raw_fd()).stat(&parts)
    }

    fn open(&self, paths: &[Vec<String>]) -> Result<Vec<Result<Opened>>> {
        let root = self.open_root()?;
        let mut walker = Walker::new(root.as_raw_fd());
        Ok(paths.iter().map(|parts| {
            let parts = file_names(parts)?;
            let file = walker.open_regular(&parts).map(std::sync::Arc::new);
            if file.as_ref().is_err_and(|e| e.is_os()) {
                walker.close_all();
            }
            file
        }).collect())
    }

    fn open_file(&self, parts: &[String]) -> Result<Opened> {
        self.open(&[parts.to_vec()])?.into_iter().next().expect("one path, one answer")
    }
}

/// Every entry of directory `parts` in name order, page by page; the directory's IoError
/// ends it.
pub fn walk_entries<'a>(files: &'a dyn FileTree, parts: &[String]) -> Box<dyn Iterator<Item = Result<Entry>> + 'a> {
    let dir = vec![(parts.to_vec(), None)];
    let mut after: Option<String> = None;
    let mut page = vec![].into_iter();
    let mut done = false;
    Box::new(std::iter::from_fn(move || loop {
        if let Some(entry) = page.next() {
            return Some(Ok(entry));
        }
        if done {
            return None;
        }
        let listed = match files.listing(&dir, after.as_deref(), None).and_then(|mut r| r.remove(0)) {
            Ok(listed) => listed,
            Err(e) => { done = true; return Some(Err(e)); }
        };
        let (entries, more) = listed.map_or((vec![], false), |l| (l.entries.unwrap_or_default(), l.more));
        if !more || entries.is_empty() {
            done = true;
        } else {
            after = entries.last().map(|e| e.name.clone());
        }
        page = entries.into_iter();
    }))
}
