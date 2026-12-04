//! Unix paths and arguments as bytes: undecodable bytes order and print as the code points
//! U+DC80..U+DCFF stand for.
use crate::*;
use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};
/// The code points of `data`, an undecodable byte `b` as U+DC00 + `b` (the order names sort in).
pub fn points(data: &[u8]) -> Vec<u32> {
    let mut points = vec![];
    for chunk in data.utf8_chunks() {
        points.extend(chunk.valid().chars().map(u32::from));
        points.extend(chunk.invalid().iter().map(|&b| 0xdc00 + u32::from(b)));
    }
    points
}
/// `data` as text, an undecodable byte `b` written as the escape `\udcXX`.
pub fn escaped(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.utf8_chunks() {
        out.push_str(chunk.valid());
        for b in chunk.invalid() {
            out.push_str(&format!("\\udc{b:02x}"));
        }
    }
    out
}
/// A path's name as UTF-8 text; a name with undecodable bytes is a InvalidType.
pub fn name(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| Error::new("InvalidType", "path must be valid UTF-8"))
}

/// Normalize a path lexically, discarding redundant separators and `.` segments while retaining `..`.
pub fn lexical_path(path: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let raw = path.as_os_str().as_bytes();
    let mut out = Vec::new();
    if raw.starts_with(b"/") {
        out.push(b'/');
    }
    if raw.starts_with(b"//") && !raw.starts_with(b"///") {
        out.push(b'/');
    }
    for part in raw
        .split(|&b| b == b'/')
        .filter(|s| !s.is_empty() && *s != b".")
    {
        if !out.is_empty() && !out.ends_with(b"/") {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    if out.is_empty() {
        out.push(b'.');
    }
    PathBuf::from(OsString::from_vec(out))
}

pub(crate) fn utf8(arg: &std::ffi::OsStr) -> Result<&str> {
    arg.to_str()
        .ok_or_else(|| Error::new("InvalidType", "path is not valid UTF-8"))
}

/// A path as messages quote it: `'name'`, or its escaped bytes when it is not UTF-8.
pub fn repr(p: &Path) -> String {
    match p.to_str() {
        Some(name) => json::repr(&Value::from(name)),
        None => escaped(p.as_os_str().as_encoded_bytes()),
    }
}
