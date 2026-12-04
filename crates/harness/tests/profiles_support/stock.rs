//! Where the locked stock binary and its prepared runtime are, whether they are of this
//! source, and the command that runs a deployment file as the node launches it.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// The node tree this crate reads (read only).
pub fn node() -> PathBuf { Path::new(env!("CARGO_MANIFEST_DIR")).join("../../node") }

pub fn lock() -> Value {
    serde_json::from_str(&std::fs::read_to_string(node().join("runtime/affordance.lock.json")).unwrap()).unwrap()
}

/// release-tree keys its default cargo directory by the locked tree.
pub fn tree() -> String { lock()["tree"].as_str().unwrap().to_string() }

/// The pin's one command (`affordance run`) or the older agents binary.
pub fn run_command() -> bool {
    lock().get("features").and_then(Value::as_array).is_some_and(|features| {
        features.iter().any(|item| item.as_str() == Some("run_command"))
    })
}

pub fn binary() -> PathBuf {
    match std::env::var_os("MULTIPLET_STOCK_AFFORDANCE") {
        Some(path) => PathBuf::from(path),
        None => node().join(".runtime/affordance-target").join(tree()).join("release").join(if run_command() { "affordance" } else { "agents" }),
    }
}

pub fn tokenizer() -> PathBuf {
    match std::env::var_os("MULTIPLET_TEST_TOKENIZER") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("affordance/ref/tokenizers/zai-org__GLM-4.6.json"),
    }
}

pub fn views() -> PathBuf { node().join("runtime/views") }

fn rglob(source: &Path) -> Vec<PathBuf> {
    fn walk(directory: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && !path.is_symlink() { walk(&path, out); }
            out.push(path);
        }
    }
    let mut out = Vec::new();
    walk(source, &mut out);
    out.sort_by(|a, b| a.components().cmp(b.components()));
    out
}

fn recorded_tree(path: &Path, keys: &[&str]) -> Option<Value> {
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    for key in keys {
        record = record.get(*key)?.clone();
    }
    Some(record)
}

/// Why the prepared runtime beside a built binary is not this source's, or None.
pub fn stale_runtime(node: &Path, binary: &Path) -> Option<String> {
    let locked: Value = serde_json::from_str(&std::fs::read_to_string(node.join("runtime/affordance.lock.json")).unwrap()).unwrap();
    let tree = locked["tree"].clone();
    let sidecar = binary.with_file_name(format!("{}.build.json", binary.file_name().unwrap().to_str().unwrap()));
    for (path, keys) in [(node.join("runtime/affordance.provenance.json"), &["upstream_tree"][..]), (sidecar, &["vendor", "upstream_tree"][..])] {
        if recorded_tree(&path, keys).as_ref() != Some(&tree) {
            return Some(format!("{} is not of the locked tree {}", path.display(), tree.as_str().unwrap_or("")));
        }
    }
    let source = node.join("apps/affordance/views/multiplet");
    for path in rglob(&source) {
        let copy = node.join("runtime/views/multiplet").join(path.strip_prefix(&source).unwrap());
        if path.is_file() && (!copy.is_file() || std::fs::read(&copy).unwrap() != std::fs::read(&path).unwrap()) {
            return Some(format!("{} differs from {}", copy.display(), path.display()));
        }
    }
    None
}

pub fn stale() -> Option<String> { if binary().is_file() { stale_runtime(&node(), &binary()) } else { None } }

pub fn current_runtime(stale: Option<&str>) -> Result<(), String> {
    match stale {
        Some(stale) if !stale.is_empty() => Err(format!("stale prepared runtime: rebuild the runtime assets ({stale})")),
        _ => Ok(()),
    }
}

/// The command that runs deployment file `path` as the node launches it.
pub fn launch_argv(path: &Path) -> Vec<String> {
    let text = |p: &Path| p.to_str().unwrap().to_string();
    if !run_command() { return vec![text(&binary()), text(path)]; }
    let escaped = path.with_file_name(format!("{}.run.json", path.file_stem().unwrap().to_str().unwrap()));
    let deployment: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    harness::doc::write_run_config(&escaped, &deployment).unwrap();
    vec![text(&binary()), "run".to_string(), text(&escaped)]
}

/// The release gate builds the pinned runtime and writes this marker.
pub fn required() -> bool { node().join(".runtime/require-stock-runtime").is_file() }

pub fn available() -> bool { binary().is_file() && tokenizer().is_file() && views().join("multiplet/session.tsx").is_file() }
