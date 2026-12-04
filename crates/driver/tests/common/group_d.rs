//! Helpers of the test files of group d (see tests/common/mod.rs).
#![allow(dead_code, unused_imports)]

use super::*;
use driver::doc::{DocMapExt as _, DocExt as _};
/// Return the live process identity of this test process.
pub fn own_identity() -> Value {
    driver::system::Kernel::pid_identity(&driver::system::RealKernel, &Value::int(std::process::id() as i128)).expect("this process has an identity")
}

/// Write `value` as JSON with a trailing newline for test setup.
pub fn put_json(path: &Path, value: &Value) { write(path, &(doc::encode(value).unwrap() + "\n")); }

/// Return a copy of JSON object `base` with `pairs` inserted or overwritten.
pub fn with(base: &Value, pairs: Vec<(&str, Value)>) -> Value {
    let mut d = base.as_dict().unwrap().clone();
    for (k, v) in pairs {
        d.set(k, v);
    }
    Value::Object(d)
}

/// A copy of the dict `base` without `key` (`del base[key]`).
pub fn without(base: &Value, key: &str) -> Value {
    let mut d = base.as_dict().unwrap().clone();
    d.pop(key);
    Value::Object(d)
}

/// Build a sample driver request shaped like `controller::perform` produces.
pub fn sample_request(overrides: Vec<(&str, Value)>) -> Value {
    let request = json(&format!(
        r#"{{"protocol": "{}", "operation_id": "{}", "operation": "message",
            "workspace": "/var/lib/multiplet/projects/demo", "fleet_uid": "uid-123",
            "spec": {{"spec": {{"vms": [], "agents": []}}, "kind": "Fleet"}},
            "payload": {{"targets": ["agent-0000"], "text": "hi"}},
            "policy": {}, "generation": 3}}"#,
        driver::driver::PROTOCOL,
        "a".repeat(32),
        serde_json::to_string(&driver::hostops::POLICY).unwrap()
    ));
    with(&request, overrides)
}

/// A platform file `{"hostRoot": <root>/host, "controlRoot": <control>}` at
/// `<root>/platform.json`, as the dispatch tests write one.
pub fn platform(root: &Path, control: &Path) -> PathBuf {
    let path = root.join("platform.json");
    put_json(&path, &dict(vec![("hostRoot", Value::String(s(&root.join("host")))), ("controlRoot", Value::String(s(control)))]));
    path
}

/// What `dispatch`'s "capabilities" asks of the modules below it, nftables present.
pub fn capabilities_node(recorder: &Arc<Recorder>) {
    recorder.returns("find_executable", serde_json::json!("/usr/sbin/nft"));
    recorder.returns("storage_health.status", json(r#"{"kind": "nfs4", "check": "nfs-ganesha", "checked_at": 1794948582.0869117, "ready": true, "detail": "each fleet's NFS server starts with it (NFS-Ganesha)"}"#));
}
