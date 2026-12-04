//! A running fleet: which spec changes apply with the harness up (a lifetime change),
//! which are refused (resize) and which take the paused path (restart-harness);
//! VM launch on a start, VM recovery that keeps the harness running, and a message
//! delivered while a lifecycle operation holds the lock.

mod common;

use common::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use driver::driver as host_driver;
use driver::host::Host;
use driver::doc::{self, JsonMap, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn live_rebind_changes(before: &Value, after: &Value) -> Option<std::collections::BTreeMap<String, String>> {
    host_driver::live_changes(before.as_object(), after.as_object()?, false).unwrap().map(|(moved, _)| moved)
}

fn live_changes(before: &Value, after: &JsonMap) -> Option<(std::collections::BTreeMap<String, String>, Vec<String>)> {
    host_driver::live_changes(before.as_object(), after, true).unwrap()
}

fn vm(identity: &str, memory: i64) -> Value { json(&format!(r#"{{"id": "{identity}", "image": "worker", "memoryMiB": {memory}, "vcpu": 4}}"#)) }

fn agent(identity: &str, home: Option<&str>) -> Value {
    dict(vec![("id", serde_json::json!(identity)), ("vm", home.map(Value::from).unwrap_or(Value::Null)), ("prompt", serde_json::json!("parse"))])
}

fn with(base: &Value, pairs: Vec<(&str, Value)>) -> Value {
    let mut d = base.as_dict().unwrap().clone();
    for (k, v) in pairs {
        d.set(k, v);
    }
    Value::Object(d)
}

fn packed() -> Value {
    dict(vec![
        ("model", json(r#"{"profile": "deepseek"}"#)),
        ("vms", list(vec![vm("small-0000", 1536), vm("large-0000", 4096)])),
        ("agents", list(vec![agent("a0", Some("small-0000")), agent("a1", Some("small-0000")), agent("a2", Some("large-0000"))])),
    ])
}

/// One agent per VM: a1 and a2 move to new floor VMs, the emptied large VM goes.
fn one_to_one() -> Value {
    with(
        &packed(),
        vec![
            ("vms", list(vec![vm("small-0000", 1536), vm("floor-0001", 256), vm("floor-0002", 256)])),
            ("agents", list(vec![agent("a0", Some("small-0000")), agent("a1", Some("floor-0001")), agent("a2", Some("floor-0002"))])),
        ],
    )
}

fn agents_of(spec: &Value) -> Vec<Value> { spec.item("agents").unwrap().as_list().unwrap().clone() }
fn vms_of(spec: &Value) -> Vec<Value> { spec.item("vms").unwrap().as_list().unwrap().clone() }

/// A launch plan of these VMs as placement writes it: each holds its whole guarantee
/// (no balloon).
fn placed(vms: Vec<Value>) -> Value {
    let vms = vms.into_iter().map(|vm| {
        let grant = vm.item("memoryMiB").unwrap().clone();
        with(&vm, vec![("resourceContract", Value::int(1)), ("memoryGrantMiB", grant)])
    });
    dict(vec![("vms", list(vms.collect()))])
}

// ---- Live rebind changes: which resizes can run with the harness up.

#[test]
fn test_moves_onto_added_vms_and_removing_emptied_ones_is_live() {
    let moved = live_rebind_changes(&packed(), &one_to_one());
    assert_eq!(moved.map(|m| serde_json::json!(m)), Some(json(r#"{"a1": "floor-0001", "a2": "floor-0002"}"#)));
}

#[test]
fn test_adding_vms_alone_is_live_with_nothing_moved() {
    let mut vms = vms_of(&packed());
    vms.push(vm("floor-0001", 256));
    assert_eq!(live_rebind_changes(&packed(), &with(&packed(), vec![("vms", list(vms))])).map(|m| serde_json::json!(m)), Some(Value::dict()));
}

#[test]
fn test_anything_else_needs_the_paused_path() {
    let one = one_to_one();
    let mut prompt_agents = agents_of(&one)[..2].to_vec();
    prompt_agents.push(with(&agent("a2", Some("floor-0002")), vec![("prompt", serde_json::json!("other"))]));
    let changed_prompt = with(&one, vec![("agents", list(prompt_agents))]);
    let reordered = with(&one, vec![("agents", list(agents_of(&one).into_iter().rev().collect()))]);
    let mut more = agents_of(&one);
    more.push(agent("a3", Some("floor-0002")));
    let added_agent = with(&one, vec![("agents", list(more))]);
    let mut loses = agents_of(&packed())[..2].to_vec();
    loses.push(agent("a2", None));
    let unbound = with(&packed(), vec![("agents", list(loses.clone()))]);
    let resized_vm = with(&packed(), vec![("vms", list(vec![vm("small-0000", 2048), vm("large-0000", 4096)]))]);
    let other_model = with(&one, vec![("model", json(r#"{"profile": "default"}"#))]);
    for (name, spec) in [("prompt", changed_prompt), ("order", reordered), ("agent added", added_agent), ("loses its VM", unbound), ("kept VM changed", resized_vm), ("model", other_model)] {
        assert!(live_rebind_changes(&packed(), &spec).is_none(), "{name}");
    }
    assert!(live_rebind_changes(&Value::Null, &one).is_none());
    let gains = with(&packed(), vec![("agents", list(loses))]);
    assert!(live_rebind_changes(&gains, &packed()).is_none());
}

// ---- Live changes: lifetime and VM CPU changes apply with the harness running.

#[test]
fn test_lifetime_only_is_live_with_nothing_moved() {
    let longer = with(&packed(), vec![("lifetime", json(r#"{"seconds": 7200}"#))]);
    let (moved, cpu) = live_changes(&with(&packed(), vec![("lifetime", json(r#"{"seconds": 3600}"#))]), longer.as_object().unwrap()).unwrap();
    assert_eq!((serde_json::json!(moved), cpu), (Value::dict(), Vec::<String>::new()));
}

#[test]
fn test_cpu_changes_on_kept_vms_are_live_and_listed() {
    let faster = with(&packed(), vec![("vms", list(vec![with(&vm("small-0000", 1536), vec![("cpuQuota", Value::float(0.1)), ("cpuLimit", Value::float(0.1))]), vm("large-0000", 4096)]))]);
    let (moved, cpu) = live_changes(&packed(), faster.as_object().unwrap()).unwrap();
    assert_eq!((serde_json::json!(moved), cpu), (Value::dict(), vec!["small-0000".to_owned()]));
}

#[test]
fn test_other_vm_or_spec_changes_still_need_the_pause() {
    assert!(live_changes(&packed(), with(&packed(), vec![("vms", list(vec![vm("small-0000", 2048), vm("large-0000", 4096)]))]).as_object().unwrap()).is_none());
    assert!(live_changes(&packed(), with(&packed(), vec![("model", json(r#"{"profile": "default"}"#))]).as_object().unwrap()).is_none());
    assert!(live_changes(&Value::Null, packed().as_object().unwrap()).is_none());
}

// ---- Reconcile of a running fleet

struct Fixture {
    world: World,
    work: PathBuf,
    addresses: network::network::AddressMap,
    host: Host,
    request: Value,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    let work = world.root().join("projects/project");
    mkdirs(&work.join("runtime"));
    mkdirs(&work.join("agents/control/inbox"));
    write(&work.join("runtime/applied-spec.json"), &doc::dumps(fleet_document(&packed()).item("spec").unwrap()));
    let harness = kernel::process::Identity { pid: 1, start_ticks: "1".into(), boot_id: None };
    let permission = authorize(&work, "uid", &["small-0000", "large-0000", "floor-0001", "floor-0002"]);
    let granted = driver::driver::typed(&permission).unwrap();
    resources::harness_record::update(&work, |held| { held.process = Some(harness); held.permission = Some(granted) }).unwrap();
    let mut addresses = JsonMap::new();
    for (i, name) in ["small-0000", "large-0000", "floor-0001", "floor-0002"].iter().enumerate() {
        addresses.set(name, json(&format!(r#"{{"ip": "10.9.0.{}", "tap": "t{}"}}"#, i + 2, i + 2)));
    }
    let addresses: network::network::AddressMap = driver::driver::typed(&Value::Object(addresses)).unwrap();
    network::record::hold(&work, "uid", 9, addresses.clone()).unwrap();
    let host_root = world.root().join("host");
    let host = world.host(resource_config(&host_root));
    host.set_permission(serde_json::from_value(permission.clone()).unwrap());
    let request = dict(vec![
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("uid")),
        ("operation_id", serde_json::json!("op1")),
        ("spec", fleet_document(&one_to_one())),
        ("permission", permission.clone()),
    ]);
    // Default stand-ins for a Host with this config and no agents' runtime.
    let rec = &world.rec;
    rec.quiet("harness.message");
    // harness.message: one mailbox file per operation.
    rec.on("harness.message", common::integration::mailbox);
    Fixture { world, work, addresses, host, request }
}

#[test]
fn test_a_resize_of_a_running_fleet_is_refused_and_never_pauses_the_harness() {
    // Moving agents and adding or removing VMs of a running fleet is not supported;
    // the CPU-only change is refused too.
    let f = fixture();
    let rec = &f.world.rec;
    rec.returns("alive", Value::Bool(true));
    let faster = with(&packed(), vec![("vms", list(vec![with(&vm("small-0000", 1536), vec![("cpuQuota", Value::float(0.1))]), vm("large-0000", 4096)]))]);
    for spec in [one_to_one(), faster] {
        let request = with(&f.request, vec![("spec", fleet_document(&spec))]);
        assert_raises(f.host.reconcile(&operation_as("reconcile", &request)), "ControlError", "not supported");
    }
    assert_eq!(rec.count("harness.pause"), 0);
    assert_eq!(rec.count("Host.provision"), 0);
    assert_eq!(read_json(&f.work.join("runtime/applied-spec.json")), *fleet_document(&packed()).item("spec").unwrap());
}

#[test]
fn test_lifetime_only_touches_no_vm_and_no_harness() {
    let f = fixture();
    let spec = with(&packed(), vec![("lifetime", json(r#"{"seconds": 7200}"#))]);
    let rec = &f.world.rec;
    rec.returns("alive", Value::Bool(true));
    let result = f.host.reconcile(&operation_as("reconcile", &with(&f.request, vec![("spec", fleet_document(&spec))]))).unwrap();
    assert_eq!(rec.count("harness.pause"), 0);
    assert_eq!(rec.count("Host.provision"), 0);
    assert_eq!(serde_json::to_string(&result).unwrap(), r#"{"status":"running","mode":"live-update"}"#);
    assert_eq!(read_json(&f.work.join("runtime/applied-spec.json")).item("lifetime").unwrap(), &json(r#"{"seconds": 7200}"#));
}

/// A live update writes the applied spec as the request carried it, byte for byte (a
/// number as wide as a u64, unknown fields, text outside ASCII).
#[test]
fn test_a_live_update_keeps_the_request_bytes_of_the_spec() {
    let f = fixture();
    // A number past u64 is refused here before anything is written (the comparison with
    // the applied spec decodes both through a flattened record).
    let odd = vec![("wide", json("18446744073709551615")), ("x-unknown", json(r#"{"name": "café ☕", "list": [1, 2.5]}"#))];
    write(&f.work.join("runtime/applied-spec.json"), &doc::dumps(fleet_document(&with(&packed(), odd.clone())).item("spec").unwrap()));
    let mut pairs = odd;
    pairs.push(("lifetime", json(r#"{"seconds": 7200}"#)));
    let spec = with(&packed(), pairs);
    f.world.rec.returns("alive", Value::Bool(true));
    let result = f.host.reconcile(&operation_as("reconcile", &with(&f.request, vec![("spec", fleet_document(&spec))]))).unwrap();
    assert_eq!(serde_json::to_string(&result).unwrap(), r#"{"status":"running","mode":"live-update"}"#);
    let written = std::fs::read_to_string(f.work.join("runtime/applied-spec.json")).unwrap();
    let expected = concat!(
        r#"{"agents":[{"id":"a0","prompt":"parse","vm":"small-0000"},{"id":"a1","prompt":"parse","vm":"small-0000"},{"id":"a2","prompt":"parse","vm":"large-0000"}],"#,
        r#""command":"work","images":{"worker":{"base":"golden"}},"lifetime":{"seconds":7200},"model":{"profile":"deepseek"},"#,
        r#""vms":[{"id":"small-0000","image":"worker","memoryMiB":1536,"vcpu":4},{"id":"large-0000","image":"worker","memoryMiB":4096,"vcpu":4}],"#,
        r#""wide":18446744073709551615,"x-unknown":{"list":[1,2.5],"name":"CAFE"}}"#,
        "\n",
    );
    assert_eq!(written, expected.replace("CAFE", &format!("caf{0}u00e9 {0}u2615", char::from(92))));
}

/// The stubs shared by launch_vms tests: disks, taps, and the marker path.
/// vms.settle_cpu is stubbed by default; vms.startup, vms.confirmed_ready,
/// and (unless stubbed by a test) `alive` are real.
fn launch_seams(f: &Fixture) {
    let rec = &f.world.rec;
    group_b::launch_real(rec);
    for name in ["vms.prepare_disk", "network.taps", "vms.settle_cpu"] {
        rec.returns(name, Value::Null);
    }
}

fn only(names: &[&str]) -> std::collections::BTreeSet<String> { names.iter().map(|n| (*n).to_owned()).collect() }

fn names(values: &[&str]) -> Vec<String> { values.iter().map(|n| n.to_string()).collect() }

#[test]
fn test_an_unreachable_kept_vm_cannot_block_the_new_ones() {
    // Launch added VMs even when a retained VM does not answer an SSH probe.
    let f = fixture();
    let rec = &f.world.rec;
    let plan = placed(vms_of(&one_to_one()));
    let (booted, probed): (Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>) = Default::default();
    launch_seams(&f);
    let log = booted.clone();
    rec.on("vms.start", move |call| {
        log.lock().unwrap().push(call.get("vm").item("id")?.str());
        Ok(Value::Null)
    });
    let log = probed.clone();
    rec.on("vms.ready", move |call| {
        let id = call.get("vm").item("id")?.str();
        log.lock().unwrap().push(id.clone());
        if id == "small-0000" {
            return Err(driver::errors::Error::control("SSH banner timeout"));
        }
        Ok(Value::Null)
    });
    f.host.launch_vms("uid", &f.work, &driver::driver::typed(&plan).unwrap(), &f.addresses, &group_b::no_stage, Some(&only(&["floor-0001", "floor-0002"])), None, None).unwrap();
    assert_eq!((group_b::sorted(&booted), group_b::sorted(&probed)), (names(&["floor-0001", "floor-0002"]), names(&["floor-0001", "floor-0002"])));
    assert_raises(f.host.launch_vms("uid", &f.work, &driver::driver::typed(&plan).unwrap(), &f.addresses, &group_b::no_stage, None, None, None), "ControlError", "SSH banner");
}

#[test]
fn test_a_running_vm_is_kept_and_never_probed_on_any_start() {
    // A full start skips re-probing already confirmed healthy VMs so a slow SSH
    // response on an existing VM cannot fail the start.
    let f = fixture();
    let rec = &f.world.rec;
    let plan = placed(vms_of(&one_to_one()));
    for vm_id in ["small-0000", "floor-0001"] {
        vm_state(&f.work, vm_id, Some(r#"{"pid": 1}"#), None);
        vm_ready(&f.work, vm_id, true); // confirmed this boot
    }
    let (booted, probed): (Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>) = Default::default();
    launch_seams(&f);
    rec.on("alive", |call| Ok(Value::Bool(call.get("identity").truthy())));
    let log = booted.clone();
    rec.on("vms.start", move |call| {
        log.lock().unwrap().push(call.get("vm").item("id")?.str());
        Ok(Value::Null)
    });
    let log = probed.clone();
    rec.on("vms.ready", move |call| {
        log.lock().unwrap().push(call.get("vm").item("id")?.str());
        Ok(Value::Null)
    });
    f.host.launch_vms("uid", &f.work, &driver::driver::typed(&plan).unwrap(), &f.addresses, &group_b::no_stage, None, None, None).unwrap();
    assert_eq!((booted.lock().unwrap().clone(), probed.lock().unwrap().clone()), (names(&["floor-0002"]), names(&["floor-0002"])));
}

#[test]
fn test_open_recovery_gate_is_respected_during_unrelated_vm_launch() {
    let f = fixture();
    let rec = &f.world.rec;
    write(&gates_file(&f.work), r#"{"blocked_vms": ["small-0000"]}"#);
    launch_seams(&f);
    rec.returns("vms.start", Value::Null);
    rec.returns("vms.ready", Value::Null);
    f.host.launch_vms("uid", &f.work, &driver::driver::typed(&placed(vms_of(&one_to_one()))).unwrap(), &f.addresses, &group_b::no_stage, None, None, None).unwrap();
    let mut started: Vec<String> = rec.calls_of("vms.start").iter().map(|call| call.item("vm").unwrap().item("id").unwrap().str()).collect();
    started.sort();
    assert_eq!(started, names(&["floor-0001", "floor-0002"]));
}

#[test]
fn test_a_running_vm_never_confirmed_is_probed_then_restarted_once() {
    // A running VM that was never confirmed ready (for example, /shared failed to
    // mount) must be probed and restarted rather than skipped.
    let f = fixture();
    let rec = &f.world.rec;
    let plan = placed(vec![vm("floor-0001", 256)]);
    vm_state(&f.work, "floor-0001", Some(r#"{"pid": 1}"#), None);
    vm_ready(&f.work, "floor-0001", false); // from an earlier boot
    let events: Arc<Mutex<Vec<&'static str>>> = Default::default();
    launch_seams(&f);
    rec.returns("alive", Value::Bool(true));
    let log = events.clone();
    rec.on("vms.stop", move |call| {
        log.lock().unwrap().push("stop");
        Ok(stop_record(&call.str("vm_id"), true))
    });
    let log = events.clone();
    rec.on("vms.start", move |_| {
        log.lock().unwrap().push("start");
        Ok(Value::Null)
    });
    let log = events.clone();
    rec.on("vms.ready", move |_| {
        let mut events = log.lock().unwrap();
        events.push("probe");
        if events.iter().filter(|e| **e == "probe").count() == 1 {
            return Err(driver::errors::Error::control("ssh failed (32)"));
        }
        Ok(Value::Null)
    });
    f.host.launch_vms("uid", &f.work, &driver::driver::typed(&plan).unwrap(), &f.addresses, &group_b::no_stage, None, None, None).unwrap();
    assert_eq!(*events.lock().unwrap(), vec!["probe", "stop", "start", "probe"]);
}

#[test]
fn test_other_changes_and_a_stopped_harness_take_the_paused_path() {
    let f = fixture();
    let rec = &f.world.rec;
    let mut more = agents_of(&one_to_one());
    more.push(agent("a3", Some("floor-0002")));
    let added = with(&one_to_one(), vec![("agents", list(more))]);
    let restart = json(r#"{"restart": "harness"}"#);
    let cases: Vec<(&str, Value, bool, Option<Value>, bool)> = vec![
        ("agent added", added, true, None, false),
        ("harness stopped", one_to_one(), false, None, false),
        // restart-harness asks to restart (payload.restart), whatever the spec.
        ("restart unchanged", packed(), true, Some(restart.clone()), false),
        ("restart requested", one_to_one(), true, Some(restart), false),
        ("harness quiescing", one_to_one(), true, None, true),
    ];
    // Model cache budget on a host without a managed endpoint admits; reconcile ignores its answer.
    rec.quiet("harness.cache_admit");
    rec.returns("harness.cache_admit", Value::list());
    for (name, spec, running, payload, quiescing) in cases {
        let pause_file = f.work.join("agents/control/pause.json");
        if quiescing {
            write(&pause_file, r#"{}"#);
        }
        let mut pairs = vec![("spec", fleet_document(&spec))];
        if let Some(payload) = payload {
            pairs.push(("payload", payload));
        }
        let request = with(&f.request, pairs);
        rec.clear();
        rec.returns("alive", Value::Bool(running));
        for patched in ["harness.pause", "network.retire", "nfs.serve"] {
            rec.returns(patched, Value::Null);
        }
        rec.returns("Host.start", start_answer());
        rec.on("vms.stop", |call| Ok(stop_record(&call.str("vm_id"), true)));
        f.host.reconcile(&operation_as("reconcile", &request)).unwrap();
        assert_eq!(rec.calls_of("harness.pause"), vec![dict(vec![("work", Value::String(s(&f.work)))])], "{name}");
        assert_eq!(rec.count("Host.start"), 1, "{name}");
        let _ = std::fs::remove_file(&pause_file);
    }
}

// ---- Message during lifecycle

#[test]
fn test_a_message_is_delivered_while_a_resize_holds_the_lifecycle_lock() {
    // Deliver a checkpoint request while a resize is in progress.
    let world = World::new();
    let root = world.root();
    let work = root.join("projects/fleet");
    mkdirs(&work.join("runtime"));
    mkdirs(&work.join("agents/control/inbox"));
    // The fleet runs: its start is in the execution meter.
    let permission = authorize(&work, "u", &[]);
    let document = fleet_document(&json(r#"{"agents": [{"id": "a0", "vm": null}]}"#));
    let started = meter::execution_meter::Update { spec: Some(driver::driver::typed(document.item("spec").unwrap()).unwrap()), running: Some(true),
        permission: Some(driver::driver::typed(&permission).unwrap()), ready: true, ..Default::default() };
    meter::execution_meter::Meter::new().update(&work, started).unwrap();
    let host = world.host(dict(vec![("controlRoot", Value::String(s(&root))), ("hostRoot", Value::String(s(&root.join("host"))))]));
    let request = dict(vec![
        ("workspace", Value::String(s(&work))),
        ("operation", serde_json::json!("message")),
        ("operation_id", serde_json::json!("m1")),
        ("fleet_uid", serde_json::json!("u")),
        ("spec", document.clone()),
        ("payload", json(r#"{"targets": ["a0"], "text": "save your work"}"#)),
    ]);
    let rec = &world.rec;
    // harness.message is real: one mailbox file per operation (as in the fixture above).
    rec.on("harness.message", common::integration::mailbox);
    let results = {
        // Hold an exclusive lock on runtime/lifecycle.lock while messaging executes.
        let _held = driver::system::locked(&work.join("runtime/lifecycle.lock")).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (host, request) = (&host, &request);
            scope.spawn(move || {
                let _ = send.send(host.execute(&operation(request)));
            });
            let result = receive.recv_timeout(std::time::Duration::from_secs(5));
            assert!(result.is_ok(), "message waited for the lifecycle lock");
            vec![serde_json::to_value(result.unwrap().unwrap()).unwrap()]
        })
    };
    assert_eq!(results, vec![json(r#"{"status": "running", "delivery": "event"}"#)]);
    let notice = read_json(&work.join("agents/control/inbox/m1.json"));
    assert_eq!((notice.item("targets").unwrap(), notice.item("payload").unwrap().item("text").unwrap()), (&json(r#"["a0"]"#), &serde_json::json!("save your work")));
}

// ---- Recovery keeps harness running

struct Recover {
    world: World,
    work: PathBuf,
    vm_root: PathBuf,
    disk: PathBuf,
    host: Host,
    request: Value,
}

/// Recovery fixture: host.start and harness.message are stubbed, alongside the
/// standard stubs for Host.runtime_config, Host.disk_admit, authority._check,
/// and execution_meter.update.
fn recover() -> Recover {
    let world = World::new();
    let root = world.root();
    let work = root.join("projects/fleet");
    mkdirs(&work.join("runtime"));
    let vm_root = work.join("vms/small-0000");
    mkdirs(&vm_root);
    let disk = vm_root.join("upper.ext4");
    std::fs::write(&disk, b"agent work that must survive a stale observation").unwrap();
    let config = dict(vec![("controlRoot", Value::String(s(&root))), ("hostRoot", Value::String(s(&root.join("host"))))]);
    let permission = authorize(&work, "uid", &["small-0000", "large-0000"]);
    let host = world.host(config.clone());
    let request = dict(vec![
        ("workspace", Value::String(s(&work))),
        ("operation", serde_json::json!("recover")),
        ("operation_id", serde_json::json!("r1")),
        ("fleet_uid", serde_json::json!("uid")),
        ("spec", fleet_document(&packed())),
        ("permission", permission),
        ("payload", json(r#"{"observation": {"issues": [{"kind": "vm-process-exited", "vm": "small-0000"}]}}"#)),
    ]);
    let rec = &world.rec;
    rec.returns("Host.start", json(r#"{"status": "running"}"#));
    rec.returns("harness.message", Value::Null);
    group_b::launch_real(rec);
    Recover { world, work, vm_root, disk, host, request }
}

impl Recover {
    /// Seed two prior recovery failure records in `recovery.json`.
    fn previous_failures(&self) -> Value {
        use driver::seam::Os;
        let history = list(["previous-1", "previous-2"].iter().map(|op| dict(vec![("at", Value::float(self.world.rec.time())), ("operation", serde_json::json!(*op))])).collect());
        write(&self.vm_root.join("recovery.json"), &doc::dumps(&history));
        history
    }
    fn running() -> Value { json(r#"{"status": "running"}"#) }
}

#[test]
fn test_recovering_one_exited_vm_never_pauses_the_fleet_harness() {
    // Recovering a single exited VM must not pause or replay the fleet harness.
    let f = recover();
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&f.request)).unwrap()).unwrap(), Recover::running());
    assert_eq!(f.world.rec.count("harness.pause"), 0);
    assert_eq!(f.world.rec.count("Host.start"), 1);
}

#[test]
fn test_stale_exit_preserves_disk_and_does_not_count_as_a_failure() {
    // A VM recovered before its queued exit observation executes.
    let f = recover();
    let own = driver::system::pid_identity(std::process::id() as i64).unwrap();
    vm_state(&f.work, "small-0000", Some(&doc::dumps(&own)), None);
    for prior_count in [0, 2] {
        let history = if prior_count > 0 { f.previous_failures() } else { Value::list() };
        assert_eq!(serde_json::to_value(f.host.execute(&operation(&f.request)).unwrap()).unwrap(), Recover::running(), "prior_count={prior_count}");
        assert_eq!(driver::system::read_or(&f.vm_root.join("recovery.json"), Value::list()).unwrap(), history, "prior_count={prior_count}");
        assert!(f.disk.exists(), "prior_count={prior_count}");
    }
    assert_eq!(f.world.rec.count("Host.start"), 2);
    assert_eq!(f.world.rec.count("harness.message"), 0);
}

#[test]
fn test_vm_reviving_before_disk_reset_keeps_its_disk() {
    let f = recover();
    let rec = &f.world.rec;
    f.previous_failures();
    rec.script("alive", vec![Ok(Value::Bool(false)), Ok(Value::Bool(true))]);
    rec.returns("run", serde_json::json!(""));
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&f.request)).unwrap()).unwrap(), Recover::running());
    assert_eq!(rec.count("alive"), 2);
    assert_eq!(rec.count("run"), 0);
    assert!(f.disk.exists());
    assert_eq!(rec.count("Host.start"), 1);
    assert_eq!(rec.count("harness.message"), 0);
}

#[test]
fn test_open_gate_preserves_failed_vm_disk_and_history_during_other_recovery() {
    let f = recover();
    let history = f.previous_failures();
    write(&gates_file(&f.work), r#"{"blocked_vms": ["small-0000"]}"#);
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&f.request)).unwrap()).unwrap(), Recover::running());
    assert_eq!(driver::system::read(&f.vm_root.join("recovery.json")).unwrap(), Some(history));
    assert!(f.disk.exists());
    assert_eq!(f.world.rec.count("harness.message"), 0);
}

#[test]
fn test_explicit_retry_gets_a_new_failure_budget_before_disk_reset() {
    use driver::seam::Os;
    let f = recover();
    f.previous_failures();
    write(&gates_file(&f.work), &doc::dumps(&dict(vec![("retry_at", dict(vec![("small-0000", Value::float(f.world.rec.time()))]))])));
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&f.request)).unwrap()).unwrap(), Recover::running());
    assert!(f.disk.exists());
    assert_eq!(f.world.rec.count("harness.message"), 0);
}

#[test]
fn test_recover_acts_only_on_an_exited_vm_the_fleet_still_has() {
    // Every issue kind the node's observation sends (observe.rs), an unknown
    // kind, a VM that is gone and malformed issues: only a well-formed
    // `vm-process-exited` naming a VM of the fleet counts a failure.
    let ignored = [
        r#"{"kind": "harness-process-exited", "vm": "small-0000"}"#,
        r#"{"kind": "egress-proxy-exited"}"#,
        r#"{"kind": "nfs-server-exited"}"#,
        r#"{"kind": "harness-observation-stale"}"#,
        r#"{"kind": "agent-stopped", "agent": "a0"}"#,
        r#"{"kind": "vm-swapped-out", "vm": "small-0000"}"#,
        r#"{"kind": "vm-process-exited", "vm": "gone-0000"}"#,
        r#"{"kind": "vm-process-exited"}"#,
        r#"{"kind": "vm-process-exited", "vm": null}"#,
        r#"{"kind": "vm-process-exited", "vm": 7}"#,
        r#"{"kind": 7, "vm": "small-0000"}"#,
        r#"{"vm": "small-0000"}"#,
        r#"["vm-process-exited", "small-0000"]"#,
        r#""vm-process-exited""#,
    ];
    for issue in ignored {
        let f = recover();
        let request = with(&f.request, vec![("payload", json(&format!(r#"{{"observation": {{"issues": [{issue}]}}}}"#)))]);
        assert_eq!(serde_json::to_value(f.host.execute(&operation(&request)).unwrap()).unwrap(), Recover::running(), "{issue}");
        assert!(!f.vm_root.join("recovery.json").exists(), "{issue}");
        assert!(f.disk.exists(), "{issue}");
        assert_eq!(f.world.rec.count("Host.start"), 1, "{issue}");
        assert_eq!(f.world.rec.count("harness.message"), 0, "{issue}");
    }
    for observation in [r#"{}"#, r#"{"issues": null}"#, r#"{"issues": {"kind": "vm-process-exited", "vm": "small-0000"}}"#] {
        let f = recover();
        let request = with(&f.request, vec![("payload", json(&format!(r#"{{"observation": {observation}}}"#)))]);
        assert_eq!(serde_json::to_value(f.host.execute(&operation(&request)).unwrap()).unwrap(), Recover::running(), "{observation}");
        assert!(!f.vm_root.join("recovery.json").exists(), "{observation}");
    }
    // The counted form, with fields recover does not read, once and twice.
    let f = recover();
    let issue = r#"{"kind": "vm-process-exited", "vm": "small-0000", "reason": "oom", "agent": null}"#;
    let request = with(&f.request, vec![("payload", json(&format!(r#"{{"observation": {{"issues": [{issue}, {issue}]}}}}"#)))]);
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&request)).unwrap()).unwrap(), Recover::running());
    let history = driver::system::read(&f.vm_root.join("recovery.json")).unwrap().unwrap();
    let operations: Vec<Value> = history.as_array().unwrap().iter().map(|a| a.get("operation").cloned().unwrap()).collect();
    assert_eq!(operations, [serde_json::json!("r1"), serde_json::json!("r1")]);
    assert!(f.disk.exists());
    assert_eq!(f.world.rec.count("Host.start"), 1);
}

#[test]
fn test_removed_vm_in_old_observation_cannot_have_its_disk_reset() {
    let f = recover();
    let history = f.previous_failures();
    let kept = with(&packed(), vec![("vms", list(vec![vms_of(&packed())[1].clone()])), ("agents", list(vec![agent("a2", Some("large-0000"))]))]);
    let request = with(&f.request, vec![("spec", fleet_document(&kept))]);
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&request)).unwrap()).unwrap(), Recover::running());
    assert_eq!(driver::system::read(&f.vm_root.join("recovery.json")).unwrap(), Some(history));
    assert!(f.disk.exists());
}

#[test]
fn test_a_start_with_an_exhausted_runtime_or_egress_gate_is_refused_before_anything_boots() {
    // Refusing before boot prevents starting VMs without a harness or egress proxy.
    let f = recover();
    let rec = &f.world.rec;
    // Exercise the real Host::start implementation rather than the fixture stub.
    rec.forget("Host.start");
    group_b::start_real(rec);
    for gate in ["blocked_runtime", "blocked_egress"] {
        write(&gates_file(&f.work), &format!(r#"{{"{gate}": true}}"#));
        rec.returns("Host.provision", Value::Null);
        rec.returns("harness.start", Value::Null);
        assert_raises(f.host.start(&operation_as("start", &f.request), None), "ControlError", "recovery_exhausted");
        assert_eq!(rec.count("Host.provision"), 0, "gate={gate}");
        assert_eq!(rec.count("harness.start"), 0, "gate={gate}");
        assert_ne!(meter::execution_meter::running(&f.work).unwrap(), Some(true), "gate={gate}: metered as running");
    }
}

/// `copy_disk`: `cp --reflink=always source target` as a plain copy.
fn copy_disk(rec: &Arc<driver::seam::Recorder>, check: bool) {
    rec.on("run", move |call| {
        let argv = call.get("argv");
        if check {
            assert_eq!(argv.as_list().unwrap()[..2], [serde_json::json!("cp"), serde_json::json!("--reflink=always")]);
        }
        std::fs::copy(argv.index(2)?.str(), argv.index(3)?.str()).unwrap();
        Ok(serde_json::json!(""))
    });
}

#[test]
fn test_third_genuine_exit_still_archives_disk_and_notifies_bound_agents() {
    let f = recover();
    let rec = &f.world.rec;
    f.previous_failures();
    let original = std::fs::read(&f.disk).unwrap();
    let disk_record = |model: &str| serde_json::from_value::<resources::vms::records::DiskPreparation>(serde_json::json!({"model": model})).unwrap();
    let set = disk_record("overlay");
    resources::vms::record::update(&f.work, "small-0000", |held| Ok(held.disk_preparation = Some(set))).unwrap();
    copy_disk(rec, true);
    assert_eq!(serde_json::to_value(f.host.execute(&operation(&f.request)).unwrap()).unwrap(), Recover::running());
    let archive = f.work.join("crashed-unrecovered/r1/small-0000");
    let saved = group_b::rglob(&archive, "upper.ext4");
    assert_eq!(saved.len(), 1);
    assert_eq!(std::fs::read(&saved[0]).unwrap(), original);
    assert_eq!(read_json(&saved[0].parent().unwrap().join("disk-preparation.json")).item("model").unwrap().str(), "overlay");
    assert!(resources::vms::record::read(&f.work, "small-0000").unwrap().disk_preparation.is_none()); // the disk went: so did its record
    assert!(!f.disk.exists());
    assert_eq!(driver::system::read(&f.vm_root.join("recovery.json")).unwrap().unwrap().len().unwrap(), 3);
    assert_eq!(rec.count("Host.start"), 1);
    assert_eq!(rec.calls_of("harness.message").last().unwrap().item("targets").unwrap(), &json(r#"["a0", "a1"]"#));
}

#[test]
fn test_retried_recovery_preserves_every_previously_archived_disk() {
    // A failed start is retried with the same operation ID and a new disk.
    let f = recover();
    let rec = &f.world.rec;
    f.previous_failures();
    let original = std::fs::read(&f.disk).unwrap();
    let disk_record = |model: &str| serde_json::from_value::<resources::vms::records::DiskPreparation>(serde_json::json!({"model": model})).unwrap();
    let set = disk_record("original");
    resources::vms::record::update(&f.work, "small-0000", |held| Ok(held.disk_preparation = Some(set))).unwrap();
    rec.script("Host.start", vec![Err(driver::errors::Error::control("replacement VM not ready")), Ok(Recover::running())]);
    copy_disk(rec, false);
    assert_raises(f.host.execute(&operation(&f.request)), "ControlError", "replacement VM not ready");
    std::fs::write(&f.disk, b"work from the replacement VM before its next crash").unwrap();
    let set = disk_record("replacement");
    resources::vms::record::update(&f.work, "small-0000", |held| Ok(held.disk_preparation = Some(set))).unwrap();
    let replacement = std::fs::read(&f.disk).unwrap();
    f.host.execute(&operation(&f.request)).unwrap();
    let archive = f.work.join("crashed-unrecovered/r1/small-0000");
    let mut saved: Vec<(Vec<u8>, String)> = group_b::rglob(&archive, "upper.ext4")
        .iter()
        .map(|path| (std::fs::read(path).unwrap(), read_json(&path.parent().unwrap().join("disk-preparation.json")).item("model").unwrap().str()))
        .collect();
    saved.sort();
    let mut expected = vec![(original, "original".to_string()), (replacement, "replacement".to_string())];
    expected.sort();
    assert_eq!(saved, expected);
}

// ---- Boot balloon

#[test]
fn test_boot_uses_only_the_admitted_backed_grant() {
    let world = World::new();
    let host = world.plain_host();
    let vm = json(r#"{"id": "vm-0", "resourceContract": 1, "memoryMiB": 512, "memoryLimitMiB": 2048, "memoryGrantMiB": 768}"#);
    assert_eq!(host.boot_balloon(&driver::driver::typed(&vm).unwrap()).unwrap(), 1280);
    assert_eq!(host.boot_balloon(&driver::driver::typed(&with(&vm, vec![("memoryGrantMiB", Value::int(2048))])).unwrap()).unwrap(), 0);
}

/// What each VM's launch is sent, per VM in order (VMs launch concurrently, so calls
/// are grouped by the VM they name): a plan of two VMs, one with a retiring VM, and one
/// whose VM and plan carry keys the reservation's record does not name.
#[test]
fn test_each_vm_launch_is_sent_its_placed_record() {
    let plans = [
        placed(vec![vm("floor-0001", 256), vm("floor-0002", 512)]),
        with(&placed(vec![vm("floor-0001", 256)]), vec![("retiring_vms", list(vec![vm("large-0000", 4096)]))]),
        with(&placed(vec![with(&vm("floor-0002", 256), vec![("placementNote", json(r#"{"zone": "b", "n": [1, 2.5]}"#))])]), vec![("planNote", serde_json::json!("kept"))]),
    ];
    let mut seen = Vec::new();
    for plan in plans {
        let f = fixture();
        let rec = &f.world.rec;
        launch_seams(&f);
        rec.returns("vms.start", Value::Null);
        rec.returns("vms.ready", Value::Null);
        rec.clear();
        f.host.launch_vms("uid", &f.work, &driver::driver::typed(&plan).unwrap(), &f.addresses, &group_b::no_stage, None, None, None).unwrap();
        let mut by_vm: std::collections::BTreeMap<String, Vec<Value>> = Default::default();
        for (name, args) in rec.calls() {
            let id = args.find("vm").unwrap().and_then(|vm| vm.find("id").unwrap().map(|id| id.str()))
                .or_else(|| args.find("vm_id").unwrap().map(|id| id.str()))
                .unwrap_or_else(|| "-".into());
            by_vm.entry(id).or_default().push(list(vec![serde_json::json!(name.as_str()), args]));
        }
        let text = doc::dumps(&serde_json::to_value(&by_vm).unwrap());
        seen.push(text.replace(&s(&f.world.root()), "<root>"));
    }
    let expected = include_str!("data/launch_vms_sends.txt");
    assert_eq!(seen.join("\n") + "\n", expected);
}
