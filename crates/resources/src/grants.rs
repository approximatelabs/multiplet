//! Grant leases on disk (`model-grants.json`). The grant itself, its checks and its decay are
//! the contract's (`multiplet_spec::grants`).

use multiplet_kernel::fs as kfs;
use multiplet_spec::grants::Grant;
use serde_json::{Map, Value};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::error::{Error, Result};

pub fn read_all(root: Option<&Value>) -> Result<Map<String, Value>> {
    let mut grants = Map::new();
    for (key, row) in stored(root.and_then(Value::as_str))? {
        if let Ok(grant) = Grant::parse(&row) {
            grants.insert(key.trim_end_matches('/').to_owned(), serde_json::to_value(grant)?);
        }
    }
    Ok(grants)
}

/// The last valid row for the normalized URL, evaluated by the grant contract.
pub(crate) fn effective(rows: &Map<String, Value>, url: &str, now: f64) -> Option<Value> {
    rows.iter().rev().filter(|(key, _)| key.trim_end_matches('/') == url)
        .find_map(|(_, row)| multiplet_spec::grants::effective(row, now).ok())
}

pub(crate) fn stored(root: Option<&str>) -> Result<Map<String, Value>> {
    let Some(root) = root.filter(|s| !s.is_empty()) else { return Ok(Map::new()) };
    let path = kfs::normalize(Path::new(root)).join("model-grants.json");
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::invalid("open: embedded null character in path"));
    }
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&path) else {
        return Ok(Map::new());
    };
    let mut bytes = vec![];
    let read = (&mut file).take((1 << 20) + 1).read_to_end(&mut bytes);
    if kfs::close_file(file).is_err() {
        return Ok(Map::new());
    }
    if read.is_err() || bytes.len() > 1 << 20 {
        return Ok(Map::new());
    }
    let Ok(Value::Object(mut file)) = serde_json::from_slice(&bytes) else { return Ok(Map::new()) };
    Ok(match file.shift_remove("grants") {
        Some(Value::Object(rows)) => rows,
        _ => Map::new(),
    })
}
