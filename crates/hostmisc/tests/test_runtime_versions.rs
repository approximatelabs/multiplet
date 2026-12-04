//! Per-fleet runtime versions: which release a
//! start runs (`pinned`) and the config pointed at it (`on`), on a node's release layout.
//! Which binary ran, the pin file written and journals set aside are the harness crate's.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::*;
use hostmisc::runtime_release;
use serde_json::json;

/// A release as a deploy leaves it: harness/agents, build.json, its lock, runtime/views.
fn make_release(base: &Path, name: &str, app: &str, contract: i64, runtime_break: i64) -> PathBuf {
    let release = base.join("releases").join(name);
    fs::create_dir_all(release.join("harness")).unwrap();
    fs::write(release.join("harness/agents"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(release.join("harness/agents"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(release.join("build.json"), json!({"multiplet_commit": name}).to_string()).unwrap();
    fs::create_dir(release.join("runtime")).unwrap();
    fs::write(release.join(runtime_release::LOCK), json!({"harness_contract": contract, "runtime_break": runtime_break}).to_string()).unwrap();
    fs::create_dir_all(release.join("runtime/views/multiplet")).unwrap();
    fs::write(release.join("runtime/views/multiplet/session.tsx"), format!("app {app}")).unwrap();
    release
}

struct Node {
    _temp: Temp,
    node: PathBuf,
    r1: PathBuf,
}

impl Node {
    fn new() -> Node {
        let temp = Temp::new();
        let node = temp.join("node");
        let r1 = make_release(&node, "r1", "1", 7, 0);
        std::os::unix::fs::symlink("releases/r1", node.join("app")).unwrap();
        fs::copy(r1.join("harness/agents"), node.join("platform-agents")).unwrap();
        Node { _temp: temp, node, r1 }
    }
    /// The services now run from `release` (a deploy switched to it).
    fn current(&self, release: &Path) {
        fs::remove_file(self.node.join("app")).unwrap();
        std::os::unix::fs::symlink(Path::new("releases").join(release.file_name().unwrap()), self.node.join("app")).unwrap();
    }
    /// The config pointed at `release`.
    fn on(&self, release: &Path) -> (String, String) {
        let mut binary = Some(self.node.join("platform-agents").display().to_string());
        let mut view = Some(self.node.join("app/runtime/views/multiplet/session.tsx").display().to_string());
        runtime_release::on(release, &mut binary, &mut view).unwrap();
        (binary.unwrap(), view.unwrap())
    }
}

#[test]
fn test_a_deploy_with_a_new_binary_keeps_each_fleet_on_its_runtime() {
    let n = Node::new();
    // A fresh fleet: the release the services run from, its own copy of the binary and apps.
    assert_eq!(runtime_release::pinned(&n.r1, None, false).unwrap(), n.r1);
    let on = n.on(&n.r1);
    assert_eq!(on.0, n.r1.join("harness/agents").display().to_string()); // the release's own copy
    assert_eq!(fs::read_to_string(on.1).unwrap(), "app 1");
    // A deploy: a new binary and a new session app, the same harness contract.
    let r2 = make_release(&n.node, "r2", "2", 7, 0);
    n.current(&r2);
    assert_eq!(runtime_release::pinned(&r2, None, false).unwrap(), r2); // a fresh fleet starts on the new runtime
    let old = runtime_release::pinned(&r2, Some("r1"), true).unwrap(); // the old one resumes on its pinned runtime
    assert_eq!(old, n.r1);
    let on = n.on(&old);
    assert_eq!(on.0, n.r1.join("harness/agents").display().to_string());
    assert_eq!(fs::read_to_string(on.1).unwrap(), "app 1"); // its own apps, too
    let new = n.on(&runtime_release::pinned(&r2, Some("r2"), true).unwrap());
    assert_eq!(new.0, r2.join("harness/agents").display().to_string());
    assert_eq!(fs::read_to_string(new.1).unwrap(), "app 2");
}

#[test]
fn test_a_pin_never_moves() {
    let n = Node::new();
    let r2 = make_release(&n.node, "r2", "1", 7, 0); // a code-only release: same binary, same apps
    n.current(&r2);
    assert_eq!(runtime_release::pinned(&r2, Some("r1"), true).unwrap(), n.r1);
}

#[test]
fn test_a_fleet_pinned_before_pins_named_releases_is_adopted_by_the_switch() {
    // A pin without a release (as written before) runs the current release; once the
    // switch has named it, its own.
    let n = Node::new();
    let r2 = make_release(&n.node, "r2", "1", 7, 0);
    n.current(&r2);
    assert_eq!(runtime_release::pinned(&r2, None, true).unwrap(), r2);
    assert_eq!(runtime_release::pinned(&r2, Some("r1"), true).unwrap(), n.r1);
}

#[test]
fn test_only_a_contract_break_retires_and_a_lost_release_is_refused() {
    let n = Node::new();
    let r2 = make_release(&n.node, "r2", "2", 7, 0);
    assert_eq!(runtime_release::pinned(&r2, Some("r1"), true).unwrap(), n.r1); // a new binary and apps: kept
    // A new harness contract: the fleet keeps its binary and journals together (kept).
    let r3 = make_release(&n.node, "r3", "1", 8, 0);
    assert_eq!(runtime_release::pinned(&r3, Some("r1"), true).unwrap(), n.r1);
    // A runtime break: its journals cannot be replayed.
    let r4 = make_release(&n.node, "r4", "1", 7, 1);
    let error = runtime_release::pinned(&r4, Some("r1"), true).unwrap_err();
    assert_eq!((error.kind, error.cause.as_deref()), (multiplet_kernel::Kind::Control, Some("runtime_incompatible")));
    assert_eq!(
        error.message,
        "this fleet runs Multiplet's agent runtime of release r1 (contract 0), which this node's release r4 (contract 1) cannot run, so its agent journals cannot be replayed"
    );
    // A pinned release gone (by hand: GC keeps it): the same.
    let r5 = make_release(&n.node, "r5", "1", 7, 1);
    fs::remove_dir_all(&r4).unwrap();
    let error = runtime_release::pinned(&r5, Some("r4"), true).unwrap_err();
    assert_eq!(error.cause.as_deref(), Some("runtime_incompatible"));
    assert_eq!(
        error.message,
        "this fleet runs Multiplet's agent runtime of release r4, which this node no longer has, so its agent journals cannot be replayed"
    );
}

#[test]
fn views_outside_the_releases_stay_where_they_are() {
    let n = Node::new();
    let outside = n.node.join("elsewhere.tsx");
    let mut view = Some(outside.display().to_string());
    let mut apps = json!({"hub": {"view": n.node.join("app/runtime/views/multiplet/session.tsx"), "entry": "Hub"}}).as_object().unwrap().clone();
    let serde_json::Value::String(hub) = &mut apps["hub"]["view"] else { panic!("a view path") };
    runtime_release::on(&n.r1, &mut None, view.iter_mut().chain([hub])).unwrap();
    assert_eq!(view.unwrap(), outside.display().to_string());
    assert_eq!(apps["hub"]["view"], json!(n.r1.join("runtime/views/multiplet/session.tsx")));
    assert_eq!(apps["hub"]["entry"], "Hub");
}
