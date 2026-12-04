//! A fleet file's local inputs.
//!
//! A fleet file names setup scripts (`images.<name>.setup`) and startup scripts
//! (`vms[].startup` and an agent group's own `agents[].vm.startup`; in the internal form also
//! `vmGroups[].template.startup`) by paths relative to the file, inside its directory.
//! `pack` replaces each with `{"asset": sha256}` and returns the bytes keyed by digest,
//! base64 encoded, so a submission carries no caller-selected server paths. A script given
//! as `{file, env}` gets its env exported after the shebang line.
//!
//! A volume's seed may be a local directory (`storage.<volume>.seed: DIR`): `local_seeds`
//! finds them, and the CLI pushes each directory as a dataset version (spec/DATASETS.md
//! "Local seeds") and puts that version in its place. Nothing else takes a directory.
use crate::errors::{quoted, spec, Error, Result};
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

/// One asset (a script). Small ones travel inline in a request; larger ones are uploaded to
/// object storage and pulled by the node.
pub const MAX_ASSET: i64 = 1073741824;
static ENV_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z_][A-Za-z0-9_]*$").unwrap());

pub fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// Where a script may be named: `(JSON pointer of the object that holds it, its key, label)`.
fn slots(document: &Value) -> Vec<(String, &'static str, String)> {
    let mut found = vec![];
    let Some(body) = document.get("spec").filter(|b| b.is_object()) else { return found };
    for (key, nested, field) in [("images", None, "setup"), ("vms", None, "startup"), ("vmGroups", Some("template"), "startup"), ("agents", Some("vm"), "startup")] {
        let entries: Vec<(String, String, &Value)> = match body.get(key) {
            Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.replace('~', "~0").replace('/', "~1"), k.clone(), v)).collect(),
            Some(Value::Array(items)) => items.iter().enumerate().map(|(i, v)| (i.to_string(), i.to_string(), v)).collect(),
            _ => vec![],
        };
        for (at, default_name, entry) in entries {
            if !entry.is_object() {
                continue;
            }
            let name = entry.get("id").or_else(|| entry.get("name")).map_or(default_name, |n| n.as_str().map_or_else(|| n.to_string(), String::from));
            let (mut pointer, mut label, mut holder) = (format!("/spec/{key}/{at}"), format!("{key}.{name}"), entry);
            if let Some(child) = nested {
                match holder.get(child).filter(|h| h.is_object()) {
                    Some(h) => holder = h,
                    None => continue,
                }
                pointer = format!("{pointer}/{child}");
                label = format!("{label}.{child}");
            }
            if holder.get(field).is_some() {
                found.push((pointer, field, format!("{label}.{field}")));
            }
        }
    }
    found
}

/// `(digest, label, field)` for every asset reference (`{asset: sha256}`) in a document.
pub fn asset_refs(document: &Value) -> Vec<(String, String, String)> {
    slots(document)
        .into_iter()
        .filter_map(|(pointer, field, label)| {
            let asset = document.pointer(&pointer)?.get(field)?.get("asset")?.as_str()?;
            Some((asset.to_string(), label, field.to_string()))
        })
        .collect()
}

fn decode_text(data: &[u8]) -> Result<String> {
    match std::str::from_utf8(data) {
        Ok(text) => Ok(text.replace("\r\n", "\n").replace('\r', "\n")),
        Err(e) => {
            let pos = e.valid_up_to();
            let reason = if e.error_len().is_none() {
                "unexpected end of data"
            } else if (0xc2..=0xf4).contains(&data[pos]) {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            };
            let end = e.error_len().map_or(data.len(), |len| pos + len);
            let location = if end == pos + 1 {
                format!("byte 0x{:02x} in position {pos}", data[pos])
            } else {
                format!("bytes in position {pos}-{}", end - 1)
            };
            Err(Error::new(
                "InvalidUtf8",
                format!("invalid UTF-8 {location}: {reason}"),
            ))
        }
    }
}

/// An I/O error naming the file.
pub fn file_error(e: std::io::Error, path: &Path) -> Error {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Error::new("InvalidValue", "embedded null byte");
    }
    let mut error = Error::from_io(e);
    error.message.push_str(": ");
    error.message.push_str(&quoted(&path.to_string_lossy()));
    error
}

/// `path` made absolute with every symbolic link replaced by its target (a link seen again
/// on the way is not followed twice).
fn resolve_with(
    path: &Path,
    read_link: &impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> Result<PathBuf> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::new("InvalidValue", "lstat: embedded null character in path"));
    }
    fn walk(
        path: &Path,
        mut out: PathBuf,
        seen: &mut HashMap<PathBuf, Option<PathBuf>>,
        read_link: &impl Fn(&Path) -> std::io::Result<PathBuf>,
    ) -> Result<PathBuf> {
        for part in path.components() {
            match part {
                Component::RootDir => out = PathBuf::from("/"),
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                Component::Normal(p) => {
                    out.push(p);
                    if !std::fs::symlink_metadata(&out).is_ok_and(|m| m.is_symlink()) {
                        continue;
                    }
                    if let Some(known) = seen.get(&out) {
                        if let Some(resolved) = known {
                            out = resolved.clone();
                        }
                    } else if let Ok(target) = read_link(&out) {
                        let link = out.clone();
                        seen.insert(link.clone(), None);
                        out.pop();
                        out = walk(&target, out, seen, read_link)?;
                        seen.insert(link, Some(out.clone()));
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }
    let base = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().map_err(|e| file_error(e, path))?
    };
    walk(path, base, &mut HashMap::new(), read_link)
}

fn resolve(path: &Path) -> Result<PathBuf> {
    resolve_with(path, &|p| std::fs::read_link(p))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    if path.is_dir() {
        return Err(file_error(std::io::Error::from_raw_os_error(libc::EISDIR), path));
    }
    std::fs::read(path).map_err(|e| file_error(e, path))
}

fn local(path: &str, base: &Path, label: String) -> Result<PathBuf> {
    let resolved = resolve(&base.join(path))?;
    if !resolved.starts_with(base) {
        return Err(spec(format!("{label} is outside the fleet file's directory")));
    }
    Ok(resolved)
}

fn shell_quote(v: &str) -> String {
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
        v.to_owned()
    } else {
        format!("'{}'", v.replace('\'', "'\"'\"'"))
    }
}

/// Replace every script a document names with `{asset: sha256}`; returns `{sha256: base64}`.
pub fn pack(document: &mut Value, base: &Path) -> Result<Map<String, Value>> {
    if !document.get("spec").is_some_and(Value::is_object) {
        return Err(spec("submission must contain spec"));
    }
    let base = resolve(base)?;
    let mut assets = Map::new();
    for (pointer, key, _) in slots(document) {
        let holder = document.pointer_mut(&pointer).expect("a slot");
        let val = &holder[key];
        let data = if let Some(script) = val.as_object() {
            let Some(path) = script.get("file") else { continue };
            let path = match path.as_str() {
                Some(path) if script.keys().all(|k| k == "env" || k == "file") => path,
                _ => return Err(spec("script input requires file and optional env")),
            };
            let env: std::collections::BTreeMap<&str, &str> = match script.get("env") {
                None => Default::default(),
                Some(value) => serde::Deserialize::deserialize(value)
                    .map_err(|_| spec("script env requires shell variable names and string values"))?,
            };
            if env.iter().any(|(name, text)| !ENV_NAME.is_match(name) || text.contains('\0')) {
                return Err(spec("script env requires shell variable names and string values"));
            }
            let file = local(path, &base, format!("input {}", quoted(path)))?;
            let text = decode_text(&read(&file)?)?;
            if !text.starts_with("#!") {
                return Err(spec("script with env must begin with a shebang"));
            }
            let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
            let mut out = format!("{first}\n");
            for (name, value) in env {
                out.push_str(&format!("export {name}={}\n", shell_quote(value)));
            }
            out.push_str(rest);
            out.into_bytes()
        } else {
            let path = val.as_str().ok_or_else(|| spec("input must be a local path or an asset reference"))?;
            let file = local(path, &base, format!("input {}", quoted(path)))?;
            if file.is_dir() {
                return Err(spec(format!("input {} is a directory; a setup or startup script is a file", quoted(path))));
            }
            read(&file)?
        };
        if data.len() > MAX_ASSET as usize {
            return Err(spec("input exceeds the 1 GiB asset limit"));
        }
        let digest = sha(&data);
        assets.insert(digest.clone(), json!(base64::engine::general_purpose::STANDARD.encode(data)));
        holder[key] = json!({"asset": digest});
    }
    Ok(assets)
}

/// A volume seeded from a local directory.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalSeed {
    /// `storage` (a fleet file) or `volumes` (the internal form).
    pub block: String,
    pub volume: String,
    /// `storage.<volume>.seed`, for messages.
    pub label: String,
    pub directory: PathBuf,
}

/// The volumes of a document seeded from a local directory (inside the fleet file's own).
pub fn local_seeds(document: &Value, base: &Path) -> Result<Vec<LocalSeed>> {
    let mut out = vec![];
    let Some(body) = document.get("spec").filter(|b| b.is_object()) else { return Ok(out) };
    let base = resolve(base)?;
    for key in ["storage", "volumes"] {
        for (name, vol) in body.get(key).and_then(Value::as_object).into_iter().flatten() {
            let Some(seed) = vol.get("seed").and_then(Value::as_str) else { continue };
            let label = format!("storage.{name}.seed");
            let msg = format!("{label}: {}", quoted(seed));
            let path = local(seed, &base, msg.clone())?;
            if !path.is_dir() {
                return Err(spec(format!("{msg} is not a directory")));
            }
            out.push(LocalSeed { block: key.into(), volume: name.clone(), label, directory: path });
        }
    }
    Ok(out)
}

#[cfg(test)]
#[test]
fn completed_symlinks_cached() {
    use std::cell::Cell;
    let base = tempfile::tempdir().unwrap();
    std::fs::create_dir(base.path().join("end")).unwrap();
    std::os::unix::fs::symlink("end", base.path().join("link")).unwrap();
    let calls = Cell::new(0u64);
    let found = resolve_with(&base.path().join("link/../link"), &|p| {
        let target = std::fs::read_link(p)?;
        calls.set(calls.get() + 1);
        Ok(target)
    })
    .unwrap();
    assert_eq!(found, base.path().join("end"));
    assert_eq!(calls.get(), 1);
}
