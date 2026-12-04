//! Cgroups are removed when what ran in them stops.
//!
//! A fake cgroup root stands in for the VM pool (`vms::CG`): an empty directory is an
//! empty cgroup, and a file inside makes rmdir fail like a busy one.
//!
//! `vms::sweep_cgroups` runs for real on the fake root (`Tunables.cg`); `vms::sweep_harness`
//! and `vms::remove_fleet_cgroup` use test stand-ins rather than walking the host tree.

mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::errors::Result;
use driver::host::Host;
use driver::doc::Value;
use driver::seam::Recorder;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct FakeRoot {
    world: World,
    tmp: PathBuf,
    cg: PathBuf,
    host: Host,
}

/// Fake cgroup root and host fixture (`hostRoot` under the temp directory).
fn fake_root() -> FakeRoot {
    let world = World::new();
    let tmp = world.root();
    let cg = tmp.join("multiplet");
    mkdirs(&cg);
    let mut host = world.host(dict(vec![("hostRoot", Value::String(s(&tmp.join("host"))))]));
    host.tunables.cg = cg.clone();
    // The host sweep also walks the harness root: point tests at a temporary
    // directory so they never touch the host's real cgroup tree.
    host.tunables.harness_cg = tmp.join("harness");
    FakeRoot { world, tmp, cg, host }
}

/// Set access and modification timestamps on `path` to `at` (seconds since epoch).
fn utime(path: &Path, at: i64) {
    let name = std::ffi::CString::new(s(path)).unwrap();
    let times = [libc::timeval { tv_sec: at, tv_usec: 0 }; 2];
    assert_eq!(unsafe { libc::utimes(name.as_ptr(), times.as_ptr()) }, 0, "utimes {}", path.display());
}

/// Create a test cgroup directory under `cg`, optionally backdated by `age` seconds.
fn group(cg: &Path, parts: &[&str], age: Option<i64>) -> PathBuf {
    let path = parts.iter().fold(cg.to_path_buf(), |path, part| path.join(part));
    mkdirs(&path);
    if let Some(age) = age {
        utime(&path, 1_000_000 - age);
    }
    path
}

fn directories(path: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(path).map(|entries| entries.map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    found.sort();
    found
}

fn name(path: &Path) -> String { path.file_name().unwrap().to_string_lossy().into_owned() }

/// The harness root is the host's own tree: its sweep stays a stand-in that only checks
/// it is given the busy check.
fn harness_sweep(rec: &Arc<Recorder>) {
    rec.on("vms.sweep_harness", |call| {
        call.busy("busy").expect("busy is a callable");
        Ok(Value::int(0))
    });
}

fn flock(file: &std::fs::File, operation: i32) -> bool { unsafe { libc::flock(file.as_raw_fd(), operation) == 0 } }

fn append(path: &Path) -> std::fs::File { std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap() }

// ---- Sweep

#[test]
fn test_host_sweep_skips_a_fleet_whose_lifecycle_lock_is_held() {
    let f = fake_root();
    let rec = &f.world.rec;
    let locked_work = f.tmp.join("projects/locked");
    mkdirs(&locked_work.join("runtime"));
    let free_work = f.tmp.join("projects/free");
    mkdirs(&free_work.join("runtime"));
    // host.resources.ledger.replace({...})
    store_registry(&f.tmp.join("host"), &dict(vec![("locked", dict(vec![("work", Value::String(s(&locked_work)))])), ("free", dict(vec![("work", Value::String(s(&free_work)))]))]));
    for uid in ["locked", "free", "unregistered"] {
        group(&f.cg, &[uid, "vm-0"], Some(10_000_000));
        utime(&f.cg.join(uid), 0);
    }
    harness_sweep(rec);
    let removed: Result<i64> = {
        let held = append(&locked_work.join("runtime/lifecycle.lock"));
        assert!(flock(&held, libc::LOCK_EX));
        f.host.sweep_cgroups()
    };
    assert_eq!(removed.unwrap(), 4);
    assert_eq!(directories(&f.cg).iter().map(|p| name(p)).collect::<Vec<_>>(), ["locked"]);
    assert!(f.cg.join("locked/vm-0").is_dir());
    // The lock taken to probe a free fleet was released again.
    let probe = append(&free_work.join("runtime/lifecycle.lock"));
    assert!(flock(&probe, libc::LOCK_EX | libc::LOCK_NB));
}

#[test]
fn test_driver_sweeps_with_the_root_cap() {
    let mut f = fake_root();
    let rec = &f.world.rec;
    f.host.config = json(r#"{"capacity": {"memoryMiB": 1024}}"#);
    // (`vms::root_cpuset` is called by `vms::prepare_root` alone.)
    // An empty, aged fleet group the sweep removes: still there when the root is prepared.
    let leftover = group(&f.cg, &["leftover"], Some(10_000_000));
    let seen = leftover.clone();
    rec.on("vms.prepare_root", move |_| {
        assert!(seen.is_dir(), "the sweep ran before the root was prepared");
        Ok(Value::Null)
    });
    rec.returns("vms.sweep_harness", Value::int(0));
    // Empty leftovers first, so an idle pool root can be recreated: the sweep runs
    // between the root's preparation and the budgets. A node without a resource contract
    // has no budgets to apply: it is refused there, after the sweep.
    let error = f.host.cap_fleet_root().unwrap_err();
    assert!(error.to_string().contains("resourceContract configuration is required"), "{error}");
    assert_eq!(rec.calls_of("vms.prepare_root").len(), 1);
    assert!(!leftover.exists(), "the sweep did not run before the budgets");
}

// ---- Stop removes fleet group

#[test]
fn test_a_stop_removes_the_fleet_group_after_vms_and_harness_stop() {
    let f = fake_root();
    let rec = &f.world.rec;
    let work = f.tmp.join("projects/work");
    place(&work, &["vm-0"]);
    network::record::hold(&work, "uid", 130, driver::driver::typed(&json(r#"{"vm-0": {}}"#)).unwrap()).unwrap();
    for child in ["harness", "vm-0"] {
        group(&f.cg, &["uid", child], None);
    }
    let request = dict(vec![("operation", serde_json::json!("stop")), ("operation_id", serde_json::json!("p")), ("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("uid")), ("payload", json(r#"{}"#))]);
    rec.returns("harness.pause", json(r#"{"checkpoint": true}"#));
    rec.returns("vms.stop", stop_record("vm-0", true));
    for name in ["network.teardown", "Host.stop_logger"] {
        rec.returns(name, Value::Null);
    }
    // No harness group exists under the (fake) harness root, nothing
    // of the fleet is metered or served, and its reservation is the ledger's (empty).
    rec.returns("vms.harness_found", list(vec![Value::Null, Value::Null]));
    rec.returns("nfs.stop", Value::Null);
    rec.returns("exportfs.release", Value::Bool(true));
    rec.returns("exportfs.release", Value::Bool(true)); // its images, unmounted once nothing serves them
    // vms.remove_fleet_cgroup: "remove any empty VM groups left, then the fleet group."
    let cg = f.cg.clone();
    rec.on("vms.remove_fleet_cgroup", move |call| {
        let fleet = cg.join(call.str("uid"));
        for child in directories(&fleet) {
            let _ = std::fs::remove_dir(child);
        }
        Ok(Value::Bool(!fleet.exists() || std::fs::remove_dir(&fleet).is_ok()))
    });
    f.host.stop(&operation(&request)).unwrap();
    assert!(!f.cg.join("uid").exists());
    // It is the fleet's own group that the driver asks for, once its harness and VMs stopped.
    assert_eq!(rec.calls_of("vms.remove_fleet_cgroup"), vec![dict(vec![("uid", serde_json::json!("uid"))])]);
    let names = rec.names();
    let at = |name: &str| names.iter().position(|n| n == name).unwrap_or_else(|| panic!("{name} was not called"));
    assert!(at("harness.pause") < at("vms.remove_fleet_cgroup"));
    assert!(at("vms.stop") < at("vms.remove_fleet_cgroup"));
}

#[test]
/// A sweep that fails (an I/O error while it walks the groups) is logged, never raised.
fn sweep_error_is_logged() {
    let f = fake_root();
    let rec = &f.world.rec;
    // The pool root is not a directory: walking it fails (ENOTDIR).
    std::fs::remove_dir(&f.cg).unwrap();
    write(&f.cg, "");
    rec.returns("vms.sweep_harness", Value::int(5));
    let result = f.host.sweep_cgroups().unwrap();
    let log = rec.calls_of("stderr").last().cloned().unwrap_or(Value::Null);
    assert_eq!(result, 0);
    assert!(log.str().contains("cgroup sweep failed"), "{}", log.str());
}
