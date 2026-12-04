//! Shared test fixtures: a temporary control root, a `Recorder` behind every seam,
//! and stand-ins for small cross-module dependencies.
#![allow(dead_code)]

use driver::errors::{Error, Result};
use driver::host::Host;
use driver::doc::{DocMapExt as _, DocExt as _};
use driver::doc::{self, JsonMap, Value};
use driver::seam::{Deps, Recorder};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Parse a JSON literal.
pub fn json(text: &str) -> Value { doc::loads(text).unwrap_or_else(|e| panic!("bad JSON literal: {e}\n{text}")) }

/// Read and parse a JSON file.
pub fn read_json(path: &Path) -> Value { json(&std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))) }

pub fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

pub fn mkdirs(path: &Path) { std::fs::create_dir_all(path).unwrap() }

pub fn s(path: &Path) -> String { path.to_string_lossy().into_owned() }

/// The volume layout of a spec, as the host decodes it once per operation.
pub fn layout(spec: &Value) -> driver::driver::Layout { driver::driver::Layout::of(spec).unwrap() }

/// `{key: value, ...}` from pairs.
pub fn dict(pairs: Vec<(&str, Value)>) -> Value { Value::Object(JsonMap::from_pairs(pairs)) }

pub fn list(items: Vec<Value>) -> Value { Value::Array(items) }

pub fn strs(items: &[&str]) -> Value { Value::str_list(items) }

/// authority.home(work): `<controlRoot>/fleet-control/NAME` for `<controlRoot>/projects/NAME`;
/// a preparation's is `fleet-control/NAME/preparations/P`.
pub fn authority_home(work: &Path) -> Result<PathBuf> {
    Ok(kernel::fleet_record::home(work)?)
}

/// recovery.gates_path(work).
pub fn gates_file(work: &Path) -> PathBuf {
    let path = authority_home(work).unwrap().join("recovery-gates.json");
    mkdirs(path.parent().unwrap());
    path
}

/// authority.path(work): the published snapshot (the host reads its `effective`).
pub fn snapshot_file(work: &Path) -> PathBuf {
    let path = authority_home(work).unwrap().join("execution-authority.json");
    mkdirs(path.parent().unwrap());
    path
}

/// Default stand-ins for small cross-module functions, left out of the call record.
pub fn standard(recorder: &Arc<Recorder>) {
    // The host side of export images (settle, thaw) and the harness configuration check:
    // nothing to settle in a test workspace, and the configuration passes.
    for name in ["exportfs.settle_all", "exportfs.thaw", "harness.configuration_preflight"] {
        recorder.quiet(name);
        recorder.returns(name, Value::Null);
    }
    // Every export image is mounted already (and read-only where it must be), so exporting
    // a fleet's folders runs no tool.
    recorder.quiet("exportfs.mounted");
    recorder.returns("exportfs.mounted", Value::Bool(true));
    recorder.quiet("exportfs.read_only");
    recorder.returns("exportfs.read_only", Value::Bool(true));
}

/// A temporary directory with a recorder behind every seam, the fleet images over a
/// `Sys` without root (a loop mount is the plain directory; e2fsprogs run unconfined) and
/// the disk quotas over the disk tests' fake XFS holding the directory.
pub struct World {
    pub dir: tempfile::TempDir,
    pub rec: Arc<Recorder>,
    pub sys: Arc<imagesys::FakeSys>,
    pub xfs: Arc<quotafs::FakeXfs>,
    pub quotas: Arc<multiplet_disk::disk_quota::Quotas>,
}

impl World {
    pub fn new() -> World {
        World::at(tempfile::tempdir().unwrap())
    }
    /// A world on the build's scratch disk, which reflinks (base_copy copies the golden
    /// image with `cp --reflink=always`).
    pub fn on_disk() -> World {
        World::at(imagesys::scratch())
    }
    fn at(dir: tempfile::TempDir) -> World {
        let rec = Recorder::new();
        standard(&rec);
        let (xfs, quotas) = quotas(dir.path());
        World { dir, rec, sys: Arc::default(), xfs, quotas }
    }
    pub fn root(&self) -> PathBuf { self.dir.path().to_path_buf() }
    pub fn deps(&self) -> Deps {
        let mut deps = Deps::recorded(&self.rec);
        deps.images = Arc::new(multiplet_disk::images::Images::new(self.sys.clone()));
        deps.quotas = self.quotas.clone();
        deps
    }
    /// Construct a `Host` with `config` on a node with an Affordance runtime installed
    /// (unless `config` names its own).
    pub fn host(&self, config: Value) -> Host { Host::new(installed_runtime(&self.root(), config), self.deps()).unwrap() }
    /// Construct a `Host` with default `hostRoot` under the temp directory.
    pub fn plain_host(&self) -> Host { self.host(dict(vec![("hostRoot", Value::String(s(&self.root().join("host"))))])) }
}

/// A real ext4 image at `image` (8 MiB) holding `files` (`(path, text)`).
pub fn ext4(image: &Path, files: &[(&str, &str)]) {
    let tree = tempfile::tempdir().unwrap();
    for (path, text) in files {
        write(&tree.path().join(path), text);
    }
    mkdirs(image.parent().unwrap());
    imagesys::ext4_image(image, tree.path(), 8);
}

/// The text of the file `path` in the ext4 image `image`, or None.
pub fn ext4_file(image: &Path, path: &str) -> Option<String> {
    multiplet_disk::ext4::read_file(image, path, 1 << 16).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// The node's golden image and the guest files a base copy puts in every image, under
/// `root`: their config entries (`goldenImage`, `guestBoot`; the watcher beside it).
pub fn golden_image(root: &Path) -> Vec<(&'static str, Value)> {
    let guest = root.join("platform/guest");
    write(&guest.join("agent-boot"), "#!/bin/sh\n");
    write(&guest.join("aff-watch"), "#!/bin/sh\n");
    ext4(&root.join("golden.ext4"), &[("etc/fstab", "/dev/vda / ext4 defaults 0 1\n")]);
    vec![("goldenImage", Value::String(s(&root.join("golden.ext4")))), ("guestBoot", Value::String(s(&guest.join("agent-boot"))))]
}

/// `config` with the runtime inputs of an installed Affordance (binary, app view, bundled
/// tokenizer) as files under `root/runtime`; a config that names a binary is left as it is.
pub fn installed_runtime(root: &Path, config: Value) -> Value {
    let Value::Object(mut config) = config else { return config };
    if config.contains_key("harnessBinary") {
        return Value::Object(config);
    }
    let runtime = root.join("runtime-install");
    for file in ["bin/affordance", "views/session.tsx", "affordance/assets/gpt2-tokenizer.json"] {
        write(&runtime.join(file), "");
    }
    config.insert("harnessBinary".into(), Value::String(s(&runtime.join("bin/affordance"))));
    config.insert("appView".into(), Value::String(s(&runtime.join("views/session.tsx"))));
    Value::Object(config)
}

/// Standard node resource configuration for contract tests.
pub fn resource_config(root: &Path) -> Value {
    json(&format!(
        r#"{{"hostRoot": {}, "capacity": {{"cpu": 4, "memoryMiB": 65536, "vms": 100}},
            "hostReserveMiB": 8192, "vmOverheadMiB": 64, "memoryReclaim": {{"enabled": true}},
            "resourceContract": {{"version": 1, "workerCpus": [0, 1, 2, 3],
                                 "harnessCpus": [4], "controlCpus": [5], "domainSize": 4}}}}"#,
        doc::dumps(&Value::String(s(root)))
    ))
}

/// Assert `result` failed with the expected error class/family and message substring.
pub fn assert_raises<T: std::fmt::Debug>(result: Result<T>, class: &str, text: &str) -> Error {
    match result {
        Ok(value) => panic!("expected {class}({text:?}), got {value:?}"),
        Err(error) => {
            let matches = error.class == class
                || match class {
                    "ControlError" => error.is_control(),
                    "IoError" => error.is_os(),
                    "InvalidValue" => error.is_value(),
                    "Unavailable" => error.kind() == kernel::Kind::Unavailable,
                    "Capacity" => error.kind() == kernel::Kind::Capacity,
                    "StopPreempted" => error.is_preempted(),
                    "NotResumable" => error.kind() == kernel::Kind::NotResumable,
                    "Pending" => error.kind() == kernel::Kind::Pending,
                    "Unsupported" => error.kind() == kernel::Kind::Unsupported,
                    "Conflict" => error.kind() == kernel::Kind::Conflict,
                    "ConnectionError" => error.is_connection(),
                    "Timeout" | "CommandTimeout" => error.kind() == kernel::Kind::Timeout,
                    "LookupError" => error.kind() == kernel::Kind::NotFound,
                    "Recoverable" => error.is_recoverable(),
                    _ => false,
                };
            assert!(matches, "expected {class}, got {}", error.repr());
            assert!(error.to_string().contains(text), "expected {text:?} in {:?}", error.to_string());
            error
        }
    }
}

pub fn assert_kind<T: std::fmt::Debug>(result: Result<T>, kind: kernel::Kind, text: &str) {
    let error = result.unwrap_err();
    assert_eq!(error.kind(), kind, "{error}");
    assert!(error.to_string().contains(text), "expected {text:?} in {error:?}");
}

// ------------------------------------------------------------------ stand-ins

/// The resource ledger under `host_root` holds exactly `records` (a test's setup).
pub fn store_registry(host_root: &Path, records: &Value) {
    resources::ledger::Ledger::new(host_root).unwrap().replace(records.as_object().unwrap()).unwrap();
}

/// What the resource ledger under `host_root` holds.
pub fn stored_registry(host_root: &Path) -> Value {
    Value::Object(resources::ledger::Ledger::new(host_root).unwrap().snapshot().unwrap())
}

#[path = "../../../disk/tests/common/imagesys.rs"]
pub mod imagesys;
#[path = "../../../disk/tests/common/mod.rs"]
pub mod quotafs;
pub mod group_a;
pub mod group_b;
pub mod group_c;
pub mod group_d;

pub mod integration;

/// A VM's state as its record holds it: the monitor's identity (`{"pid": ..}`) and its
/// boot (`{"cgroup": ..}`), each when given.
pub fn vm_state(work: &Path, vm: &str, process: Option<&str>, incarnation: Option<Value>) {
    resources::vms::record::update(work, vm, |held| {
        if let Some(process) = process {
            held.process = serde_json::from_str(process).unwrap();
        }
        if let Some(incarnation) = incarnation {
            held.incarnation = Some(serde_json::from_value(incarnation).unwrap());
        }
        Ok(())
    })
    .unwrap();
}

/// The fleet at `work` placed with the VMs `ids` (its placement names its VMs).
pub fn place(work: &Path, ids: &[&str]) {
    let vms: Vec<Value> = ids.iter().map(|id| serde_json::json!({"id": id})).collect();
    let plan = serde_json::json!({"cpuByNode": {}, "memoryByNode": {}, "vms": vms, "harnessMemoryMiB": 0});
    kernel::fleet_record::update::<resources::placement::Placement, _>(work, |held| Ok(held.plan = Some(serde_json::from_value(plan).unwrap()))).unwrap();
}

/// A booted VM's incarnation (boot `nonce`), as a start records it.
pub fn booted(nonce: &str) -> Value {
    serde_json::json!({"cgroup": "", "resourceContract": 1, "at": 1.0, "socket": "/nonexistent.sock",
        "jail": {"id": "j", "uid": 1, "chroot": "/c", "netns": "/n"},
        "address": {"ip": "10.1.0.2", "gateway": "10.1.0.1", "mac": "06:00:00:00:00:01", "tap": "t0"},
        "console_offset": 0, "disk_model": "clone", "readiness": "ssh", "boot_nonce": nonce,
        "launch_seconds_cumulative": {}, "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0},
        "memory_events_at_start": {}})
}

/// VM `vm` booted (boot "n1") with the guest's readiness confirmed for that boot, or, when
/// not `current`, for an earlier one.
pub fn vm_ready(work: &Path, vm: &str, current: bool) {
    vm_state(work, vm, None, Some(booted("n1")));
    let ready = resources::vms::record::Ready { boot: if current { "n1" } else { "n0" }.into(), document: Default::default() };
    resources::vms::record::update(work, vm, |held| Ok(held.ready = Some(ready))).unwrap();
}

/// `booted("n1")` with `fields` (its `at`, `cgroup`, counters) set.
pub fn booted_with(fields: Value) -> Value {
    let mut incarnation = booted("n1");
    for (key, value) in fields.as_object().unwrap() {
        incarnation[key] = value.clone();
    }
    incarnation
}

pub fn registry_spec(body: &serde_json::Value) -> driver::hostops::FleetDocument {
    driver::hostops::FleetDocument { spec: body.as_object().unwrap().clone(), ..Default::default() }
}


/// A whole fleet document around the spec `body`: the fields every fleet file has (a
/// command, images for the VMs' image names) where `body` names none.
pub fn fleet_document(body: &Value) -> Value {
    let mut spec = json(r#"{"command": "work", "images": {"worker": {"base": "golden"}}, "model": {"profile": "default"}}"#);
    for (key, value) in body.as_object().unwrap() {
        spec.as_object_mut().unwrap().insert(key.clone(), value.clone());
    }
    dict(vec![("apiVersion", serde_json::json!("fleet/v1alpha1")), ("kind", serde_json::json!("Fleet")), ("metadata", json(r#"{"name": "f"}"#)), ("spec", spec)])
}

/// What `Host.stop` answers (its timing record abridged to the fields every one has).
pub fn stop_answer() -> Value {
    json(r#"{"status": "stopped", "retirement_verified": true, "timing": {"operation_id": "op", "kind": "cold_stop", "status": "complete"}, "sync_failures": []}"#)
}

/// What `Host.start` answers.
pub fn start_answer() -> Value { json(r#"{"status": "running"}"#) }

/// Publish a running execution authority for the fleet `uid` at `work` with the VMs `vms`;
/// answers the permission an operation of it carries.
pub fn authorize(work: &Path, uid: &str, vms: &[&str]) -> Value { publish_authority(work, uid, vms, "running") }

/// Publish the fleet's execution authority asking it `state` ("running" or "stopped").
pub fn publish_authority(work: &Path, uid: &str, vms: &[&str], state: &str) -> Value {
    let digest = "a".repeat(64);
    let snapshot = serde_json::json!({
        "version": 1, "mode": "managed", "uid": uid, "workspace": s(work), "generation": 1, "epoch": 1, "sequence": 1,
        "requested": state, "effective": state, "constraints": [], "layout_digest": digest, "vms": vms, "bindings": {},
    });
    write(&snapshot_file(work), &snapshot.to_string());
    serde_json::json!({"version": 1, "epoch": 1, "generation": 1, "uid": uid, "workspace": s(work), "layout_digest": digest})
}

/// The fleet `uid` at `work` runs, its VMs `vms` (512 MiB each) counted by the execution
/// meter under a published authority; answers its permission.
pub fn metered_start(work: &Path, uid: &str, vms: &[&str]) -> Value {
    let permission = authorize(work, uid, vms);
    let machines: Vec<Value> = vms.iter().map(|id| serde_json::json!({"id": id, "memoryMiB": 512})).collect();
    let body = serde_json::json!({"vms": machines, "agents": []});
    let started = meter::execution_meter::Update { spec: Some(driver::driver::typed(&body).unwrap()), running: Some(true),
        permission: Some(driver::driver::typed(&permission).unwrap()), ready: true, ..Default::default() };
    meter::execution_meter::Meter::new().update(work, started).unwrap();
    permission
}

/// What the execution meter counts for the fleet `uid` at `work`: its VMs, and whether its
/// agents (the harness) are counted.
pub fn metered(work: &Path, uid: &str) -> (Vec<String>, bool) {
    use meter::execution_meter as meters;
    let root = meters::root_of(work);
    let projection = meters::projection(&root).unwrap().snapshot();
    let key = meter::effects::capture::fleet_key(&root, work).unwrap();
    let (_, usage) = meters::current(&projection, &key, Some(uid));
    usage.map_or((Vec::new(), false), |usage| (usage.vms.keys().cloned().collect(), !usage.agents.is_empty()))
}

/// The disk crate's quotas on the disk tests' fake XFS (100 GiB free of 200) mounted at
/// `root`: the control root's projects under `root/control`, the published views under
/// `root/host/disk-quota`; labels and limits are the fake's, in memory.
pub fn quotas(root: &Path) -> (Arc<quotafs::FakeXfs>, Arc<multiplet_disk::disk_quota::Quotas>) {
    use multiplet_disk::disk_quota::{QuotaOptions, Quotas};
    mkdirs(&root.join("control/projects"));
    let mountinfo = root.join("control/mountinfo");
    write(&mountinfo, &format!("1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:17 / {} rw,relatime - xfs /dev/sdb1 rw,attr2,prjquota\n", root.display()));
    let xfs = Arc::new(quotafs::FakeXfs::default());
    *xfs.space.lock().unwrap() = (100 * quotafs::GIB, 200 * quotafs::GIB);
    let config = serde_json::json!({"controlRoot": s(&root.join("control")), "hostRoot": s(&root.join("host"))});
    let quotas = Quotas::new(config, QuotaOptions { backend: Some(xfs.clone()), mountinfo, ..Default::default() }).unwrap();
    (xfs, Arc::new(quotas))
}

/// A test request typed as the host receives it: protocol, policy, id, payload and spec (sent, not read) filled in where left out.
pub fn operation(request: &Value) -> driver::hostops::Operation {
    let mut full = serde_json::json!({"protocol": driver::driver::PROTOCOL, "policy": driver::hostops::POLICY, "operation_id": "", "payload": {}, "spec": {"spec": {}}});
    full.as_object_mut().unwrap().extend(request.as_object().unwrap().clone());
    serde_json::from_value(full).unwrap_or_else(|e| panic!("not an operation request: {e}\n{request}"))
}

/// `operation(request)` of the `kind` operation where the request does not name one.
pub fn operation_as(kind: &str, request: &Value) -> driver::hostops::Operation {
    let mut named = serde_json::json!({"operation": kind});
    named.as_object_mut().unwrap().extend(request.as_object().unwrap().clone());
    operation(&named)
}

/// What `vms.stop` answers for the VM `vm` it stopped with a guest sync (a
/// `resources::vms::records::StopRecord`).
pub fn stop_record(vm: &str, sync_confirmed: bool) -> Value {
    serde_json::json!({"vm": vm, "identity": {"pid": 4242, "start_ticks": "1"}, "sync_confirmed": sync_confirmed, "stop_mode": "sync", "at": 1767225600.0})
}
