use hostbase::doc::{DocMapExt as _, DocExt as _};
use nodecore::{
    authority, control,
    image_validation::NativeWorker,
    doc, recovery,
    vm_exec::{self, Bounds, NodeExecutor},
    Value,
};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output, Stdio},
};

fn worker() -> NativeWorker {
    NativeWorker {
        executable: env!("CARGO_BIN_EXE_image_validation_worker").into(),
    }
}

fn run(binary: &Path, bindings: &Path, call: &Value, path: &Path) -> Output {
    let mut child = Command::new(binary)
        .arg(bindings)
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(doc::dumps(call).as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn test_executor_refuses_missing_authority_recovery_gate_and_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("projects/f");
    let bindings = work.join("runtime/bindings.json");
    fs::create_dir_all(bindings.parent().unwrap()).unwrap();
    let gate = recovery::gates_path(&work).unwrap();
    fs::create_dir_all(gate.parent().unwrap()).unwrap();

    let host = NodeExecutor {
        authority: Box::new(authority::NodeHost),
        image_worker: worker(),
    };
    let bounds = Bounds {
        execution_tail_bytes: 65536,
        executions_kept_whole: 64,
    };
    let valid_binding = r#"{"a":{"target":"agent@192.0.2.1","key":"key","known_hosts":"hosts"}}"#;
    let valid_call = r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"a"},"args":{"cmd":"whoami"}}"#;

    // Without published authority, executor fails closed with exit 125 & execution_blocked.
    fs::write(&bindings, valid_binding).unwrap();
    let mut out = Vec::new();
    vm_exec::main(&host, &bindings, &mut valid_call.as_bytes(), &mut out, &bounds).unwrap();
    let parsed = doc::loads(std::str::from_utf8(&out).unwrap()).unwrap();
    assert_eq!(parsed.item("exit").unwrap(), &serde_json::Value::from(125));
    assert_eq!(parsed.item("execution_blocked").unwrap(), &serde_json::Value::from(true));

    // Active recovery gate blocks agent execution with exit 125 & recovery_required.
    fs::write(&gate, r#"{"blocked_agents":["a"]}"#).unwrap();
    out.clear();
    vm_exec::main(&host, &bindings, &mut valid_call.as_bytes(), &mut out, &bounds).unwrap();
    let parsed = doc::loads(std::str::from_utf8(&out).unwrap()).unwrap();
    assert_eq!(parsed.item("exit").unwrap(), &serde_json::Value::from(125));
    assert_eq!(parsed.item("recovery_required").unwrap(), &serde_json::Value::from(true));

    // Corrupt recovery gate record fails loudly.
    fs::write(&gate, r#"{"blocked_vms":"not-a-list"}"#).unwrap();
    assert!(vm_exec::main(&host, &bindings, &mut valid_call.as_bytes(), &mut out, &bounds).is_err());
    fs::remove_file(&gate).unwrap();

    // Missing VM binding, non-text cmd, bad result_kind, non-numeric timeout_s all fail.
    for bad_call in [
        r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"unbound"},"args":{"cmd":"whoami"}}"#,
        r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"a"},"args":{"cmd":42}}"#,
        r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"a"},"args":{"cmd":"whoami","result_kind":"other"}}"#,
        r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"a"},"args":{"cmd":"whoami","timeout_s":"10"}}"#,
    ] {
        out.clear();
        assert!(
            vm_exec::main(&host, &bindings, &mut bad_call.as_bytes(), &mut out, &bounds).is_err(),
            "{bad_call}"
        );
    }
}

/// A workspace with published authority and agent `a` bound to it: (temp dir, workspace,
/// bindings path, snapshot, authority path).
fn published() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf, Value, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("projects/f");
    let binding = work.join("runtime/bindings.json");
    fs::create_dir_all(binding.parent().unwrap()).unwrap();
    let snapshot = doc::loads(r#"{"version":1,"mode":"managed","uid":"f","epoch":1,"generation":1,"sequence":1,"bindings":{"a":null},"vms":[],"requested":"running","effective":"running","constraints":[],"budget":{}}"#).unwrap();
    let mut snapshot = snapshot;
    snapshot
        .as_dict_mut()
        .unwrap()
        .set("workspace", work.to_str().unwrap().into());
    let typed: control::Snapshot = serde_json::from_value(snapshot.clone()).unwrap();
    typed.validate().unwrap();
    let permission = serde_json::to_value(typed.permission()).unwrap();
    let location = authority::path(&work).unwrap();
    fs::create_dir_all(location.parent().unwrap()).unwrap();
    fs::write(&location, doc::dumps(&snapshot)).unwrap();
    let target = format!(
        r#"{{"a":{{"target":"test","key":"key","known_hosts":"kh","permission":{}}}}}"#,
        doc::dumps(&permission)
    );
    fs::write(&binding, target).unwrap();
    (dir, work, binding, snapshot, location)
}

#[test]
fn native_executor_checks_published_authority_before_starting_the_command() {
    let (dir, _work, binding, mut snapshot, location) = published();
    let ssh = dir.path().join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\nread -r line\nprintf '%s\\r\\n' \"$line\"\n",
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let call = doc::loads(r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"a"},"args":{"cmd":"native stdout"}}"#).unwrap();
    let binary = Path::new(env!("CARGO_BIN_EXE_vm_exec"));
    let result = run(binary, &binding, &call, dir.path());
    assert!(result.status.success(), "{:?}", result.stderr);
    let v = doc::loads(std::str::from_utf8(&result.stdout).unwrap()).unwrap();
    assert_eq!(
        v.item("output").unwrap().as_str(),
        Some("native stdout\r\n")
    );
    assert_eq!(v.item("exit").unwrap(), &serde_json::Value::from(0));
    snapshot.as_dict_mut().unwrap().set("epoch", 2.into());
    fs::write(&location, doc::dumps(&snapshot)).unwrap();
    fs::remove_file(&ssh).unwrap();
    let result = run(binary, &binding, &call, dir.path());
    assert!(result.status.success());
    let v: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!((&v["output"], &v["exit"], &v["execution_blocked"]),
               (&"execution permission was revoked".into(), &125.into(), &true.into()));
}

/// What a recorded guest command leaves: the answer on stdout, the execution record's
/// files and their contents (pinned on the executor before its host traits were removed).
#[test]
fn a_recorded_guest_command_writes_its_record_and_answer() {
    let (dir, work, binding, _, _) = published();
    let ssh = dir.path().join("ssh");
    fs::write(&ssh, "#!/bin/sh\nread -r line\nprintf '%s\\n' \"$line\"\nprintf 'to stderr' >&2\nexit 3\n").unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let call = doc::loads(r#"{"client":{"id":"00000000-0000-0000-0000-000000000000","name":"a"},"call":5,"args":{"cmd":"echo pinned"}}"#).unwrap();
    let binary = Path::new(env!("CARGO_BIN_EXE_vm_exec"));
    let result = run(binary, &binding, &call, dir.path());
    assert!(result.status.success(), "{:?}", result.stderr);
    let record = work.join("executions").join(vm_exec::execution_key("a", 5));
    let mut listing: Vec<_> = fs::read_dir(work.join("executions")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    listing.sort();
    let mut files: Vec<_> = fs::read_dir(&record).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    files.sort();
    let started: serde_json::Value = serde_json::from_slice(&fs::read(record.join("started.json")).unwrap()).unwrap();
    let result_json = String::from_utf8(fs::read(record.join("result.json")).unwrap()).unwrap();
    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    assert_eq!(listing, [vm_exec::execution_key("a", 5)]);
    assert_eq!(files, ["lock", "result.json", "started.json"]);
    assert!(started["at"].as_f64().is_some_and(|at| at <= before && at > before - 60.), "{started}");
    assert_eq!(started, serde_json::json!({"agent": "a", "task": 5, "args": {"cmd": "echo pinned"}, "at": started["at"]}));
    assert_eq!(String::from_utf8(result.stdout).unwrap(), result_json);
    let seconds = result_json.split(r#""seconds":"#).nth(1).unwrap().trim_end_matches("}\n");
    assert!(seconds.parse::<f64>().is_ok_and(|s| s < 60.));
    assert_eq!(result_json, format!(r#"{{"output":"echo pinned\nto stderr","exit":3,"timed_out":false,"truncated":false,"seconds":{seconds}}}
"#));
}
