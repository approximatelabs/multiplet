//! Unix filesystem paths with reversible JSON text encoding.

use std::path::{Component, Path, PathBuf};

pub fn quote(text: &str) -> String {
    format!("{text:?}")
}

pub fn path_label(path: &Path) -> String {
    format!("{path:?}")
}


pub fn tail(text: &str, count: usize) -> &str {
    let total = text.chars().count();
    if total <= count {
        return text;
    }
    let (at, _) = text.char_indices().nth(total - count).unwrap();
    &text[at..]
}

/// The first `count` Unicode scalar values of `text`.
pub fn head(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

pub fn path_str(text: &str) -> String {
    path(Path::new(text)).into_os_string().into_string().expect("normalized UTF-8 path")
}

pub fn path_join(a: &str, b: &str) -> String {
    path(&Path::new(a).join(b)).into_os_string().into_string().expect("normalized UTF-8 path")
}

/// Final path component, or empty string for root or `.`.
pub fn basename(text: &str) -> String {
    let normal = path_str(text);
    if normal == "/" || normal == "//" || normal == "." {
        return String::new();
    }
    normal.rsplit('/').next().unwrap_or("").to_string()
}

/// Non-strict canonicalization: resolve symlinks for the existing prefix, append the rest,
/// and fold `.` and `..`.
pub fn realpath(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    if let Ok(real) = std::fs::canonicalize(&absolute) {
        return real;
    }
    // Expand links component by component, including a link with a missing target.
    // A link is active until its own target has been resolved (rather than forever).
    enum Pending { Part(PathBuf), Done(PathBuf) }
    let parts = |p: &Path| p.components().map(|c| Pending::Part(c.as_os_str().into())).collect::<Vec<_>>();
    let mut pending = parts(&absolute);
    pending.reverse();
    let mut real = PathBuf::from("/");
    let mut active = std::collections::HashSet::new();
    while let Some(item) = pending.pop() {
        let part = match item {
            Pending::Done(link) => { active.remove(&link); continue; }
            Pending::Part(part) => part,
        };
        match part.components().next() {
            Some(Component::RootDir) => real = PathBuf::from("/"),
            Some(Component::ParentDir) => { real.pop(); }
            Some(Component::Normal(name)) => {
                real.push(name);
                if !active.contains(&real) {
                    if let Ok(target) = std::fs::read_link(&real) {
                        active.insert(real.clone());
                        pending.push(Pending::Done(real.clone()));
                        real.pop();
                        pending.extend(parts(&target).into_iter().rev());
                    }
                }
            }
            _ => {}
        }
    }
    real
}

pub use crate::exports::system::lexical_path as path;

pub fn check_path(path: &Path, operation: &str) -> crate::exports::Result<()> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(crate::exports::Error::Invalid(if operation.is_empty() { "embedded null byte".into() }
            else { format!("{operation}: embedded null character in path") }));
    }
    Ok(())
}


pub fn stat_fields(raw: &str) -> impl Iterator<Item = &str> {
    let tail = raw.rsplit_once(')').map_or(raw, |(_, rest)| rest);
    tail[tail.chars().next().map_or(0, char::len_utf8)..].split_whitespace()
}

pub fn mkdirs(path: &Path) -> crate::exports::Result<()> {
    std::fs::create_dir_all(path).map_err(|error| crate::exports::Error::from_io(&error, Some(path)))
}

/// Sort encoded names by codepoint, with non-UTF-8 bytes ordered after ASCII.
pub fn filename_key(name: &std::ffi::OsStr) -> Vec<u32> {
    use std::os::unix::ffi::OsStrExt;
    let mut key = Vec::new();
    for chunk in name.as_bytes().utf8_chunks() {
        key.extend(chunk.valid().chars().map(u32::from));
        key.extend(chunk.invalid().iter().map(|&b| 0xdc00 + u32::from(b)));
    }
    key
}

/// Append `suffix` to the file name component of `path`.
pub fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

/// Normalized path formatted as a string.
pub fn display_path(path: &Path) -> String {
    path_str(&crate::exports::text::fsdecode(path.as_os_str()))
}

/// True when `path` is a directory and not a symbolic link.
pub fn real_dir(path: &Path) -> bool {
    path.is_dir() && !path.is_symlink()
}

/// True when `lstat(path)` succeeds (broken symlinks included).
pub fn lexists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}
