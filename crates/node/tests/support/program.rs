//! The node program (`multiplet-node --state DIR serve`) started on a state directory, as
//! the service starts it, and the previous release's schema objects to start it on.
#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// `fixtures/schema-v1.sql`: the schema objects the previous release creates, without
/// `retired_unfinished` (as a database only ever opened by that release's node service),
/// and synthetic rows.
pub const PREVIOUS: &str = include_str!("../fixtures/schema-v1.sql");

/// The `CREATE` statements of `PREVIOUS` whose text starts with one of `prefixes`
/// (`"TRIGGER project_"`, `"VIEW fleet_console_documents"`, ...).
pub fn previous_statements(prefixes: &[&str]) -> Vec<String> {
    PREVIOUS.split("\nCREATE ").skip(1)
        .filter(|s| prefixes.iter().any(|p| s.starts_with(p)))
        .map(|s| format!("CREATE {}", s.split("\nPRAGMA ").next().unwrap().split("\n-- ").next().unwrap().trim_end().trim_end_matches(';')))
        .collect()
}

/// The node program started on `root` (its log lines read until it has built every
/// missing index after saying it serves, or until it exits), then stopped: its log.
pub fn start(root: &Path) -> Vec<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_multiplet-node"))
        .args(["--state", root.to_str().unwrap(), "serve", "127.0.0.1", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, lines) = mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut log = vec![];
    // After "serving": the link line, one line per index built, then that they are complete.
    while let Ok(line) = lines.recv_timeout(Duration::from_secs(60)) {
        let done = line.starts_with("node: lookup indexes complete") || line.contains("missing lookup indexes were not built");
        log.push(line);
        if done {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    log
}

pub fn indexes_built(log: &[String]) -> Vec<String> {
    log.iter().filter_map(|l| l.strip_prefix("control.sqlite: built index ")).map(|l| l.split(' ').next().unwrap().to_owned()).collect()
}

pub fn serving_line(log: &[String]) -> usize {
    log.iter().position(|l| l.starts_with("node: serving http://127.0.0.1:")).unwrap_or_else(|| panic!("the node did not serve: {log:#?}"))
}

