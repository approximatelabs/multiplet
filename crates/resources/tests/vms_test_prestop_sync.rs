//! How a guest's pre-stop sync answer is recorded: confirmed only on exit 0 with the
//! exact marker line, never with an error's message, stderr bounded and cleaned.
#[path = "vms_common/mod.rs"] mod common;
use common::class_of;
use serde_json::{json, Value};
use resources::vms::records::SyncAttempt;
use resources::vms::{Error, SshResult};

fn sync_receipt(answer: resources::vms::Result<SshResult>) -> Value {
    let mut attempt: SyncAttempt = serde_json::from_value(json!({
        "schema_version": 1, "vm": "vm-1", "operation_id": "pause-1",
        "process": {"pid": 4321, "start_ticks": "123", "boot_id": "boot-1"},
        "started_at": 1.0, "deadline_at": 9.0, "timeout_seconds": 8, "status": "",
        "marker_exact": false, "finished_at": 1.0, "duration_seconds": 0.0, "stderr": "", "stderr_truncated": false,
    }))
    .unwrap();
    attempt.record(answer).unwrap();
    let attempt = serde_json::to_value(attempt).unwrap();
    json!({"sync_confirmed": attempt["status"] == "confirmed", "stop_mode": "sync", "sync_attempt": attempt})
}
fn ssh_out(code: i32, out: &str, err: &str) -> resources::vms::Result<SshResult> {
    Ok(SshResult { argv: vec![], returncode: code, stdout: out.into(), stderr: err.into() })
}
#[test]
fn test_zero_exit_and_exact_marker_confirm() {
    for output in ["MULTIPLET_SYNCED\n", "MULTIPLET_SYNCED\r\n"] {
        let r = sync_receipt(ssh_out(0, output, ""));
        let a = &r["sync_attempt"];
        assert_eq!(r["sync_confirmed"], true);
        assert_eq!(r["stop_mode"], "sync");
        assert_eq!(a["status"], "confirmed");
        assert!(a["error_class"].is_null());
        assert_eq!(a["returncode"], 0);
        assert_eq!(a["marker_exact"], true);
    }
}
#[test]
fn test_nonzero_sync_cannot_be_confirmed_even_with_marker() {
    let r = sync_receipt(ssh_out(1, "MULTIPLET_SYNCED\n", "sync: IO error"));
    let a = &r["sync_attempt"];
    assert_eq!(r["sync_confirmed"], false);
    assert_eq!(a["marker_exact"], true);
    assert_eq!(a["returncode"], 1);
    assert_eq!(a["status"], "nonzero_exit");
}
#[test]
fn test_ssh_255_is_retained_without_guessing_transport_cause() {
    let r = sync_receipt(ssh_out(255, "", "ssh: Connection refused"));
    let a = &r["sync_attempt"];
    assert_eq!(r["sync_confirmed"], false);
    assert_eq!(a["returncode"], 255);
    assert_eq!(a["stderr"], "ssh: Connection refused");
    assert_eq!(a["error_class"], "ProcessExit");
}
#[test]
fn test_missing_marker_or_substring_is_not_confirmation() {
    for output in [
        "",
        "prefixMULTIPLET_SYNCEDsuffix\n",
        " MULTIPLET_SYNCED\n",
        "\x0bMULTIPLET_SYNCED\n",
        "MULTIPLET_SYNCED\0\n",
    ] {
        let r = sync_receipt(ssh_out(0, output, ""));
        assert_eq!(r["sync_confirmed"], false);
        assert_eq!(r["sync_attempt"]["marker_exact"], false);
        assert_eq!(r["sync_attempt"]["status"], "missing_marker");
    }
}
#[test]
fn test_timeout_is_not_confirmation_and_does_not_store_stderr() {
    let r = sync_receipt(Err(resources::vms::timed_out(
        "Command '[ssh, private-argv]' timed out after 8 seconds",
    )));
    let a = &r["sync_attempt"];
    assert_eq!(r["sync_confirmed"], false);
    assert_eq!(a["status"], "timeout");
    assert_eq!(a["error_class"], "CommandTimeout");
    assert!(a["returncode"].is_null());
    assert_eq!(a["marker_exact"], false);
    assert_eq!(a["stderr"], "");
    assert!(!r.to_string().contains("private-argv"));
}
#[test]
fn test_io_and_control_errors_still_kill_and_cleanup() {
    for sample in [
        Error {
            kind: resources::vms::Kind::Io,
            message: "sensitive detail".into(),
            errno: Some(libc::EMFILE),
            cause: None, details: None, mib: None,
        },
        Error::control("sensitive detail"),
    ] {
        let class = class_of(&sample).to_owned();
        let errno = sample.errno;
        let r = sync_receipt(Err(sample));
        assert_eq!(r["sync_confirmed"], false);
        assert_eq!(r["sync_attempt"]["status"], "error");
        assert_eq!(r["sync_attempt"]["error_class"], class);
        assert_eq!(r["sync_attempt"]["marker_exact"], false);
        assert_eq!(r["sync_attempt"]["stderr"], "");
        assert!(!r.to_string().contains("sensitive detail"));
        match errno {
            Some(errno) => assert_eq!(r["sync_attempt"]["errno"], errno),
            None => assert!(r["sync_attempt"]["errno"].is_null()),
        }
    }
}
#[test]
fn test_stderr_is_bounded_valid_utf8_without_terminal_controls() {
    let raw = format!(
        "\x1b]0;malicious title\x07\x1b[31m{}\x1b[0m\0\r\n",
        "α".repeat(2000)
    );
    let r = sync_receipt(ssh_out(255, "", &raw));
    let a = &r["sync_attempt"];
    let text = a["stderr"].as_str().unwrap();
    assert!(text.len() <= 2048);
    assert_eq!(a["stderr_truncated"], true);
    assert!(!text.contains(['\x1b', '\0']));
    assert!(!text.contains("malicious title"));
}

