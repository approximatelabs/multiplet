//! What is this crate's own among its file and process helpers: CPU lists in the
//! kernel's spelling, paths stored in JSON records, the liveness of a recorded process,
//! the digest that names a state folder and the resource worker's location. Files,
//! locks, the clock, process identities and child setup come from `multiplet_kernel`.

use multiplet_kernel::fs as kfs;
use crate::edge;
use crate::error::{Error, Result};
use crate::model::CpuId;
use multiplet_kernel::process::Identity;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The file name a record's text stands for (the reversible text of `multiplet_disk::exports::text`).
pub fn fsencode(text: &str) -> Result<std::ffi::OsString> {
    multiplet_disk::exports::text::fsencode(text).map_err(|error| Error::invalid(error.to_string()))
}

/// A path stored in a JSON field, normalized. A NUL byte is refused here, where the path
/// enters, as no system call accepts one.
pub fn path_value(v: &Value) -> Result<PathBuf> {
    let s = v.as_str().ok_or_else(|| Error::invalid("expected a path string"))?;
    let path = fsencode(s)?;
    if path.as_encoded_bytes().contains(&0) {
        return Err(Error::invalid("embedded null byte"));
    }
    Ok(kfs::normalize(path))
}

/// Whether the recorded incarnation still runs: every fact in the record (pid, start
/// time, boot) matches the running process. A record needs its pid (> 1) and start time
/// so a bare `{"pid": 1}` cannot match init.
pub fn alive(identity: Option<&Value>) -> bool {
    let Some(record) = identity.and_then(Value::as_object) else { return false };
    let Some(pid) = record.get("pid").and_then(|v| edge::whole(v).ok()).filter(|pid| *pid > 1) else { return false };
    let Some(now) = Identity::of(pid) else { return false };
    record.get("start_ticks").and_then(Value::as_str) == Some(now.start_ticks.as_str())
        && record.iter().all(|(key, value)| match key.as_str() {
            "pid" | "start_ticks" => true,
            "boot_id" => match &now.boot_id { Some(boot) => value.as_str() == Some(boot), None => value.is_null() },
            _ => value.is_null(),
        })
}

/// Whether a record names exactly this incarnation, including its boot fence.
pub(crate) fn same_process(identity: &Identity, record: &Value) -> bool {
    let Some(fields) = record.as_object() else { return false };
    fields.len() == 2 + usize::from(identity.boot_id.is_some())
        && fields.get("pid").and_then(|v| edge::whole(v).ok()) == Some(identity.pid)
        && fields.get("start_ticks").and_then(Value::as_str) == Some(identity.start_ticks.as_str())
        && identity.boot_id.as_ref().is_none_or(|boot| fields.get("boot_id").and_then(Value::as_str) == Some(boot))
}

/// The identity of `pid` as a record stores it; null when it does not run.
pub fn identity_value(pid: i64) -> Value {
    Identity::of(pid).and_then(|identity| serde_json::to_value(identity).ok()).unwrap_or(Value::Null)
}

/// CPU ids in a kernel list such as `0-3,8`.
pub fn cpus(value: &str) -> Result<Vec<CpuId>> {
    let mut result = Vec::new();
    for part in value.trim().split(',') {
        if part.is_empty() { continue; }
        let (lo, hi) = match part.split_once('-') { Some((lo, hi)) => (lo, hi), None => (part, part) };
        let low: i32 = lo.trim().parse().map_err(|_| Error::invalid(format!("invalid cpu list {value}")))?;
        let high: i32 = hi.trim().parse().map_err(|_| Error::invalid(format!("invalid cpu list {value}")))?;
        if high < low { continue; }
        let length = high as i64 - low as i64 + 1;
        if length > 1_048_576 { return Err(Error::invalid("cpu list is too long")); }
        result.reserve(length as usize);
        for cpu in low..=high { result.push(cpu); }
    }
    Ok(result)
}

/// Sorted, de-duplicated CPU list in the kernel's comma-separated spelling.
pub fn cpulist(values: &[CpuId]) -> String {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    sorted.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",")
}

/// The SHA-256 of `text` in lowercase hex: the name of a state folder.
pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Cargo installs the resource worker beside the executable using this crate.
pub fn resource_worker() -> PathBuf {
    let executable = std::env::current_exe().expect("executable path");
    let mut directory = executable.parent().unwrap();
    if directory.file_name().is_some_and(|name| name == "deps") {
        directory = directory.parent().unwrap();
    }
    directory.join("resource-io")
}

/// Start `command` (set up by `multiplet_kernel::process::child_setup`); a failure names
/// the program.
pub(crate) fn spawn(command: &mut std::process::Command) -> Result<std::process::Child> {
    command.spawn().map_err(|e| multiplet_kernel::Error::os(&e, Some(Path::new(command.get_program()))).into())
}
