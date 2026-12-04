//! The harness's model requests leave from the host's network namespace: the host keeps an
//! idle connection's congestion window, so a turn's prompt is sent in one round trip.
mod common;

use harness::harness::tune_host_network;
use std::path::{Path, PathBuf};

const KEY: &str = "net/ipv4/tcp_slow_start_after_idle";

fn proc(root: &Path, value: &str) -> PathBuf {
    let path = root.join(KEY);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("{value}\n")).unwrap();
    path
}

#[test]
fn test_restart_after_idle_is_turned_off_once() {
    let root = tempfile::tempdir().unwrap();
    let path = proc(root.path(), "1");
    assert_eq!(tune_host_network(root.path()).unwrap(), vec![KEY.to_string()]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "0");
    assert_eq!(tune_host_network(root.path()).unwrap(), Vec::<String>::new());
}

#[test]
fn test_a_host_that_refuses_starts_harnesses_as_before() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(tune_host_network(root.path()).unwrap(), Vec::<String>::new());
    let path = proc(root.path(), "1");
    // A read-only /proc/sys refuses the write.
    let mut readonly = std::fs::metadata(&path).unwrap().permissions();
    readonly.set_readonly(true);
    std::fs::set_permissions(&path, readonly).unwrap();
    assert_eq!(tune_host_network(root.path()).unwrap(), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "1");
}
