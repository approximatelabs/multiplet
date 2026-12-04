//! What a deleted fleet may still have on the node, checked without reading anything
//! else (docs/deletion.md): every path it owned is absent, and no row of it remains in
//! the node's databases (keyed queries). Its bytes are gone with them: files are
//! unlinked, rows are deleted under `secure_delete` and the WAL is truncated after.

use crate::storage::Database;
use kernel::{Error, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Host folders whose entries a deletion may remove by name (`jobs/<id>`, ...).
pub const HOST_STAGING: [&str; 2] = ["jobs", "resource-reclaim"];
const LEDGER_TABLES: [&str; 5] = ["allocations", "transitions", "grants", "demands", "waiters"];

/// Something of a deleted fleet that is still there.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Remains {
    pub path: PathBuf,
    pub reason: String,
}

fn hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A fleet id (a UUID, or a DNS label from before the node joined a control plane) and
/// a node uid (32 hex digits, or none).
pub fn validate_identity(fleet: &str, uid: &str) -> Result<()> {
    let uuid = fleet.len() == 36
        && fleet.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && fleet.split('-').all(|part| hex(part, part.len()));
    let legacy = (3..=63).contains(&fleet.len())
        && fleet.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !fleet.starts_with('-');
    if !(uuid || legacy) || (!uid.is_empty() && !hex(uid, 32)) {
        return Err(Error::invalid("invalid verification identity"));
    }
    Ok(())
}

/// The fleet's own directories under the control root.
pub fn fleet_paths(state: &Path, fleet: &str) -> Vec<PathBuf> {
    vec![
        state.join("projects").join(fleet),
        state.join("fleet-control").join(fleet),
        state.join("secrets").join(fleet),
        state.join("archive-restores").join(fleet),
        meter::effects::fleets::dir(state, fleet),
    ]
}

/// The fleet's copies, named by the key its copy and fetch routes name them by
/// (`coldstore::fleet_key`: the fleet id, or a legacy fleet's UUID from its uid): the
/// fetched copies (`archive-restores/<key>`, written by `coldstore::fetch`) and the copy
/// records and seals (`archive-copies/<key>-<n>.json`, `.seal.json`, by `archive_copy`).
/// Without its uid a legacy fleet has no key, and no copy of it can have been named by one.
pub fn copies(state: &Path, fleet: &str, uid: &str) -> Vec<PathBuf> {
    let Ok(key) = crate::coldstore::fleet_key(fleet, uid) else { return vec![] };
    let mut paths = vec![state.join("archive-restores").join(&key)];
    if let Ok(entries) = std::fs::read_dir(state.join("archive-copies")) {
        let own = format!("{key}-");
        paths.extend(entries.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&own)).map(|e| e.path()));
    }
    paths
}

/// The fleet's due entry in the host's storage record (`<state>/storage-jobs/<fleet>`):
/// `run_storage` writes it under the node's state root, not under the control root.
pub fn storage_due(control: &Path, fleet: &str) -> Option<PathBuf> {
    kernel::paths::NodePaths::of_control(control).map(|node| node.storage_jobs().join(fleet))
}

/// Each of `paths` that still exists (a link counts, unfollowed).
pub fn absent(paths: impl IntoIterator<Item = PathBuf>) -> Vec<Remains> {
    paths.into_iter()
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .map(|path| Remains { path, reason: "former path still present".into() })
        .collect()
}

/// The host staging entries a deletion recorded (`jobs/<id>`, ...), under `host`.
pub fn host_staging(host: &Path, former: &[String]) -> Result<Vec<PathBuf>> {
    former.iter().map(|rel| {
        let path = Path::new(rel);
        let parent = path.parent().and_then(Path::to_str).unwrap_or_default();
        let named = path.file_name().is_some_and(|n| n != "." && n != "..");
        if !HOST_STAGING.contains(&parent) || !named {
            return Err(Error::invalid(format!("unknown host staging entry {rel}")));
        }
        Ok(host.join(path))
    }).collect()
}

/// The fleet's rows in the node's database (`control.sqlite`, by fleet id and uid; its
/// `deleted` tombstone stays).
pub fn node_rows(state: &Path, fleet: &str, uid: &str) -> Result<Vec<Remains>> {
    validate_identity(fleet, uid)?;
    let mut out = Vec::new();
    let control = state.join("control.sqlite");
    if control.is_file() {
        let db = Database::read_only(&control)?;
        if let Some(table) = ::store::erasure::remaining(&db, fleet, uid)? {
            out.push(Remains { path: control, reason: format!("residual {table} record") });
        }
    }
    Ok(out)
}

/// The fleet's rows in the host's resource ledger (`resources.sqlite`, by uid).
pub fn host_rows(host: &Path, uid: &str) -> Result<Vec<Remains>> {
    let ledger = host.join("resources.sqlite");
    if uid.is_empty() {
        return Ok(Vec::new());
    }
    let grant = format!("{}{uid}", resources::ledger::GRANT_DEMAND);
    Ok(::store::sqlite_file::tables_with_rows(&ledger, &LEDGER_TABLES, "uid", &[uid, grant.as_str()])?
        .into_iter()
        .map(|table| Remains { path: ledger.clone(), reason: format!("residual {table} record") })
        .collect())
}

pub use ::store::sqlite_file::truncate_wal;

/// The operator's check of a deleted fleet (`multiplet node verify-deleted`).
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub clean: bool,
    pub remains: Vec<Remains>,
    /// Files that contain `marker`, when one was given.
    pub marker: Vec<PathBuf>,
    pub files: u64,
    pub bytes: u64,
}

/// Every check a deletion makes that needs no record of it (its fixed paths and its rows),
/// and with `marker`, a plain byte search of every file under the node's roots for it.
pub fn audit(state: &Path, host: &Path, archive: &Path, fleet: &str, uid: &str, marker: Option<&str>) -> Result<Report> {
    validate_identity(fleet, uid)?;
    let mut remains = absent(fleet_paths(state, fleet).into_iter().chain(copies(state, fleet, uid)).chain(storage_due(state, fleet))
        .chain([archive.join(fleet)]));
    remains.extend(node_rows(state, fleet, uid)?);
    remains.extend(host_rows(host, uid)?);
    let (mut found, mut files, mut bytes) = (Vec::new(), 0, 0);
    if let Some(marker) = marker.filter(|m| !m.is_empty()) {
        let mut seen = std::collections::BTreeSet::new();
        for root in [state, host, archive] {
            search(root, marker.as_bytes(), &mut seen, &mut found, &mut files, &mut bytes)?;
        }
    }
    Ok(Report { clean: remains.is_empty() && found.is_empty(), remains, marker: found, files, bytes })
}

/// Search the regular files under `dir` (links not followed) for `needle`, its name included.
fn search(dir: &Path, needle: &[u8], seen: &mut std::collections::BTreeSet<(u64, u64)>, found: &mut Vec<PathBuf>, files: &mut u64, bytes: &mut u64) -> Result<()> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let contains = |data: &[u8]| data.windows(needle.len()).any(|w| w == needle);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(Error::os(&err, Some(dir))),
    };
    for entry in entries {
        let path = entry.map_err(|err| Error::os(&err, Some(dir)))?.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|err| Error::os(&err, Some(&path)))?;
        if !seen.insert((meta.dev(), meta.ino())) {
            continue;
        }
        if contains(path.as_os_str().as_encoded_bytes()) {
            found.push(path.clone());
        }
        if meta.is_dir() {
            search(&path, needle, seen, found, files, bytes)?;
        } else if meta.is_file() {
            let mut file = std::fs::File::open(&path).map_err(|err| Error::os(&err, Some(&path)))?;
            let (mut buffer, mut tail) = (vec![0u8; (1 << 20) + needle.len()], 0usize);
            *files += 1;
            loop {
                let n = file.read(&mut buffer[tail..]).map_err(|err| Error::os(&err, Some(&path)))?;
                if n == 0 {
                    break;
                }
                *bytes += n as u64;
                if contains(&buffer[..tail + n]) {
                    found.push(path.clone());
                    break;
                }
                let keep = (needle.len() - 1).min(tail + n);
                buffer.copy_within(tail + n - keep..tail + n, 0);
                tail = keep;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::text;

    #[test]
    fn identities_and_host_staging_names_are_checked() {
        assert!(validate_identity("3404c76b-0d87-477c-bdde-160e193fc934", "9837fab1c6aaa3338538bc70f577db45").is_ok());
        assert!(validate_identity("../escape", "").is_err());
        assert!(validate_identity("Not_A_Fleet", "").is_err());
        let host = Path::new("/h");
        assert_eq!(host_staging(host, &["jobs/a1".into()]).unwrap(), vec![PathBuf::from("/h/jobs/a1")]);
        assert!(host_staging(host, &["ledgers/x".into()]).is_err());
        assert!(host_staging(host, &["jobs/..".into()]).is_err());
    }

    #[test]
    fn rows_paths_and_a_marker_are_found_until_they_are_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (state, host) = (dir.path().join("control"), dir.path().join("host"));
        let fleet = "3404c76b-0d87-477c-bdde-160e193fc934";
        std::fs::create_dir_all(state.join("projects").join(fleet)).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        let db = Database::open(&state.join("control.sqlite"), false, 30.0, false).unwrap();
        db.executescript("PRAGMA journal_mode=WAL; CREATE TABLE operations(id INTEGER PRIMARY KEY, fleet TEXT, body TEXT);").unwrap();
        db.execute("INSERT INTO operations(fleet, body) VALUES(?, 'canary-7f3a')", &[text(fleet)]).unwrap();
        let archive = state.join("run-archives");
        let report = audit(&state, &host, &archive, fleet, "", Some("canary-7f3a")).unwrap();
        assert!(!report.clean);
        assert_eq!(report.remains.len(), 2, "{report:?}");
        assert!(!report.marker.is_empty());

        std::fs::remove_dir(state.join("projects").join(fleet)).unwrap();
        db.execute("DELETE FROM operations WHERE fleet=?", &[text(fleet)]).unwrap();
        assert!(truncate_wal(&state.join("control.sqlite")).unwrap());
        let report = audit(&state, &host, &archive, fleet, "", Some("canary-7f3a")).unwrap();
        assert!(report.clean, "secure_delete and a truncated WAL leave no copy: {report:?}");
    }

    /// The vendored SQLite's `rebuildPage` scrub (vendor/libsqlite3-sys/SOURCE.md): a page
    /// rebuild moves cells and, unpatched, leaves a copy of one in the gap that survives
    /// the cell's secure deletion. The file then holds no byte of the deleted fleet.
    #[test]
    fn a_deleted_row_leaves_no_copy_after_a_page_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sqlite");
        let fleet_id = |n| format!("1730474b-0d87-477c-bdde-{n:012x}");
        let db = Database::open(&path, false, 30.0, false).unwrap();
        assert_eq!(db.first("PRAGMA secure_delete", &[]).unwrap(), Some(rusqlite::types::Value::Integer(1)));
        db.executescript("PRAGMA page_size=512; PRAGMA journal_mode=WAL;
             CREATE TABLE operations(id INTEGER PRIMARY KEY, fleet TEXT NOT NULL, body TEXT NOT NULL);
             CREATE INDEX by_fleet ON operations(fleet); BEGIN;").unwrap();
        // These record sizes and insertion order trigger a leaf rebuild that, unpatched,
        // leaves a copy of fleet 404 in the page's unallocated region.
        for (row, id, copies) in [(131, 225, 9), (126, 171, 1), (124, 444, 5), (119, 174, 12), (128, 74, 2),
                                  (122, 446, 9), (36, 376, 9), (127, 404, 1), (124, 241, 7)] {
            let id = fleet_id(id);
            db.execute("INSERT OR REPLACE INTO operations VALUES(?,?,?)",
                       &[rusqlite::types::Value::Integer(row), text(&id), text(&id.repeat(copies))]).unwrap();
        }
        db.commit().unwrap();
        assert_eq!(db.execute("DELETE FROM operations WHERE fleet=?", &[text(&fleet_id(404))]).unwrap(), 1);
        db.close().unwrap();
        assert!(truncate_wal(&path).unwrap());
        let data = std::fs::read(&path).unwrap();
        let needle = fleet_id(404);
        assert!(!data.windows(needle.len()).any(|w| w == needle.as_bytes()), "a copy of the deleted row survived");
        assert!(!std::path::Path::new(&format!("{}-wal", path.display())).metadata().is_ok_and(|m| m.len() > 0));
    }
}
