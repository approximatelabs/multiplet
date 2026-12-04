//! Where an Affordance run keeps each instance's files, in a fleet's work directory. The run
//! directory is `agents/` and the model captures are `requests/` (`AFFORDANCE_CAPTURE_DIR`).
//!
//! Contract 9: each instance lives in `agents/instances/<id>/` under an id the runtime assigned;
//! its `instance.json` records its name (`id`), beside its `journal.jsonl` and `trace.jsonl`.
//! Its captures are in `requests/i-<escaped name>/` and name it in `client`.
//! Earlier contracts (saved runs still open): `agents/<name>/agent.json`, captures in
//! `requests/<name>/` naming the instance in `agent`.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// The run directory, in a fleet's work directory.
pub const RUN: &str = "agents";
/// The model request captures, in a fleet's work directory.
pub const CAPTURES: &str = "requests";

/// One instance of a run.
#[derive(Clone, Debug)]
pub struct Instance {
    /// Its name (`root/alice`): the `id` of its record.
    pub name: String,
    /// Its directory, relative to the work directory, `/`-separated.
    pub dir: String,
    /// Its record (`instance.json`, or `agent.json` before contract 9).
    pub record: Value,
}

/// A record, if it is a regular file (never through a link) of at most 16 MiB holding an object.
fn read_record(path: &Path) -> Option<Value> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(16 << 20).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object)
}

fn scan(work: &Path, under: &str, record: &str, out: &mut Vec<Instance>) {
    let Ok(entries) = std::fs::read_dir(work.join(under)) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(dir) = entry.file_name().to_str().map(str::to_owned) else { continue };
        let path = entry.path().join(record);
        let earlier = record == "agent.json";
        // Before contract 9 an unreadable record, or one without an id, was named by its directory.
        let data = match read_record(&path) {
            Some(data) => data,
            None if earlier && path.symlink_metadata().is_ok_and(|m| m.is_file()) => Value::Object(Default::default()),
            None => continue,
        };
        let name = data.get("id").and_then(Value::as_str).map(str::to_owned);
        let Some(name) = name.or_else(|| earlier.then(|| dir.clone())) else { continue };
        out.push(Instance { name, dir: format!("{under}/{dir}"), record: data });
    }
}

/// Every instance of the run in `work`, by name: contract 9's `agents/instances/*/instance.json`,
/// else an earlier run's `agents/*/agent.json`. A contract-9 directory whose record cannot be read
/// is left out, as Affordance leaves it out.
pub fn instances(work: &Path) -> Vec<Instance> {
    let mut out = Vec::new();
    scan(work, &format!("{RUN}/instances"), "instance.json", &mut out);
    scan(work, RUN, "agent.json", &mut out);
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.dir.cmp(&b.dir)));
    out
}

/// The directories that may hold an instance's files, without reading any record (to poll
/// journals): `agents/instances/*` and, for an earlier run, `agents/*`.
pub fn instance_dirs(work: &Path) -> Vec<PathBuf> {
    let run = work.join(RUN);
    let mut dirs = [run.join("instances"), run]
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name() != "instances")
        .map(|e| e.path())
        .collect::<Vec<_>>();
    dirs.sort();
    dirs
}

/// The instance named `name` of the run in `work`.
pub fn instance(work: &Path, name: &str) -> Option<Instance> {
    instances(work).into_iter().find(|i| i.name == name)
}

/// The directory of the instance named `name` (relative to `work`): its own, else where an
/// earlier contract kept it (`agents/<name>`, which holds nothing when the instance does not exist).
pub fn dir(work: &Path, name: &str) -> String {
    Dirs::of(work).get(name)
}

/// Every instance's directory, read once to look up many.
pub struct Dirs(std::collections::HashMap<String, String>);

impl Dirs {
    pub fn of(work: &Path) -> Dirs {
        Dirs(instances(work).into_iter().map(|i| (i.name, i.dir)).collect())
    }

    /// [`dir`] of `name`.
    pub fn get(&self, name: &str) -> String {
        self.0.get(name).cloned().unwrap_or_else(|| format!("{RUN}/{name}"))
    }
}

/// [`dir`] joined to `work`, with one of its files.
pub fn file(work: &Path, name: &str, file: &str) -> PathBuf {
    work.join(dir(work, name)).join(file)
}

/// The capture folder contract 9 writes for an instance: `i-` and its name with ASCII letters,
/// digits, `-` and `.` kept and every other byte written `_xx` (`root/alice` -> `i-root_2falice`).
pub fn capture_folder(name: &str) -> String {
    let mut out = String::from("i-");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("_{byte:02x}"));
        }
    }
    out
}

/// An instance's capture directory in `work`: contract 9's escaped folder, else (an earlier
/// run's) the one named as the instance. Where neither exists yet, the run's `run.json` (written
/// from contract 9 on) says which it will be.
pub fn captures(work: &Path, name: &str) -> PathBuf {
    let escaped = work.join(CAPTURES).join(capture_folder(name));
    let raw = work.join(CAPTURES).join(name);
    if escaped.is_dir() || (!raw.is_dir() && work.join(RUN).join("run.json").is_file()) { escaped } else { raw }
}

/// [`captures`], relative to the work directory, `/`-separated.
pub fn captures_rel(work: &Path, name: &str) -> String {
    let dir = captures(work, name);
    let folder = dir.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{CAPTURES}/{folder}")
}

/// The instance a capture record names (`client`; `agent` before contract 9).
pub fn capture_client(record: &Value) -> Option<&str> {
    record.get("client").or_else(|| record.get("agent")).and_then(Value::as_str)
}

/// The instance directory and file of a work-relative path inside one instance's directory:
/// `agents/instances/<id>/<file>` or `agents/<name>/<file>`, as (`agents/instances/<id>`, file).
pub fn instance_file(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(RUN)?.strip_prefix('/')?;
    let (first, after) = rest.split_once('/')?;
    let depth = if first == "instances" { after.split_once('/')?.0.len() + 1 } else { 0 };
    let dir_len = RUN.len() + 1 + first.len() + depth;
    let file = &path[dir_len + 1..];
    (!file.is_empty() && !file.contains('/') && !first.is_empty()).then(|| (&path[..dir_len], file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/contract9-run")
    }

    #[test]
    fn a_contract9_run_lists_its_instances_by_name() {
        let found = instances(&fixture());
        let names: Vec<_> = found.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["alice", "alice/kid", "team.b_1"]);
        for i in &found {
            assert!(i.dir.starts_with("agents/instances/01"), "{}", i.dir);
            assert!(fixture().join(&i.dir).join("journal.jsonl").is_file());
            assert_eq!(i.record["pins"]["contract"], 9);
        }
        assert_eq!(instance(&fixture(), "alice/kid").unwrap().record["entry"], "Kid");
        assert!(file(&fixture(), "alice/kid", "journal.jsonl").is_file());
        assert_eq!(instance_dirs(&fixture()).iter().filter(|d| d.join("journal.jsonl").is_file()).count(), 3);
    }

    #[test]
    fn a_contract9_capture_is_found_under_its_escaped_folder_and_names_its_client() {
        assert_eq!(capture_folder("root/alice"), "i-root_2falice");
        assert_eq!(capture_folder("team.b_1"), "i-team.b_5f1");
        let dir = captures(&fixture(), "alice/kid");
        assert_eq!(captures_rel(&fixture(), "alice/kid"), "requests/i-alice_2fkid");
        assert_eq!(captures_rel(&fixture(), "none yet"), "requests/i-none_20yet");
        let file = std::fs::read_dir(&dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().ends_with(".request.json")).unwrap();
        let record: Value = serde_json::from_slice(&std::fs::read(file.path()).unwrap()).unwrap();
        assert_eq!(capture_client(&record), Some("alice/kid"));
    }

    #[test]
    fn an_earlier_run_still_reads() {
        let work = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(work.path().join("agents/worker")).unwrap();
        std::fs::create_dir_all(work.path().join("agents/control")).unwrap();
        std::fs::create_dir_all(work.path().join("requests/worker")).unwrap();
        std::fs::write(work.path().join("agents/worker/agent.json"), r#"{"props":{}}"#).unwrap();
        let found = instances(work.path());
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].name.as_str(), found[0].dir.as_str()), ("worker", "agents/worker"));
        assert_eq!(file(work.path(), "worker", "journal.jsonl"), work.path().join("agents/worker/journal.jsonl"));
        assert_eq!(captures(work.path(), "worker"), work.path().join("requests/worker"));
        assert_eq!(captures(work.path(), "a/b"), work.path().join("requests/a/b"));
        assert_eq!(capture_client(&serde_json::json!({"agent": "worker"})), Some("worker"));
    }

    #[test]
    fn paths_inside_an_instance_are_recognised_in_both_layouts() {
        assert_eq!(instance_file("agents/instances/01ab/trace.jsonl"), Some(("agents/instances/01ab", "trace.jsonl")));
        assert_eq!(instance_file("agents/worker/agent.json"), Some(("agents/worker", "agent.json")));
        assert_eq!(instance_file("agents/instances/01ab"), None);
        assert_eq!(instance_file("agents/run.json"), None);
        assert_eq!(instance_file("agents/a/b/c"), None);
        assert_eq!(instance_file("requests/a/b"), None);
    }
}
