//! This node's grant of a shared model server's budget.
//!
//! Several nodes may send to one model server (one node's SGLang serves itself and another node). The
//! server has one budget: a total of in-flight calls and a total share of its KV cache,
//! set once, at the control plane (``model_servers``).
//! The control plane grants each node a part of it in proportion to the node's demand
//! (its agents at the server), every few seconds, over the node link
//! (``POST /node/v1/admission``), and never grants more in all than the total. This node
//! enforces its current grant: the endpoint's admission daemon apportions the granted
//! ``admission`` among its fleets, and the model cache budget admits starts within the
//! granted ``cacheShare`` of the server's pool.
//!
//! A grant is a lease. The node keeps it ``hold_s`` after it was issued, then lets it decay
//! toward its ``floor`` (half the excess every ``half_life_s``), so a node cut off from the
//! control plane keeps working and ends at a part of the server that is safe whatever the
//! other nodes do. Without a grant for an endpoint (a standalone node, or a server the control
//! plane does not list) nothing changes: the profile's ``admission`` and ``cache.share`` apply.
//!
//! The grants live in ``<controlRoot>/model-grants.json``, written here by the node service
//! (it answers the link) and read by the admission daemon and the start path
//! (``resources::grants``, the owner of the record, its checks and its decay).

use kernel::{Error, Result};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const FILE: &str = "model-grants.json";
pub const LOCK: &str = "model-grants.lock";

use multiplet_spec::grants::SKEW_S;

pub fn path(control_root: &Path) -> PathBuf {
    kernel::fs::normalize(control_root.join(FILE))
}

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid(message)
}

fn from_resources(e: resources::Error) -> Error {
    let mut error = Error::new(if e.errno.is_some() { kernel::Kind::Io } else { kernel::Kind::Invalid }, e.message);
    error.errno = e.errno;
    error
}

/// The stored grants, `{url: grant}`.
pub fn read_all(control_root: &Path) -> Result<Map<String, Value>> {
    resources::grants::read_all(Some(&Value::String(kernel::fs::path_text(control_root)))).map_err(from_resources)
}

/// Accept the control plane's grants: each checked, kept unless an older `seq` than the
/// stored one, held from its arrival (at most `SKEW_S` after it was issued). With
/// `managed`, a grant for an endpoint this node does not use is refused. Returns what is stored.
pub fn accept(control_root: &Path, grants: &[Value], managed: Option<&[String]>, now: f64) -> Result<Map<String, Value>> {
    let mut parsed = Vec::with_capacity(grants.len());
    for entry in grants {
        let mut row = entry.as_object().cloned().ok_or_else(|| invalid("a grant must be an object"))?;
        if row.contains_key("received_at") {
            return Err(invalid("a grant names an unknown key: received_at"));
        }
        row.insert("received_at".into(), now.into());
        let grant = multiplet_spec::grants::Grant::parse(&Value::Object(row))
            .map_err(|e| invalid(format!("{} (seq {}, url {})", e.message, entry["seq"], entry["url"])))?;
        let mut stored = serde_json::to_value(&grant).map_err(|e| invalid(e.to_string()))?;
        stored["received_at"] = (grant.issued_at + SKEW_S).min(now).into();
        parsed.push((grant.url, grant.seq as f64, stored));
    }
    if let Some(managed) = managed {
        let managed: Vec<String> = managed.iter().map(|u| multiplet_spec::grants::url(&Value::String(u.clone()))).collect();
        let mut unknown: Vec<&str> = parsed.iter().map(|(url, ..)| url.as_str()).filter(|u| !managed.iter().any(|m| m == u)).collect();
        if !unknown.is_empty() {
            unknown.sort();
            unknown.dedup();
            return Err(invalid(format!("this node uses no managed model endpoint at {}", unknown.join(", "))));
        }
    }
    kernel::fs::locked(&control_root.join(LOCK))?.run(|| {
        let mut stored = read_all(control_root)?;
        let mut changed = false;
        for (url, seq, grant) in parsed {
            if stored.get(&url).and_then(|old| old["seq"].as_f64()).is_some_and(|old| old > seq) {
                continue;
            }
            stored.insert(url, grant);
            changed = true;
        }
        if changed {
            kernel::fs::atomic_json(&path(control_root), &serde_json::json!({ "grants": stored }))?;
        }
        Ok(stored)
    })
}
