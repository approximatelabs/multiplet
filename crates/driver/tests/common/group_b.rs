//! Helpers for host start, launch, and stop test suites.
#![allow(dead_code, unused_imports)]

use super::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use std::sync::Mutex;

/// No-op stage callback for `launch_vms`.
pub fn no_stage(_: &str) -> Result<()> { Ok(()) }

/// `{**base, key: value, ...}`.
pub fn merged(base: &Value, pairs: Vec<(&str, Value)>) -> Value {
    let mut d = base.as_dict().unwrap().clone();
    for (k, v) in pairs {
        d.set(k, v);
    }
    Value::Object(d)
}

/// The names in a shared list, sorted.
pub fn sorted(values: &Mutex<Vec<String>>) -> Vec<String> {
    let mut out = values.lock().unwrap().clone();
    out.sort();
    out
}

/// The guest startup script of `launch_vms`, left out of the call record: none of these
/// tests' VMs has one.
pub fn launch_real(recorder: &Arc<Recorder>) {
    recorder.quiet("vms.startup");
    recorder.on("vms.startup", |call| {
        let vm: resources::vms::VmSpec = driver::driver::typed(&call.get("vm"))?;
        assert!(vm.startup.is_none(), "a VM with a startup script needs the real vms.startup");
        Ok(Value::Null)
    });
}

/// Default quiet responses for cross-module calls made by `Host::start` and
/// `Host::provision` in a fresh test run folder:
/// - run_storage.before_start: null (nothing was released, no stop waits to be packed);
/// - harness.cache_admit: `[]` for a spec without agents;
/// - vms.renew_guest_boot: `[]`, no image or disk exists yet;
/// - ports.policy: passed through to `network.setup`;
/// - authority.read: None, no authority was published;
///   authority.check: admitted.
pub fn start_real(recorder: &Arc<Recorder>) {
    let answers: Vec<(&str, Value)> = vec![
        ("run_storage.before_start", Value::Null),
        ("harness.cache_admit", Value::list()),
        ("vms.renew_guest_boot", Value::list()),
    ];
    for (name, value) in answers {
        recorder.quiet(name);
        recorder.returns(name, value);
    }
}

/// Every file named `name` below `root` (`root.rglob(name)`).
pub fn rglob(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else { return found };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(rglob(&path, name));
        } else if entry.file_name().to_string_lossy() == name {
            found.push(path);
        }
    }
    found
}

/// Assertion check inside a fake callback on a pool or harness thread.
pub fn check(ok: bool, text: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error::new("Assertion", text))
    }
}

/// Shared launch-plan helper for start-from-stopped tests (`test_vm_disks`,
/// `test_memreclaim_safety_host`): each VM holds its whole memory guarantee (no balloon).
pub fn placed(machines: &Value) -> Value {
    let vms = machines.as_list().unwrap().iter().map(|vm| {
        let memory = vm.find("memoryMiB").unwrap().cloned().unwrap_or(Value::int(512));
        merged(vm, vec![("resourceContract", Value::int(1)), ("memoryMiB", memory.clone()), ("memoryGrantMiB", memory)])
    });
    dict(vec![("resourceContract", Value::int(1)), ("vms", Value::Array(vms.collect()))])
}

/// The seams of a start, with its reservation standing in for the one the ledger under
/// `host_root` would hold.
pub fn start_patches(recorder: &Arc<Recorder>, host_root: &Path, machines: &Value, addresses: &Value) {
    start_real(recorder);
    launch_real(recorder);
    reserved(recorder, host_root, list(vec![placed(machines), Value::int(128), addresses.clone()]));
    for name in ["Host.logger", "network.setup", "nfs.serve", "vms.settle_cpu"] {
        recorder.returns(name, Value::Null);
    }
}

/// `Host.reserve` of `[plan, slot, addresses]` answers `[plan, slot]` and leaves the fleet's
/// row in the ledger under `host_root` and its addresses in its network section, as a
/// reservation does.
pub fn reserved(recorder: &Arc<Recorder>, host_root: &Path, answer: Value) {
    let root = host_root.to_path_buf();
    recorder.on("Host.reserve", move |call| {
        let uid = call.str("uid");
        store_registry(&root, &dict(vec![(uid.as_str(), Value::dict())]));
        let slot = answer.index(1)?.as_i64().unwrap() as u8;
        network::record::hold(&call.path("work"), &uid, slot, driver::driver::typed(answer.index(2)?)?)?;
        Ok(list(vec![answer.index(0)?.clone(), answer.index(1)?.clone()]))
    });
}
