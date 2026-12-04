//! The central configuration store (SR-02, US-25).
//!
//! Every tunable is one row of `table.rs`: name, type, default, range, unit, who may set
//! it, when a change applies, the platform.json key it is imported from, what it does and
//! when to change it. The `table!` macro makes each row both a `KeySpec` and a field of
//! the typed `Config`, so a key cannot be read without its type or exist without its
//! documentation. `docs/config-reference.md` is generated from the same rows.
//!
//! Layers, most specific last: the product default; the operator's, the node's revision
//! log (`store::Store`). A process reads its snapshot with `get()`. Bound to its node's
//! store (`bind`), it sees a committed change at its next read: the log's length and
//! mtime are compared on every read, in every process (daemon, host service, reclaimer,
//! harness, VM commands, CLI). A key whose reader runs once per service start says
//! `Restart`, and `multiplet config list` shows it pending until that service restarts.

use serde::Serialize;
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

pub mod store;
#[macro_use]
mod macros;
mod table;
pub use table::*;

/// Who may set a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// the node's operator (`multiplet config set`)
    Node,
    /// an organization's limits record on a control plane, never a node's store
    Org,
    /// no layer sets it: the documented value of the product
    Fixed,
}

/// When a committed change takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reload {
    /// at the reader's next read, in every process
    Live,
    /// for the next fleet or VM that starts; running ones keep what they started with
    NextStart,
    /// when the reading service restarts
    Restart,
}

/// What a limit row adds for the control plane's `/limits`: what it bounds, what
/// happens at the limit, and the part of a fleet's demand it caps.
#[derive(Clone, Copy, Debug)]
pub struct Limit {
    pub bounds: &'static str,
    pub at_limit: &'static str,
    pub usage: Option<&'static str>,
}

pub struct KeySpec {
    pub name: &'static str,
    pub ty: &'static str,
    pub unit: &'static str,
    lo: Option<&'static str>,
    hi: Option<&'static str>,
    pub scope: Scope,
    pub reload: Reload,
    /// platform.json paths imported into this key, each with its factor into the key's unit
    pub legacy: &'static [(&'static str, f64)],
    pub limit: Option<Limit>,
    pub effect: &'static str,
    pub when: &'static str,
    default: fn() -> Value,
    parse: fn(&KeySpec, &Value, Option<&mut Config>) -> Result<Value, String>,
}

impl KeySpec {
    pub fn min(&self) -> Option<f64> {
        self.lo?.parse().ok()
    }
    pub fn max(&self) -> Option<f64> {
        self.hi?.parse().ok()
    }
    pub fn default(&self) -> Value {
        (self.default)()
    }
    /// The value as this key stores it (`2` for a float key is `2.0`), or why it cannot be.
    pub fn validate(&self, value: &Value) -> Result<Value, String> {
        (self.parse)(self, value, None)
    }
    fn check_range(&self, number: Option<f64>) -> Result<(), String> {
        if let Some(n) = number {
            if self.min().is_some_and(|lo| n < lo) || self.max().is_some_and(|hi| n > hi) {
                return Err(format!("{}: {n} is outside {} {}", self.name, self.range(), self.unit));
            }
        }
        Ok(())
    }
    /// The range as integers, for an integer key.
    pub fn int_range(&self) -> (Option<i128>, Option<i128>) {
        (self.lo.and_then(|t| t.parse().ok()), self.hi.and_then(|t| t.parse().ok()))
    }
    pub fn range(&self) -> String {
        match (self.lo, self.hi) {
            (Some(lo), Some(hi)) => format!("{lo}..={hi}"),
            _ => "-".into(),
        }
    }
    pub fn type_name(&self) -> String {
        self.ty.replace(' ', "")
    }
    /// The key as `multiplet config list` shows it: its typed `value` beside its default,
    /// type, unit, range (numbers) or allowed values (switches; `null` where the type is
    /// optional), effect, who sets it and when a change applies.
    pub fn describe(&self, value: Value) -> Value {
        let nullable = self.ty.starts_with("Option");
        let allowed = (self.ty.trim_start_matches("Option < ").trim_end_matches(" >") == "bool").then(|| {
            let mut choices = vec![Some(true), Some(false)];
            if nullable { choices.push(None); }
            choices
        });
        let number = |t: Option<&str>| t.and_then(|t| serde_json::from_str::<serde_json::Number>(t).ok());
        let range = (self.lo.is_some() || self.hi.is_some())
            .then(|| serde_json::json!({"min": number(self.lo), "max": number(self.hi), "null": nullable}));
        serde_json::json!({
            "key": self.name, "value": value, "default": self.default(), "type": self.type_name(),
            "unit": self.unit, "range": range, "allowed": allowed, "effect": self.effect,
            "scope": self.scope, "applies": self.reload,
        })
    }
    fn settable(&self, layer: Scope) -> bool {
        match layer {
            Scope::Node => self.scope == Scope::Node,
            _ => false,
        }
    }
}

pub fn spec(name: &str) -> Option<&'static KeySpec> {
    KEYS.iter().find(|k| k.name == name)
}

fn lookup<'a>(tree: &'a Value, dotted: &str) -> Option<&'a Value> {
    dotted.split('.').try_fold(tree, |v, part| v.get(part))
}

impl Config {
    /// This config with `layer` (`{key: value}`) set by `scope` over it. A key that
    /// scope may not set, or a bad value, stays as it was and is reported.
    pub fn with_layer(&self, layer: &Map<String, Value>, scope: Scope) -> (Config, Vec<String>) {
        let mut config = self.clone();
        let mut problems = vec![];
        for (key, value) in layer {
            match spec(key) {
                None if REMOVED.iter().any(|(name, _, _)| name == key) => {} // retired: nothing reads it
                None => problems.push(format!("{key}: no such key")),
                Some(k) if !k.settable(scope) => problems.push(format!("{key}: a {:?} key, not set here", k.scope)),
                Some(k) => {
                    if let Err(error) = (k.parse)(k, value, Some(&mut config)) {
                        problems.push(error);
                    }
                }
            }
        }
        (config, problems)
    }

    /// The keys imported from platform.json section `section` (e.g. `memoryReclaim`), under
    /// their names there and in its shape and units: for code that still takes that
    /// section as a map. The values are this config's; nothing is read from the file.
    pub fn legacy(&self, section: &str) -> Value {
        let tree = std::cell::LazyCell::new(|| serde_json::to_value(self).ok());
        let prefix = format!("{section}.");
        let mut out = Value::Object(Map::new());
        for k in KEYS {
            for (path, factor) in k.legacy.iter().filter(|(p, _)| p.starts_with(&prefix)) {
                let mut value = tree.as_ref().and_then(|tree| lookup(tree, k.name)).cloned().unwrap_or_default();
                if let Some(n) = value.as_f64().filter(|_| *factor != 1.0) {
                    value = Value::from(n / factor);
                }
                let parts: Vec<&str> = path[section.len() + 1..].split('.').collect();
                let (last, inner) = parts.split_last().expect("a key");
                let node = inner.iter().fold(&mut out, |node, p| node.as_object_mut().unwrap().entry(*p).or_insert(Value::Object(Map::new())));
                node[*last] = value;
            }
        }
        out
    }

    /// One key's value.
    pub fn value(&self, key: &str) -> Option<Value> {
        lookup(&serde_json::to_value(self).ok()?, key).cloned()
    }
}

/// The values a platform.json gives store keys under their old names, each scaled into
/// the key's unit: `(key, platform path, value)`.
pub fn legacy_values(platform: &Value) -> Vec<(&'static KeySpec, &'static str, Value)> {
    let mut out = vec![];
    for k in KEYS {
        for (path, factor) in k.legacy {
            let Some(raw) = lookup(platform, path) else { continue };
            let scaled = match raw.as_f64() {
                Some(n) if *factor != 1.0 && (n * factor).fract() == 0.0 => Value::from((n * factor) as i64),
                Some(n) if *factor != 1.0 => Value::from(n * factor),
                _ => raw.clone(),
            };
            out.push((k, *path, scaled));
        }
    }
    out
}

/// Keys of a platform.json that nothing reads any more and that are ignored: a node whose
/// file still names one upgrades all the same (the file is rewritten without it later).
pub fn removed(platform: &Value) -> Vec<String> {
    let removed = REMOVED.iter().filter(|(_, path, _)| !path.is_empty() && lookup(platform, path).is_some());
    removed.map(|(_, path, why)| format!("{path} is no longer read: {why}")).collect()
}

/// Why a platform.json cannot be imported as it is: a retired key it still carries, or a
/// section holding store keys that is not an object.
pub fn retired(platform: &Value) -> Vec<String> {
    let present = RETIRED.iter().filter(|(path, _)| lookup(platform, path).is_some());
    let mut out: Vec<String> = present.map(|(path, key)| format!("{path} is no longer read; set {key}")).collect();
    let sections = KEYS.iter().flat_map(|k| k.legacy).filter_map(|(path, _)| path.rsplit_once('.').map(|(s, _)| s));
    for section in sections.collect::<std::collections::BTreeSet<_>>() {
        if lookup(platform, section).is_some_and(|v| !v.is_object() && !v.is_null()) {
            out.push(format!("{section} must be an object"));
        }
    }
    for section in IMPORTED_SECTIONS {
        let path = |key: &String| format!("{section}.{key}");
        let owned = |key: &String| KEYS.iter().flat_map(|k| k.legacy).any(|(p, _)| *p == path(key) || p.starts_with(&(path(key) + ".")));
        let known = |key: &String| owned(key) || RETIRED.iter().any(|(r, _)| *r == path(key)) || REMOVED.iter().any(|(_, r, _)| *r == path(key));
        let unknown = lookup(platform, section).and_then(Value::as_object).into_iter().flat_map(|m| m.keys()).filter(|k| !known(k));
        out.extend(unknown.map(|k| format!("{section}.{k} is not a configuration key")));
    }
    out
}

/// The config a platform.json would import into an empty store, and what it would refuse.
pub fn from_platform(platform: &Value) -> (Arc<Config>, Vec<String>) {
    let layer = legacy_values(platform).into_iter().map(|(k, _, v)| (k.name.to_string(), v)).collect();
    let (config, problems) = Config::default().with_layer(&layer, Scope::Node);
    let problems = problems.into_iter().chain(retired(platform)).collect();
    (Arc::new(config), problems)
}

/// platform.json sections whose every key moved into the store: no code reads them.
pub const IMPORTED_SECTIONS: &[&str] = &["limits", "memoryAdmission", "diskQuota", "memoryReclaim", "storage.cold", "storage.database"];

/// A platform.json as the rest of the node may read it: bootstrap and identity (paths,
/// names, capacity, models, addresses), without any value the store owns. Every loader
/// of the platform file passes it through here, so a stale copy of an imported value
/// left in the file is never read.
pub fn bootstrap(mut platform: Value) -> Value {
    fn remove(v: &mut Value, path: &[&str]) {
        match path {
            [last] => drop(v.as_object_mut().and_then(|m| m.remove(*last))),
            [first, rest @ ..] => {
                if let Some(child) = v.get_mut(*first) {
                    remove(child, rest)
                }
            }
            [] => {}
        }
    }
    owned_paths().for_each(|path| remove(&mut platform, &path.split('.').collect::<Vec<_>>()));
    platform
}

/// The platform.json paths the store owns (`bootstrap` removes them): every key's old
/// name and every imported section.
pub fn owned_paths() -> impl Iterator<Item = &'static str> {
    KEYS.iter().flat_map(|k| k.legacy.iter().map(|(path, _)| *path)).chain(IMPORTED_SECTIONS.iter().copied())
}

static DEFAULT: LazyLock<Arc<Config>> = LazyLock::new(Default::default);

struct Bound {
    store: store::Store,
    stamp: Option<(u64, std::time::SystemTime)>,
    now: Arc<Config>,
    version: u64,
}

impl Bound {
    fn refresh(&mut self) {
        let stamp = std::fs::metadata(self.store.log_path()).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
        if stamp == self.stamp {
            return;
        }
        match self.store.snapshot() {
            Ok(snapshot) => (self.now, self.version, self.stamp) = (snapshot.config, snapshot.version, stamp),
            // Keep the last good snapshot; `multiplet config list` reports the log's error.
            Err(e) => eprintln!("config store {}: {e}", self.store.dir().display()),
        }
    }
}

static BOUND: Mutex<Option<Bound>> = Mutex::new(None);

thread_local! {
    static SCOPED: RefCell<Option<Arc<Config>>> = const { RefCell::new(None) };
}

/// Read this node's store (`dir`) from now on. Every service binds at start, and names
/// itself so that `config list` can show a `Restart` key pending until it restarts; a
/// process that never binds reads the product defaults.
pub fn bind(dir: &Path, service: Option<&str>) {
    let mut bound = Bound { store: store::Store::open(dir), stamp: None, now: DEFAULT.clone(), version: 0 };
    bound.refresh();
    if let Some(service) = service {
        let _ = bound.store.started(service, bound.version);
    }
    *BOUND.lock().unwrap_or_else(|e| e.into_inner()) = Some(bound);
}

/// Sections whose keys guard the host's memory: a service refuses to start rather than
/// run on their defaults because a value was refused.
pub const SAFETY_SECTIONS: [&str; 3] = ["reclaim", "admission", "resources"];

pub fn safety_critical(key: &str) -> bool {
    SAFETY_SECTIONS.iter().any(|s| key.split_once('.').is_some_and(|(section, _)| section == *s))
}

/// Why a service must not start on `report` and `snapshot`: safety-critical keys whose
/// value was refused (by this import, or in the log), so they would read as defaults.
fn refuse_unsafe(report: &store::Import, snapshot: &store::Snapshot) -> Result<(), String> {
    let refusals: Vec<_> = report.active_refusals(snapshot).collect();
    let mut keys: Vec<_> = refusals.iter().map(|r| r.key.as_str()).filter(|k| safety_critical(k)).collect();
    keys.extend(snapshot.problems.iter().filter_map(|p| p.split(':').next()).filter(|k| safety_critical(k) && spec(k).is_some()));
    if keys.is_empty() {
        return Ok(());
    }
    Err(format!(
        "config store: refusing to start: {} would run on product defaults because their value was refused ({}); fix the platform file or `multiplet config set`",
        keys.join(", "),
        refusals.iter().map(|r| &r.message).chain(&snapshot.problems).cloned().collect::<Vec<_>>().join("; ")
    ))
}

/// Start a service on its node's store: import what its platform file carries (the store
/// wins; conflicts are reported), then bind. A file without `controlRoot` has no store:
/// the service refuses to start rather than run on product defaults.
pub fn start_file(path: &Path, service: &str) -> Result<store::Import, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let platform: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let root = platform.get("controlRoot").and_then(Value::as_str).filter(|r| !r.is_empty());
    let root = root.ok_or_else(|| format!("{}: no controlRoot, so no config store; refusing to run on product defaults", path.display()))?;
    let store = store::Store::of_node(Path::new(root));
    let report = store.import(&platform, &path.to_string_lossy(), false).map_err(|e| format!("config store {}: {e}", store.dir().display()))?;
    let snapshot = store.snapshot().map_err(|e| format!("config store {}: {e}", store.dir().display()))?;
    refuse_unsafe(&report, &snapshot)?;
    bind(store.dir(), Some(service));
    Ok(report)
}

/// `bind` for a service started without the platform file (the admission daemon): it
/// refuses while the node has never imported one, rather than run on product defaults.
pub fn start_imported(control_root: &Path, service: &str) -> Result<(), String> {
    let store = store::Store::of_node(control_root);
    let report = store.last_import().ok_or_else(|| format!("{}: the node has not imported its platform.json into the config store yet", store.dir().display()))?;
    let snapshot = store.snapshot().map_err(|e| format!("config store {}: {e}", store.dir().display()))?;
    refuse_unsafe(&report, &snapshot)?;
    bind(store.dir(), Some(service));
    Ok(())
}

/// What the bound store could not apply: values the last import refused and keys in the
/// log this release rejects. Each reads as its default; /healthz reports them.
pub fn problems() -> Vec<String> {
    let Some(dir) = bound() else { return vec![] };
    let store = store::Store::open(&dir);
    let snapshot = match store.snapshot() {
        Ok(snapshot) => snapshot,
        Err(e) => return vec![format!("{}: {e}", store.log_path().display())],
    };
    let mut out = vec![];
    if let Some(report) = store.last_import() {
        out.extend(report.active_refusals(&snapshot).map(|r| r.message.clone()));
        out.extend(report.errors);
    }
    out.extend(snapshot.problems);
    out
}

/// The store this process reads, if bound.
pub fn bound() -> Option<PathBuf> {
    BOUND.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|b| b.store.dir().to_path_buf())
}

/// The current snapshot.
pub fn get() -> Arc<Config> {
    if let Some(scoped) = SCOPED.with(|s| s.borrow().clone()) {
        return scoped;
    }
    let mut bound = BOUND.lock().unwrap_or_else(|e| e.into_inner());
    match bound.as_mut() {
        Some(b) => {
            b.refresh();
            b.now.clone()
        }
        None => DEFAULT.clone(),
    }
}

/// Run `f` with `config` as this thread's snapshot: a dry run calls the real
/// admission code this way, and tests set keys this way.
pub fn with<T>(config: Arc<Config>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<Config>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SCOPED.with(|s| *s.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(SCOPED.with(|s| s.borrow_mut().replace(config)));
    f()
}

/// This thread reads `config` from now on: a background job keeps its caller's snapshot,
/// and a test (each runs on its own thread) sets keys this way.
pub fn set_thread(config: Arc<Config>) {
    SCOPED.with(|s| *s.borrow_mut() = Some(config));
}

/// The product defaults with `layer` set by the operator, for tests and dry runs.
pub fn config_with(layer: Value) -> Arc<Config> {
    let (config, problems) = Config::default().with_layer(layer.as_object().expect("{key: value}"), Scope::Node);
    assert!(problems.is_empty(), "{problems:?}");
    Arc::new(config)
}

/// `driver.lock_wait_s`: the longest any lock is waited for (`kernel::fs::flock_within`).
pub fn lock_wait() -> std::time::Duration {
    std::time::Duration::from_secs_f64(get().driver.lock_wait_s)
}
