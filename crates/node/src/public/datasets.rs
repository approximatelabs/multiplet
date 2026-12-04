//! The dataset catalog of the public API (node/api/SPEC.md "Public API", spec/DATASETS.md):
//! names, versions and tags here, every blob (and each version's canonical manifest) in
//! `<state>/public/blobs/<sha256>`, uploaded in parts through `/cp/v1/uploads`. The node's
//! dataset cache pulls a version from this listener with capability URLs, exactly as it
//! pulls from presigned object-store URLs.
use super::fleets::Prepared;
use super::store::UploadState;
use super::{bad, error, error_with, internal, not_found, store, Answer, Ctx, Reply};
use nodecore::api::PublicReply;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

type R<T> = std::result::Result<T, Reply>;

const PART_SIZE: i64 = 16 * 1024 * 1024;

fn sha_ok(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(super) fn name_ok(t: &str) -> bool {
    t.len() <= 63
        && t.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}
fn spec_err(e: multiplet_spec::Error) -> Reply {
    bad(e.message)
}

// ---- bytes on this listener

/// A file as the answer, honouring `Range: bytes=N-` (a resumed pull).
pub(super) fn serve_file(c: &Ctx, path: &Path) -> Answer {
    let mut f = std::fs::File::open(path).map_err(|_| not_found("no such object"))?;
    let len = f.metadata().map_err(internal)?.len();
    let start = c
        .request
        .header("Range")
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.strip_suffix('-'))
        .and_then(|n| n.parse::<u64>().ok());
    let mut headers = vec![("Content-Type".to_string(), "application/octet-stream".to_string())];
    let (status, length) = match start {
        Some(n) if n >= len && len > 0 => return Err(error(416, "range", "the range starts past the object")),
        Some(n) => {
            f.seek(SeekFrom::Start(n)).map_err(internal)?;
            headers.push(("Content-Range".into(), format!("bytes {n}-{}/{len}", len.saturating_sub(1))));
            (206, len - n)
        }
        None => (200, len),
    };
    Ok(Reply::Raw(PublicReply { status, headers, body: Box::new(f), length }))
}

pub fn serve_blob(c: &Ctx, sha: &str) -> Answer {
    c.capable(&format!("/cp/v1/blobs/{sha}"))?;
    if !sha_ok(sha) {
        return Err(not_found("no such blob"));
    }
    serve_file(c, &c.store.blob_path(sha))
}
fn blob_url(c: &Ctx, sha: &str) -> R<String> {
    c.capability_url(&format!("/cp/v1/blobs/{sha}"))
}

// ---- uploads

fn part_path(c: &Ctx, id: &str, n: i64) -> PathBuf {
    c.store.dir.join("uploads").join(id).join(format!("part-{n}"))
}
fn parts(size: i64) -> i64 {
    ((size + PART_SIZE - 1) / PART_SIZE).max(1)
}
fn pending_parts(c: &Ctx, id: &str, upload: &store::Upload) -> R<Vec<Value>> {
    let size = upload.size;
    let mut urls = vec![];
    if upload.state == UploadState::Uploading {
        for n in 1..=parts(size) {
            let offset = (n - 1) * PART_SIZE;
            let length = PART_SIZE.min(size - offset);
            let have = std::fs::metadata(part_path(c, id, n)).map_or(-1, |m| m.len() as i64);
            if have != length {
                let url = c.capability_url(&format!("/cp/v1/uploads/{id}/parts/{n}"))?;
                urls.push(json!({"part_number":n,"url":url,"offset":offset,"length":length}));
            }
        }
    }
    Ok(urls)
}

fn upload_view(c: &Ctx, id: &str) -> R<Value> {
    let upload = c.store.upload(id).map_err(internal)?.ok_or_else(|| not_found(format!("no upload {id}")))?;
    upload_response(c, id, upload)
}

fn upload_response(c: &Ctx, id: &str, upload: store::Upload) -> R<Value> {
    let urls = pending_parts(c, id, &upload)?;
    let state = if upload.state == UploadState::Claimed { UploadState::Verified } else { upload.state };
    Ok(json!({"upload_id":id,"sha256":upload.sha256,"size":upload.size,"state":state,"error":upload.error,
              "parts":parts(upload.size),"part_size":PART_SIZE,"urls":urls}))
}

pub fn start_upload(c: &Ctx) -> Answer {
    c.params(&[])?;
    let b = c.json()?;
    let sha = b["sha256"].as_str().filter(|s| sha_ok(s)).ok_or_else(|| bad("sha256 must be a 64-hex digest"))?;
    let size = b["size"].as_i64().filter(|n| *n >= 0).ok_or_else(|| bad("size must be a non-negative integer"))?;
    let id = store::uuid7();
    let publication = store::lock_assets(c.root).map_err(internal)?;
    c.store.add_upload(&id, sha, size).map_err(internal)?;
    if c.store.has_blob(sha, Some(size as u64)) {
        c.store.set_upload(&id, UploadState::Verified, None).map_err(internal)?;
    } else if size == 0 {
        drop(publication);
        return complete_upload(c, &id);
    }
    Ok(Reply::Json(201, upload_view(c, &id)?))
}

pub fn get_upload(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    Ok(Reply::Json(200, upload_view(c, id)?))
}

pub fn put_part(c: &Ctx, id: &str, n: &str) -> Answer {
    c.capable(&format!("/cp/v1/uploads/{id}/parts/{n}"))?;
    let upload = c.store.upload(id).map_err(internal)?.ok_or_else(|| not_found(format!("no upload {id}")))?;
    let size = upload.size;
    let n: i64 = n.parse().ok().filter(|n| (1..=parts(size)).contains(n)).ok_or_else(|| not_found("no such part"))?;
    if upload.state != UploadState::Uploading {
        return Err(error(409, "conflict", format!("the upload is {}", upload.state.name())));
    }
    let offset = (n - 1) * PART_SIZE;
    if c.body.len() as i64 != PART_SIZE.min(size - offset) {
        return Err(bad("the part has the wrong length"));
    }
    let path = part_path(c, id, n);
    kernel::fs::atomic_write(&path, c.body).map_err(internal)?;
    let etag = format!("\"{:x}\"", Sha256::digest(c.body));
    Ok(Reply::Raw(PublicReply {
        status: 200,
        headers: vec![("ETag".into(), etag)],
        body: Box::new(std::io::empty()),
        length: 0,
    }))
}

pub fn complete_upload(c: &Ctx, id: &str) -> Answer {
    let upload = c.store.upload(id).map_err(internal)?.ok_or_else(|| not_found(format!("no upload {id}")))?;
    if upload.state != UploadState::Uploading {
        return Ok(Reply::Json(200, upload_response(c, id, upload)?));
    }
    let missing = pending_parts(c, id, &upload)?;
    if !missing.is_empty() {
        return Err(error_with(409, "conflict", "parts are missing", json!({"missing":missing})));
    }
    let (sha, size) = (upload.sha256, upload.size);
    let staged = c.store.dir.join("uploads").join(format!("{id}.blob"));
    let result = (|| -> std::io::Result<String> {
        let mut out = std::fs::File::create(&staged)?;
        let mut h = Sha256::new();
        if size > 0 {
            for n in 1..=parts(size) {
                let data = std::fs::read(part_path(c, id, n))?;
                h.update(&data);
                out.write_all(&data)?;
            }
        }
        out.sync_all()?;
        Ok(format!("{:x}", h.finalize()))
    })();
    let state = match result {
        Ok(got) if got == sha => {
            let _publication = store::lock_assets(c.root).map_err(internal)?;
            std::fs::rename(&staged, c.store.blob_path(&sha)).map_err(internal)?;
            c.store.set_upload(id, UploadState::Verified, None).map_err(internal)?;
            UploadState::Verified
        }
        Ok(got) => {
            let _ = std::fs::remove_file(&staged);
            c.store.set_upload(id, UploadState::Failed, Some(&format!("the bytes hash to {got}, not {sha}"))).map_err(internal)?;
            UploadState::Failed
        }
        Err(e) => return Err(internal(e)),
    };
    let _ = std::fs::remove_dir_all(c.store.dir.join("uploads").join(id));
    let mut v = upload_view(c, id)?;
    v["state"] = state.name().into();
    Ok(Reply::Json(200, v))
}

// ---- the catalog

fn version_source(v: &store::Version) -> Option<Value> {
    v.source_json.as_deref().and_then(|s| serde_json::from_str(s).ok())
}

fn version_json(c: &Ctx, v: &store::Version, tags: &std::collections::BTreeMap<String, String>) -> R<Value> {
    let fleets = c.store.seeds_from(&v.name, Some(&v.digest)).map_err(internal)?.len();
    let names: Vec<&String> = tags.iter().filter(|(_, d)| *d == &v.digest).map(|(t, _)| t).collect();
    Ok(json!({"digest": v.digest, "state": v.state, "files": v.files, "bytes": v.bytes, "blobs": v.blobs.len(),
              "created_at": store::iso(v.created_at), "completed_at": v.completed_at.map(store::iso), "tags": names,
              "source": version_source(v), "fleets": fleets}))
}

pub fn list(c: &Ctx) -> Answer {
    c.params(&[])?;
    let mut items = vec![];
    for (name, created) in c.store.datasets().map_err(internal)? {
        let versions = c.store.versions(&name).map_err(internal)?;
        let tags = c.store.tags(&name).map_err(internal)?;
        let latest = match tags.get("latest").map(String::as_str) {
            Some(d) => versions.iter().find(|v| v.digest == d).map(|v| json!({"digest": v.digest, "files": v.files, "bytes": v.bytes, "source": version_source(v)})),
            None => None,
        };
        let fleets = c.store.seeds_from(&name, None).map_err(internal)?.len();
        items.push(json!({"name": name, "created_at": store::iso(created), "versions": versions.len(), "tags": tags, "latest": latest, "fleets": fleets}));
    }
    Ok(Reply::Json(200, json!({"items": items})))
}

pub fn create(c: &Ctx) -> Answer {
    c.params(&[])?;
    let b = c.json()?;
    let name = b["name"].as_str().filter(|n| name_ok(n)).ok_or_else(|| bad("name: lowercase letters, digits, dots, dashes, underscores; at most 63"))?;
    c.store.add_dataset(name).map_err(internal)?;
    let created = c.store.dataset(name).map_err(internal)?.unwrap_or_else(store::now);
    Ok(Reply::Json(200, json!({"name": name, "created_at": store::iso(created)})))
}

pub fn get(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    let created = c.store.dataset(name).map_err(internal)?.ok_or_else(|| not_found(format!("no dataset {name}")))?;
    let tags = c.store.tags(name).map_err(internal)?;
    let versions = c.store.versions(name).map_err(internal)?;
    let items = versions.iter().take(100).map(|v| version_json(c, v, &tags)).collect::<R<Vec<_>>>()?;
    let fleets = c.store.seeds_from(name, None).map_err(internal)?.len();
    Ok(Reply::Json(200, json!({"name": name, "created_at": store::iso(created), "tags": tags, "versions": items, "fleets": fleets})))
}

fn missing(c: &Ctx, v: &store::Version) -> Vec<Value> {
    v.blobs.iter().filter(|(sha, size)| !c.store.has_blob(sha, Some(*size as u64))).map(|(sha, size)| json!({"sha256": sha, "size": size})).collect()
}

pub fn push_version(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    if c.store.dataset(name).map_err(internal)?.is_none() {
        return Err(not_found(format!("no dataset {name}")));
    }
    let b = c.json()?;
    let manifest = b.get("manifest").ok_or_else(|| bad("manifest is required"))?;
    let v = add_version(c, name, manifest, None)?;
    let mut out = version_json(c, &v, &c.store.tags(name).map_err(internal)?)?;
    out["name"] = name.into();
    out["missing"] = missing(c, &v).into();
    Ok(Reply::Json(200, out))
}

/// Check a manifest, keep its canonical bytes as the blob at its digest, record the version.
fn add_version(c: &Ctx, name: &str, manifest: &Value, source: Option<Value>) -> R<store::Version> {
    use multiplet_spec::datasets as fmt;
    let checked = fmt::check(manifest, false, Some(fmt::MAX_BLOB), Some(fmt::MAX_FILES)).map_err(spec_err)?;
    let (version, canonical) = version_record(name, &checked, source)?;
    register_version(c, &version, &canonical)
}

fn version_record(name: &str, checked: &Value, source: Option<Value>) -> R<(store::Version, Vec<u8>)> {
    use multiplet_spec::datasets as fmt;
    let canonical = fmt::canonical(checked);
    let digest = format!("{:x}", Sha256::digest(&canonical));
    let (files, bytes) = fmt::totals(checked);
    let table = checked["blobs"].as_array().ok_or_else(|| internal("checked manifest has no blob table"))?;
    let blobs = table.iter().map(|row| {
        let sha = row["sha256"].as_str().ok_or_else(|| internal("checked blob has no digest"))?;
        let size = row["size"].as_i64().ok_or_else(|| internal("checked blob has no size"))?;
        Ok((sha.to_owned(), size))
    }).collect::<R<_>>()?;
    let v = store::Version {
        name: name.into(), digest, state: store::VersionState::Pending,
        files: files.as_i64().unwrap_or(0), bytes: bytes.as_i64().unwrap_or(0),
        blobs, source_json: source.map(|s| s.to_string()), created_at: store::now(), completed_at: None,
    };
    Ok((v, canonical))
}

fn register_version(c: &Ctx, v: &store::Version, canonical: &[u8]) -> R<store::Version> {
    let digest = &v.digest;
    c.store.reserve([digest.as_str()]).map_err(internal)?;
    if !c.store.has_blob(digest, Some(canonical.len() as u64)) {
        kernel::fs::atomic_write(&c.store.blob_path(digest), canonical).map_err(internal)?;
    }
    c.store.add_version(v).map_err(internal)?;
    c.store.release([digest.as_str()]).map_err(internal)?;
    c.store.version(&v.name, digest).map_err(internal)?.ok_or_else(|| internal("the version vanished"))
}

fn finish_version(c: &Ctx, name: &str, digest: &str, tag: Option<&str>) -> R<store::Version> {
    let v = c.store.version(name, digest).map_err(internal)?.ok_or_else(|| not_found(format!("no version {digest} of {name}")))?;
    let gone = missing(c, &v);
    if !gone.is_empty() {
        return Err(error_with(409, "conflict", "blobs are missing", json!({"missing": gone})));
    }
    c.store.complete_version(name, digest).map_err(internal)?;
    c.store.claim(v.blobs.iter().map(|(s, _)| s.as_str()).chain([digest])).map_err(internal)?;
    c.store.set_tag(name, "latest", digest).map_err(internal)?;
    if let Some(t) = tag {
        if !name_ok(t) || t.len() == 64 {
            return Err(bad("a tag is a name, not a digest"));
        }
        c.store.set_tag(name, t, digest).map_err(internal)?;
    }
    c.store.version(name, digest).map_err(internal)?.ok_or_else(|| internal("the version vanished"))
}

pub fn complete_version(c: &Ctx, name: &str, digest: &str) -> Answer {
    c.params(&[])?;
    let b = c.json()?;
    let v = finish_version(c, name, digest, b["tag"].as_str())?;
    let mut out = version_json(c, &v, &c.store.tags(name).map_err(internal)?)?;
    out["name"] = name.into();
    Ok(Reply::Json(200, out))
}

/// `latest`, a tag or a digest, to a complete version.
pub(super) fn resolve(c: &Ctx, name: &str, reference: &str) -> R<store::Version> {
    if c.store.dataset(name).map_err(internal)?.is_none() {
        register_run(c, name).map_err(|e| not_found(format!("no dataset {name}: {e}")))?;
    }
    let digest = if sha_ok(reference) {
        reference.to_string()
    } else {
        c.store
            .tags(name)
            .map_err(internal)?
            .remove(reference)
            .ok_or_else(|| not_found(format!("dataset {name} has no tag {reference}")))?
    };
    match c.store.version(name, &digest).map_err(internal)? {
        Some(v) if v.state == store::VersionState::Complete => Ok(v),
        Some(_) => Err(error(409, "conflict", format!("version {digest} of {name} is not complete"))),
        None => Err(not_found(format!("dataset {name} has no version {digest}"))),
    }
}

pub(super) fn pull_body(c: &Ctx, v: &store::Version) -> R<Value> {
    let size = std::fs::metadata(c.store.blob_path(&v.digest)).map_or(0, |m| m.len());
    let blobs = v.blobs.iter().map(|(sha, n)| Ok(json!({"sha256": sha, "size": n, "url": blob_url(c, sha)?}))).collect::<R<Vec<Value>>>()?;
    Ok(json!({"manifest": {"url": blob_url(c, &v.digest)?, "size": size}, "blobs": blobs}))
}

pub fn get_version(c: &Ctx, name: &str, reference: &str) -> Answer {
    c.params(&[])?;
    let v = resolve(c, name, reference)?;
    let mut out = version_json(c, &v, &c.store.tags(name).map_err(internal)?)?;
    out["name"] = name.into();
    if let (Value::Object(o), Value::Object(p)) = (&mut out, pull_body(c, &v)?) {
        o.extend(p);
    }
    Ok(Reply::Json(200, out))
}

pub fn tag(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    let b = c.json()?;
    let tag = b["tag"].as_str().filter(|t| name_ok(t) && t.len() != 64).ok_or_else(|| bad("tag must be a name"))?;
    let digest = b["digest"].as_str().ok_or_else(|| bad("digest is required"))?;
    let v = resolve(c, name, digest)?;
    c.store.set_tag(name, tag, &v.digest).map_err(internal)?;
    Ok(Reply::Json(200, json!({"name": name, "tag": tag, "digest": v.digest})))
}

/// The fleets (not deleted) seeded from a dataset or one of its versions.
fn users(c: &Ctx, name: &str, digest: Option<&str>) -> R<Vec<String>> {
    let mut out = vec![];
    for s in c.store.seeds_from(name, digest).map_err(internal)? {
        if let Some(f) = c.store.fleet(&s.fleet_id).map_err(internal)? {
            out.push(format!("{} ({})", f.display_name, f.fleet_id));
        }
    }
    out.dedup();
    Ok(out)
}
fn refuse_if_used(c: &Ctx, name: &str, digest: Option<&str>, what: &str) -> R<()> {
    let u = users(c, name, digest)?;
    if u.is_empty() {
        return Ok(());
    }
    Err(error_with(409, "conflict", format!("{what} is used by fleets: {}", u.join(", ")), json!({"fleets": u})))
}

pub fn delete_tag(c: &Ctx, name: &str, tag: &str) -> Answer {
    c.params(&[])?;
    if !c.store.delete_tag(name, tag).map_err(internal)? {
        return Err(not_found(format!("dataset {name} has no tag {tag}")));
    }
    Ok(Reply::Json(200, json!({"name": name, "tag": tag, "deleted": true})))
}

pub fn delete_version(c: &Ctx, name: &str, reference: &str) -> Answer {
    c.params(&[])?;
    let digest = if sha_ok(reference) {
        reference.to_string()
    } else {
        resolve(c, name, reference)?.digest
    };
    c.store.version(name, &digest).map_err(internal)?.ok_or_else(|| not_found(format!("dataset {name} has no version {digest}")))?;
    refuse_if_used(c, name, Some(&digest), &format!("version {digest} of {name}"))?;
    c.store.delete_version(name, &digest).map_err(internal)?;
    collect_garbage(c)?;
    Ok(Reply::Json(200, json!({"name": name, "digest": digest, "deleted": true})))
}

pub fn delete(c: &Ctx, name: &str) -> Answer {
    c.params(&[])?;
    c.store.dataset(name).map_err(internal)?.ok_or_else(|| not_found(format!("no dataset {name}")))?;
    refuse_if_used(c, name, None, &format!("dataset {name}"))?;
    c.store.delete_dataset(name).map_err(internal)?;
    collect_garbage(c)?;
    Ok(Reply::Json(200, json!({"name": name, "deleted": true})))
}

/// Blobs no version names leave the store: at once once a version named them (a deleted
/// dataset or version), else after datasets.unclaimed_upload_keep_s.
pub(super) fn collect_garbage(c: &Ctx) -> R<()> {
    let _publication = store::lock_assets(c.root).map_err(internal)?;
    collect_garbage_store(&c.store).map_err(internal)
}

pub(super) fn collect_garbage_store(store: &store::Store) -> store::Result<()> {
    let grace_s = multiplet_config::get().datasets.unclaimed_upload_keep_s;
    let mut keep = std::collections::BTreeSet::new();
    // The raw manifests of kept run copies (what a restore sends as manifest.json).
    keep.extend(store.copy_manifests()?);
    for (name, _) in store.datasets()? {
        for v in store.versions(&name)? {
            keep.insert(v.digest.clone());
            keep.extend(v.blobs.into_iter().map(|(s, _)| s));
        }
    }
    for entry in std::fs::read_dir(store.dir.join("blobs")).map_err(|e| e.to_string())?.flatten() {
        let sha = entry.file_name().to_string_lossy().into_owned();
        if !sha_ok(&sha) {
            // An in-flight write (`<sha>.<random>.tmp`) is not a blob yet: only a stale one, left
            // by a crash, is removed.
            let stale = entry.metadata().and_then(|m| m.modified()).ok()
                .and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs_f64() > grace_s);
            if stale {
                let _ = std::fs::remove_file(entry.path());
            }
            continue;
        }
        if keep.contains(&sha) || store.reserved(&sha)? {
            continue;
        }
        let recent = store.unclaimed_upload(&sha)?.is_some_and(|at| store::now() - at < grace_s);
        if !recent {
            match std::fs::remove_file(entry.path()) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.to_string()),
                _ => (),
            }
        }
    }
    Ok(())
}

pub fn fleets_of(c: &Ctx, name: &str) -> Answer {
    c.params(&["digest", "cursor", "limit"])?;
    let mut items = vec![];
    for s in c.store.seeds_from(name, c.param("digest")).map_err(internal)? {
        let Some(f) = c.store.fleet(&s.fleet_id).map_err(internal)? else { continue };
        let state = c.node().get(&format!("/fleets/{}", f.fleet_id), "").map(|v| v["state"].clone()).unwrap_or(Value::Null);
        items.push(json!({"fleet_id": f.fleet_id, "display_name": f.display_name, "state": state, "created_at": store::iso(f.created_at),
                          "volumes": [seed_json(&s)]}));
    }
    Ok(Reply::Json(200, json!({"items": items, "next_cursor": null})))
}

fn seed_json(s: &store::Seed) -> Value {
    json!({"volume": s.volume, "mount": s.mount, "name": s.name, "digest": s.digest, "ref": s.reference, "read_only": s.read_only})
}

pub fn fleet_datasets(c: &Ctx, id: &str) -> Answer {
    c.params(&[])?;
    super::fleets::known(c, id)?;
    let items: Vec<Value> = c.store.seeds_of(id).map_err(internal)?.iter().map(seed_json).collect();
    Ok(Reply::Json(200, json!({"items": items})))
}

// ---- seeds of a fleet file or a build

/// Each dataset seed of the lowered spec resolved to a complete version (its digest
/// written into the spec); a seed naming another fleet resolves to that fleet's newest
/// saved run, registered as a version first.
pub(super) fn resolve_seeds(c: &Ctx, doc: &mut Value, p: &mut Prepared) -> R<()> {
    let Some(volumes) = doc.pointer_mut("/spec/volumes").and_then(Value::as_object_mut) else { return Ok(()) };
    for (volume, spec) in volumes.iter_mut() {
        let read_only = spec.pointer("/access/write").is_some_and(|w| w == "none" || w == &json!([]))
            || spec.get("readOnly") == Some(&Value::Bool(true))
            || spec.get("mode").and_then(Value::as_str) == Some("ro");
        let mount = spec.get("mount").and_then(Value::as_str).map(String::from);
        let Some(seed) = spec.get_mut("seed").filter(|s| s.is_object()) else { continue };
        let label = format!("storage.{volume}.seed");
        let reference = if let Some(fleet) = seed.get("fleet").and_then(Value::as_str) {
            match fleet_seed(c, fleet, seed.get("volume").and_then(Value::as_str)) {
                Ok(r) => r,
                Err(e) => {
                    p.errors.push(format!("{label}: {e}"));
                    continue;
                }
            }
        } else if let Some(r) = seed.get("dataset").and_then(Value::as_str) {
            r.to_string()
        } else {
            continue;
        };
        let (name, at) = reference.split_once('@').unwrap_or((&reference, "latest"));
        match resolve(c, name, at) {
            Ok(v) => {
                if seed.get("digest").and_then(Value::as_str).is_some_and(|d| d != v.digest) {
                    p.errors.push(format!("{label}: digest does not match {reference}"));
                    continue;
                }
                *seed = json!({"dataset": format!("{name}@{at}"), "digest": v.digest});
                p.seeds.push(store::Seed {
                    fleet_id: String::new(),
                    volume: volume.clone(),
                    name: name.into(),
                    digest: v.digest,
                    reference: at.into(),
                    mount,
                    read_only,
                });
            }
            Err(Reply::Json(_, e)) => p.errors.push(format!("{label}: {}", e.pointer("/error/message").and_then(Value::as_str).unwrap_or("unknown dataset"))),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Ask the node to pull every version the seeds name into its dataset cache.
pub(super) fn pull_seeds(c: &Ctx, seeds: &[store::Seed]) -> R<()> {
    let mut done = std::collections::BTreeSet::new();
    for s in seeds {
        if !done.insert(s.digest.clone()) {
            continue;
        }
        let v = c.store.version(&s.name, &s.digest).map_err(internal)?.ok_or_else(|| not_found(format!("version {} is gone", s.digest)))?;
        c.node().json("POST", &format!("/datasets/{}/pull", s.digest), &pull_body(c, &v)?)?.check()?;
    }
    Ok(())
}

/// A build's `{VOLUME: {dataset: NAME@REF, mount?}}` as the node takes it, `{VOLUME:
/// {digest, mount}}`, each version pulled when the build is submitted.
pub(super) fn resolve_build_seeds(c: &Ctx, seeds: &Value, pull: bool) -> R<Value> {
    let mut out = serde_json::Map::new();
    let mut uses = vec![];
    for (volume, seed) in seeds.as_object().ok_or_else(|| bad("seeds must be an object"))? {
        let reference = seed["dataset"].as_str().ok_or_else(|| bad(format!("seeds.{volume}.dataset is required")))?;
        let (name, at) = reference.split_once('@').unwrap_or((reference, "latest"));
        let v = resolve(c, name, at)?;
        let mount = seed.get("mount").and_then(Value::as_str).map(String::from).unwrap_or_else(|| format!("/{volume}"));
        out.insert(volume.clone(), json!({"digest": v.digest, "mount": mount}));
        uses.push(store::Seed { fleet_id: String::new(), volume: volume.clone(), name: name.into(), digest: v.digest, reference: at.into(), mount: Some(mount), read_only: true });
    }
    if pull {
        pull_seeds(c, &uses)?;
    }
    Ok(Value::Object(out))
}

/// The fleets seeded from this fleet's saved runs that are not deleted.
pub(super) fn dependents_of_fleet(c: &Ctx, id: &str) -> R<Vec<String>> {
    // Its saved runs and volume registrations (`fleet-<id>.run-<n>`, `fleet-<id>.<volume>`).
    let prefix = format!("fleet-{id}.");
    let mut out = vec![];
    for (name, _) in c.store.datasets().map_err(internal)? {
        if name.starts_with(&prefix) {
            out.extend(users(c, &name, None)?);
        }
    }
    out.retain(|u| !u.contains(id));
    Ok(out)
}

// ---- a directory, a fleet's export or saved run, as a version

/// Plan a directory as a version (the CLI's push, done here): its manifest and the bytes of
/// every blob, stored in the blob store.
pub(super) fn version_from_dir(c: &Ctx, name: &str, dir: &Path, source: Option<Value>, tag: Option<&str>) -> R<store::Version> {
    use multiplet_spec::datasets as fmt;
    let mut rows = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(top) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&top).map_err(internal)?.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let meta = std::fs::symlink_metadata(e.path()).map_err(internal)?;
            if meta.is_dir() {
                stack.push(e.path());
            } else if meta.is_file() {
                let rel = e.path().strip_prefix(dir).unwrap().to_string_lossy().into_owned();
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let mode = if meta.permissions().mode() & 0o111 != 0 { 0o755 } else { 0o644 };
                rows.push((rel, e.path(), meta.len(), meta.mtime(), mode));
            }
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let files: Vec<fmt::PlanFile> = rows
        .iter()
        .map(|(rel, full, size, _, mode)| fmt::PlanFile { path: rel.clone(), source: PathBuf::from(full.to_string_lossy().into_owned()), size: *size, mode: *mode })
        .collect();
    let mut hashes = std::collections::HashMap::new();
    for (rel, full, size, _, _) in &rows {
        hashes.insert(rel.clone(), fmt::hash_file(full, *size as usize).map_err(spec_err)?);
    }
    let mut read = |path: &std::path::Path, offset: u64, length: u64| -> multiplet_spec::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path).map_err(multiplet_spec::Error::from_io)?;
        f.seek(SeekFrom::Start(offset)).map_err(multiplet_spec::Error::from_io)?;
        let mut out = vec![];
        f.take(length).read_to_end(&mut out).map_err(multiplet_spec::Error::from_io)?;
        Ok(out)
    };
    let planned = fmt::plan(&files, &hashes, &mut fmt::PackCache::new(), &mut read).map_err(spec_err)?;
    let manifest = planned.manifest;
    let sources = planned.sources;
    let checked = fmt::check(&manifest, false, Some(fmt::MAX_BLOB), Some(fmt::MAX_FILES)).map_err(spec_err)?;
    let (v, canonical) = version_record(name, &checked, source)?;
    c.store.reserve(v.blobs.iter().map(|(sha, _)| sha.as_str())).map_err(internal)?;
    let registered = (|| -> R<store::Version> {
    for (sha, size) in &v.blobs {
        let size = *size as u64;
        if c.store.has_blob(sha, Some(size)) {
            continue;
        }
        let segments = sources.get(sha).map(Vec::as_slice).unwrap_or_default();
        let data = fmt::read_segments(segments, 0, size, &mut read).map_err(spec_err)?;
        kernel::fs::atomic_write(&c.store.blob_path(sha), &data).map_err(internal)?;
    }
    c.store.add_dataset(name).map_err(internal)?;
    let v = register_version(c, &v, &canonical)?;
    finish_version(c, name, &v.digest, tag)
    })();
    c.store.release(v.blobs.iter().map(|(sha, _)| sha.as_str())).map_err(internal)?;
    registered
}

/// A fleet's packed export, registered as a version of `dataset` (once).
pub(super) fn register_export(c: &Ctx, fleet: &str, export_id: &str, dataset: &str, tag: Option<&str>) -> R<Value> {
    let done = c.store.dir.join("exports").join(format!("{export_id}.json"));
    if let Ok(b) = std::fs::read(&done) {
        return serde_json::from_slice(&b).map_err(internal);
    }
    let bundle = c.root.join("exports").join(export_id).join("bundle.tar");
    let staging = c.store.dir.join("staging").join(export_id);
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(internal)?;
    let unpacked = (|| -> std::io::Result<()> {
        let mut a = tar::Archive::new(std::fs::File::open(&bundle)?);
        a.set_preserve_permissions(true);
        a.set_overwrite(true);
        a.unpack(&staging)
    })();
    let result = unpacked.map_err(|e| bad(format!("the export is not a readable tar: {e}"))).and_then(|()| {
        version_from_dir(c, dataset, &staging, Some(json!({"fleet": fleet, "export_id": export_id})), tag)
    });
    let _ = std::fs::remove_dir_all(&staging);
    let v = result?;
    let out = json!({"dataset": dataset, "digest": v.digest, "files": v.files, "bytes": v.bytes, "blobs": v.blobs.len(),
                     "origin": "node", "use": format!("seed: {{dataset: {dataset}@{}}}", v.digest)});
    kernel::fs::atomic_json(&done, &out).map_err(internal)?;
    Ok(out)
}

/// A saved run named as a dataset (`fleet-<id>.run-<n>`), registered from the node's run
/// version on first use: its manifest and blobs as they are.
pub(super) fn register_run(c: &Ctx, name: &str) -> std::result::Result<(), String> {
    let rest = name.strip_prefix("fleet-").ok_or("not a saved run")?;
    let (id, n) = rest.split_once(".run-").ok_or("not a saved run")?;
    let n: i64 = n.parse().map_err(|_| "not a saved run")?;
    let folder = crate::api::saved_run_folder(c.root, id, n).ok_or_else(|| format!("saved run {n} of fleet {id} is not on this node"))?;
    let message = |e: Reply| match e {
        Reply::Json(_, v) => v.pointer("/error/message").and_then(Value::as_str).unwrap_or("failed").to_string(),
        _ => "failed".into(),
    };
    let entries: Vec<(String, std::path::PathBuf, u64)> = std::fs::read_dir(folder.join("blobs")).map_err(|e| e.to_string())?.flatten()
        .filter_map(|e| { let sha = e.file_name().to_string_lossy().into_owned(); let len = e.metadata().ok()?.len(); sha_ok(&sha).then_some((sha, e.path(), len)) })
        .collect();
    // A sweep's collection leaves these alone until the version row names them.
    c.store.reserve(entries.iter().map(|(s, _, _)| s.as_str())).map_err(|e| e.to_string())?;
    let registered = (|| -> std::result::Result<(), String> {
        for (sha, path, len) in &entries {
            c.store.put_blob(path, sha, Some(*len))?;
        }
        let manifest: Value = serde_json::from_slice(&std::fs::read(folder.join("manifest.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        c.store.add_dataset(name)?;
        let v = add_version(c, name, &manifest, Some(json!({"fleet": id, "run": n}))).map_err(message)?;
        finish_version(c, name, &v.digest, None).map_err(message)?;
        Ok(())
    })();
    c.store.release(entries.iter().map(|(s, _, _)| s.as_str())).map_err(|e| e.to_string())?;
    registered
}

/// `{fleet: NAME, volume?}`: the fleet's writable volume, registered once as a version of
/// `fleet_dataset_name(fleet_id, volume)` from a snapshot export of it. While the export
/// packs, the request answers `still fetching` (the CLI asks again).
fn fleet_seed(c: &Ctx, fleet: &str, volume: Option<&str>) -> std::result::Result<String, String> {
    let f = match c.store.fleet_by_name(fleet).map_err(|e| e.to_string())? {
        Some(f) => f,
        None => c.store.fleet(fleet).map_err(|e| e.to_string())?.ok_or_else(|| format!("no fleet {fleet}"))?,
    };
    let name = multiplet_spec::datasets::fleet_dataset_name(&f.fleet_id, volume.unwrap_or(""));
    if c.store.tags(&name).map_err(|e| e.to_string())?.contains_key("latest") {
        return Ok(format!("{name}@latest"));
    }
    let h = format!("{:x}", Sha256::digest(format!("fleet-seed\n{}\n{}", f.fleet_id, volume.unwrap_or("")).as_bytes()));
    let rid = format!("{}-{}-7{}-8{}-{}", &h[..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32]);
    let export_id = match c.store.export_by_request(&rid).map_err(|e| e.to_string())? {
        Some((e, _, _, _)) => e,
        None => {
            let export_id = store::uuid7();
            let mut body = json!({"export_id": export_id, "snapshot": true});
            if let Some(v) = volume {
                body["source"] = v.into();
            }
            match c.node().json("POST", &format!("/fleets/{}/exports", f.fleet_id), &body) {
                Ok(a) if a.ok() => {}
                Ok(a) => return Err(a.value().pointer("/error/message").and_then(Value::as_str).unwrap_or("the export was refused").to_string()),
                Err(_) => return Err("the export was refused".into()),
            }
            c.store.add_export(&export_id, &f.fleet_id, &rid, Some(&name), None).map_err(|e| e.to_string())?;
            export_id
        }
    };
    let v = super::fleets::export_view(c, &f.fleet_id, &export_id).map_err(|_| "the export vanished".to_string())?;
    match v["state"].as_str() {
        Some("ready") if v.get("digest").is_some() => Ok(format!("{name}@latest")),
        Some("failed") => Err(format!("registering {fleet}'s files failed: {}", v["error"])),
        _ => Err(format!("still fetching fleet seed {fleet}: its files are being packed")),
    }
}

/// A fleet's saved run `n` registered under `name` (`dataset from-fleet --run N`): the same
/// manifest and blobs as its version `fleet-<id>.run-<n>`, nothing copied.
pub(super) fn register_run_as(c: &Ctx, fleet: &str, n: i64, name: &str, tag: Option<&str>) -> R<Value> {
    if !name_ok(name) {
        return Err(bad("dataset is a name: lowercase letters, digits and . _ -, starting with a letter or digit"));
    }
    let run = resolve(c, &format!("fleet-{fleet}.run-{n}"), "latest")?;
    let manifest: Value = serde_json::from_slice(&std::fs::read(c.store.blob_path(&run.digest)).map_err(internal)?).map_err(internal)?;
    c.store.add_dataset(name).map_err(internal)?;
    let v = add_version(c, name, &manifest, Some(json!({"fleet": fleet, "run": n})))?;
    let v = finish_version(c, name, &v.digest, tag)?;
    Ok(json!({"dataset": name, "digest": v.digest, "files": v.files, "bytes": v.bytes, "blobs": v.blobs.len(),
              "origin": "archive", "use": format!("seed: {{dataset: {name}@{}}}", v.digest)}))
}
