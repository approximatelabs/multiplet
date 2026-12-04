use nodecore::{
    buildqueue,
    failures::{self, Class, Failures},
};
use serde_json::{json, Value};
fn examples() -> Value {
    serde_json::from_str(r#"{
  "other": ["image worker build failed: driver error: Command '['ssh', '-T', '-o', 'BatchMode=yes', '-o', 'UserKnownHostsFile=/data/multiplet/control/projects/_build-bb4e/preparations/image/keys/known_hosts.10.133.1.2', '-i', '/data/multiplet/control/projects/_build-bb4e/preparations/image/keys/id_ed25519', 'agent@10.133.1.2', 'bash -s']' timed out after 20 seconds","setup.sh for image image failed (see image/setup.log); last output:\n\n  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current\n                                 Dload  Upload   Total   Spent    Left  Speed\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\nclippy-1.90.0-x86_64-unknown-linux-gnu.tar.xz: OK\n    clippy installed.\n\r  0     0    0     0    0     0      0      0 --:--:--  0:00:14 --:--:--     0\ncurl: (35) Recv failure: Connection reset by peer","driver error: [Errno 28] No space left on device: '/data/multiplet/control/projects/01a1/agents/model_inflight.7d.tmp'","driver error: database is locked","cannot open /data/multiplet/control/projects/x/runtime/placement.json: denied"],
  "setup": ["setup.sh for image image failed (see image/setup.log); last output:\nE: Unable to locate package nope","setup.sh for image image failed (see image/setup.log); last output:\ncurl: (22) The requested URL returned error: 404"],
  "download": "setup.sh for image image failed (see image/setup.log); last output:\nfetching http://10.0.0.5:9000/blob then https://static.example.org/x.tar\ncurl: (56) Recv failure",
  "ssh": "image worker build failed: driver error: Command '['ssh', '-T', '-o', 'BatchMode=yes', '-o', 'UserKnownHostsFile=/data/multiplet/control/projects/_build-bb4e/preparations/image/keys/known_hosts.10.133.1.2', '-i', '/data/multiplet/control/projects/_build-bb4e/preparations/image/keys/id_ed25519', 'agent@10.133.1.2', 'bash -s']' timed out after 20 seconds",
  "curl": "setup.sh for image image failed (see image/setup.log); last output:\n\n  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current\n                                 Dload  Upload   Total   Spent    Left  Speed\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\n  0     0    0     0    0     0      0      0 --:--:--  0:00:01 --:--:--     0\nclippy-1.90.0-x86_64-unknown-linux-gnu.tar.xz: OK\n    clippy installed.\n\r  0     0    0     0    0     0      0      0 --:--:--  0:00:14 --:--:--     0\ncurl: (35) Recv failure: Connection reset by peer"
}"#).unwrap()
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}
fn failures() -> Failures {
    Failures::named("test-node7", "test-node7.example")
}
#[test]
fn test_internal_ssh_timeout_is_infrastructure_without_paths() {
    let d = failures().describe(text(&examples()["ssh"]));
    assert_eq!((d.class, d.transient), (Class::Infrastructure, true));
    assert_eq!(d.reason, "infrastructure: internal SSH command to the VM timed out after 20 s (image worker)");
}
#[test]
fn test_reset_download_is_network_without_progress_bars() {
    let d = failures().describe(&format!("driver error: {}", text(&examples()["curl"])));
    assert_eq!((d.class, d.transient), (Class::Network, true));
    assert!(d.reason.contains("Connection reset by peer (curl 35)"));
    assert!(!d.reason.contains("--:--"));
    assert!(!d.reason.contains("setup.log"));
}
#[test]
fn test_reasons_never_carry_host_paths_or_argv() {
    let f = failures();
    for v in examples()["other"].as_array().unwrap() {
        let reason = f.reason(text(v));
        assert!(!reason.contains("/data/"));
        assert!(!reason.contains("id_ed25519"));
        assert!(reason.chars().count() <= failures::MAX_REASON);
        assert_eq!(f.reason(&reason), reason);
    }
}
#[test]
fn test_recipe_failures_are_not_transient() {
    for v in examples()["setup"].as_array().unwrap() {
        let d = failures().describe(text(v));
        assert_eq!((d.class, d.transient), (Class::Setup, false));
        assert!(d.reason.starts_with("setup script failed: "));
    }
}
#[test]
fn test_a_start_no_wireguard_tunnel_answered_is_setup_and_failed_once() {
    // The provider does not answer the node's key: a retry would only send it to new servers.
    let f = failures();
    let silent = format!("driver error: {}", network::wireguard::no_handshake(5.0, 20));
    let d = f.describe(&silent);
    assert_eq!((d.class, d.transient), (Class::Setup, false));
    assert_eq!(d.reason, "setup: no WireGuard egress tunnel completed a handshake within 5 s (0 of 20 tried); the fleet is not started");
    assert_eq!(f.describe(&d.reason).class, Class::Setup);
    // The node's own rate limit is still retried: its message asks for a minute.
    let throttled = "driver error: the node reached network.wireguard_handshakes_per_min (60): no WireGuard tunnel may be brought up now; the fleet is not started (retry in a minute)";
    assert_eq!(f.describe(throttled).class, Class::Error);
}
#[test]
fn test_infrastructure_and_network_build_failures_are_retried_three_times() {
    let f = failures();
    let reason = f.reason(text(&examples()["curl"]));
    let redrive = |reason, attempts| buildqueue::redrive_at(&f, Some(reason), attempts, 0.0);
    assert_eq!(
        (0..4).map(|n| redrive(&reason, n)).collect::<Vec<_>>(),
        vec![Some(30.0), Some(60.0), Some(120.0), None]
    );
    assert_eq!(redrive("setup script failed: exit 1", 0), None);
    assert_eq!(
        redrive("capacity: resource profile changed", 4),
        Some(480.0)
    );
    assert_eq!(redrive("capacity: resource profile changed", 5), None);
}

#[test]
fn a_placement_refusal_can_be_retried_after_the_old_retry_limit() {
    let reason = "capacity: placement does not fit: memoryMiB requires 32832, available 25696";
    assert_eq!(
        buildqueue::redrive_at(&failures(), Some(reason), multiplet_config::get().images.build_redrive_attempts as i64, 100.0),
        Some(130.0)
    );
}
#[test]
fn test_a_node_named_by_an_ordinary_word_does_not_eat_that_word() {
    let f = Failures::named("ready", "ready");
    assert_eq!(
        f.scrub("the setup is ready; key of root@ready refused"),
        "the setup is ready; key of root@(node) refused"
    );
}
#[test]
fn test_what_a_scrubbed_text_keeps_and_drops() {
    let f = failures();
    for (raw, private, public) in [
        ("cannot read /data/multiplet/secrets/key", "/data/multiplet", "cannot read"),
        ("test-node7.example refused it", "test-node7.example", "refused it"),
        ("connect to 10.133.1.2 port 80: timed out", "10.133.1.2", "timed out"),
        ("see http://user:secret@files.example.com:8443/x", "user:secret", "files.example.com"),
    ] {
        let scrubbed = f.scrub(raw);
        assert!(!scrubbed.contains(private), "{scrubbed}");
        assert!(scrubbed.contains(public), "{scrubbed}");
        assert_eq!(f.scrub(&scrubbed), scrubbed);
    }
}
#[test]
fn test_a_download_names_only_a_public_host() {
    assert_eq!(
        failures().reason(text(&examples()["download"])),
        "network: download from static.example.org failed: Recv failure (curl 56) during the setup script"
    );
}
#[test]
fn test_every_free_text_field_of_a_record_is_scrubbed_at_any_depth() {
    let raw = json!({"attempts": 2, "error": "cannot read /data/multiplet/key",
        "child": [{"detail": "timeout at http://10.0.0.5:9000/blob"}]});
    let shown = failures().public(&raw);
    assert_eq!(shown["attempts"], 2);
    let error = text(&shown["error"]);
    let detail = text(&shown["child"][0]["detail"]);
    assert!(error.contains("cannot read") && !error.contains("/data/multiplet"));
    assert!(detail.contains("timeout") && !detail.contains("10.0.0.5"));
}
