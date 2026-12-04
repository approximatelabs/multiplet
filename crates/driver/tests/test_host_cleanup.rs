//! Failed preparation and live removal must retain ownership until cleanup succeeds.
//!
//! Shared fixture hooks configure Host.disk_admit, Host.runtime_config returning
//! the host's config, the authority check (common::standard), and execution_meter.update.
//!
//! Covers preparation cleanup both with and without setup seeds.

mod common;

use common::group_c::*;
use driver::doc::DocExt as _;
use common::*;
use driver::driver::run_setup;
use driver::errors::{Error, Result};
use driver::host::Host;
use driver::doc::Value;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Shared module fixture hook.
fn module_fixtures(world: &World) {
    let _rec = &world.rec;
}

// ---- Preparation cleanup

struct Preparation {
    world: World,
    host: Host,
    work: PathBuf,
    metadata: PathBuf,
    image: PathBuf,
    request: Value,
    reservations: Arc<Mutex<BTreeSet<String>>>,
    contract: Arc<Mutex<Value>>, // the resource contract of the reservation's placement
}

impl Preparation {
    fn rec(&self) -> &Arc<driver::seam::Recorder> { &self.world.rec }
    /// Return the `uid` passed to the most recent `Host.reserve` call.
    fn prep_uid(&self) -> String { self.rec().calls_of("Host.reserve").last().expect("reserve was called").item("uid").unwrap().str() }
    fn reserved(&self) -> BTreeSet<String> { self.reservations.lock().unwrap().clone() }
    fn prepare(&self) -> Result<driver::host::Answer> { self.host.prepare(&operation(&self.request)) }
}

/// Build an image preparation fixture, optionally configuring `controlRoot` and
/// seed `volumes` on the request spec.
fn preparation_with(volumes: Option<&dyn Fn(&std::path::Path) -> Value>) -> Preparation {
    // The image is a real copy of a golden ext4 image (reflinked: on the scratch disk) that
    // the fleet key is written into; its loop mount is the plain directory (the test `Sys`).
    let world = World::on_disk();
    let rec = &world.rec;
    let root = world.root();
    let work = root.join("projects/project");
    write(&work.join("inputs/base/setup.sh"), "true\n");
    let image = work.join("images/base/prepared.ext4");
    mkdirs(&image.with_file_name("mount/usr/local/sbin"));
    let mut config = vec![("hostRoot", Value::String(s(&root.join("host"))))];
    config.extend(golden_image(&root));
    let mut images = dict(vec![("images", json(r#"{"base": {"setup": "setup.sh"}}"#))]);
    if let Some(volumes) = volumes {
        config.push(("controlRoot", Value::String(s(&root))));
        images = with(&images, vec![("volumes", volumes(&root))]);
    }
    let config = dict(config);
    let host = world.host(config.clone());
    module_fixtures(&world);
    let reservations: Arc<Mutex<BTreeSet<String>>> = Default::default();
    let address = json(r#"{"tap": "mtprep0000", "bridge": "mpprep01", "ip": "10.130.1.2"}"#);

    let contract = Arc::new(Mutex::new(Value::int(1))); let made_under = contract.clone();
    let held = reservations.clone();
    rec.on("Host.reserve", move |call| {
        held.lock().unwrap().insert(call.str("uid"));
        network::record::hold(&call.path("work"), &call.str("uid"), 130, driver::driver::typed(&dict(vec![("setup", address.clone())]))?)?;
        Ok(list(vec![dict(vec![("resourceContract", made_under.lock().unwrap().clone()), ("vms", call.get("spec").item("vms")?.clone())]), Value::int(130)]))
    });
    let held = reservations.clone();
    rec.on("Host.release", move |call| {
        // reservations.remove(uid): MissingKey for one that is not held
        if held.lock().unwrap().remove(&call.str("uid")) { Ok(Value::Null) } else { Err(Error::key(&call.get("uid"))) }
    });
    for name in ["network.setup", "nfs.serve", "Host.logger", "vms.ready", "vms.settle_cpu", "network.teardown", "nfs.stop", "vms.remove_fleet_cgroup", "Host.stop_logger"] {
        rec.returns(name, Value::Null);
    }
    rec.on("vms.stop", |call| Ok(stop_record(&call.str("vm_id"), true)));
    let (built, pubkey) = (image.clone(), work.join("keys/id_ed25519.pub"));
    rec.on("vms.start", move |call| {
        // The setup VM boots the build image: the golden one with this fleet's key.
        let key = std::fs::read_to_string(&pubkey).unwrap();
        let line = key.split_whitespace().take(2).collect::<Vec<_>>().join(" ") + "\n";
        assert_eq!(ext4_file(&built, "/home/agent/.ssh/authorized_keys"), Some(line));
        assert!(ext4_file(&built, "/etc/fstab").is_some());
        write(&call.path("work").join("vms/setup/root.ext4"), "configured");
        Ok(Value::Null)
    });
    // Detached setup (run_setup): launch, one poll returning exit code 0,
    // fetch setup.log, then the final sync+poweroff confirming MULTIPLET_SYNCED.
    rec.script("vms.ssh", ["", "0", "setup output", "MULTIPLET_SYNCED"].iter().map(|reply| Ok(serde_json::json!(*reply))).collect());
    rec.returns("alive", Value::Bool(true));
    // jail.disown is real: a file no jailed VMM owns is left as it is.
    let mut host = host;
    host.tunables.setup_poll_s = 0.0;
    host.set_permission(serde_json::from_value(authorize(&work, "project-uid", &[])).unwrap());
    let request = dict(vec![
        ("operation", serde_json::json!("build")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("project-uid")),
        ("spec", dict(vec![("spec", images)])),
        ("payload", json(r#"{"tags": {}, "build": [], "sizing": {"vcpu": 2, "cpuQuota": 2, "memoryMiB": 2048}}"#)),
    ]);
    Preparation { world, host, work, metadata: image.with_file_name("prepared.json"), image, request, reservations, contract }
}

fn preparation() -> Preparation { preparation_with(None) }

/// Seam or hook name mapping for preparation cleanup tests.
fn mock(name: &str) -> &'static str {
    match name {
        "setup" => "network.setup",
        "logger" => "Host.logger",
        "start" => "vms.start",
        "ready" => "vms.ready",
        "stop" => "vms.stop",
        "teardown" => "network.teardown",
        "stop_logger" => "Host.stop_logger",
        other => panic!("no mock {other}"),
    }
}

#[test]
fn test_failures_after_reservation_clean_up_partial_preparation() {
    for failure in ["cgroups", "setup", "logger", "start", "ready"] {
        let p = preparation();
        let rec = p.rec();
        if failure == "cgroups" {
            // The VM groups refuse a placement made under no current resource contract.
            *p.contract.lock().unwrap() = Value::Null;
            assert_raises(p.prepare(), "ControlError", "missing the current resource contract");
        } else {
            rec.raises(mock(failure), Error::control("injected setup failure"));
            assert_raises(p.prepare(), "ControlError", "injected setup failure");
        }
        assert_eq!(rec.count("vms.stop"), 1, "{failure}");
        assert_eq!(rec.count("network.teardown"), 1, "{failure}");
        assert_eq!(rec.count("Host.stop_logger"), 1, "{failure}");
        assert_eq!(rec.count("Host.release"), 1, "{failure}");
        assert_eq!(p.reserved(), BTreeSet::new(), "{failure}");
        assert!(!p.metadata.exists(), "{failure}");
    }
}

/// Its stop unmounts its tmpfs, and an unmount right after a memory cgroup's removal
/// waits for the kernel to move that group's inodes. A stop that fails (a deferred
/// unmount) retains the allocation.
#[test]
fn test_the_file_server_stops_before_the_vms_groups_are_removed() {
    let p = preparation();
    let order: Arc<Mutex<Vec<&str>>> = Default::default();
    for (seam, name) in [("nfs.stop", "nfs_stop"), ("vms.remove_fleet_cgroup", "remove_cgroup")] {
        let order = order.clone();
        p.rec().on(seam, move |_| {
            order.lock().unwrap().push(name);
            Ok(Value::Null)
        });
    }
    p.prepare().unwrap();
    assert_eq!(*order.lock().unwrap(), ["nfs_stop", "remove_cgroup"]);

    let p = preparation();
    p.rec().raises("nfs.stop", Error::control("the unmount is deferred"));
    assert_raises(p.prepare(), "ControlError", "deferred");
    assert_eq!(p.rec().count("vms.remove_fleet_cgroup"), 0);
    assert_eq!(p.rec().count("Host.release"), 0);
}

/// "Failed VM stop retains the full allocation. A verified VM stop permits release while
/// unfinished networking keeps its slot. The setup was published once its VM confirmed
/// the final sync and stopped, so a retry repeats only the cleanup."
#[test]
fn test_cleanup_failure_retains_unverified_ownership_but_keeps_the_setup() {
    for (failure, keep_slot) in [("stop", true), ("teardown", true), ("stop_logger", false)] {
        let p = preparation();
        let rec = p.rec();
        // The first stop confirms the completed image; the second is cleanup.
        if failure == "stop" {
            rec.script("vms.stop", vec![Ok(stop_record("setup", true)), Err(Error::control("cleanup failed"))]);
        } else {
            rec.raises(mock(failure), Error::control("cleanup failed"));
        }
        assert_raises(p.prepare(), "ControlError", "cleanup failed");
        if failure == "stop" {
            assert_eq!(rec.count("Host.release"), 0);
            assert_eq!(p.reserved(), BTreeSet::from([p.prep_uid()]));
        } else {
            assert_eq!(rec.calls_of("Host.release"), vec![dict(vec![("uid", Value::String(p.prep_uid())), ("keep_slot", Value::Bool(keep_slot))])], "{failure}");
            assert_eq!(p.reserved(), BTreeSet::new(), "{failure}");
        }
        assert!(read_json(&p.metadata).item("setup_executed").unwrap().truthy(), "{failure}");
        assert_eq!(std::fs::read_to_string(&p.image).unwrap(), "configured", "{failure}");
        if failure == "stop" {
            assert_eq!(rec.count("network.teardown"), 0);
        }
    }
}

#[test]
fn setup_ignores_a_null_launch_reply_and_reports_a_nontext_log_as_type_error() {
    let p = preparation();
    p.rec().script("vms.ssh", vec![Ok(Value::Null), Ok(serde_json::json!("0")), Ok(Value::int(42))]);
    let error = assert_raises(p.prepare(), "InvalidType", "expected string data, got int");
    assert_eq!(error.to_string(), "expected string data, got int");
}

#[test]
fn setup_vm_uses_the_rounded_cpu_limit_from_build_sizing() {
    let mut p = preparation();
    p.request["payload"]["sizing"] = serde_json::json!({"cpuLimit": 3.5, "cpuQuota": 2, "memoryMiB": 2048});
    p.prepare().unwrap();
    let reserved = p.rec().calls_of("Host.reserve");
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0]["spec"]["vms"][0]["vcpu"], 4);
}

#[test]
fn test_successful_preparation_publishes_the_setup_disk() {
    let p = preparation();
    p.prepare().unwrap();
    assert_eq!(std::fs::read_to_string(&p.image).unwrap(), "configured");
    assert!(p.metadata.exists());
    // Read by the image store and by a fleet of the previous release: its bytes are pinned.
    let text = std::fs::read_to_string(&p.metadata).unwrap();
    let record: serde_json::Value = serde_json::from_str(&text).unwrap();
    let (started, finished) = (&record["started"], &record["finished"]);
    assert!(started.is_f64() && finished.is_f64(), "{text}");
    assert_eq!(text, format!("{{\"base\":\"golden\",\"finished\":{finished},\"setup\":\"setup.sh\",\"setup_executed\":true,\"started\":{started}}}\n"));
    // The build's cgroup goes with its setup VM.
    assert_eq!(p.rec().calls_of("vms.remove_fleet_cgroup"), vec![dict(vec![("uid", Value::String(p.prep_uid()))])]);
}

/// A build that keeps its network slot keeps an empty reservation in the resource ledger
/// (resources.sqlite under hostRoot); a VM without published ports keeps no port claim.
#[test]
fn test_release_keeping_the_slot_frees_resources_but_not_the_subnet() {

    let world = World::new();
    let directory = world.root();
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&directory))), ("controlRoot", Value::String(s(&directory)))]));
    let work = directory.join("projects/build");
    store_registry(&directory, &json(&format!(r#"{{"build": {{"resources": {{"cpu": 16, "memoryMiB": 32768, "vms": 1}}, "cpuByNode": {{"0": 16}},
        "memoryByNode": {{"0": 32768}}, "vms": [{{"id": "setup"}}], "harnessMemoryMiB": 0, "slot": 131, "work": "{}", "at": 1}}}}"#, work.display())));
    host.convert_earlier_records().unwrap(); // a fleet placed before the upgrade
    let placed = || kernel::fleet_record::read::<resources::placement::Placement>(&work).unwrap().plan;
    assert_eq!(placed().unwrap().memory_by_node[&0], 32768.0);
    host.release("build", true).unwrap();
    // Released is the placement's absence: there is no second statement of it to disagree.
    assert_eq!(placed(), None);
    let stored = stored_registry(&directory);
    let left = stored.item("build").unwrap();
    // The slot is the network section's alone: the kept reservation names none.
    assert!(left.find("slot").unwrap().is_none());
    assert_eq!(left.item("networkPending").unwrap(), &Value::Bool(true));
    assert_eq!(left.item("resources").unwrap(), &json(r#"{"cpu": 0, "memoryMiB": 0, "vms": 0}"#));
    assert_eq!(left.item("vms").unwrap(), &list(vec![]));
    host.release("build", false).unwrap();
    assert_eq!(stored_registry(&directory), Value::dict());
    let written = kernel::fleet_record::generation(&work).unwrap();
    host.release("build", false).unwrap();
    assert_eq!(kernel::fleet_record::generation(&work).unwrap(), written);
}

/// A crash between the ledger and a record, in either order, leaves a plan without a row (the
/// record is written before the row and emptied after it). The host service's start heals
/// every record to its row, both ways, and a second start writes nothing.
#[test]
fn test_the_start_makes_every_placement_equal_to_the_ledger() {
    use resources::placement::Placement;
    let world = World::new();
    let directory = world.root();
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&directory))), ("controlRoot", Value::String(s(&directory)))]));
    let (held, gone) = (directory.join("projects/held"), directory.join("projects/gone"));
    let row = |mib: i64| format!(r#"{{"cpuByNode": {{"0": 1}}, "memoryByNode": {{"0": {mib}}}, "vms": [], "harnessMemoryMiB": 0, "work": "{}"}}"#, held.display());
    let set = |work: &Path, mib| kernel::fleet_record::update::<Placement, _>(work, |p| Ok(p.plan = Some(serde_json::from_str(&row(mib)).unwrap()))).unwrap();
    set(&gone, 512); // reserve died after the record, or release after the ledger
    set(&held, 1); // a record that disagrees with its row
    store_registry(&directory, &json(&format!(r#"{{"held": {}}}"#, row(4096))));
    host.convert_earlier_records().unwrap();
    let plan = |work: &Path| kernel::fleet_record::read::<Placement>(work).unwrap().plan;
    assert_eq!((plan(&gone), plan(&held).unwrap().memory_by_node[&0]), (None, 4096.0));
    let written = [&held, &gone].map(|work| kernel::fleet_record::generation(work).unwrap());
    host.convert_earlier_records().unwrap();
    assert_eq!([&held, &gone].map(|work| kernel::fleet_record::generation(work).unwrap()), written);
}

#[test]
fn test_setup_failure_surfaces_the_setup_output_and_writes_the_log() {
    // A setup.sh that fails (no success sentinel) surfaces its own
    // output in the raised error -- not the ssh/boot tail -- and the transcript
    // is persisted to setup.log for diagnosis, while the image is NOT recorded.
    let p = preparation();
    p.rec().script(
        "vms.ssh",
        ["", "1", "installing...\nE: unable to locate /shared/fixture/gen_data.sql\n", "MULTIPLET_SYNCED"].iter().map(|reply| Ok(serde_json::json!(*reply))).collect(),
    );
    assert_raises(p.prepare(), "ControlError", "gen_data.sql");
    assert!(!p.metadata.exists());
    let log = p.work.join("images").join("base").join("setup.log");
    assert!(std::fs::read_to_string(log).unwrap().contains("gen_data.sql"));
}

/// When a build VM's cgroup retirement waits on remaining charged memory, retrying
/// preparation retries only cleanup rather than re-running the image's setup script.
#[test]
fn test_a_retirement_wait_retries_only_the_cleanup() {
    let p = preparation();
    let rec = p.rec();
    rec.raises("Host.release", Error::unavailable("waiting_retirement: kernel memory reclaim remains charged"));
    assert_kind(p.prepare(), kernel::Kind::Unavailable, "waiting_retirement");
    assert!(read_json(&p.metadata).item("setup_executed").unwrap().truthy());
    assert_eq!(std::fs::read_to_string(&p.image).unwrap(), "configured");
    let prep_uid = p.prep_uid();
    store_registry(&p.host.root, &dict(vec![(prep_uid.as_str(), Value::dict())]));
    rec.returns("Host.stop", stop_answer());
    assert_eq!(serde_json::to_string(&p.prepare().unwrap()).unwrap(), r#"{"status":"stopped"}"#);
    let stopped = rec.calls_of("Host.stop");
    assert_eq!(stopped.last().unwrap().item("request").unwrap().item("fleet_uid").unwrap(), &Value::String(prep_uid));
    assert_eq!(rec.count("vms.start"), 1); // setup ran once
}

// ---- Reconcile cleanup

#[test]
fn test_retirement_precedes_new_reservation_and_preserves_history() {
    for failure in [None, Some("stop"), Some("retire")] {
        let world = World::new();
        let rec = &world.rec;
        let work = world.root().join("projects/project");
        mkdirs(&work.join("runtime"));
        let addresses = json(r#"{"keep": {"tap": "mtkeep"}, "removed": {"tap": "mtremoved"}}"#);
        network::record::hold(&work, "uid", 130, driver::driver::typed(&addresses).unwrap()).unwrap();
        let history = network::record::read(&work).unwrap();
        for name in ["keep", "removed"] {
            write(&work.join("vms").join(name).join("root.ext4"), name);
        }
        place(&work, &["keep", "removed"]);
        let config = dict(vec![("hostRoot", Value::String(s(&world.root().join("host"))))]);
        let host = world.host(config.clone());
        module_fixtures(&world);
        let request = dict(vec![("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("uid")), ("spec", json(r#"{"spec": {"vms": [{"id": "keep"}], "agents": []}}"#))]);
        let events: Arc<Mutex<Vec<&str>>> = Default::default();
        // A spec without agents reserves nothing in the model cache.
        rec.returns("harness.cache_admit", list(vec![]));
        rec.quiet("harness.cache_admit");
        rec.returns("harness.pause", Value::Null);
        let log = events.clone();
        rec.on("vms.stop", move |call| {
            log.lock().unwrap().push("stop");
            if failure == Some("stop") { Err(Error::control("VM still alive")) } else { Ok(stop_record(&call.str("vm_id"), true)) }
        });
        let log = events.clone();
        rec.on("network.retire", move |_| {
            log.lock().unwrap().push("retire");
            if failure == Some("retire") { Err(Error::control("network cleanup failed")) } else { Ok(Value::Null) }
        });
        let log = events.clone();
        rec.on("Host.start", move |_| {
            log.lock().unwrap().push("start");
            Ok(start_answer())
        });
        rec.returns("Host.release", Value::Null);
        if failure.is_some() {
            let error = host.reconcile(&operation_as("reconcile", &request)).unwrap_err();
            assert!(error.is_control(), "{failure:?}: {}", error.repr());
            assert_eq!(rec.count("Host.start"), 0, "{failure:?}");
        } else {
            host.reconcile(&operation_as("reconcile", &request)).unwrap();
            assert_eq!(*events.lock().unwrap(), ["stop", "retire", "start"]);
            assert_eq!(
                rec.calls_of("network.retire"),
                vec![dict(vec![("uid", serde_json::json!("uid")), ("work", Value::String(s(&work))), ("active_ids", strs(&["keep"]))])]
            );
        }
        assert_eq!(
            rec.calls_of("vms.stop"),
            vec![dict(vec![("work", Value::String(s(&work))), ("vm_id", serde_json::json!("removed")), ("address", addresses.item("removed").unwrap().clone())])],
            "{failure:?}"
        );
        assert_eq!(rec.count("Host.release"), 0, "{failure:?}");
        if failure == Some("stop") {
            assert_eq!(rec.count("network.retire"), 0);
        }
        assert_eq!(network::record::read(&work).unwrap(), history, "{failure:?}");
        assert_eq!(std::fs::read_to_string(work.join("vms/removed/root.ext4")).unwrap(), "removed", "{failure:?}");
    }
}

#[test]
fn test_reconcile_keeps_the_channel_hub() {
    // The hub is the harness's own agent, never in the spec: retiring it would lose
    // runtime-created channels and make the next reconcile fail with a retired-identity error.
    let world = World::new();
    let rec = &world.rec;
    let work = world.root().join("projects/project");
    mkdirs(&work.join("runtime"));
    // `common::standard` supplies the default channel hub name.
    let hub = "multiplet-channels";
    for name in ["a", "gone", hub] {
        write(&work.join("agents").join(name).join("agent.json"), "{}");
    }
    let config = dict(vec![("hostRoot", Value::String(s(&world.root().join("host"))))]);
    let host = world.host(config.clone());
    module_fixtures(&world);
    let request = dict(vec![("workspace", Value::String(s(&work))), ("fleet_uid", serde_json::json!("uid")), ("spec", json(r#"{"spec": {"vms": [], "agents": [{"id": "a"}]}}"#))]);
    for name in ["harness.pause", "network.retire"] {
        rec.returns(name, Value::Null);
    }
    rec.returns("Host.start", start_answer());
    rec.returns("harness.cache_admit", list(vec![])); // no model cache roots
    host.reconcile(&operation_as("reconcile", &request)).unwrap();
    host.reconcile(&operation_as("reconcile", &request)).unwrap();
    assert!(work.join("agents/multiplet-channels/agent.json").exists());
    assert!(!work.join("retired/agents/multiplet-channels").exists());
    assert!(work.join("retired/agents/gone/agent.json").exists());
}

// ---- Detached setup: "run_setup: heavy builds outlive one SSH call and a busy
// guest's missed polls."

/// Run `run_setup` against scripted SSH replies and return `(result, commands_sent)`.
fn run_with(replies: Vec<Result<String>>, alive: bool, deadline_s: i64) -> (Result<(Value, Value)>, Vec<String>) {
    let calls: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let clock = RefCell::new(0.0);
    let replies = RefCell::new(std::collections::VecDeque::from(replies));
    let ssh = |command: &str, _timeout: i64| -> Result<String> {
        calls.borrow_mut().push(command.to_string());
        replies.borrow_mut().pop_front().expect("pop from empty list")
    };
    // each poll is ten minutes of build time
    let sleep = |_seconds: f64| *clock.borrow_mut() += 600.0;
    let result = run_setup(&ssh, "make all\n", &|| Ok(alive), deadline_s as f64, 600.0, &|| *clock.borrow(), &sleep);
    (result.map(|(rc, log)| (rc.into(), log.into())), calls.into_inner())
}

fn reply(text: &str) -> Result<String> { Ok(text.to_owned()) }

#[test]
fn test_long_build_survives_missed_polls() {
    let (result, calls) = run_with(
        vec![
            reply(""),                                                               // launch
            reply("RUNNING"),                                                        // 10 min
            Err(Error::timeout_expired(&["ssh".to_string()], Some(30.0), None, None)), // 20 min: guest saturated
            Err(Error::control("ssh failed (255)")),                                 // 30 min: dropped connection
            reply("0"),                                                              // 40 min: done
            reply("BUILD OK"),                                                       // setup.log
        ],
        true,
        3600,
    );
    assert_eq!(result.unwrap(), (Value::int(0), serde_json::json!("BUILD OK")));
    assert!(calls[0].contains("setsid"));
    assert!(calls[0].contains("make all"));
}

#[test]
fn test_nonzero_exit_returns_code_and_transcript() {
    let (result, _) = run_with(vec![reply(""), reply("2"), reply("E: missing fixture")], true, 3600);
    assert_eq!(result.unwrap(), (Value::int(2), serde_json::json!("E: missing fixture")));
}

#[test]
fn test_vm_exit_fails_fast() {
    let (result, _) = run_with(vec![reply("")], false, 3600);
    assert_raises(result, "ControlError", "build VM exited");
}

#[test]
fn test_deadline_reports_still_running_with_output() {
    let (result, _) = run_with(vec![reply(""), reply("RUNNING"), reply("RUNNING"), reply("step 7 of 9")], true, 1200);
    // assertRaisesRegex(ControlError, "still running after 1200 s(.|\n)*step 7")
    let error = assert_raises(result, "ControlError", "still running after 1200 s").to_string();
    let after = &error[error.find("still running after 1200 s").unwrap()..];
    assert!(after.contains("step 7"), "{error:?}");
}

// ---- Setup seeds: "A build's seeds are dataset versions of the node's cache, exported
// read-only to the setup VM at their mounts: the build has no writable directory of its
// own to stage a seed in, and nothing setup.sh writes outside the image is kept."

#[test]
fn test_the_setup_vm_mounts_the_builds_seeds_read_only() {
    let digest = "a".repeat(64);
    let volumes = |control: &std::path::Path| {
        mkdirs(&control.join("datasets").join(&digest));
        write(&control.join("datasets").join(format!("{digest}.json")), "{}");
        json(&format!(
            r#"{{"atlas": {{"mount": "/data/atlas", "readOnly": true, "archive": false, "scope": "fleet",
                           "seed": {{"dataset": "atlas@{digest}", "digest": "{digest}"}}}}}}"#
        ))
    };
    let p = preparation_with(Some(&volumes));
    let rec = p.rec();
    // The seed's version is not an image mounted read-only yet: the build makes it one.
    rec.returns("exportfs.read_only", Value::Bool(false));
    rec.returns("exportfs.ensure", Value::Null);
    let control = p.work.parent().unwrap().parent().unwrap().to_path_buf();
    assert_eq!(p.host.config.item("controlRoot").unwrap(), &Value::String(s(&control)));
    p.prepare().unwrap();
    let version = s(&driver::system::resolve(&control.join("datasets").join(&digest)).unwrap());
    let seeds = list(vec![dict(vec![
        ("name", serde_json::json!("atlas")),
        ("mount", serde_json::json!("/data/atlas")),
        ("path", Value::String(version.clone())),
        ("readOnly", Value::Bool(true)),
        ("scope", serde_json::json!("fleet")),
    ])]);
    // The seed is exported as a read-only image of its own, and nothing else is.
    let ensured = rec.calls_of("exportfs.ensure");
    assert_eq!(ensured.len(), 1);
    assert_eq!((ensured[0].item("path").unwrap(), ensured[0].item("read_only").unwrap()), (&Value::String(version), &Value::Bool(true)));
    let served = rec.calls_of("nfs.serve");
    let served = served.last().unwrap();
    assert_eq!((served.item("work").unwrap(), served.item("request").unwrap().item("volumes").unwrap()), (&Value::String(s(&p.work.join("preparations/base"))), &seeds));
    assert!(!served.contains("registry").unwrap());
    assert!(!rec.calls_of("vms.start").last().unwrap().contains("shared").unwrap());
    assert!(!p.work.join("shared").exists());
    assert!(p.metadata.exists());
}

#[test]
fn test_a_build_without_seeds_exports_nothing() {
    let p = preparation();
    let rec = p.rec();
    p.prepare().unwrap();
    assert_eq!(rec.count("exportfs.ensure"), 0);
    assert_eq!(rec.calls_of("nfs.serve").last().unwrap().item("request").unwrap().item("volumes").unwrap(), &list(vec![]));
    assert!(!p.work.join("shared").exists());
}

