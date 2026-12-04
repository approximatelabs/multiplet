//! A node below a test's temporary directory: its cgroup filesystem (the CPUs the
//! tests assume), its meminfo (4 TiB) and pool paths where no group exists unless the
//! test makes one.
#![allow(dead_code)]

use resources::host::Host;
use resources::{Error, Kind, Result};
use serde_json::{json, Value};
use std::path::Path;

pub fn node(root: &Path) -> Host {
    let cgroup_fs = root.join("sysfs-cgroup");
    mkdirs(&cgroup_fs);
    put(&cgroup_fs.join("cpuset.cpus.effective"), "0-255");
    let meminfo = root.join("meminfo");
    put(&meminfo, format!("MemTotal: {} kB\n", 4u64 << 30));
    Host {
        cg: root.join("no-vm-pool"),
        harness_cg: root.join("no-harness-pool"),
        vms_root: root.join("no-service"),
        ..Host::under(&cgroup_fs, &meminfo)
    }
}

pub const MIB: i64 = 1024 * 1024;

pub fn read(path: &Path) -> String { std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())) }
pub fn put(path: &Path, text: impl AsRef<str>) { std::fs::write(path, text.as_ref()).unwrap_or_else(|e| panic!("{}: {e}", path.display())) }
pub fn mkdirs(path: &Path) { std::fs::create_dir_all(path).unwrap() }

/// `config(root)` of the original tests.
pub fn config(root: &Path) -> Value {
    json!({"hostRoot": root.to_string_lossy(), "capacity": {"cpu": 4, "memoryMiB": 65536, "vms": 100},
           "hostReserveMiB": 8192, "vmOverheadMiB": 64, "memoryReclaim": {"enabled": true},
           "resourceContract": {"version": 1, "workerCpus": [0, 1, 2, 3], "harnessCpus": [4], "controlCpus": [5], "domainSize": 4}})
}

/// `assertRaisesRegex(kind, pattern)` with a plain substring (or `^prefix`).
pub fn assert_raises<T: std::fmt::Debug>(outcome: Result<T>, class: Kind, pattern: &str) -> Error {
    let error = outcome.expect_err("an error was expected");
    assert!(error.is(class), "expected {class:?}, got {:?}: {}", error.kind, error.message);
    let matched = match pattern.strip_prefix('^') { Some(prefix) => error.message.starts_with(prefix), None => error.message.contains(pattern) };
    assert!(matched, "{:?} does not match {pattern:?}", error.message);
    error
}
