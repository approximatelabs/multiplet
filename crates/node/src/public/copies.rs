//! Saved runs read on a standalone machine (US-05, US-16, US-17): a run version the node
//! saved is kept in the public store as dataset `fleet-<id>.run-<n>` (its manifest and
//! blobs, hard-linked) when something first reads it, and downloads and file reads of a
//! stopped fleet read it. The node's archive root is the verified destination here
//! (run_storage), so no copy is confirmed or sent back for a restore.
use super::{datasets, error, internal, not_found, store, Answer, Ctx, Reply};
use multiplet_spec::datasets as fmt;
use nodecore::api::PublicReply;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

type R<T> = std::result::Result<T, Reply>;

fn run_name(id: &str, n: i64) -> String {
    format!("fleet-{id}.run-{n}")
}

/// Keep run version `n` of a fleet here (once): `(digest, raw manifest sha256)`.
pub(super) fn ensure_copy(c: &Ctx, id: &str, n: i64) -> R<(String, String)> {
    if let Some((raw, _)) = c.store.copy(id, n).map_err(internal)? {
        if let Ok(v) = datasets::resolve(c, &run_name(id, n), "latest") {
            return Ok((v.digest, raw));
        }
    }
    let folder = crate::api::saved_run_folder(c.root, id, n).ok_or_else(|| not_found(format!("saved run {n} of fleet {id} is not on this node")))?;
    let manifest = std::fs::read(folder.join("manifest.json")).map_err(internal)?;
    let raw = format!("{:x}", Sha256::digest(&manifest));
    // Reserved until the copy's row names it (a collection would take it otherwise).
    c.store.reserve([raw.as_str()]).map_err(internal)?;
    let kept = (|| -> R<String> {
        c.store.put_blob(&folder.join("manifest.json"), &raw, Some(manifest.len() as u64)).map_err(internal)?;
        datasets::register_run(c, &run_name(id, n)).map_err(|e| internal(e))?;
        let v = datasets::resolve(c, &run_name(id, n), "latest")?;
        c.store.set_copy(id, n, &raw, false).map_err(internal)?;
        Ok(v.digest)
    })();
    c.store.release([raw.as_str()]).map_err(internal)?;
    Ok((kept?, raw))
}

fn reader(c: &Ctx, digest: &str) -> R<fmt::Reader<fmt::LocalBlobs>> {
    let data = std::fs::read(c.store.blob_path(digest)).map_err(internal)?;
    let m = multiplet_spec::json::parse(&data).map_err(|e| internal(e.message))?;
    let m = fmt::check(&m, false, None, None).map_err(|e| internal(e.message))?;
    fmt::Reader::new(m, fmt::local_blobs(&c.store.dir), true).map_err(|e| internal(e.message))
}

/// The newest copy of a stopped fleet, kept now if the node still has the run.
fn newest(c: &Ctx, id: &str) -> R<Option<(i64, String)>> {
    let archives = c.node().get(&format!("/fleets/{id}/archives"), "").unwrap_or(Value::Null);
    if let Some(n) = archives["saved"].as_array().into_iter().flatten().filter_map(|n| n.as_str()?.parse::<i64>().ok()).max() {
        if let Ok((digest, _)) = ensure_copy(c, id, n) {
            return Ok(Some((n, digest)));
        }
    }
    Ok(match c.store.newest_copy(id).map_err(internal)? {
        Some((n, _)) => Some((n, datasets::resolve(c, &run_name(id, n), "latest")?.digest)),
        None => None,
    })
}

/// The volume a request names, else the first in the run version (the fleet's default:
/// its first writable volume in name order; read-only volumes are not archived).
fn volume_of(r: &fmt::Reader<fmt::LocalBlobs>, asked: Option<&str>) -> R<String> {
    if let Some(v) = asked.filter(|v| !v.is_empty()) {
        return Ok(v.to_string());
    }
    for e in r.entries("volumes") {
        let e = e.map_err(|e| internal(e.message))?;
        if let Some(name) = e["path"].as_str().and_then(|p| p.split('/').nth(1).map(String::from)) {
            return Ok(name);
        }
    }
    declared(r).into_iter().next().ok_or_else(|| not_found("the saved run holds no volume"))
}

/// The writable volumes the run's `volumes.json` lists (an empty one has no entries).
fn declared(r: &fmt::Reader<fmt::LocalBlobs>) -> Vec<String> {
    let Ok(Some(entry)) = r.stat("volumes.json") else { return vec![] };
    let doc: Value = r.read(&entry, None).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    doc["volumes"].as_array().into_iter().flatten().filter(|v| v["archive"] != false).filter_map(|v| v["name"].as_str().map(String::from)).collect()
}

/// `GET /fleets/{id}/download`: a stopped fleet downloads from its saved run.
pub fn download(c: &Ctx, id: &str) -> Answer {
    c.params(&["source", "path"])?;
    super::fleets::known(c, id)?;
    let summary = c.node().get(&format!("/fleets/{id}"), "").unwrap_or(Value::Null);
    if summary["state"] != "stopped" {
        return Ok(Reply::Json(200, json!({"fleet_id": id, "origin": "node", "why": "the fleet is not stopped: its files are read from this node"})));
    }
    let Some((n, digest)) = newest(c, id)? else {
        return Ok(Reply::Json(200, json!({"fleet_id": id, "origin": "node", "why": "the fleet has no saved run yet"})));
    };
    let r = reader(c, &digest)?;
    let source = volume_of(&r, c.param("source"))?;
    let path = c.param("path").unwrap_or("/").split('/').filter(|p| !p.is_empty() && *p != ".").collect::<Vec<_>>();
    if path.contains(&"..") {
        return Err(super::bad("path must be a path inside the volume, without '..'"));
    }
    let prefix = if path.is_empty() { format!("volumes/{source}") } else { format!("volumes/{source}/{}", path.join("/")) };
    let entry = r.stat(&prefix).map_err(|e| internal(e.message))?;
    // A volume the run never wrote to has no entries: nothing to download.
    let total = if entry.is_none() && path.is_empty() && declared(&r).contains(&source) {
        json!({"files": 0, "bytes": 0})
    } else if entry.is_none() {
        return Err(error(404, "no_such_path", format!("the fleet's stop {n} holds no volume {source} path /{}", path.join("/"))));
    } else {
        let entry = entry.unwrap_or_default();
        json!({"files": entry.get("files").cloned().unwrap_or(json!(1)), "bytes": entry.get("size").cloned().unwrap_or(json!(0))})
    };
    let v = datasets::resolve(c, &run_name(id, n), &digest)?;
    let mut plan = datasets::pull_body(c, &v)?;
    plan["origin"] = "archive".into();
    plan["state"] = "ready".into();
    plan["archive"] = n.to_string().into();
    plan["digest"] = digest.into();
    plan["prefix"] = prefix.into();
    plan["total"] = total;
    Ok(Reply::Json(200, plan))
}

/// `/files` and `/files/content` of a fleet whose node released its files: from its copy.
pub fn files(c: &Ctx, id: &str, content: bool) -> Answer {
    let Some((_, digest)) = newest(c, id)? else {
        return Err(error(409, "archived", "the fleet's files were released and no copy of its saved run is kept here"));
    };
    let r = reader(c, &digest)?;
    let source = volume_of(&r, c.param("volume"))?;
    let rel = c.param("path").unwrap_or("").split('/').filter(|p| !p.is_empty() && *p != ".").collect::<Vec<_>>();
    if rel.contains(&"..") {
        return Err(super::bad("path must be inside the volume"));
    }
    let base = format!("volumes/{source}");
    let full = if rel.is_empty() { base.clone() } else { format!("{base}/{}", rel.join("/")) };
    if content {
        let Some(e) = r.entry(&full).map_err(|e| internal(e.message))? else {
            return Err(not_found(format!("no file /{}", rel.join("/"))));
        };
        let size = e["size"].as_u64().unwrap_or(0);
        if size > 64 << 20 {
            return Err(error(413, "too_large", "the file is over 64 MiB: download it (multiplet download)"));
        }
        let mut data = Vec::with_capacity(size as usize);
        r.copy(&e, &mut data).map_err(|e| internal(e.message))?;
        let offset = c.param("offset").and_then(|o| o.parse::<usize>().ok()).unwrap_or(0).min(data.len());
        let length = c.param("length").and_then(|l| l.parse::<usize>().ok()).unwrap_or(crate::handlers::MAX_CONTENT as usize);
        let part = data[offset..(offset + length).min(data.len())].to_vec();
        let mut reply = PublicReply::bytes(200, "application/octet-stream", part);
        reply.headers.push(("X-Multiplet-File-Size".into(), size.to_string()));
        return Ok(Reply::Raw(reply));
    }
    let mut items: BTreeMap<String, Value> = Default::default();
    let child = format!("{full}/");
    for e in r.entries(&full) {
        let e = e.map_err(|e| internal(e.message))?;
        let Some(rest) = e["path"].as_str().and_then(|p| p.strip_prefix(&child)) else { continue };
        let (name, deeper) = rest.split_once('/').map_or((rest, false), |(n, _)| (n, true));
        let item = if deeper {
            json!({"name": name, "type": "dir", "size": null, "mtime": null})
        } else {
            json!({"name": name, "type": "file", "size": e["size"], "mtime": e.get("mtime").cloned().unwrap_or(Value::Null)})
        };
        items.entry(name.to_string()).or_insert(item);
        if items.len() > crate::handlers::MAX_DIR_ENTRIES as usize {
            break;
        }
    }
    let truncated = items.len() > crate::handlers::MAX_DIR_ENTRIES as usize;
    let items: Vec<Value> = items.into_values().take(crate::handlers::MAX_DIR_ENTRIES as usize).collect();
    Ok(Reply::Json(200, json!({"path": format!("/{}", rel.join("/")), "items": items, "truncated": truncated, "next_cursor": null, "origin": "archive"})))
}


/// Upkeep of the public store, on its own thread for the life of a standalone node:
/// deletions the node finished after their request answered (the `deleting` marks only),
/// then unreferenced blobs. Fleets are not looked at.
pub fn start(root: std::path::PathBuf, origin: String) {
    let _ = std::thread::Builder::new().name("public-upkeep".into()).spawn(move || loop {
        if !root.join(nodecore::dialin::LINK_FILE).exists() {
            let request = nodecore::api::PublicRequest {
                method: "GET".into(),
                target: "/".into(),
                headers: vec![],
                body: vec![],
                origin: origin.clone(),
                authorized: true,
            };
            if let Ok(store) = store::Store::open(&root) {
                let ctx = Ctx { root: &root, method: "GET", path: vec![], query: vec![], raw_query: "", body: &[], request: &request, store };
                super::fleets::finish_deletions(&ctx);
                let _ = datasets::collect_garbage(&ctx);
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(15));
    });
}
