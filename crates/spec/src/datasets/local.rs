//! The local side of a push and a restore: hashing files, reading the byte ranges a plan
//! names, and decoding a sparse file.
use super::reader::{os_error, read_n};
use super::{CHUNK, MAX_BLOB, SPARSE};
use crate::errors::{Error, Result};
use crate::inputs::file_error;
use num_bigint::BigInt;
use num_traits::{FromPrimitive, ToPrimitive, Zero};
use crate::json::type_name;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// `f` again while it is interrupted by a signal.
pub(super) fn retry<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// A path as messages show it: undecodable bytes as `\udcXX`.
pub fn path_text(path: &Path) -> String {
    let mut out = String::new();
    for chunk in path.as_os_str().as_encoded_bytes().utf8_chunks() {
        out.push_str(chunk.valid());
        for byte in chunk.invalid() {
            out.push_str(&format!("\\u{:04x}", 0xdc00 + u32::from(*byte)));
        }
    }
    out
}

/// A path quoted for a message (`'a\'b'`); a path with undecodable bytes is shown bare.
fn path_repr(path: &Path) -> String {
    match path.to_str() {
        Some(text) => format!("'{}'", text.escape_debug()),
        None => path_text(path),
    }
}

/// Open a regular file to read. `named`: an error names the file after its errno text
/// (`[Errno 2] No such file or directory: 'x'`) rather than in the path's own words.
fn open(path: &Path, named: bool) -> Result<File> {
    let path_error = |e| {
        if named && !path.as_os_str().as_encoded_bytes().contains(&0) {
            let mut e = Error::from_io(e);
            e.message.push_str(": ");
            e.message.push_str(&path_repr(path));
            e
        } else {
            file_error(e, path)
        }
    };
    let file = File::open(path).map_err(path_error)?;
    match file.metadata() {
        Ok(m) if m.is_dir() => return Err(path_error(io::Error::from_raw_os_error(libc::EISDIR))),
        Err(e) if e.raw_os_error() == Some(libc::EBADF) => return Err(Error::from_io(e)),
        _ => {}
    }
    Ok(file)
}
pub(super) fn open_file(path: &Path) -> Result<File> {
    open(path, false)
}

/// Up to `count` bytes (to the end when None).
fn read_up_to(file: &mut File, count: Option<usize>) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buf = [0; 65536];
    loop {
        let want = count.map_or(buf.len(), |n| (n - data.len()).min(buf.len()));
        if want == 0 {
            break;
        }
        match retry(|| file.read(&mut buf[..want])) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) => return Err(Error::from_io(e)),
        }
    }
    Ok(data)
}

/// A file's sha256 and, for a file larger than one blob, the sha256 of each blob-sized piece.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHash {
    pub sha256: String,
    pub pieces: Option<Vec<String>>,
}

pub struct Hasher {
    size: usize,
    max_blob: usize,
    whole: Sha256,
    piece: Sha256,
    pieces: Vec<String>,
    in_piece: usize,
}
impl Hasher {
    pub fn new(size: usize) -> Self {
        Self::with_max_blob(size, MAX_BLOB as usize)
    }
    pub fn with_max_blob(size: usize, max_blob: usize) -> Self {
        Self { size, max_blob, whole: Sha256::new(), piece: Sha256::new(), pieces: vec![], in_piece: 0 }
    }
    pub fn update(&mut self, mut block: &[u8]) {
        self.whole.update(block);
        if self.size > self.max_blob {
            while !block.is_empty() {
                let n = (self.max_blob - self.in_piece).min(block.len());
                self.piece.update(&block[..n]);
                self.in_piece += n;
                block = &block[n..];
                if self.in_piece == self.max_blob {
                    self.pieces.push(format!("{:x}", self.piece.finalize_reset()));
                    self.in_piece = 0
                }
            }
        }
    }
    pub fn result(&mut self) -> FileHash {
        if self.size > self.max_blob && self.in_piece != 0 {
            self.pieces.push(format!("{:x}", self.piece.clone().finalize()));
            self.in_piece = 0
        }
        FileHash {
            sha256: format!("{:x}", self.whole.clone().finalize()),
            pieces: (self.size > self.max_blob).then(|| self.pieces.clone()),
        }
    }
}
pub fn hash_file(path: &Path, size: usize) -> Result<FileHash> {
    hash_file_with(path, Hasher::new(size))
}
pub fn hash_file_with(path: &Path, mut hasher: Hasher) -> Result<FileHash> {
    let mut file = open(path, false)?;
    loop {
        let buf = read_up_to(&mut file, Some(CHUNK as usize))?;
        if buf.is_empty() {
            break;
        }
        hasher.update(&buf);
    }
    Ok(hasher.result())
}

/// Reads `length` bytes of a local file from `offset` (fewer at its end).
pub trait RangeRead {
    fn read(&mut self, source: &Path, offset: u64, length: u64) -> Result<Vec<u8>>;
}
impl<F: FnMut(&Path, u64, u64) -> Result<Vec<u8>>> RangeRead for F {
    fn read(&mut self, source: &Path, offset: u64, length: u64) -> Result<Vec<u8>> {
        self(source, offset, length)
    }
}
pub struct LocalReader;
impl RangeRead for LocalReader {
    fn read(&mut self, source: &Path, offset: u64, length: u64) -> Result<Vec<u8>> {
        read_file(source, offset, length)
    }
}
pub fn read_file(source: &Path, offset: u64, length: u64) -> Result<Vec<u8>> {
    let mut file = open(source, true)?;
    let offset = i64::try_from(offset).map_err(|_| Error::new("InvalidValue", "offset out of range for i64"))?;
    file.seek(SeekFrom::Start(offset as u64)).map_err(os_error)?;
    let count = isize::try_from(length).map_err(|_| Error::new("Overflow", "length out of range for isize"))?;
    read_up_to(&mut file, Some(count as usize))
}

/// Bytes of a local file that make up part of a blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub source: PathBuf,
    pub offset: u64,
    pub length: u64,
}

/// `length` bytes from `offset` of the blob made of `segments` laid end to end.
pub fn read_segments(segments: &[Segment], offset: u64, length: u64, read: &mut impl RangeRead) -> Result<Vec<u8>> {
    let end = offset.saturating_add(length);
    let mut at = 0u64;
    let mut out = vec![];
    for seg in segments {
        if end <= at {
            break;
        }
        let next = at + seg.length;
        if offset < next {
            let lo = offset.max(at) - at;
            let hi = end.min(next) - at;
            let n = hi - lo;
            let data = read.read(&seg.source, seg.offset + lo, n)?;
            if data.len() as u64 != n {
                return Err(Error::new("IoError", format!("{} changed after it was hashed", path_text(&seg.source))));
            }
            out.extend(data)
        }
        at = next
    }
    Ok(out)
}

/// A sparse decode truncates first. Earlier extents stay written if a later read fails.
fn ftruncate(fd: &File, size: i64) -> Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(os_error(e));
        }
    }
}
fn pwrite(fd: &File, data: &[u8], offset: i64) -> Result<usize> {
    use std::os::unix::fs::FileExt;
    retry(|| fd.write_at(data, offset as u64)).map_err(os_error)
}

/// What a sparse decode wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SparseTotals {
    pub logical_bytes: i64,
    pub allocated_bytes: BigInt,
    pub extents: usize,
}

fn sparse_error(msg: impl Into<String>) -> Error {
    Error::new("SparseError", msg)
}
/// Require a JSON array for sparse-header extent lists and entries.
fn items(v: Value) -> Result<Vec<Value>> {
    match v {
        Value::Array(items) => Ok(items),
        _ => Err(Error::new("InvalidType", format!("expected an array, got {}", type_name(&v)))),
    }
}
fn extent(v: Value) -> Result<(BigInt, BigInt)> {
    let kind = type_name(&v);
    let items = items(v).map_err(|_| Error::new("InvalidType", format!("expected a 2-element array, got {kind}")))?;
    match items.as_slice() {
        [at, length] => Ok((integer(at)?, integer(length)?)),
        other => Err(Error::new("InvalidValue", format!("expected a 2-element array, got {} elements", other.len()))),
    }
}
/// A header number as an integer: an integer, a float (truncated), a boolean or decimal text.
fn integer(v: &Value) -> Result<BigInt> {
    match v {
        Value::Bool(flag) => Ok(BigInt::from(u8::from(*flag))),
        Value::Number(n) if !n.as_str().contains(['.', 'e', 'E']) => Ok(n.as_str().parse().expect("a JSON integer")),
        Value::Number(n) => {
            let x: f64 = n.as_str().parse().expect("a JSON number");
            BigInt::from_f64(x).ok_or_else(|| {
                if x.is_nan() {
                    Error::new("InvalidValue", "cannot convert float NaN to integer")
                } else {
                    Error::new("Overflow", "cannot convert float infinity to integer")
                }
            })
        }
        Value::String(t) => {
            let invalid = || Error::new("InvalidValue", format!("invalid integer: '{}'", t.escape_debug()));
            let text = t.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
            let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
            if !digits.split('_').all(|group| !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit())) {
                return Err(invalid());
            }
            text.replace('_', "").parse::<BigInt>().map_err(|_| invalid())
        }
        _ => Err(Error::new(
            "InvalidType",
            format!("expected integer or numeric string, got {}", type_name(v)),
        )),
    }
}
fn file_integer(n: &BigInt) -> Result<i64> {
    n.to_i64().ok_or_else(|| Error::new("Overflow", "integer out of range for i64"))
}

/// Decode a sparse stream (`multiplet-sparse/v1`: a JSON header line `{format, size,
/// extents: [[offset, length], ...]}`, then each extent's bytes) into `fd`.
pub fn sparse_decode(reader: &mut impl Read, fd: &File) -> Result<SparseTotals> {
    sparse_decode_with(
        |count| match count {
            None => {
                let mut data = Vec::new();
                reader.read_to_end(&mut data).map_err(os_error)?;
                Ok(data)
            }
            Some(n) => read_n(reader, n).map_err(os_error),
        },
        fd,
    )
}
/// `sparse_decode` from `read(n)`: up to n bytes (everything left for None), empty at the end.
pub fn sparse_decode_with(mut read: impl FnMut(Option<usize>) -> Result<Vec<u8>>, fd: &File) -> Result<SparseTotals> {
    let mut line = vec![];
    while !line.ends_with(b"\n") {
        let buf = read(Some(1))?;
        if buf.is_empty() {
            return Err(sparse_error("no sparse header"));
        }
        line.extend(buf);
        if line.len() > 256 << 20 {
            return Err(sparse_error("sparse header too long"));
        }
    }
    let meta = crate::json::parse(&line)?;
    let Value::Object(mut meta) = meta else {
        return Err(Error::new("MissingAttribute", "expected an object"));
    };
    let key = |k: &str| meta.get(k).ok_or_else(|| Error::new("MissingKey", format!("'{k}'")));
    let format = meta.get("format").unwrap_or(&Value::Null);
    if format != SPARSE {
        return Err(sparse_error(format!("unknown sparse format {}", header_repr(format))));
    }
    let size = integer(key("size")?)?;
    let logical_bytes = file_integer(&size)?;
    ftruncate(fd, logical_bytes)?;
    let extents = items(meta.shift_remove("extents").ok_or_else(|| Error::new("MissingKey", "'extents'"))?)?;
    let count = extents.len();
    let mut allocated = BigInt::zero();
    for item in extents {
        let (mut at, length) = extent(item)?;
        let mut left = length.clone();
        while !left.is_zero() {
            let want = if left.sign() == num_bigint::Sign::Minus { None } else { Some(left.to_usize().unwrap_or(usize::MAX).min(4 << 20)) };
            let chunk = read(want)?;
            if chunk.is_empty() {
                return Err(sparse_error("ends inside an extent"));
            }
            pwrite(fd, &chunk, file_integer(&at)?)?;
            at += chunk.len();
            left -= chunk.len();
        }
        allocated += length
    }
    if !read(Some(1))?.is_empty() {
        return Err(sparse_error("data after the last extent"));
    }
    Ok(SparseTotals { logical_bytes, allocated_bytes: allocated, extents: count })
}

/// A header value as the format message shows it (`None`, `'text'`, `1.5`, `[1, 'a']`).
fn header_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            format!("{:?}", n.as_str().parse::<f64>().expect("a JSON number"))
        }
        Value::Number(n) => n.as_str().parse::<BigInt>().expect("a JSON integer").to_string(),
        Value::String(t) => format!("'{}'", t.escape_debug()),
        Value::Array(items) => format!("[{}]", items.iter().map(header_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter().map(|(k, v)| format!("'{}': {}", k.escape_debug(), header_repr(v))).collect::<Vec<_>>().join(", ")
        ),
    }
}
