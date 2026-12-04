//! Export images: every directory a fleet's file server exports is the
//! mount of an image of its own.
//! controller call it." Here: `Host.export_images` / `served_unsealed` (class Callers) and
//! the "observe", "exports" and "datasets" operations of `dispatch`.
//!
//! exportfs itself (Guards, MountRule's mount_all, CopyTree, RealImages), disk_quota
//! (`test_the_tenant_limit_is_set_inside_writable_volumes_only`), coldstore, the dataset
//! cache and ops/preflight are other modules' tests.

mod common;

use common::group_d::*;
use driver::doc::DocExt as _;
use common::*;
use driver::dispatch::dispatch;
use driver::errors::Error;
use driver::host::Host;
use driver::doc::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn request(operation: &str, pairs: Vec<(&str, Value)>) -> Value {
    let mut request = vec![("protocol", serde_json::json!(driver::driver::PROTOCOL)), ("operation", serde_json::json!(operation))];
    request.extend(pairs);
    dict(request)
}

// ---- MountRule

struct Mounts {
    world: World,
    base: PathBuf,
    released: PathBuf,
    config: PathBuf,
}

/// Fixture setup and platform config shared by dispatch tests.
fn mounts() -> Mounts {
    let world = World::new();
    let base = world.root();
    for name in ["running", "stopped", "released", "_build-x"] {
        let work = base.join("projects").join(name);
        for export in ["volumes/shared", "fleet", "volumes/out"] {
            mkdirs(&work.join(export));
        }
        mkdirs(&work.join("runtime"));
    }
    let config = base.join("platform.json");
    put_json(&config, &dict(vec![("controlRoot", Value::String(s(&base))), ("hostRoot", Value::String(s(&base.join("host"))))]));
    let released = base.join("projects/released");
    Mounts { world, base, released, config }
}

#[test]
fn test_nothing_unmounts_a_released_fleets_images_as_the_host_serves_requests() {
    // Only a holder letting go (exports let-go) or a removal unmounts; serving a fleet's
    // requests never does.
    let f = mounts();
    let rec = &f.world.rec;
    // exportfs.release raises Assertion("released"); unmounts.unmount has no seam at
    // all: the driver cannot reach it.
    rec.raises("exportfs.release", Error::new("Assertion", "released"));
    // Whatever else an observation asks of the modules below answers nothing.
    rec.otherwise(|_| Ok(Value::Null));
    rec.returns("harness.settle_burst", Value::Null);
    // The fleet's disk is admitted; its usage view is gone and older than the refresh interval.
    f.world.quotas.admit("u", &f.released, &json(r#"{"vms": []}"#), &[]).unwrap();
    let view = f.base.join("host/disk-quota/fleets/u.json");
    let _ = std::fs::remove_file(&view);
    f.world.quotas.set_clock(std::sync::Arc::new(|| multiplet_disk::disk_quota::Amount::from_float(4e9).unwrap()));
    let observe = request("observe", vec![("fleet_uid", serde_json::json!("u")), ("workspace", Value::String(s(&f.released))), ("spec", json(r#"{"spec": {"vms": [], "agents": []}}"#)), ("memory_after_seq", Value::int(0))]);
    for _ in 0..3 {
        let observation = dispatch(&observe, &f.config, Path::new(""), &f.world.deps()).unwrap();
        assert_eq!(observation.item("vms").unwrap(), &json("[]"));
    }
    assert_eq!(rec.count("exportfs.release"), 0);
    // Serving the request asked nothing at all of the export images.
    assert!(rec.names().iter().all(|name| !name.starts_with("exportfs.")), "{:?}", rec.names());
    // Each observation republishes the fleet's disk usage (at most every usage_refresh_s).
    assert!(view.exists());
}

#[test]
fn test_the_host_mounts_a_workspace_only_of_this_node() {
    let f = mounts();
    let rec = &f.world.rec;
    let call = |pairs: Vec<(&str, Value)>| dispatch(&request("exports", pairs), &f.config, Path::new(""), &f.world.deps());
    let released = Value::String(s(&f.released));
    // Stub exportfs.mount_workspace to return 2 mounted volumes.
    rec.returns("exportfs.mount_workspace", Value::int(2));
    // What exportfs answers for this workspace (three plain directories): its exports,
    // none unavailable.
    let resolved = driver::system::resolve(&f.released).unwrap();
    let exports: Vec<String> = ["fleet", "volumes/out", "volumes/shared"].iter().map(|e| s(&resolved.join(e))).collect();
    rec.returns("exportfs.exports", Value::str_list(&exports));
    rec.returns("exportfs.unavailable", Value::Null);
    assert_eq!(call(vec![("action", serde_json::json!("mount")), ("workspace", released.clone())]).unwrap(), json(r#"{"mounted": 2, "unavailable": {}}"#));
    assert_eq!(rec.calls_of("exportfs.mount_workspace"), vec![dict(vec![("work", Value::String(s(&resolved)))])]);
    for outside in ["/".to_string(), s(&f.base), s(&f.released.join("volumes/shared")), s(&f.base.join("projects/../..")), "/etc".to_string()] {
        assert_raises(call(vec![("action", serde_json::json!("mount")), ("workspace", Value::String(outside))]), "ControlError", "workspace of this node");
    }
    assert_raises(call(vec![("action", serde_json::json!("unmount")), ("workspace", released.clone())]), "ContractError", "expected `mount` or `let-go`");
    assert_eq!(rec.count("exportfs.mount_workspace"), 1);
}

// ---- Callers: "Where the node calls the module: once each, beside what it already did."

struct Callers {
    world: World,
    base: PathBuf,
    work: PathBuf,
    host: Host,
    paths: Vec<PathBuf>,
    /// The fleet's quota project and the limits its admission set.
    project: i64,
    held: (i128, i128),
}

/// Fixture with fleet `u` admitted to its disk quota.
fn callers() -> Callers {
    let world = World::new();
    let base = world.root();
    let work = base.join("projects/f");
    for name in ["volumes/shared", "fleet", "volumes/out", "vms/vm-0"] {
        mkdirs(&work.join(name));
    }
    let host = world.host(dict(vec![("controlRoot", Value::String(s(&base))), ("hostRoot", Value::String(s(&base.join("host"))))]));
    let admitted = world.quotas.admit("u", &work, &json(r#"{"vms": []}"#), &[]).unwrap();
    let project = admitted.project.to_string().parse().unwrap();
    let held = world.xfs.limit_of(project);
    world.xfs.take_calls();
    let rec = &world.rec;
    // Without effect on these plain directories: exportfs.thaw (nothing is frozen),
    // exportfs._ours (no export.img: not an image of ours).
    for (name, answer) in [("exportfs.thaw", Value::Null), ("exportfs._ours", Value::Bool(false))] {
        rec.quiet(name);
        rec.returns(name, answer);
    }
    rec.quiet("exportfs.mounted");
    let paths = vec![work.join("fleet"), work.join("volumes/out"), work.join("volumes/shared")];
    Callers { world, base, work, host, paths, project, held }
}

impl Callers {
    /// The limits set on the fleet's project since the last asked, in order.
    fn limits_set(&self) -> Vec<(i128, i128)> {
        let number = |value: &serde_json::Value| value.to_string().parse::<i128>().unwrap();
        self.world.xfs.take_calls().iter().filter(|call| call[0] == "limit" && number(&call[1]) == self.project as i128).map(|call| (number(&call[2]), number(&call[3]))).collect()
    }
    /// `exportfs.ensure` answers nothing (or fails with ENOSPC) and keeps the fleet's
    /// limit each move ran under.
    fn ensure_watched(&self, fail: bool) -> Arc<Mutex<Vec<(i128, i128)>>> {
        let (xfs, project, seen) = (self.world.xfs.clone(), self.project, Arc::new(Mutex::new(Vec::new())));
        let kept = seen.clone();
        self.world.rec.on("exportfs.ensure", move |_| {
            kept.lock().unwrap().push(xfs.limit_of(project));
            if fail { Err(Error::os(28, None)) } else { Ok(Value::Null) }
        });
        seen
    }
}

fn path_arg(path: &Path) -> Value { dict(vec![("path", Value::String(s(path)))]) }

/// Format and sort recorded `(name, args)` calls for deterministic comparison.
fn sorted(calls: &[(String, Value)]) -> Vec<String> {
    let mut texts: Vec<String> = calls.iter().map(|(name, args)| format!("{name} {}", driver::doc::encode(args).unwrap())).collect();
    texts.sort();
    texts
}

#[test]
fn test_a_start_from_stopped_makes_every_export_an_image_with_the_limit_lifted_for_the_move() {
    let f = callers();
    let rec = &f.world.rec;
    let version = f.base.join("datasets").join("ab".repeat(32));
    mkdirs(&version);
    rec.returns("exportfs.mounted", Value::Bool(false));
    let moves = f.ensure_watched(false);
    f.host.export_images("u", &f.work, &f.paths, &[version.clone()]).unwrap();
    // The limit is lifted for the moves and set again after.
    assert_eq!(*moves.lock().unwrap(), [(0, 0); 4]);
    assert_eq!(f.limits_set(), [(0, 0), f.held]);
    let calls = rec.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    // The three images are made in parallel (EXPORT_WORKERS), so compare sorted.
    let made: Vec<(String, Value)> = f.paths.iter().map(|p| ("exportfs.ensure".to_string(), path_arg(p))).collect();
    assert_eq!(sorted(&calls[0..3]), sorted(&made));
    assert_eq!(calls[3], ("exportfs.ensure".to_string(), dict(vec![("path", Value::String(s(&version))), ("read_only", Value::Bool(true))])));
}

#[test]
fn test_moving_vm_directories_lifts_the_limit_of_the_image_they_are_in() {
    // "Each VM's directory is copied into its own image inside the private volume's
    // (registry's) image: that image's limit is lifted while they are made, and set again after,
    // also when a move fails."
    let f = callers();
    let rec = &f.world.rec;
    let paths = vec![f.work.join("volumes/shared/vms/vm-1"), f.work.join("fleet/vms/vm-1"), f.work.join("volumes/shared/vms/vm-2")];
    rec.returns("exportfs.mounted", Value::Bool(false));
    rec.returns("exportfs.limit", Value::Null);
    let moves = f.ensure_watched(false);
    f.host.export_images("u", &f.work, &paths, &[]).unwrap();
    assert_eq!(*moves.lock().unwrap(), [(0, 0); 3]);
    assert_eq!(f.limits_set(), [(0, 0), f.held]);
    let calls = rec.calls();
    let limit = |path: PathBuf| ("exportfs.limit".to_string(), dict(vec![("path", Value::String(s(&path))), ("block_bytes", Value::int(0)), ("inodes", Value::int(0))]));
    assert_eq!(sorted(&calls[0..2]), sorted(&[limit(f.work.join("fleet")), limit(f.work.join("volumes/shared"))]));
    let made: Vec<(String, Value)> = paths.iter().map(|p| ("exportfs.ensure".to_string(), path_arg(p))).collect();
    assert_eq!(sorted(&calls[2..5]), sorted(&made));
    assert_eq!(calls.len(), 5, "{calls:?}");
    // Reset the recorder and fail exportfs.ensure with ENOSPC.
    rec.clear();
    f.ensure_watched(true);
    let error = f.host.export_images("u", &f.work, &paths[..1], &[]).unwrap_err();
    assert!(error.is_os(), "{}", error.repr());
    assert_eq!(f.limits_set(), [(0, 0), f.held]); // set again after the failed move
}

#[test]
fn test_a_dataset_version_an_earlier_server_still_serves_is_left_alone() {
    // "A version cached before images that a fleet running its earlier file server
    // exports as a directory is not moved into an image under it (it would empty it);
    // the start waits, and it is converted once that fleet stops."
    let f = callers();
    let rec = &f.world.rec;
    let version = f.base.join("datasets").join("ab".repeat(32));
    mkdirs(&version);
    write(&version.join("data.csv"), "x");
    let old = f.base.join("projects/old-fleet/network/nfs");
    mkdirs(&old);
    write(&old.join("ganesha.conf"), &format!("EXPORT {{ Export_Id = 65520; Path = \"{}\"; Pseudo = \"/volumes/d\"; }}\n", s(&version)));
    put_json(&old.join("supervisor.json"), &own_identity()); // it runs
    rec.returns("exportfs.mounted", Value::Bool(false));
    // Fail if exportfs.ensure is invoked while the fleet is running.
    rec.raises("exportfs.ensure", Error::new("Assertion", "converted under a running fleet"));
    assert_kind(f.host.export_images("u", &f.work, &[], &[version.clone()]), kernel::Kind::Unavailable, "still served as a directory by fleet old-fleet");
    assert_eq!(rec.count("exportfs.ensure"), 0);
    std::fs::remove_file(old.join("supervisor.json")).unwrap(); // it stopped
    rec.returns("exportfs.ensure", Value::Null);
    f.host.export_images("u", &f.work, &[], &[version.clone()]).unwrap();
    assert_eq!(rec.calls_of("exportfs.ensure"), vec![dict(vec![("path", Value::String(s(&version))), ("read_only", Value::Bool(true))])]);
    assert_eq!(f.host.served_unsealed(&f.base.join("datasets").join("cd".repeat(32))).unwrap(), None);
}

#[test]
fn test_a_private_vm_directory_is_made_an_image_unless_its_own_vm_runs() {
    // "With a private volume each VM alone uses its own directories: those of a VM
    // a resize adds are made images while the others run (the limit is not lifted for
    // it); one of a VM that runs from before images is refused, nothing touched."
    let f = callers();
    let rec = &f.world.rec;
    mkdirs(&f.work.join("vms/vm-0"));
    vm_state(&f.work, "vm-0", Some(&driver::doc::dumps(&own_identity())), None); // vm-0 runs
    place(&f.work, &["vm-0"]);
    let new = vec![f.work.join("volumes/shared/vms/vm-1"), f.work.join("fleet/vms/vm-1")];
    rec.returns("exportfs.mounted", Value::Bool(false));
    let moves = f.ensure_watched(false);
    rec.returns("exportfs.limit", Value::Null); // the real one: not a mounted image, nothing to do
    rec.quiet("exportfs.limit");
    f.host.export_images("u", &f.work, &new, &[]).unwrap();
    let ensured = |rec: &driver::seam::Recorder| -> Vec<(String, Value)> { rec.calls_of("exportfs.ensure").into_iter().map(|a| ("exportfs.ensure".to_string(), a)).collect() };
    let made: Vec<(String, Value)> = new.iter().map(|p| ("exportfs.ensure".to_string(), path_arg(p))).collect();
    assert_eq!(sorted(&ensured(rec)), sorted(&made));
    // no lift while vm-0 runs: the moves run under the held limit, set again after
    assert_eq!(*moves.lock().unwrap(), [f.held; 2]);
    assert_eq!(f.limits_set(), [f.held]);
    assert_raises(f.host.export_images("u", &f.work, &[f.work.join("volumes/shared/vms/vm-0")], &[]), "ControlError", "stop and resume the fleet");
    assert_eq!(ensured(rec).len(), 2);
}

#[test]
fn test_mounted_images_cost_no_tool() {
    // "A resize, a recovery, a resume with its images mounted: nothing to do (the
    // admission before it set the limits inside them, Quotas._limit)."
    let f = callers();
    let rec = &f.world.rec;
    rec.returns("exportfs.mounted", Value::Bool(true));
    rec.raises("exportfs.ensure", Error::new("Assertion", "ensured"));
    f.host.export_images("u", &f.work, &f.paths, &[]).unwrap();
    assert_eq!(rec.count("exportfs.ensure"), 0);
    assert_eq!(rec.calls(), vec![]); // no quota or exportfs calls were made
    assert_eq!(f.limits_set(), []);
}

#[test]
fn test_nothing_is_moved_into_an_image_while_the_fleet_runs() {
    // "A running fleet from before images keeps its plain directories until its next
    // start from stopped: a resize or a recovery of it is refused, saying so."
    let f = callers();
    let rec = &f.world.rec;
    vm_state(&f.work, "vm-0", Some(&driver::doc::dumps(&own_identity())), None);
    place(&f.work, &["vm-0"]);
    write(&f.work.join("fleet/fleet.json"), "{}"); // its volume is empty, its registry is not
    // exportfs.mounted is the real one here: a plain directory is not the mount of an image.
    rec.returns("exportfs.mounted", Value::Bool(false));
    rec.raises("exportfs.ensure", Error::new("Assertion", "an image was made under running guests"));
    assert_raises(f.host.export_images("u", &f.work, &f.paths, &[]), "ControlError", "stop and resume the fleet");
    assert_eq!(rec.count("exportfs.ensure"), 0);
    assert_eq!(f.limits_set(), []); // no lift
    assert_eq!(std::fs::read_dir(f.work.join("volumes/shared")).unwrap().count(), 0);
}

#[test]
fn test_a_build_trim_has_no_export_image_to_unmount() {
    // "A build's seeds are dataset versions of the node's cache: its workspace holds
    // no export, and its trim removes its disks without unmounting anything."
    let f = callers();
    let rec = &f.world.rec;
    let work = f.base.join("projects/_build-t");
    let disk = work.join("preparations/base/vms/setup/root.ext4");
    write(&disk, "setup disk");
    // No resource allocations are active for this build workspace.
    rec.raises("exportfs.release", Error::new("Assertion", "released"));
    let request = dict(vec![("operation", serde_json::json!("build")), ("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("u")), ("payload", json(r#"{"tags": {}, "build": []}"#))]);
    assert!(f.host.trim_build(&operation(&request), false, Some(&Error::control("setup failed"))).unwrap());
    assert!(!disk.exists());
    assert_eq!(rec.count("exportfs.release"), 0);
    assert!(f.world.sys.calls.lock().unwrap().is_empty());
}

#[test]
fn test_the_dataset_operation_reaches_only_a_versions_own_directory() {
    let f = callers();
    let rec = &f.world.rec;
    let config = f.base.join("platform.json");
    put_json(&config, &dict(vec![("controlRoot", Value::String(s(&f.base))), ("hostRoot", Value::String(s(&f.base.join("host"))))]));
    let digest = "cd".repeat(32);
    let path = Value::String(s(&driver::system::resolve(&f.base.join("datasets").join(&digest)).unwrap()));
    rec.returns("exportfs.ensure", Value::Bool(true));
    rec.returns("exportfs.release", Value::Bool(true));
    let call = |action: &str, digest: Value| dispatch(&request("datasets", vec![("action", serde_json::json!(action)), ("digest", digest)]), &config, Path::new(""), &f.world.deps());
    assert_eq!(call("image", Value::String(digest.clone())).unwrap(), json(r#"{"changed": true}"#));
    assert_eq!(call("seal", Value::String(digest.clone())).unwrap(), json(r#"{"changed": true}"#));
    assert_eq!(call("release", Value::String(digest.clone())).unwrap(), json(r#"{"changed": true}"#));
    assert_eq!(
        rec.calls_of("exportfs.ensure"),
        vec![dict(vec![("path", path.clone()), ("adopt", Value::Bool(false))]), dict(vec![("path", path.clone()), ("read_only", Value::Bool(true)), ("adopt", Value::Bool(false))])]
    );
    assert_eq!(rec.calls_of("exportfs.release"), vec![dict(vec![("path", path.clone())])]);
    for bad in [serde_json::json!("../projects/f/volumes/shared"), serde_json::json!("x"), Value::String(format!("{digest}/..")), Value::String(digest.to_uppercase())] {
        assert_raises(call("release", bad), "ControlError", "digest");
    }
    // Not a request of the contract: refused before any directory is named.
    assert_raises(call("release", Value::Null), "ContractError", "expected a string");
    assert_raises(call("adopt", Value::String(digest.clone())), "ContractError", "expected one of `image`, `seal`, `release`");
    assert_eq!(rec.count("exportfs.ensure") + rec.count("exportfs.release"), 3);
}

// The real-kernel XFS/loop-device variant of moving VM directories near the quota limit
// requires root and scratch loop devices; the host-side limit-lift and restore sequence
// is covered with fakes by test_moving_vm_directories_lifts_the_limit_of_the_image_they_are_in.

#[test]
fn thread_creation_cleanup() {
    // Apply the soft limit only to a disposable, unprivileged copy of this test.
    if std::env::var_os("DRIVER_TEST_THREAD_REFUSAL").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "thread_creation_cleanup"]).env("DRIVER_TEST_THREAD_REFUSAL", "1").status().unwrap();
        assert!(status.success());
        return;
    }
    let f = callers();
    f.world.rec.returns("exportfs.mounted", Value::Bool(false));
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) }, 0);
    limit.rlim_cur = 0;
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &limit) }, 0);
    let error = f.host.export_images("u", &f.work, &f.paths[..1], &[]).unwrap_err();
    // The moves cannot start their threads, nor can the restore that follows limit the
    // export images inside (its own threads): that refusal is what returns, as an error.
    assert_eq!(error.errno, Some(libc::EAGAIN), "{}", error.repr());
    assert_eq!(f.world.rec.names(), Vec::<String>::new()); // no move was made
    assert_eq!(f.limits_set(), [(0, 0), f.held]); // the limit is set again
}
