//! Reading a version: its entries (inline or in parts), a file's bytes and the batched
//! reads of many small files. Entries are the checked manifest's JSON objects.
use super::wire::{self, Blob, Part};
use super::{format, MERGE_GAP, MERGE_SPAN, RUN};
use crate::errors::{Error, Result};
use crate::inputs::sha as hex_digest;
use indexmap::IndexMap;
use num_bigint::BigInt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};

pub(super) fn data_error(msg: impl Into<String>) -> Error {
    Error::new("DataError", msg)
}
pub(super) fn os_error(e: io::Error) -> Error {
    Error::from_io(e)
}

pub trait SeekRead: Read + Seek + Send {}
impl<T: Read + Seek + Send> SeekRead for T {}

// A zstd stream read one frame at a time: a read returns what was produced up to the end
// of a frame. End of input can also return a partial result.
struct FrameReader<R> {
    source: io::BufReader<R>,
    context: zstd::zstd_safe::DCtx<'static>,
}
#[derive(Debug)]
struct FrameError(&'static str);
impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "zstd decompress error: {}", self.0)
    }
}
impl std::error::Error for FrameError {}
impl<R: Read> FrameReader<R> {
    fn new(reader: R) -> Self {
        Self {
            source: io::BufReader::with_capacity(zstd::zstd_safe::DCtx::in_size(), reader),
            context: zstd::zstd_safe::DCtx::create(),
        }
    }
}
impl<R: Read> Read for FrameReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::io::BufRead;
        use zstd::zstd_safe::{get_error_name, InBuffer, OutBuffer};
        let capacity = buf.len();
        let mut out = OutBuffer::around(buf);
        while out.pos() < capacity {
            let source = self.source.fill_buf()?;
            if source.is_empty() {
                break;
            }
            let mut incoming = InBuffer::around(source);
            let remaining = self
                .context
                .decompress_stream(&mut out, &mut incoming)
                .map_err(|code| io::Error::other(FrameError(get_error_name(code))))?;
            let read = incoming.pos();
            self.source.consume(read);
            if remaining == 0 && out.pos() > 0 {
                break;
            }
        }
        Ok(out.pos())
    }
}

fn entry_path(entry: &Value) -> &str {
    entry.get("path").and_then(Value::as_str).unwrap_or_default()
}

fn stored_error(e: io::Error, path: &str) -> Error {
    if e.get_ref().is_some_and(|cause| cause.is::<FrameError>()) {
        data_error(format!("{path}: its stored bytes are damaged ({e})"))
            .during(Error::new("ZstdError", e.to_string()), true)
    } else {
        os_error(e)
    }
}

/// Where a version's blobs come from.
pub trait OpenBlob: Send + Sync {
    fn open_blob(&self, sha: &str) -> Result<Box<dyn SeekRead>>;
    /// Up to `size` bytes from the current position (fewer only at the end).
    fn read_blob(&self, file: &mut dyn SeekRead, size: u64) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        file.take(size).read_to_end(&mut out)?;
        Ok(out)
    }
    fn close_blob(&self, file: Box<dyn SeekRead>) -> Result<()> {
        drop(file);
        Ok(())
    }
    fn decompressor<'a>(&self, source: Box<dyn Read + 'a>) -> io::Result<Box<dyn Read + 'a>> {
        Ok(decompressor(source))
    }
}
impl<B: OpenBlob + ?Sized> OpenBlob for Box<B> {
    fn open_blob(&self, sha: &str) -> Result<Box<dyn SeekRead>> {
        (**self).open_blob(sha)
    }
    fn read_blob(&self, file: &mut dyn SeekRead, size: u64) -> io::Result<Vec<u8>> {
        (**self).read_blob(file, size)
    }
    fn close_blob(&self, file: Box<dyn SeekRead>) -> Result<()> {
        (**self).close_blob(file)
    }
    fn decompressor<'a>(&self, source: Box<dyn Read + 'a>) -> io::Result<Box<dyn Read + 'a>> {
        (**self).decompressor(source)
    }
}
pub fn decompressor<'a>(source: Box<dyn Read + 'a>) -> Box<dyn Read + 'a> {
    Box::new(FrameReader::new(source))
}

/// An open blob, shared by the readers stacked on it and closed through its provider: on
/// `finish` (a close error replaces the result) or, ignoring a close error, when dropped.
struct Opened<'a, B: OpenBlob + ?Sized> {
    provider: &'a B,
    file: Option<SharedFile>,
}
#[derive(Clone)]
struct SharedFile(Rc<RefCell<Box<dyn SeekRead>>>);
impl Read for SharedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.borrow_mut().read(buf)
    }
}
impl<'a, B: OpenBlob + ?Sized> Opened<'a, B> {
    fn new(provider: &'a B, sha: &str) -> Result<Self> {
        let file = provider.open_blob(sha)?;
        Ok(Self { provider, file: Some(SharedFile(Rc::new(RefCell::new(file)))) })
    }
    fn shared(&self) -> SharedFile {
        self.file.clone().expect("an open blob")
    }
    fn seek(&self, offset: u64) -> Result<()> {
        self.shared().0.borrow_mut().seek(SeekFrom::Start(offset)).map(drop).map_err(os_error)
    }
    fn read(&self, size: u64) -> Result<Vec<u8>> {
        let file = self.shared();
        let mut file = file.0.borrow_mut();
        self.provider.read_blob(&mut **file, size).map_err(os_error)
    }
    fn take(&mut self) -> Option<Box<dyn SeekRead>> {
        let file = self.file.take()?;
        Rc::try_unwrap(file.0).ok().map(RefCell::into_inner)
    }
    fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        let closed = match self.take() {
            Some(file) => self.provider.close_blob(file),
            None => Ok(()),
        };
        match (result, closed) {
            (Err(previous), Err(close)) => Err(close.during(previous, false)),
            (_, Err(close)) => Err(close),
            (result, Ok(())) => result,
        }
    }
}
impl<B: OpenBlob + ?Sized> Drop for Opened<'_, B> {
    fn drop(&mut self) {
        if let Some(file) = self.take() {
            let _ = self.provider.close_blob(file);
        }
    }
}

/// At most `left` bytes of `f`.
pub struct Bounded<T> {
    pub f: T,
    pub left: u64,
}
impl<T: Read> Read for Bounded<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if n == 0 {
            return Ok(0);
        }
        let got = self.f.read(&mut buf[..n])?;
        self.left -= got as u64;
        Ok(got)
    }
}
pub(super) fn read_n(f: &mut dyn Read, n: usize) -> io::Result<Vec<u8>> {
    let mut data = vec![0; n];
    let size = f.read(&mut data)?;
    data.truncate(size);
    Ok(data)
}

/// One extent of an entry's data: `[blob, offset, length]` or `[blob, offset, length, "zstd"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub blob: usize,
    pub offset: u64,
    pub length: u64,
    pub zstd: bool,
}
impl serde::Serialize for Extent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if self.zstd {
            (self.blob, self.offset, self.length, super::ZSTD).serialize(serializer)
        } else {
            (self.blob, self.offset, self.length).serialize(serializer)
        }
    }
}

impl Extent {
    pub fn parse(value: &Value, blobs: usize) -> Result<Self> {
        let fields = value.as_array().map_or(&[][..], Vec::as_slice);
        if fields.len() < 3 {
            return Err(Error::new(
                "InvalidValue",
                format!("expected at least 3 elements, got {}", fields.len()),
            ));
        }
        let blob = fields[0].as_number().and_then(format::integer)
            .and_then(|n| i64::try_from(n).ok())
            .and_then(|n| if n < 0 { usize::try_from(n + blobs as i64).ok() } else { usize::try_from(n).ok() })
            .filter(|&n| n < blobs)
            .ok_or_else(|| Error::new("OutOfBounds", "index out of bounds"))?;
        let offset = fields[1].as_number().and_then(format::integer)
            .and_then(|n| i64::try_from(n).ok())
            .ok_or_else(|| Error::new("InvalidValue", "offset out of range for i64"))?;
        let offset = u64::try_from(offset).map_err(|_| Error::new("IoError", "[Errno 22] Invalid argument"))?;
        let length = match fields[2].as_number().and_then(format::integer) {
            Some(n) if n.sign() == num_bigint::Sign::Minus => return Err(data_error("an extent has a negative length")),
            Some(n) => u64::try_from(&n).unwrap_or(u64::MAX),
            None => 0,
        };
        Ok(Self { blob, offset, length, zstd: fields.len() > 3 })
    }
}
fn extents(entry: &Value) -> &[Value] {
    entry.get("data").and_then(Value::as_array).map_or(&[][..], Vec::as_slice)
}

/// The decoded bytes of one extent read whole.
pub fn decode_extent(data: &[u8], zstd: bool) -> Result<Vec<u8>> {
    if !zstd {
        return Ok(data.into());
    }
    let mut decoded = Vec::new();
    let mut reader = FrameReader::new(data);
    loop {
        let chunk = read_n(&mut reader, 1 << 20).map_err(|e| {
            data_error(format!("a zstd frame is damaged: {e}")).during(Error::new("ZstdError", e.to_string()), true)
        })?;
        if chunk.is_empty() {
            return Ok(decoded);
        }
        decoded.extend(chunk);
    }
}

/// A path as entries name it: surrounding slashes dropped, `.` the root (""). White space
/// is part of a name (a file name may begin or end with a space or a newline): trimming
/// it made such a file impossible to find in its own version.
pub fn norm(path: &str) -> String {
    let clean = path.trim_matches('/');
    if clean == "." { String::new() } else { clean.to_string() }
}

pub const PART_CACHE: usize = 32;
enum EntryTable {
    Inline(Arc<Vec<Value>>),
    Parts(Vec<Part>),
}

pub struct Reader<B: OpenBlob> {
    pub open_blob: B,
    pub check_files: bool,
    pub blobs: Vec<Blob>,
    pub run: bool,
    table: EntryTable,
    parts: Mutex<IndexMap<usize, Arc<Vec<Value>>>>,
    parts_loading: Mutex<HashMap<usize, Arc<Mutex<()>>>>,
}

impl<B: OpenBlob> Reader<B> {
    /// The reader of a checked manifest (`check`).
    pub fn new(manifest: Value, open_blob: B, check_files: bool) -> Result<Self> {
        let Value::Object(mut fields) = manifest else {
            return Err(Error::new("InvalidType", "a manifest is a mapping"));
        };
        let blobs = Blob::table(fields.get("blobs").ok_or_else(|| Error::new("MissingKey", "'blobs'"))?)?;
        let run = fields.get("kind").is_some_and(|kind| kind == RUN);
        let table = match fields.remove("files") {
            Some(Value::Array(files)) => EntryTable::Inline(Arc::new(files)),
            Some(_) => return Err(Error::new("InvalidType", "manifest files must be a list")),
            None => EntryTable::Parts(wire::parts(fields.get("parts").ok_or_else(|| Error::new("MissingKey", "'parts'"))?)?),
        };
        Ok(Self {
            open_blob,
            check_files,
            blobs,
            run,
            table,
            parts: Default::default(),
            parts_loading: Default::default(),
        })
    }

    pub fn map_open_blob<C: OpenBlob>(self, map: impl FnOnce(B) -> C) -> Reader<C> {
        Reader {
            open_blob: map(self.open_blob),
            check_files: self.check_files,
            blobs: self.blobs,
            run: self.run,
            table: self.table,
            parts: self.parts,
            parts_loading: self.parts_loading,
        }
    }

    /// The entries of part `index`, read, verified and checked (the last few are cached).
    pub fn part(&self, index: usize) -> Result<Arc<Vec<Value>>> {
        {
            let mut parts = self.parts.lock().unwrap();
            if let Some(entries) = parts.shift_remove(&index) {
                parts.insert(index, entries.clone());
                return Ok(entries);
            }
        }
        let EntryTable::Parts(records) = &self.table else {
            return Err(data_error("this version has no parts"));
        };
        let p = records.get(index).ok_or_else(|| Error::new("OutOfBounds", "index out of bounds"))?;
        let part_lock = {
            let mut loading = self.parts_loading.lock().unwrap();
            Arc::clone(loading.entry(index).or_insert_with(|| Arc::new(Mutex::new(()))))
        };
        struct LoadingGuard<'a>(&'a Mutex<HashMap<usize, Arc<Mutex<()>>>>, usize, Arc<Mutex<()>>);
        impl Drop for LoadingGuard<'_> {
            fn drop(&mut self) {
                let mut loading = self.0.lock().unwrap();
                if loading.get(&self.1).is_some_and(|e| Arc::ptr_eq(e, &self.2) && Arc::strong_count(e) <= 2) {
                    loading.remove(&self.1);
                }
            }
        }
        let guard = LoadingGuard(&self.parts_loading, index, part_lock);
        let _one = guard.2.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut parts = self.parts.lock().unwrap();
            if let Some(entries) = parts.shift_remove(&index) {
                parts.insert(index, entries.clone());
                return Ok(entries);
            }
        }
        let size = p.size.as_str();
        let count = size.parse::<i64>().ok().filter(|_| size.parse::<isize>().is_ok());
        let count = count.ok_or_else(|| Error::new("Overflow", "size out of range for isize"))?;
        let data = {
            let handle = Opened::new(&self.open_blob, &p.sha256)?;
            let read = handle.read(u64::try_from(count).unwrap_or(u64::MAX));
            handle.finish(read)?
        };
        if data.len().to_string() != size || hex_digest(&data) != p.sha256 {
            return Err(data_error(format!("part {index} of the version does not match its sha256")));
        }
        let decoded = decode_extent(&data, true)?;
        let entries = crate::json::parse(&decoded)
            .and_then(|entries| format::check_part(p, &format!("parts[{index}]"), &entries, self.run, &self.blobs))
            .map(Arc::new)
            .map_err(|e| {
                if e.matches_category("InvalidValue") || e.matches_category("SpecError") {
                    data_error(format!("part {index} of the version is malformed: {e}")).during(e, true)
                } else {
                    e
                }
            })?;
        let mut cache = self.parts.lock().unwrap();
        cache.shift_remove(&index);
        cache.insert(index, entries.clone());
        while cache.len() > PART_CACHE {
            cache.shift_remove_index(0);
        }
        Ok(entries)
    }

    /// The parts that can hold paths from `low` up to (not including) `high`.
    fn span(&self, low: &str, high: Option<&str>) -> Vec<Option<usize>> {
        let EntryTable::Parts(records) = &self.table else {
            return vec![None];
        };
        let first = records.partition_point(|r| r.from.as_str() <= low).saturating_sub(1);
        let last = match high {
            None => records.len(),
            Some(high) => records.partition_point(|r| r.from.as_str() < high),
        };
        (first..last.max(first + 1)).map(Some).collect()
    }
    fn entries_of(&self, index: Option<usize>) -> Result<Arc<Vec<Value>>> {
        match (&self.table, index) {
            (EntryTable::Inline(files), None) => Ok(files.clone()),
            (_, Some(index)) => self.part(index),
            _ => Err(data_error("this version requires a part index")),
        }
    }
    fn lower_bound(entries: &[Value], path: &str) -> usize {
        entries.partition_point(|e| entry_path(e) < path)
    }

    /// The entries at and below `prefix` (every entry for ""), in path order.
    pub fn entries(&self, prefix: &str) -> Entries<'_, B> {
        let prefix = norm(prefix);
        let high = (!prefix.is_empty()).then(|| format!("{prefix}0"));
        let parts = self.span(&prefix, high.as_deref());
        Entries { reader: self, child: format!("{prefix}/"), prefix, high, parts: parts.into_iter(), current: None, done: false }
    }

    /// The entry at `path`, if there is one.
    pub fn entry(&self, path: &str) -> Result<Option<Value>> {
        let path = norm(path);
        if path.is_empty() {
            return Ok(None);
        }
        for index in self.span(&path, Some(&format!("{path}\0"))) {
            let entries = self.entries_of(index)?;
            let at = Self::lower_bound(&entries, &path);
            if let Some(e) = entries.get(at) {
                if entry_path(e) == path {
                    return Ok(Some(e.clone()));
                }
            }
        }
        Ok(None)
    }

    pub fn require(&self, path: &str) -> Result<Value> {
        match self.entry(path)? {
            Some(entry) => Ok(entry),
            None => {
                let path = norm(path);
                let shown = if path.is_empty() { "/" } else { &path };
                Err(data_error(format!("no such file in the version: {shown}")))
            }
        }
    }

    /// The entry at `path`, or the directory there: `{path, kind: "dir", size, files}`.
    pub fn stat(&self, path: &str) -> Result<Option<Value>> {
        if let Some(file) = self.entry(path)? {
            return Ok(Some(file));
        }
        let path = norm(path);
        let mut count = 0usize;
        let mut size = BigInt::default();
        for e in self.entries(&path) {
            size += size_of(&e?);
            count += 1;
        }
        Ok((count != 0 || path.is_empty()).then(|| {
            serde_json::json!({"path": path, "kind": "dir", "size": crate::json::number(&size), "files": count})
        }))
    }

    /// What is directly in the directory `path`: its entries (with `name`, and `kind`) and
    /// subdirectories (`{path, name, kind: "dir", size, files}`, `opaque` when an opaque
    /// entry stands for it), sorted by name.
    pub fn children(&self, path: &str) -> Result<Vec<Value>> {
        let path = norm(path);
        let base = if path.is_empty() { 0 } else { path.len() + 1 };
        struct Directory {
            path: String,
            size: BigInt,
            files: u64,
        }
        let mut children = BTreeMap::new();
        let mut dirs = BTreeMap::new();
        for e in self.entries(&path) {
            let e = e?;
            let p = entry_path(&e);
            if p == path {
                continue;
            }
            let rest = &p[base..];
            if let Some(end) = rest.find('/') {
                let dir = dirs.entry(rest[..end].to_string()).or_insert_with(|| Directory {
                    path: p[..base + end].into(), size: BigInt::default(), files: 0,
                });
                dir.files += 1;
                dir.size += size_of(&e);
            } else {
                let name = rest.to_string();
                let kind = e.get("kind").cloned().unwrap_or_else(|| "file".into());
                let Value::Object(mut leaf) = e else { unreachable!("an entry is a mapping") };
                leaf.insert("name".into(), name.clone().into());
                leaf.insert("kind".into(), kind);
                children.insert(name, Value::Object(leaf));
            }
        }
        for (name, Directory { path, size, files }) in dirs {
            let mut dir = serde_json::json!({"path": path, "name": name, "kind": "dir", "size": crate::json::number(&size), "files": files});
            if children.get(&name).is_some_and(|leaf| leaf["kind"] == "opaque") {
                dir["opaque"] = true.into();
            }
            children.insert(name, dir);
        }
        Ok(children.into_values().collect())
    }

    fn blob(&self, index: usize) -> &str {
        &self.blobs[index].sha256
    }

    /// The bytes of `entry` in chunks, at most `limit` bytes. Read whole, they are checked
    /// against the entry's sha256 (when the reader checks files).
    pub fn chunks(&self, entry: &Value, limit: Option<u64>) -> Chunks<'_, B> {
        Chunks {
            reader: self,
            path: entry_path(entry).to_owned(),
            digest: entry.get("sha256").map(|v| v.as_str().unwrap_or_default().to_owned()),
            extents: extents(entry).to_vec().into_iter(),
            current: None,
            sha: Sha256::new(),
            whole: limit.is_none(),
            left: limit,
            done: false,
        }
    }

    pub fn read(&self, entry: &Value, limit: Option<u64>) -> Result<Vec<u8>> {
        let mut out = vec![];
        for chunk in self.chunks(entry, limit) {
            out.extend(chunk?)
        }
        Ok(out)
    }

    /// The bytes of the file at `path`.
    pub fn read_path(&self, path: &str, limit: Option<u64>) -> Result<Vec<u8>> {
        self.read(&self.require(path)?, limit)
    }

    pub fn copy(&self, entry: &Value, out: &mut impl Write) -> Result<()> {
        for chunk in self.chunks(entry, None) {
            out.write_all(&chunk?).map_err(os_error)?;
        }
        Ok(())
    }

    /// `length` bytes of `entry` from `offset` (fewer at its end).
    pub fn read_range(&self, entry: &Value, offset: u64, length: u64) -> Result<Vec<u8>> {
        let mut out = vec![];
        let mut at = 0u64;
        let end = offset.saturating_add(length);
        for ext in extents(entry) {
            let ext = Extent::parse(ext, self.blobs.len())?;
            if at >= end {
                break;
            }
            let handle = Opened::new(&self.open_blob, self.blob(ext.blob))?;
            let result = (|| {
                handle.seek(ext.offset)?;
                if !ext.zstd {
                    let skip = offset.saturating_sub(at).min(ext.length);
                    if skip < ext.length {
                        handle.seek(ext.offset + skip)?;
                        let n = (end - at - skip).min(ext.length - skip);
                        if n > 0 {
                            out.extend(handle.read(n)?);
                        }
                    }
                    at += ext.length;
                    return Ok(());
                }
                let head = handle.read(ext.length.min(18))?;
                if let Ok(Some(known)) = zstd::zstd_safe::get_frame_content_size(&head) {
                    if at.saturating_add(known) <= offset {
                        at += known;
                        return Ok(());
                    }
                }
                handle.seek(ext.offset)?;
                let mut reader = self
                    .open_blob
                    .decompressor(Box::new(Bounded { f: handle.shared(), left: ext.length }))
                    .map_err(os_error)?;
                while at < end {
                    let data = read_n(&mut reader, 1 << 20).map_err(|e| stored_error(e, entry_path(entry)))?;
                    if data.is_empty() {
                        break;
                    }
                    let n = data.len() as u64;
                    let lo = offset.saturating_sub(at).min(n) as usize;
                    let hi = (end - at).min(n) as usize;
                    if hi > lo {
                        out.extend(&data[lo..hi])
                    }
                    at += n
                }
                Ok(())
            })();
            handle.finish(result)?;
        }
        Ok(out)
    }

    /// The bytes of many entries: each small file stored in one extent comes with its bytes,
    /// read in few range reads of its blob (blobs in table order); then every other entry
    /// comes without, for the caller to read by `chunks`.
    pub fn contents(&self, entries: Vec<Value>) -> Contents<'_, B> {
        Contents { reader: self, pending: Some(entries), groups: Vec::new().into_iter(), group: None, many: Vec::new().into_iter(), done: false }
    }
}

fn size_of(entry: &Value) -> BigInt {
    entry["size"].as_number().and_then(format::integer).unwrap_or_default()
}

/// `Reader::entries`.
pub struct Entries<'a, B: OpenBlob> {
    reader: &'a Reader<B>,
    prefix: String,
    high: Option<String>,
    child: String,
    parts: std::vec::IntoIter<Option<usize>>,
    current: Option<(Arc<Vec<Value>>, usize)>,
    done: bool,
}
impl<B: OpenBlob> Iterator for Entries<'_, B> {
    type Item = Result<Value>;
    fn next(&mut self) -> Option<Result<Value>> {
        while !self.done {
            let Some((entries, at)) = &mut self.current else {
                let Some(index) = self.parts.next() else {
                    self.done = true;
                    return None;
                };
                match self.reader.entries_of(index) {
                    Ok(entries) => {
                        let start = Reader::<B>::lower_bound(&entries, &self.prefix);
                        self.current = Some((entries, start));
                    }
                    Err(e) => {
                        self.done = true;
                        return Some(Err(e));
                    }
                }
                continue;
            };
            let Some(e) = entries.get(*at) else {
                self.current = None;
                continue;
            };
            *at += 1;
            let path = entry_path(e);
            if self.high.as_deref().is_some_and(|high| path >= high) {
                self.current = None;
                continue;
            }
            if self.prefix.is_empty() || path == self.prefix || path.starts_with(&self.child) {
                return Some(Ok(e.clone()));
            }
        }
        None
    }
}

/// `Reader::chunks`.
pub struct Chunks<'a, B: OpenBlob> {
    reader: &'a Reader<B>,
    path: String,
    digest: Option<String>,
    extents: std::vec::IntoIter<Value>,
    current: Option<(Opened<'a, B>, Box<dyn Read + 'a>)>,
    sha: Sha256,
    whole: bool,
    left: Option<u64>,
    done: bool,
}
impl<'a, B: OpenBlob> Chunks<'a, B> {
    fn fail(&mut self, error: Error) -> Option<Result<Vec<u8>>> {
        self.done = true;
        Some(Err(error))
    }
    /// Close the current extent's blob; a close error ends the chunks.
    fn close(&mut self, result: Result<()>) -> Result<()> {
        let (handle, reader) = self.current.take().expect("an open extent");
        drop(reader);
        handle.finish(result)
    }
    fn open(&mut self, ext: Extent) -> Result<()> {
        let reader = self.reader;
        let handle = Opened::new(&reader.open_blob, reader.blob(ext.blob))?;
        let stream = (|| {
            handle.seek(ext.offset)?;
            let raw: Box<dyn Read + 'a> = Box::new(Bounded { f: handle.shared(), left: ext.length });
            if ext.zstd {
                reader.open_blob.decompressor(raw).map_err(os_error)
            } else {
                Ok(raw)
            }
        })();
        match stream {
            Ok(stream) => {
                self.current = Some((handle, stream));
                Ok(())
            }
            Err(e) => handle.finish(Err(e)),
        }
    }
}
// The stream holds the blob: it goes first, so the blob closes.
impl<B: OpenBlob> Drop for Chunks<'_, B> {
    fn drop(&mut self) {
        if let Some((handle, stream)) = self.current.take() {
            drop(stream);
            drop(handle);
        }
    }
}
impl<B: OpenBlob> Iterator for Chunks<'_, B> {
    type Item = Result<Vec<u8>>;
    fn next(&mut self) -> Option<Result<Vec<u8>>> {
        while !self.done {
            if let Some((_, stream)) = &mut self.current {
                if self.left == Some(0) {
                    self.done = true;
                    return self.close(Ok(())).err().map(Err);
                }
                let n = self.left.map_or(1 << 20, |n| n.min(1 << 20) as usize);
                let data = match read_n(stream, n) {
                    Ok(data) => data,
                    Err(e) => {
                        let e = stored_error(e, &self.path);
                        let error = self.close(Err(e)).unwrap_err();
                        return self.fail(error);
                    }
                };
                if data.is_empty() {
                    if let Err(e) = self.close(Ok(())) {
                        return self.fail(e);
                    }
                    if self.left == Some(0) {
                        self.done = true;
                        return None;
                    }
                    continue;
                }
                if self.whole {
                    self.sha.update(&data)
                }
                if let Some(n) = &mut self.left {
                    *n -= data.len() as u64
                }
                return Some(Ok(data));
            }
            let Some(ext) = self.extents.next() else {
                self.done = true;
                let sha = format!("{:x}", self.sha.clone().finalize());
                if self.whole && self.reader.check_files {
                    let Some(expected) = self.digest.as_deref() else {
                        return Some(Err(Error::new("MissingKey", "'sha256'")));
                    };
                    if expected == sha {
                        return None;
                    }
                    return Some(Err(data_error(format!("{}: its bytes do not match their sha256", self.path))));
                }
                return None;
            };
            if let Err(e) = Extent::parse(&ext, self.reader.blobs.len()).and_then(|extent| self.open(extent)) {
                return self.fail(e);
            }
        }
        None
    }
}

/// `Reader::contents`.
pub struct Contents<'a, B: OpenBlob> {
    reader: &'a Reader<B>,
    pending: Option<Vec<Value>>,
    groups: std::vec::IntoIter<(usize, Vec<(Extent, Value)>)>,
    group: Option<Group<'a, B>>,
    many: std::vec::IntoIter<Value>,
    done: bool,
}
struct Group<'a, B: OpenBlob> {
    handle: Opened<'a, B>,
    sha: String,
    entries: Vec<(Extent, Value)>,
    next: usize,
    // The bytes of the last range read, the first offset they hold, and which of
    // `entries` they hold (the next to return first).
    range: Vec<u8>,
    start: u64,
    held: std::ops::Range<usize>,
}
impl<'a, B: OpenBlob> Contents<'a, B> {
    fn sort(&mut self, entries: Vec<Value>) -> Result<()> {
        let mut single: BTreeMap<usize, Vec<(Extent, Value)>> = BTreeMap::new();
        let mut many = vec![];
        for e in entries {
            let data = extents(&e);
            if data.len() == 1 {
                let ext = Extent::parse(&data[0], self.reader.blobs.len())?;
                if ext.length <= MERGE_SPAN as u64 {
                    single.entry(ext.blob).or_default().push((ext, e));
                    continue;
                }
            }
            many.push(e)
        }
        let mut groups: Vec<_> = single.into_iter().collect();
        for (_, group) in &mut groups {
            group.sort_by_key(|(ext, _)| ext.offset);
        }
        self.groups = groups.into_iter();
        self.many = many.into_iter();
        Ok(())
    }
    fn step(&mut self) -> Result<Option<(Value, Option<Vec<u8>>)>> {
        if let Some(entries) = self.pending.take() {
            self.sort(entries)?;
        }
        loop {
            let Some(group) = &mut self.group else {
                let Some((blob, entries)) = self.groups.next() else {
                    return Ok(self.many.next().map(|e| (e, None)));
                };
                let sha = self.reader.blob(blob).to_string();
                let handle = Opened::new(&self.reader.open_blob, &sha)?;
                self.group = Some(Group { handle, sha, entries, next: 0, range: vec![], start: 0, held: 0..0 });
                continue;
            };
            match group.next_item(self.reader) {
                Ok(Some(item)) => return Ok(Some(item)),
                Ok(None) => {
                    let group = self.group.take().unwrap();
                    group.handle.finish(Ok(()))?;
                }
                Err(e) => {
                    let group = self.group.take().unwrap();
                    return Err(group.handle.finish::<()>(Err(e)).unwrap_err());
                }
            }
        }
    }
}
impl<'a, B: OpenBlob> Group<'a, B> {
    fn next_item(&mut self, reader: &Reader<B>) -> Result<Option<(Value, Option<Vec<u8>>)>> {
        if self.held.is_empty() {
            if self.next >= self.entries.len() {
                return Ok(None);
            }
            let (span, gap) = (MERGE_SPAN as u64, MERGE_GAP as u64);
            let k = self.next;
            let start = self.entries[k].0.offset;
            let mut end = start + self.entries[k].0.length;
            let mut j = k + 1;
            while j < self.entries.len() {
                let ext = self.entries[j].0;
                let next = ext.offset + ext.length;
                if ext.offset.saturating_sub(end) > gap || end.max(next) - start > span {
                    break;
                }
                end = end.max(next);
                j += 1
            }
            self.handle.seek(start)?;
            let length = end - start;
            let data = self.handle.read(length)?;
            if data.len() as u64 != length {
                return Err(data_error(format!("blob {} is shorter than the version says", self.sha)));
            }
            self.next = j;
            self.range = data;
            self.start = start;
            self.held = k..j;
        }
        let at = self.held.start;
        self.held.start += 1;
        let (ext, e) = &mut self.entries[at];
        let lo = ((ext.offset - self.start) as usize).min(self.range.len());
        let hi = ((ext.offset - self.start + ext.length) as usize).min(self.range.len()).max(lo);
        let decoded = decode_extent(&self.range[lo..hi], ext.zstd)?;
        if reader.check_files {
            let expected = e.get("sha256").ok_or_else(|| Error::new("MissingKey", "'sha256'"))?;
            if expected.as_str() == Some(hex_digest(&decoded).as_str()) {
                return Ok(Some((e.take(), Some(decoded))));
            }
            return Err(data_error(format!("{}: its bytes do not match their sha256", entry_path(e))));
        }
        Ok(Some((e.take(), Some(decoded))))
    }
}
impl<B: OpenBlob> Iterator for Contents<'_, B> {
    type Item = Result<(Value, Option<Vec<u8>>)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(item)) => Some(Ok(item)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// `prefix` + the folder's name (undecodable bytes as `\udcXX`) + `suffix`, a DataError.
fn folder_error(prefix: &str, folder: &Path, suffix: &str) -> Error {
    data_error(format!("{prefix}{}{suffix}", super::local::path_text(folder)))
}

/// The blobs of a version in a local folder (`<folder>/blobs/<sha256>`).
pub struct LocalBlobs(PathBuf);
pub fn local_blobs(folder: &Path) -> LocalBlobs {
    LocalBlobs(folder.into())
}
impl LocalBlobs {
    pub fn open(&self, sha: &str) -> Result<File> {
        if !crate::seeds::is_digest(sha) {
            return Err(data_error("not a blob digest"));
        }
        let path = self.0.join("blobs").join(sha);
        super::local::open_file(&path).map_err(|e| {
            if e.kind == "NotFound" {
                folder_error(&format!("blob {sha} is not in "), &self.0, "").during(e, true)
            } else {
                e
            }
        })
    }
}
impl OpenBlob for LocalBlobs {
    fn open_blob(&self, sha: &str) -> Result<Box<dyn SeekRead>> {
        Ok(Box::new(self.open(sha)?))
    }
}

/// The version in `folder` (`manifest.json` and `blobs/`): its digest and reader.
pub fn open_local(folder: &Path) -> Result<(String, Reader<LocalBlobs>)> {
    if folder.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::new("InvalidValue", "embedded null byte"));
    }
    let path = folder.join("manifest.json");
    let data = super::local::open_file(&path)
        .and_then(|mut file| {
            let mut data = Vec::new();
            super::local::retry(|| file.read_to_end(&mut data)).map_err(os_error)?;
            Ok(data)
        })
        .map_err(|e| {
            if e.matches_category("IoError") {
                folder_error("", folder, ": no version here (no manifest.json)").during(e, true)
            } else {
                e
            }
        })?;
    let m = crate::json::parse(&data).and_then(|v| format::check(&v, false, None, None)).map_err(|e| {
        if e.matches_category("InvalidValue") || e.matches_category("SpecError") {
            folder_error("", folder, &format!(": its manifest is not a version: {e}")).during(e, true)
        } else {
            e
        }
    })?;
    Ok((hex_digest(&data), Reader::new(m, local_blobs(folder), true)?))
}

/// The chunks of an iterator read as a stream.
pub struct ChunkReader<I> {
    chunks: I,
    buffer: Vec<u8>,
    at: usize,
}
impl<I: Iterator<Item = Result<Vec<u8>>>> ChunkReader<I> {
    pub fn new(chunks: I) -> Self {
        Self { chunks, buffer: vec![], at: 0 }
    }
    /// Up to `n` bytes (everything left when None); fewer means the next chunk.
    pub fn read(&mut self, n: Option<usize>) -> Result<Vec<u8>> {
        if self.at >= self.buffer.len() {
            self.buffer = self.chunks.next().transpose()?.unwrap_or_default();
            self.at = 0
        }
        let end = match n {
            None => self.buffer.len(),
            Some(n) => self.at.saturating_add(n).min(self.buffer.len()),
        };
        let mut out = self.buffer[self.at..end].to_vec();
        if n.is_none() {
            for block in self.chunks.by_ref() {
                out.extend(block?)
            }
            self.buffer.clear();
            self.at = 0
        } else {
            self.at = end;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    struct SlowBlobs {
        data: HashMap<String, Vec<u8>>,
        opens: AtomicUsize,
    }

    impl OpenBlob for SlowBlobs {
        fn open_blob(&self, sha: &str) -> Result<Box<dyn SeekRead>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(25));
            let bytes = self.data.get(sha).cloned().ok_or_else(|| Error::new("NotFound", sha))?;
            Ok(Box::new(io::Cursor::new(bytes)))
        }
    }

    #[test]
    fn part_deduplicates_concurrent_cold_loads_and_refreshes_lru() {
        assert_eq!(PART_CACHE, 32);
        let payload = b"hello";
        let payload_sha = hex_digest(payload);
        let entries = vec![
            serde_json::json!({
                "path": "a.txt",
                "size": payload.len(),
                "mode": 0o644,
                "sha256": payload_sha,
                "data": [[0, 0, payload.len()]]
            }),
            serde_json::json!({
                "path": "b.txt",
                "size": payload.len(),
                "mode": 0o644,
                "sha256": payload_sha,
                "data": [[0, 0, payload.len()]]
            }),
        ];
        let mut blobs = HashMap::new();
        blobs.insert(payload_sha.clone(), payload.to_vec());
        let mut part_shas = Vec::new();
        let mut store_part = |sha: &str, data: &[u8]| {
            part_shas.push(sha.to_owned());
            blobs.insert(sha.to_owned(), data.to_vec());
            Ok(())
        };
        let manifest = super::super::with_part_limits(
            &serde_json::json!({"format": "multiplet-dataset/v2"}),
            entries,
            vec![serde_json::json!({"sha256": payload_sha, "size": payload.len()})],
            &mut store_part,
            1,
            1,
        )
        .unwrap();
        assert_eq!(part_shas.len(), 2);

        // Two threads request the same cold part simultaneously; only one blob open occurs.
        let start = Arc::new(Barrier::new(2));
        let reader = Arc::new(
            Reader::new(
                manifest,
                SlowBlobs { data: blobs, opens: AtomicUsize::new(0) },
                true,
            )
            .unwrap(),
        );
        let r1 = Arc::clone(&reader);
        let s1 = Arc::clone(&start);
        let t1 = std::thread::spawn(move || {
            s1.wait();
            r1.part(0).unwrap()
        });
        start.wait();
        let p2 = reader.part(0).unwrap();
        let p1 = t1.join().unwrap();
        assert!(Arc::ptr_eq(&p1, &p2));
        assert_eq!(reader.open_blob.opens.load(Ordering::SeqCst), 1);
    }
}

