//! The operator's layer: one append-only log of revisions per node
//! (`<controlRoot>/config/revisions.jsonl`). The log is the only record; a snapshot is
//! its fold over the product defaults. Each change is one line naming the key, the
//! value before and after (`null`: back to the default), who made it (from how the
//! caller authenticated) and why. Writers hold `lock`; readers need no lock, since a
//! line is appended whole.
//!
//! `import` moves a node's platform.json values into the log, at init and when a service
//! starts. Precedence: the store wins. A key the log has never recorded takes the file's
//! value; for a key it has (imported before, or set since), a file value that differs is
//! reported as a conflict and not applied, so a later `config set` stands over an
//! unchanged or a changed file. `multiplet config import` (`force`) applies the file.

use crate::{spec, Config, Scope};
use multiplet_kernel::clock::wall_time;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_DIRECTORY: i32 = 0o40000;
#[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
const O_DIRECTORY: i32 = 0o200000;

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
const O_NOFOLLOW: i32 = 0o400000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Revision {
    pub version: u64,
    pub key: String,
    pub old: Value,
    pub new: Value,
    pub actor: String,
    pub reason: String,
    pub at: f64,
}

pub struct Snapshot {
    pub version: u64,
    pub layer: Map<String, Value>,
    pub config: Arc<Config>,
    /// keys in the log this release does not know or no longer accepts
    pub problems: Vec<String>,
    recorded: BTreeSet<String>,
}

impl Snapshot {
    fn resolves(&self, key: &str) -> bool {
        self.recorded.contains(key) && Store::check(key, self.layer.get(key).unwrap_or(&Value::Null)).is_ok()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Refusal {
    pub key: String,
    pub message: String,
}

/// Revisions and diagnostics from an import.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Import {
    pub source: String,
    pub imported: Vec<Revision>,
    pub errors: Vec<String>,
    #[serde(default)]
    pub refusals: Vec<Refusal>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default, skip_serializing)]
    refused: Vec<String>,
}

impl Import {
    pub fn messages(&self) -> impl Iterator<Item = &str> {
        self.errors.iter().map(String::as_str)
            .chain(self.refusals.iter().map(|r| r.message.as_str()))
            .chain(self.conflicts.iter().map(String::as_str))
    }

    pub(crate) fn active_refusals<'a>(&'a self, snapshot: &'a Snapshot) -> impl Iterator<Item = &'a Refusal> {
        self.refusals.iter().filter(|r| !snapshot.resolves(&r.key))
    }
}

const CONFLICT_ADVICE: &str = "the store's stands; `multiplet config set` or `multiplet config import` to change it";

pub struct Store {
    dir: PathBuf,
}

fn invalid(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

impl Store {
    pub fn open(dir: &Path) -> Store {
        Store { dir: dir.to_path_buf() }
    }
    /// The store of the node whose control root is `control_root`.
    pub fn of_node(control_root: &Path) -> Store {
        Store::open(&control_root.join("config"))
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn log_path(&self) -> PathBuf {
        self.dir.join("revisions.jsonl")
    }
    fn lock(&self) -> io::Result<multiplet_kernel::fs::Locked> {
        fs::create_dir_all(&self.dir)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(O_NOFOLLOW)
            .open(self.dir.join("lock"))?;
        self.own_dir(&self.dir);
        self.own_file(&file);
        file.lock()?;
        Ok(multiplet_kernel::fs::Locked::held(file))
    }
    fn owner(&self) -> Option<(u32, u32)> {
        self.dir.parent().and_then(|p| fs::metadata(p).ok()).map(|m| (m.uid(), m.gid()))
    }
    /// Services running as root import too: what they create stays the control root owner's.
    fn own_dir(&self, path: &Path) {
        if let Ok(dir) = OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(path)
        {
            self.own_file(&dir);
        }
    }
    fn own_file(&self, file: &File) {
        if let Some((uid, gid)) = self.owner() {
            let _ = std::os::unix::fs::fchown(file, Some(uid), Some(gid));
        }
    }

    pub fn revisions(&self) -> io::Result<Vec<Revision>> {
        let text = match fs::read_to_string(self.log_path()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            other => other?,
        };
        let lines = text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty());
        lines
            .map(|(n, line)| serde_json::from_str(line).map_err(|e| invalid(format!("{} line {}: {e}", self.log_path().display(), n + 1))))
            .collect()
    }

    fn fold<'a>(revisions: impl IntoIterator<Item = &'a Revision>) -> (u64, Map<String, Value>) {
        let mut layer = Map::new();
        let mut version = 0;
        for r in revisions {
            version = r.version;
            match &r.new {
                Value::Null => layer.remove(&r.key),
                v => layer.insert(r.key.clone(), v.clone()),
            };
        }
        (version, layer)
    }

    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let revisions = self.revisions()?;
        let (version, layer) = Self::fold(&revisions);
        let (config, problems) = Config::default().with_layer(&layer, Scope::Node);
        let recorded = revisions.into_iter().map(|r| r.key).collect();
        Ok(Snapshot { version, layer, config: Arc::new(config), problems, recorded })
    }

    /// The snapshot `changes` would make, written nowhere (a dry run).
    pub fn candidate(&self, changes: &[(&str, Value)]) -> Result<Arc<Config>, String> {
        let mut config = self.snapshot().map_err(|e| e.to_string())?.config;
        for (key, value) in changes {
            let k = Self::node_key(key)?;
            let default;
            let raw = if value.is_null() { default = k.default(); &default } else { value };
            (k.parse)(k, raw, Some(Arc::make_mut(&mut config)))?;
        }
        Ok(config)
    }

    fn node_key(key: &str) -> Result<&'static crate::KeySpec, String> {
        let k = spec(key).ok_or_else(|| format!("{key}: no such key (multiplet config list)"))?;
        if k.scope != Scope::Node {
            return Err(format!("{key}: a {:?} key, not set on a node", k.scope));
        }
        Ok(k)
    }

    fn check(key: &str, value: &Value) -> Result<Value, String> {
        let k = Self::node_key(key)?;
        if value.is_null() { Ok(Value::Null) } else { k.validate(value) }
    }

    fn append(&self, revisions: &[Revision]) -> io::Result<()> {
        let mut text = String::new();
        for r in revisions {
            text += &serde_json::to_string(r).map_err(invalid)?;
            text.push('\n');
        }
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(O_NOFOLLOW)
            .open(self.log_path())?;
        log.write_all(text.as_bytes())?;
        self.own_file(&log);
        log.sync_all()
    }

    /// Commit `changes` as one revision each (`null`: back to the default). `actor` is
    /// who the caller authenticated as; nothing a request says can set it.
    pub fn set(&self, changes: &[(&str, Value)], actor: &str, reason: &str) -> Result<Vec<Revision>, String> {
        let checked = changes.iter().map(|(k, v)| Ok((*k, Self::check(k, v)?))).collect::<Result<Vec<_>, String>>()?;
        let _lock = self.lock().map_err(|e| e.to_string())?;
        let revisions = self.revisions().map_err(|e| e.to_string())?;
        let (mut version, mut layer) = Self::fold(&revisions);
        let mut out = vec![];
        for (key, new) in checked {
            let old = layer.get(key).cloned().unwrap_or(Value::Null);
            if old == new {
                continue;
            }
            version += 1;
            match &new {
                Value::Null => layer.remove(key),
                v => layer.insert(key.to_string(), v.clone()),
            };
            out.push(Revision { version, key: key.into(), old, new, actor: actor.into(), reason: reason.into(), at: wall_time() });
        }
        self.append(&out).map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// The changes that put the operator's layer back as it was after `version`.
    pub fn rollback_changes(&self, version: u64) -> Result<Vec<(String, Value)>, String> {
        let revisions = self.revisions().map_err(|e| e.to_string())?;
        let (_, then) = Self::fold(revisions.iter().filter(|r| r.version <= version));
        let (_, now) = Self::fold(&revisions);
        let keys = now.keys().chain(then.keys()).collect::<std::collections::BTreeSet<_>>();
        Ok(keys.into_iter().filter(|k| now.get(*k) != then.get(*k)).map(|k| (k.clone(), then.get(k).cloned().unwrap_or(Value::Null))).collect())
    }

    /// Move the tunables a platform.json (`platform`, read from `source`) carries into the
    /// log, the store winning (see the module notes); `force` applies every file value. A
    /// value not valid for its key, and a conflict, are reported, never dropped silently;
    /// the report is also kept (atomically) as `import.json` for `config list`.
    pub fn import(&self, platform: &Value, source: &str, force: bool) -> io::Result<Import> {
        let _lock = self.lock()?;
        let revisions = self.revisions()?;
        let (mut version, layer) = Self::fold(&revisions);
        let mut report = Import { source: source.into(), ..Default::default() };
        report.errors.extend(crate::retired(platform).into_iter().map(|e| format!("{source} {e}")));
        for ignored in crate::removed(platform) {
            eprintln!("warning: {source} {ignored}");
        }
        for (k, path, scaled) in crate::legacy_values(platform) {
            let old = layer.get(k.name).cloned().unwrap_or(Value::Null);
            let recorded = revisions.iter().any(|r| r.key == k.name);
            let value = match Self::check(k.name, &scaled) {
                Ok(v) => v,
                Err(e) => {
                    let message = format!("{source} {path}: {e}");
                    if recorded && Self::check(k.name, &old).is_ok() {
                        report.conflicts.push(format!("{message}; the store's {} stands", k.name));
                    } else {
                        report.refusals.push(Refusal { key: k.name.into(), message });
                    }
                    continue;
                }
            };
            if recorded && (old == value || (old.is_null() && value == k.default())) {
                continue;
            }
            if recorded && !force {
                let now = if old.is_null() { k.default() } else { old };
                report.conflicts.push(format!("{source} {path} = {value} conflicts with the store's {} = {now}: {CONFLICT_ADVICE}", k.name));
                continue;
            }
            version += 1;
            let reason = format!("platform.json {path}{}", if force { " (explicit import)" } else { "" });
            report.imported.push(Revision { version, key: k.name.into(), old, new: value, actor: format!("import {source}"), reason, at: wall_time() });
        }
        self.append(&report.imported)?;
        let mut text = serde_json::to_vec(&report).map_err(invalid)?;
        text.push(b'\n');
        let path = self.dir.join("import.json");
        multiplet_kernel::fs::atomic_write_with(&path, None, |file| {
            file.write_all(&text)?;
            self.own_file(file);
            Ok(())
        })
        .map_err(io::Error::other)?;
        Ok(report)
    }

    /// The platform.json paths whose key the log has never recorded: valid values no import
    /// has moved in yet, which a process must not run without (refused ones are reported).
    pub fn pending(&self, platform: &Value) -> io::Result<Vec<String>> {
        let revisions = self.revisions()?;
        let known = |name: &str| revisions.iter().any(|r| r.key == name);
        Ok(crate::legacy_values(platform).into_iter().filter(|(k, _, v)| !known(k.name) && Self::check(k.name, v).is_ok()).map(|(_, path, _)| path.to_string()).collect())
    }

    /// The config this node's services will run on with `platform`: the store's, plus the
    /// valid values an import would still move in (the store wins), written nowhere. For
    /// readers that must not write the store, such as the root-run unit renderer.
    pub fn effective(&self, platform: &Value) -> io::Result<Arc<Config>> {
        let mut snapshot = self.snapshot()?;
        for (k, _, value) in crate::legacy_values(platform) {
            if !snapshot.recorded.contains(k.name) && k.scope == Scope::Node {
                let _ = (k.parse)(k, &value, Some(Arc::make_mut(&mut snapshot.config)));
            }
        }
        Ok(snapshot.config)
    }

    /// The last import's report, if any.
    pub fn last_import(&self) -> Option<Import> {
        let mut report: Import = serde_json::from_slice(&fs::read(self.dir.join("import.json")).ok()?).ok()?;
        // Older reports stored conflict and refusal messages together in errors.
        for message in std::mem::take(&mut report.errors) {
            let key = message.strip_prefix(&report.source)
                .and_then(|detail| detail.split_once(": "))
                .and_then(|(_, detail)| detail.split_once(": "))
                .map(|(key, _)| key);
            if message.ends_with(CONFLICT_ADVICE) {
                report.conflicts.push(message);
            } else if let Some(key) = key.filter(|key| report.refused.iter().any(|refused| refused == key)) {
                report.refusals.push(Refusal { key: key.into(), message });
            } else {
                report.errors.push(message);
            }
        }
        Some(report)
    }

    /// Record the version a service started with: `config list` shows a `Restart` key
    /// changed since then as pending.
    pub fn started(&self, service: &str, version: u64) -> io::Result<()> {
        // Never made here: a reader running as root must not own the writers' directory.
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(O_NOFOLLOW)
            .open(self.dir.join(format!("started-{service}")))?;
        file.write_all(version.to_string().as_bytes())?;
        self.own_file(&file);
        Ok(())
    }

    /// The oldest version a running service started with.
    pub fn oldest_start(&self) -> Option<u64> {
        let names = fs::read_dir(&self.dir).ok()?;
        names
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("started-"))
            .filter_map(|e| fs::read_to_string(e.path()).ok()?.trim().parse().ok())
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_opens_refuse_symlinks_with_o_nofollow() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("config");
        fs::create_dir_all(&store_dir).unwrap();
        let target = dir.path().join("victim");
        fs::write(&target, "untouched").unwrap();

        let store = Store::open(&store_dir);

        // Symlinked lock file is refused.
        std::os::unix::fs::symlink(&target, store_dir.join("lock")).unwrap();
        assert!(store.lock().is_err(), "lock() must refuse symlink");
        fs::remove_file(store_dir.join("lock")).unwrap();

        // Symlinked revisions.jsonl is refused on append.
        std::os::unix::fs::symlink(&target, store.log_path()).unwrap();
        assert!(store.append(&[]).is_err(), "append() must refuse symlink");
        fs::remove_file(store.log_path()).unwrap();

        // Symlinked started-* marker is refused.
        std::os::unix::fs::symlink(&target, store_dir.join("started-host")).unwrap();
        assert!(store.started("host", 7).is_err(), "started() must refuse symlink");
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    }
}
