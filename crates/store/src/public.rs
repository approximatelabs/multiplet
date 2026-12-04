//! Public API catalog tables inside `control.sqlite` (retired `<state>/public/public.sqlite`).
//!
//! Display names and create request ids of standalone public fleets (`public_fleets`),
//! deletion tombstones (`deleted`), registered models, sealed secret values, the dataset
//! catalog (`datasets`, `versions`, `tags`, `uploads`, `seeds`, `reserved`), local run copies
//! (`copies`), and exports (`exports`).
//!
//! All SQL stays inside `multiplet-store` so `control.sqlite` is the single SQLite database
//! under `<state>`, guarded by `writer.lock` and `PRAGMA secure_delete=ON`.
use crate::sql::{row, rows, write};
use crate::storage::Database;
use kernel::Result;
use rusqlite::params;
use std::collections::BTreeMap;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS public_fleets(fleet_id TEXT PRIMARY KEY, display_name TEXT NOT NULL UNIQUE,
  request_id TEXT NOT NULL UNIQUE, created_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS deleted(fleet_id TEXT PRIMARY KEY, deleted_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS models(name TEXT PRIMARY KEY, endpoint TEXT NOT NULL, updated_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS secrets(name TEXT PRIMARY KEY, sealed BLOB NOT NULL, updated_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS datasets(name TEXT PRIMARY KEY, created_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS versions(name TEXT NOT NULL, digest TEXT NOT NULL, state TEXT NOT NULL,
  files INTEGER NOT NULL, bytes INTEGER NOT NULL, blobs TEXT NOT NULL, source TEXT,
  created_at REAL NOT NULL, completed_at REAL, PRIMARY KEY(name, digest));
CREATE TABLE IF NOT EXISTS tags(name TEXT NOT NULL, tag TEXT NOT NULL, digest TEXT NOT NULL,
  updated_at REAL NOT NULL, PRIMARY KEY(name, tag));
CREATE TABLE IF NOT EXISTS uploads(upload_id TEXT PRIMARY KEY, sha256 TEXT NOT NULL, size INTEGER NOT NULL,
  state TEXT NOT NULL, error TEXT, created_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS seeds(fleet_id TEXT NOT NULL, volume TEXT NOT NULL, name TEXT NOT NULL,
  digest TEXT NOT NULL, ref TEXT NOT NULL, mount TEXT, read_only INTEGER NOT NULL, PRIMARY KEY(fleet_id, volume));
CREATE TABLE IF NOT EXISTS reserved(sha256 TEXT PRIMARY KEY, at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS copies(fleet_id TEXT NOT NULL, n INTEGER NOT NULL, digest TEXT NOT NULL,
  confirmed_at REAL, PRIMARY KEY(fleet_id, n));
CREATE TABLE IF NOT EXISTS exports(export_id TEXT PRIMARY KEY, fleet_id TEXT NOT NULL, request_id TEXT NOT NULL UNIQUE,
  dataset TEXT, tag TEXT, created_at REAL NOT NULL);
CREATE INDEX IF NOT EXISTS uploads_by_sha ON uploads(sha256, state, created_at);
CREATE INDEX IF NOT EXISTS seeds_by_name ON seeds(name, digest, fleet_id);
CREATE INDEX IF NOT EXISTS exports_by_fleet ON exports(fleet_id, created_at);
";

pub(crate) const TABLES: [&str; 12] = [
    "public_fleets",
    "deleted",
    "models",
    "secrets",
    "datasets",
    "versions",
    "tags",
    "uploads",
    "seeds",
    "reserved",
    "copies",
    "exports",
];

pub struct Fleet {
    pub fleet_id: String,
    pub display_name: String,
    pub request_id: String,
    pub created_at: f64,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VersionState {
    Pending,
    Complete,
    #[serde(untagged)]
    Other(String),
}

impl VersionState {
    pub fn read(name: String) -> Self {
        match name.as_str() {
            "pending" => Self::Pending,
            "complete" => Self::Complete,
            _ => Self::Other(name),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Pending => "pending",
            Self::Complete => "complete",
            Self::Other(name) => name,
        }
    }
}

#[derive(Clone)]
pub struct Version {
    pub name: String,
    pub digest: String,
    pub state: VersionState,
    pub files: i64,
    pub bytes: i64,
    /// `[[sha256, size]]` the version needs.
    pub blobs: Vec<(String, i64)>,
    /// JSON-serialized dataset source provenance (opaque to the store).
    pub source_json: Option<String>,
    pub created_at: f64,
    pub completed_at: Option<f64>,
}

#[derive(Clone)]
pub struct Seed {
    pub fleet_id: String,
    pub volume: String,
    pub name: String,
    pub digest: String,
    pub reference: String,
    pub mount: Option<String>,
    pub read_only: bool,
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UploadState {
    Uploading,
    Verified,
    Failed,
    Claimed,
    #[serde(untagged)]
    Other(String),
}

impl UploadState {
    pub fn read(name: &str) -> Self {
        match name {
            "uploading" => Self::Uploading,
            "verified" => Self::Verified,
            "failed" => Self::Failed,
            "claimed" => Self::Claimed,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Uploading => "uploading",
            Self::Verified => "verified",
            Self::Failed => "failed",
            Self::Claimed => "claimed",
            Self::Other(name) => name,
        }
    }
}

pub struct Upload {
    pub sha256: String,
    pub size: i64,
    pub state: UploadState,
    pub error: Option<String>,
}

// ---- reserved blobs

pub fn reserve<'a>(db: &Database, shas: impl IntoIterator<Item = &'a str>, now: f64) -> Result<()> {
    for sha in shas {
        write(db, "INSERT OR REPLACE INTO reserved VALUES(?, ?)", params![sha, now])?;
    }
    Ok(())
}

pub fn release<'a>(db: &Database, shas: impl IntoIterator<Item = &'a str>) -> Result<()> {
    for sha in shas {
        write(db, "DELETE FROM reserved WHERE sha256=?", [sha])?;
    }
    Ok(())
}

pub fn reserved(db: &Database, sha: &str, now: f64) -> Result<bool> {
    Ok(row(db, "SELECT EXISTS(SELECT 1 FROM reserved WHERE sha256=? AND at > ?)", params![sha, now - 3600.], |r| r.get::<_, bool>(0))?.unwrap_or(false))
}

// ---- public_fleets & deleted tombstones

fn fleet_row(r: &rusqlite::Row) -> rusqlite::Result<Fleet> {
    Ok(Fleet { fleet_id: r.get(0)?, display_name: r.get(1)?, request_id: r.get(2)?, created_at: r.get(3)? })
}

pub fn fleet(db: &Database, id: &str) -> Result<Option<Fleet>> {
    row(db, "SELECT fleet_id, display_name, request_id, created_at FROM public_fleets WHERE fleet_id=?", [id], fleet_row)
}

pub fn fleet_by_request(db: &Database, rid: &str) -> Result<Option<Fleet>> {
    row(db, "SELECT fleet_id, display_name, request_id, created_at FROM public_fleets WHERE request_id=?", [rid], fleet_row)
}

pub fn fleet_by_name(db: &Database, name: &str) -> Result<Option<Fleet>> {
    row(db, "SELECT fleet_id, display_name, request_id, created_at FROM public_fleets WHERE display_name=?", [name], fleet_row)
}

pub fn fleets(db: &Database) -> Result<Vec<Fleet>> {
    rows(db, "SELECT fleet_id, display_name, request_id, created_at FROM public_fleets ORDER BY fleet_id", [], fleet_row)
}

pub fn add_fleet(db: &Database, f: &Fleet) -> Result<()> {
    write(db, "INSERT INTO public_fleets VALUES(?,?,?,?)", params![f.fleet_id, f.display_name, f.request_id, f.created_at])?;
    Ok(())
}

pub fn drop_fleet(db: &Database, id: &str, tombstone: bool, now: f64) -> Result<()> {
    write(db, "DELETE FROM public_fleets WHERE fleet_id=?", [id])?;
    write(db, "DELETE FROM seeds WHERE fleet_id=?", [id])?;
    write(db, "DELETE FROM exports WHERE fleet_id=?", [id])?;
    write(db, "DELETE FROM copies WHERE fleet_id=?", [id])?;
    if tombstone {
        write(db, "INSERT OR REPLACE INTO deleted VALUES(?,?)", params![id, now])?;
    }
    Ok(())
}

pub fn mark_deleted(db: &Database, id: &str, now: f64) -> Result<()> {
    write(db, "INSERT OR IGNORE INTO deleted VALUES(?,?)", params![id, now])?;
    Ok(())
}

pub fn deleted(db: &Database, id: &str) -> Result<Option<f64>> {
    row(db, "SELECT deleted_at FROM deleted WHERE fleet_id=?", [id], |r| r.get(0))
}

/// Whether the public catalog holds any records belonging to `fleet_id` (fleet row, seeds,
/// exports, copies, or `fleet-<id>.%` saved-run datasets).
pub fn has_fleet_records(db: &Database, fleet_id: &str) -> Result<bool> {
    let prefix = format!("fleet-{fleet_id}.%");
    for (sql, arg) in [
        ("SELECT 1 FROM public_fleets WHERE fleet_id=? LIMIT 1", fleet_id),
        ("SELECT 1 FROM seeds WHERE fleet_id=? LIMIT 1", fleet_id),
        ("SELECT 1 FROM exports WHERE fleet_id=? LIMIT 1", fleet_id),
        ("SELECT 1 FROM copies WHERE fleet_id=? LIMIT 1", fleet_id),
        ("SELECT 1 FROM datasets WHERE name LIKE ? LIMIT 1", prefix.as_str()),
    ] {
        if row(db, sql, [arg], |_| Ok(()))?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---- models

pub fn models(db: &Database) -> Result<Vec<(String, String, f64)>> {
    rows(db, "SELECT name, endpoint, updated_at FROM models ORDER BY name", [], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?))
    })
}

pub fn set_model(db: &Database, name: &str, endpoint_json: &str, now: f64) -> Result<()> {
    write(db, "INSERT OR REPLACE INTO models VALUES(?,?,?)", params![name, endpoint_json, now])?;
    Ok(())
}

pub fn delete_model(db: &Database, name: &str) -> Result<bool> {
    Ok(write(db, "DELETE FROM models WHERE name=?", [name])? > 0)
}

// ---- secrets (ciphertext only; sealing key stays under `<state>/public/secrets.key`)

pub fn set_secret_sealed(db: &Database, name: &str, sealed: &[u8], now: f64) -> Result<()> {
    write(db, "INSERT OR REPLACE INTO secrets VALUES(?,?,?)", params![name, sealed, now])?;
    Ok(())
}

pub fn secret_sealed(db: &Database, name: &str) -> Result<Option<Vec<u8>>> {
    row(db, "SELECT sealed FROM secrets WHERE name=?", [name], |r| r.get(0))
}

pub fn secrets(db: &Database) -> Result<Vec<(String, f64)>> {
    rows(db, "SELECT name, updated_at FROM secrets ORDER BY name", [], |r| Ok((r.get(0)?, r.get(1)?)))
}

pub fn delete_secret(db: &Database, name: &str) -> Result<bool> {
    Ok(write(db, "DELETE FROM secrets WHERE name=?", [name])? > 0)
}

// ---- datasets, versions, tags

pub fn datasets(db: &Database) -> Result<Vec<(String, f64)>> {
    rows(db, "SELECT name, created_at FROM datasets ORDER BY name", [], |r| Ok((r.get(0)?, r.get(1)?)))
}

pub fn dataset(db: &Database, name: &str) -> Result<Option<f64>> {
    row(db, "SELECT created_at FROM datasets WHERE name=?", [name], |r| r.get(0))
}

pub fn add_dataset(db: &Database, name: &str, now: f64) -> Result<()> {
    write(db, "INSERT OR IGNORE INTO datasets VALUES(?,?)", params![name, now])?;
    Ok(())
}

pub fn delete_dataset(db: &Database, name: &str) -> Result<()> {
    write(db, "DELETE FROM datasets WHERE name=?", [name])?;
    write(db, "DELETE FROM versions WHERE name=?", [name])?;
    write(db, "DELETE FROM tags WHERE name=?", [name])?;
    Ok(())
}

fn version_row(r: &rusqlite::Row) -> rusqlite::Result<Version> {
    let blobs: String = r.get(5)?;
    let source_json: Option<String> = r.get(6)?;
    Ok(Version {
        name: r.get(0)?,
        digest: r.get(1)?,
        state: VersionState::read(r.get(2)?),
        files: r.get(3)?,
        bytes: r.get(4)?,
        blobs: serde_json::from_str(&blobs).unwrap_or_default(),
        source_json,
        created_at: r.get(7)?,
        completed_at: r.get(8)?,
    })
}

const VERSION_SELECT: &str = "SELECT name, digest, state, files, bytes, blobs, source, created_at, completed_at FROM versions";

pub fn versions(db: &Database, name: &str) -> Result<Vec<Version>> {
    rows(db, &format!("{VERSION_SELECT} WHERE name=? ORDER BY created_at DESC"), [name], version_row)
}

pub fn version(db: &Database, name: &str, digest: &str) -> Result<Option<Version>> {
    row(db, &format!("{VERSION_SELECT} WHERE name=? AND digest=?"), [name, digest], version_row)
}

pub fn add_version(db: &Database, v: &Version) -> Result<()> {
    let blobs_json = serde_json::to_string(&v.blobs).unwrap_or_else(|_| "[]".into());
    write(
        db,
        "INSERT OR IGNORE INTO versions VALUES(?,?,?,?,?,?,?,?,?)",
        params![
            v.name,
            v.digest,
            v.state.name(),
            v.files,
            v.bytes,
            blobs_json,
            v.source_json.as_deref(),
            v.created_at,
            v.completed_at
        ],
    )?;
    Ok(())
}

pub fn complete_version(db: &Database, name: &str, digest: &str, now: f64) -> Result<()> {
    write(
        db,
        "UPDATE versions SET state='complete', completed_at=? WHERE name=? AND digest=? AND state!='complete'",
        params![now, name, digest],
    )?;
    Ok(())
}

pub fn delete_version(db: &Database, name: &str, digest: &str) -> Result<()> {
    write(db, "DELETE FROM versions WHERE name=? AND digest=?", [name, digest])?;
    write(db, "DELETE FROM tags WHERE name=? AND digest=?", [name, digest])?;
    Ok(())
}

pub fn tags(db: &Database, name: &str) -> Result<BTreeMap<String, String>> {
    let list = rows(db, "SELECT tag, digest FROM tags WHERE name=? ORDER BY tag", [name], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(list.into_iter().collect())
}

pub fn set_tag(db: &Database, name: &str, tag: &str, digest: &str, now: f64) -> Result<()> {
    write(db, "INSERT OR REPLACE INTO tags VALUES(?,?,?,?)", params![name, tag, digest, now])?;
    Ok(())
}

pub fn delete_tag(db: &Database, name: &str, tag: &str) -> Result<bool> {
    Ok(write(db, "DELETE FROM tags WHERE name=? AND tag=?", [name, tag])? > 0)
}

// ---- uploads

pub fn upload(db: &Database, id: &str) -> Result<Option<Upload>> {
    row(db, "SELECT sha256, size, state, error FROM uploads WHERE upload_id=?", [id], |r| {
        let state = UploadState::read(&r.get::<_, String>(2)?);
        Ok(Upload { sha256: r.get(0)?, size: r.get(1)?, state, error: r.get(3)? })
    })
}

pub fn add_upload(db: &Database, id: &str, sha: &str, size: i64, now: f64) -> Result<()> {
    write(db, "INSERT INTO uploads VALUES(?,?,?,'uploading',NULL,?)", params![id, sha, size, now])?;
    Ok(())
}

pub fn set_upload(db: &Database, id: &str, state: UploadState, error: Option<&str>) -> Result<()> {
    write(db, "UPDATE uploads SET state=?, error=? WHERE upload_id=?", params![state.name(), error, id])?;
    Ok(())
}

pub fn claim<'a>(db: &Database, shas: impl IntoIterator<Item = &'a str>) -> Result<()> {
    for sha in shas {
        write(db, "UPDATE uploads SET state='claimed' WHERE sha256=? AND state='verified'", [sha])?;
    }
    Ok(())
}

pub fn claim_asset(db: &Database, sha: &str) -> Result<()> {
    write(
        db,
        "UPDATE uploads SET state='claimed' WHERE upload_id=(
            SELECT upload_id FROM uploads WHERE sha256=? AND state='verified'
            ORDER BY created_at, upload_id LIMIT 1)",
        [sha],
    )?;
    Ok(())
}

pub fn unclaimed_upload(db: &Database, sha: &str) -> Result<Option<f64>> {
    Ok(row(
        db,
        "SELECT max(created_at) FROM uploads WHERE sha256=? AND state IN ('uploading','verified')",
        [sha],
        |r| r.get::<_, Option<f64>>(0),
    )?
    .flatten())
}

// ---- seeds

fn seed_row(r: &rusqlite::Row) -> rusqlite::Result<Seed> {
    Ok(Seed {
        fleet_id: r.get(0)?,
        volume: r.get(1)?,
        name: r.get(2)?,
        digest: r.get(3)?,
        reference: r.get(4)?,
        mount: r.get(5)?,
        read_only: r.get(6)?,
    })
}

pub fn add_seed(db: &Database, s: &Seed) -> Result<()> {
    write(
        db,
        "INSERT OR REPLACE INTO seeds VALUES(?,?,?,?,?,?,?)",
        params![s.fleet_id, s.volume, s.name, s.digest, s.reference, s.mount, s.read_only],
    )?;
    Ok(())
}

pub fn seeds_of(db: &Database, fleet: &str) -> Result<Vec<Seed>> {
    rows(db, "SELECT fleet_id, volume, name, digest, ref, mount, read_only FROM seeds WHERE fleet_id=? ORDER BY volume", [fleet], seed_row)
}

pub fn seeds_from(db: &Database, name: &str, digest: Option<&str>) -> Result<Vec<Seed>> {
    rows(
        db,
        "SELECT fleet_id, volume, name, digest, ref, mount, read_only FROM seeds WHERE name=? AND (?2 IS NULL OR digest=?2) ORDER BY fleet_id DESC",
        params![name, digest],
        seed_row,
    )
}

// ---- exports

pub fn export_by_request(db: &Database, rid: &str) -> Result<Option<(String, String, Option<String>, Option<String>)>> {
    row(db, "SELECT export_id, fleet_id, dataset, tag FROM exports WHERE request_id=?", [rid], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
}

pub fn export(db: &Database, id: &str) -> Result<Option<(String, String, Option<String>, Option<String>)>> {
    row(db, "SELECT export_id, fleet_id, dataset, tag FROM exports WHERE export_id=?", [id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
}

pub fn exports_of(db: &Database, fleet: &str) -> Result<Vec<String>> {
    rows(db, "SELECT export_id FROM exports WHERE fleet_id=? ORDER BY created_at", [fleet], |r| r.get(0))
}

pub fn add_export(db: &Database, id: &str, fleet: &str, rid: &str, dataset: Option<&str>, tag: Option<&str>, now: f64) -> Result<()> {
    write(db, "INSERT INTO exports VALUES(?,?,?,?,?,?)", params![id, fleet, rid, dataset, tag, now])?;
    Ok(())
}

// ---- copies

pub fn copy(db: &Database, fleet: &str, n: i64) -> Result<Option<(String, Option<f64>)>> {
    row(db, "SELECT digest, confirmed_at FROM copies WHERE fleet_id=? AND n=?", params![fleet, n], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
}

pub fn newest_copy(db: &Database, fleet: &str) -> Result<Option<(i64, String)>> {
    row(db, "SELECT n, digest FROM copies WHERE fleet_id=? ORDER BY n DESC LIMIT 1", [fleet], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
}

pub fn set_copy(db: &Database, fleet: &str, n: i64, digest: &str, confirmed_at: Option<f64>) -> Result<()> {
    write(
        db,
        "INSERT INTO copies VALUES(?,?,?,?) ON CONFLICT(fleet_id, n) DO UPDATE SET digest=excluded.digest, confirmed_at=coalesce(copies.confirmed_at, excluded.confirmed_at)",
        params![fleet, n, digest, confirmed_at],
    )?;
    Ok(())
}

pub fn copy_manifests(db: &Database) -> Result<Vec<String>> {
    rows(db, "SELECT digest FROM copies", [], |r| r.get(0))
}
