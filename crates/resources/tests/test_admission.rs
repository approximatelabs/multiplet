//! Admission: the endpoint cap, fleets' shares, the daemon, and cap writes under each
//! fleet's execution authority (real gates, published authorities, real processes).

use resources::admission::{self, DEFAULT_CAP};
use resources::error::{Kind, Result};
use resources::system;

fn read(path: &Path) -> multiplet_kernel::Result<Option<Value>> { multiplet_kernel::fs::read(path) }
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;


/// Held by the tests that start child processes and by those that try a gate without
/// waiting. A child being started holds copies of this process's open files between
/// fork and exec, an flock with them: a gate just released by one test could still be
/// seen held while another test was starting its `sleep` children.
static FORKS_AND_GATES: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> { FORKS_AND_GATES.lock().unwrap_or_else(|e| e.into_inner()) }
/// Publish the execution authority of the fleet at `work` (running, its layout `digest`);
/// the permission a member of it holds.
fn authorize(work: &Path, uid: &str, digest: &str) -> Value {
    let home = work.parent().unwrap().parent().unwrap().join("fleet-control").join(work.file_name().unwrap());
    mkdirs(&home);
    std::fs::write(home.join("execution-authority.json"), json!({
        "version": 1, "mode": "managed", "uid": uid, "workspace": work, "generation": 1, "epoch": 1, "sequence": 1,
        "requested": "running", "effective": "running", "constraints": [], "layout_digest": digest, "vms": [], "bindings": {},
    }).to_string()).unwrap();
    json!({"version": 1, "epoch": 1, "generation": 1, "uid": uid, "workspace": work, "layout_digest": digest})
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

fn fleets(n: usize, agents: i64) -> Vec<(String, i64, i64)> {
    (0..n).map(|i| (format!("fleet-{i:02}"), agents, agents)).collect()
}

fn sum(assigned: &[(String, i64)]) -> i64 { assigned.iter().map(|(_, n)| n).sum() }

fn s(path: &Path) -> String { path.to_string_lossy().to_string() }

/// Read an integer gate value from disk.
fn gate(path: &Path) -> i64 { std::fs::read_to_string(path).unwrap().trim().parse().unwrap() }

fn mkdirs(path: &Path) { std::fs::create_dir_all(path).unwrap(); }

/// Helper endpoint for managed admission tests.
fn endpoint(root: &Path, cap: Option<i64>) -> (Value, Value, PathBuf) {
    let mut config = json!({"hostRoot": s(&root.join("host"))});
    if let Some(cap) = cap { config["harnessAdmission"] = json!(cap); }
    let applied = json!({"model": {"kind": "sglang", "url": "http://127.0.0.1:1", "ranks": 8},
                         "instances": vec![json!({}); 256], "model_threads": 256});
    let endpoint = admission::endpoint_root(&config, &applied["model"]).unwrap().unwrap();
    (config, applied, endpoint)
}

fn with(config: &Value, key: &str, value: Value) -> Value {
    let mut config = config.clone();
    config[key] = value;
    config
}

fn error_of<T: std::fmt::Debug>(result: Result<T>, class: Kind, text: &str) {
    let e = result.expect_err("an error");
    assert!(e.is(class) && e.message.contains(text), "{e:?} is not {class:?} with {text:?}");
}

// ---- Caps ----

#[test]
fn test_one_integer_setting_is_accepted_and_invalid_values_refused() {
    let cap = |config: Value| admission::cap(&config, None);
    assert_eq!(cap(json!({})).unwrap(), DEFAULT_CAP);
    assert_eq!(cap(json!({"harnessAdmission": 2560})).unwrap(), 2560);
    for bad in [json!(0), json!(-1), json!(2.5), json!(true), json!("2560"), json!({"maximum": 2560})] {
        error_of(cap(json!({"harnessAdmission": bad})), Kind::Control, "");
    }
    // float("nan") has no JSON value: the same check (`_int`) on the number itself.
}

#[test]
fn test_the_profile_at_the_endpoint_url_sets_the_cap() {
    let url = "http://192.0.2.10:30001";
    let local = json!({"mode": "local-sglang", "url": url, "ranks": 8, "admission": 2560});
    let mut config = json!({"harnessAdmission": 1280, "models": {"default": local, "local": local,
                                                                "other": {"mode": "remote", "url": "http://10.0.0.1:1"}}});
    assert_eq!(admission::cap(&config, Some(&json!(format!("{url}/")))).unwrap(), 2560);
    assert_eq!(admission::cap(&config, Some(&json!({"kind": "sglang", "url": url}))).unwrap(), 2560);
    assert_eq!(admission::cap(&config, Some(&json!("http://10.0.0.1:1"))).unwrap(), 1280);
    config["models"]["local"]["admission"] = json!(3584);
    error_of(admission::cap(&config, Some(&json!(url))), Kind::Control, "one admission cap");
}

#[test]
fn test_the_cap_is_shared_by_every_fleet_and_none_starves() {
    // Twelve 256-agent fleets sharing one endpoint with a 2,560-call budget
    // should divide slots evenly without starving any fleet.
    let divide = |budget, members: &[(String, i64, i64)]| {
        admission::allocate(budget, members.iter().map(|(uid, agents, threads)| Ok((uid.as_str(), *agents, *threads)))).unwrap()
    };
    let assigned = divide(2560, &fleets(12, 256));
    let counts: Vec<i64> = assigned.iter().map(|(_, n)| *n).collect();
    assert_eq!(sum(&assigned), 2560);
    assert!(counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1);
    // A small fleet takes no more than its agents; the rest goes to the others.
    let mut members = fleets(10, 256);
    members.push(("small".into(), 8, 8));
    let assigned = divide(2560, &members);
    assert_eq!((assigned.iter().find(|(uid, _)| uid == "small").unwrap().1, sum(&assigned)), (8, 2560));
    // Under the cap nobody waits: every agent has a slot.
    let expected: Vec<_> = fleets(4, 256).into_iter().map(|(uid, n, _)| (uid, n)).collect();
    assert_eq!(divide(2560, &fleets(4, 256)), expected);
    // More fleets than slots per fleet still leaves each one slot.
    assert!(divide(3, &fleets(3, 64)).iter().all(|(_, n)| *n == 1));
}

// ---- Managed admission ----

#[test]
fn test_twelve_fleets_registering_never_exceed_the_cap() {
    let (_dir, root) = tmp();
    let (config, applied, endpoint) = endpoint(&root, Some(2560));
    for i in 0..12usize {
        let work = root.join("projects").join(format!("f{i:02}"));
        mkdirs(&work.join("runtime"));
        admission::prepare(&format!("f{i:02}"), &work, &config, &applied, None, None).unwrap();
        let gates: Vec<i64> = (0..=i).map(|j| gate(&root.join(format!("projects/f{j:02}/agents/model_inflight")))).collect();
        assert_eq!(gates.iter().sum::<i64>(), 2560.min(256 * (i as i64 + 1)));
        assert!(gates.iter().max().unwrap() - gates.iter().min().unwrap() <= 1);
    }
    let registry = read(&endpoint.join("registry.json")).unwrap().unwrap();
    assert_eq!((&registry["cap"], &registry["assigned_limit"]), (&json!(2560), &json!(2560)));
    assert!(registry.get("dial").is_none());
}

#[test]
fn test_a_learned_dial_cannot_exceed_the_cap() {
    // The registry of the earlier controller kept a dial (the GPU node: 3,584) and a policy.
    let (_dir, root) = tmp();
    let (config, applied, endpoint) = endpoint(&root, Some(2560));
    mkdirs(&endpoint);
    std::fs::write(endpoint.join("registry.json"), json!({
        "url": "http://127.0.0.1:1", "ranks": 8, "members": {},
        "policy": {"initial": 3584, "minimum": 3584, "maximum": 3584}, "dial": 3584, "dial_at": multiplet_kernel::clock::wall_time()}).to_string()).unwrap();
    for i in 0..12 {
        mkdirs(&root.join(format!("projects/f{i}/runtime")));
        admission::prepare(&format!("f{i}"), &root.join(format!("projects/f{i}")), &config, &applied, None, None).unwrap();
    }
    let registry = read(&endpoint.join("registry.json")).unwrap().unwrap();
    assert_eq!((&registry["cap"], &registry["assigned_limit"]), (&json!(2560), &json!(2560)));
}

#[test]
fn test_a_cap_edited_without_reload_refuses_the_next_start() {
    let (_dir, root) = tmp();
    let (config, applied, _endpoint) = endpoint(&root, Some(2560));
    mkdirs(&root.join("projects/a/runtime"));
    mkdirs(&root.join("projects/b/runtime"));
    admission::prepare("a", &root.join("projects/a"), &config, &applied, None, None).unwrap();
    error_of(admission::prepare("b", &root.join("projects/b"), &with(&config, "harnessAdmission", json!(2048)), &applied, None, None),
             Kind::Control, "release-tree switch-upgrade");
}

#[test]
fn test_global_budget_not_multiplied_by_number_of_fleets() {
    let members = [("large", 2048), ("small", 64), ("unbound", 3)];
    for budget in [3, 16, 896, 2048, 9999] {
        let assigned = admission::allocate(budget, members.map(|(uid, n)| Ok((uid, n, n)))).unwrap();
        assert_eq!(sum(&assigned), budget.min(2115));
        assert!(assigned.iter().zip(members).all(|((uid, n), (fleet, total))| uid == fleet && 1 <= *n && *n <= total));
    }
    assert_eq!(admission::allocate(896, ["a", "b"].map(|uid| Ok((uid, 2048, 2048)))).unwrap(), [("a".into(), 448), ("b".into(), 448)]);
}

#[test]
fn test_pending_registration_and_a_stop_remove_only_the_owner() {
    let (_dir, root) = tmp();
    let config = json!({"hostRoot": s(&root.join("host"))});
    let applied = json!({"model": {"kind": "sglang", "url": "http://127.0.0.1:1", "ranks": 8},
                         "instances": vec![json!({}); 2048], "model_threads": 2048});
    for uid in ["a", "b"] {
        let work = root.join("projects").join(uid);
        mkdirs(&work.join("runtime"));
        admission::prepare(uid, &work, &config, &applied, None, None).unwrap();
    }
    let registry_root = admission::endpoint_root(&config, &applied["model"]).unwrap().unwrap();
    let registry = read(&registry_root.join("registry.json")).unwrap().unwrap();
    let uids = |registry: &Value| registry["members"].as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(uids(&registry), ["a".to_string(), "b".to_string()].into());
    assert_eq!(gate(&root.join("projects/a/agents/model_inflight")), 512);
    assert_eq!(gate(&root.join("projects/b/agents/model_inflight")), 512);
    assert_eq!(registry["assigned_limit"], json!(1024));
    admission::unregister(&root.join("projects/a"), None).unwrap();
    assert_eq!(uids(&read(&registry_root.join("registry.json")).unwrap().unwrap()), ["b".to_string()].into());
    error_of(admission::prepare("a", &root.join("projects/a"), &with(&config, "harnessAdmission", json!(1000)), &applied, None, None),
             Kind::Control, "one admission cap");
}

#[test]
fn test_full_disk_quota_of_one_fleet_does_not_fail_another_fleets_start() {
    // When fleet "full" has an exhausted project quota, another fleet's start
    // must not fail trying to rewrite "full"'s cap file.
    let (_dir, root) = tmp();
    let config = json!({"hostRoot": s(&root.join("host"))});
    let applied = json!({"model": {"kind": "sglang", "url": "http://127.0.0.1:1", "ranks": 8},
                         "instances": vec![json!({}); 64], "model_threads": 64});
    for uid in ["full", "next"] { mkdirs(&root.join("projects").join(uid).join("runtime")); }
    admission::prepare("full", &root.join("projects/full"), &config, &applied, None, None).unwrap();
    // Its quota is full: nothing more can be written in its directory.
    let mode = |bits| for dir in ["projects/full/agents", "projects/full/runtime"] {
        std::fs::set_permissions(root.join(dir), std::os::unix::fs::PermissionsExt::from_mode(bits)).unwrap();
    };
    // Its cap must change (the record of its registration is outside the workspace, so only
    // the cap file can fail).
    std::fs::write(root.join("projects/full/agents/model_inflight"), "1").unwrap();
    mode(0o555);
    assert_eq!(admission::prepare("next", &root.join("projects/next"), &config, &applied, None, None).unwrap(), Some(json!(64)));
    let own = admission::prepare("full", &root.join("projects/full"), &config, &applied, None, None).expect_err("its own start fails");
    assert!(own.is(Kind::Control) || own.is(Kind::Io), "{own:?}");
    mode(0o755);
    assert_eq!(gate(&root.join("projects/next/agents/model_inflight")), 64);
}

#[test]
fn test_stale_process_record_does_not_receive_a_share() {
    let current = system::identity_value(std::process::id() as i64);
    let mut stale = current.clone();
    stale["start_ticks"] = json!("0");
    let now = multiplet_kernel::clock::wall_time();
    let live = admission::live_members(&json!({
        "live": {"process": current}, "stale": {"process": stale},
        "pending": {"process": null, "starter": current, "pending_until": now + 10.0},
        "expired": {"process": null, "starter": current, "pending_until": 0},
    }), multiplet_kernel::clock::wall_time()).unwrap();
    assert_eq!(live.keys().cloned().collect::<std::collections::BTreeSet<_>>(), ["live".to_string(), "pending".to_string()].into());
}

#[test]
fn test_an_old_stop_cannot_unregister_a_resumed_process() {
    let (_dir, root) = tmp();
    let config = json!({"hostRoot": s(&root.join("host"))});
    let applied = json!({"model": {"kind": "sglang", "url": "http://localhost:1", "ranks": 8}, "instances": [{}], "model_threads": 1});
    let work = root.join("projects/a");
    mkdirs(&work.join("runtime"));
    let current = system::identity_value(std::process::id() as i64);
    admission::prepare("a", &work, &config, &applied, Some(&current), None).unwrap();
    let mut old = current.clone();
    old["start_ticks"] = json!("0");
    admission::unregister(&work, Some(&old)).unwrap();
    let endpoint = admission::endpoint_root(&config, &applied["model"]).unwrap().unwrap();
    assert!(read(&endpoint.join("registry.json")).unwrap().unwrap()["members"].get("a").is_some());
    admission::unregister(&work, Some(&current)).unwrap();
    assert_eq!(read(&endpoint.join("registry.json")).unwrap().unwrap()["members"], json!({}));
}

/// The fleets' harness processes (`sleep 60`, as the original tests start them), killed
/// when the test ends.
struct Owners(Vec<(String, Child)>);

impl Owners {
    fn start(uids: &[&str]) -> Owners {
        Owners(uids.iter().map(|uid| (uid.to_string(), Command::new("cat").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap())).collect())
    }
    fn identity(&self, uid: &str) -> Value {
        system::identity_value(self.0.iter().find(|(u, _)| u == uid).unwrap().1.id() as i64)
    }
    /// Terminate the owner process and wait for it to exit.
    fn end(&mut self, uid: &str) {
        let child = &mut self.0.iter_mut().find(|(u, _)| u == uid).unwrap().1;
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Owners {
    fn drop(&mut self) {
        for (_, child) in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Helper to run fleets for managed admission tests.
fn run_fleets(root: &Path, config: &Value, applied: &Value, owners: &Owners) {
    for (uid, _) in &owners.0 {
        mkdirs(&root.join("projects").join(uid).join("runtime"));
        admission::prepare(uid, &root.join("projects").join(uid), config, applied, Some(&owners.identity(uid)), None).unwrap();
    }
    for (uid, _) in &owners.0 {
        admission::activate(uid, &root.join("projects").join(uid), config, applied, Some(&owners.identity(uid)), None).unwrap();
    }
}

#[test]
fn test_daemon_returns_an_ended_fleets_share_and_exits_with_the_last() {
    let _serial = serial();
    const NAME: &str = "test_daemon_returns_an_ended_fleets_share_and_exits_with_the_last";
    if std::env::var_os("RESOURCES_DAEMON_CHILD").is_none() {
        assert!(Command::new(std::env::current_exe().unwrap()).args(["--exact",NAME,"--nocapture"])
            .env("RESOURCES_DAEMON_CHILD","1").status().unwrap().success());
        return;
    }
    let (_dir, root) = tmp();
    let (mut config, applied, endpoint) = endpoint(&root,Some(500));
    // The daemon reads its period from the node's config store, under the control root.
    let control = root.join("control");
    multiplet_config::store::Store::of_node(&control).set(&[("admission.period_s", json!(0.2))], "test", "").unwrap();
    multiplet_config::store::Store::of_node(&control).import(&json!({}), "test", false).unwrap();
    config["controlRoot"] = json!(s(&control));
    let mut owners = Owners::start(&["a","b","c"]);
    run_fleets(&root,&config,&applied,&owners);
    let identity = read(&endpoint.join("process.json")).unwrap().unwrap();
    let gates = |uids: &[&str]| uids.iter().map(|uid|gate(&root.join("projects").join(uid).join("agents/model_inflight"))).collect::<Vec<_>>();
    assert_eq!(gates(&["a","b","c"]),[167,167,166]);
    let until = |mut ready: Box<dyn FnMut()->bool + '_>| {
        let end=std::time::Instant::now()+std::time::Duration::from_secs(5);
        while !ready() {assert!(std::time::Instant::now()<end,"{}",std::fs::read_to_string(endpoint.join("controller.log")).unwrap());std::thread::yield_now();}
    };
    owners.end("c");
    until(Box::new(||gates(&["a","b"])==[250,250]));
    assert_eq!(read(&endpoint.join("process.json")).unwrap(),Some(identity.clone()));
    assert!(system::alive(Some(&identity)));
    until(Box::new(||read(&endpoint.join("state.json")).unwrap().is_some_and(|s|
        s["limit"]==500 && s["assigned"]==500 && s["reason"]=="cap")));
    owners.end("a"); owners.end("b");
    until(Box::new(||read(&endpoint.join("process.json")).unwrap()==Some(Value::Null)&&!system::alive(Some(&identity))));
}

#[test]
fn test_the_daemon_starts_on_the_node_config_store_and_ends_idle() {
    let (_dir, root) = tmp();
    // The daemon starts on the node's config store, which the registry names.
    let control = root.join("control");
    multiplet_config::store::Store::of_node(&control).import(&json!({}), "test", false).unwrap();
    std::fs::write(root.join("registry.json"), json!({"control_root": control}).to_string()).unwrap();
    admission::main(&root).unwrap(); // no fleet: one idle pass
    assert_eq!(read(&root.join("state.json")).unwrap().unwrap()["idle"], json!(true));
    // Without a config store it does nothing.
    let (_dir, root) = tmp();
    assert!(admission::main(&root).is_err());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

// ---- Cap writes: write_caps under registry.lock: what a pass costs and what it waits for ----

struct CapWrite {
    _serial: std::sync::MutexGuard<'static, ()>,
    _dir: tempfile::TempDir,
    members: Map<String, Value>,
}

impl CapWrite {
    /// Two running fleets, each member holding the permission of its current layout.
    fn set_up() -> CapWrite {
        let serial = serial();
        let (dir, root) = tmp();
        let mut members = Map::new();
        for uid in ["a", "b"] {
            let work = root.join("projects").join(uid);
            mkdirs(&work.join("runtime"));
            mkdirs(&work.join("agents"));
            let registration = format!("{uid}-reg");
            let owner = resources::harness_record::Admission { root: root.join("endpoint"), uid: uid.into(), registration: registration.clone() };
            resources::harness_record::update(&work, |held| held.admission = Some(owner)).unwrap();
            let permission = authorize(&work, uid, &"1".repeat(64));
            members.insert(uid.into(), json!({
                "work": s(&work), "cap": s(&work.join("agents/model_inflight")), "agents": 8, "model_threads": 8,
                "registration": registration, "permission": permission}));
        }
        CapWrite { _serial: serial, _dir: dir, members }
    }
    fn work(&self, uid: &str) -> &str { self.members[uid]["work"].as_str().unwrap() }
    fn cap(&self, uid: &str) -> i64 { gate(Path::new(self.members[uid]["cap"].as_str().unwrap())) }
    fn write(&self, a: i64, b: i64) -> std::collections::BTreeMap<String, String> {
        admission::write_caps(&self.members, &[("a".into(), a), ("b".into(), b)], None).unwrap()
    }
    /// The fleet's cap file can no longer be replaced: a write would fail.
    fn freeze(&self, uid: &str) {
        let agents = Path::new(self.work(uid)).join("agents");
        std::fs::set_permissions(agents, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    }
}

#[test]
fn test_a_pass_that_changes_nothing_takes_no_gate_and_writes_nothing() {
    let t = CapWrite::set_up();
    t.write(3, 5);
    // Both gates held elsewhere and both cap files frozen: a pass that took a gate
    // would be refused, one that wrote would fail.
    let _a = multiplet_meter::authority::gate(Path::new(t.work("a"))).unwrap();
    let _b = multiplet_meter::authority::gate(Path::new(t.work("b"))).unwrap();
    t.freeze("a");
    t.freeze("b");
    assert!(t.write(3, 5).is_empty());
    assert_eq!((t.cap("a"), t.cap("b")), (3, 5));
}

#[test]
fn test_a_fleet_whose_gate_is_held_does_not_stall_the_others() {
    // The daemon waited for every member's gate with the
    // endpoint's registry.lock held; one fleet's stop stalled every fleet.
    let t = CapWrite::set_up();
    t.write(3, 5);
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let _held = multiplet_meter::authority::gate(Path::new(t.work("b"))).unwrap();
        scope.spawn(|| {
            t.write(6, 2);
            done.send(()).unwrap();
        });
        assert!(finished.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "write_caps waited for fleet b's gate");
    });
    assert_eq!((t.cap("a"), t.cap("b")), (6, 5)); // b keeps its cap this pass
    t.write(6, 2); // and gets it on the next
    assert_eq!(t.cap("b"), 2);
}


#[test]
fn test_a_released_gate_is_free_to_the_next_pass_while_a_child_forked_under_it_has_not_exec_d() {
    // Another test thread forks a child while a pass holds a's gate; the pass releases it, and
    // the next one writes a's cap although the child has not yet exec'd.
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    let t = CapWrite::set_up();
    t.write(3, 5);
    let gate = multiplet_meter::authority::try_gate(Path::new(t.work("a"))).unwrap(); // as a pass takes it
    let (mut ready, mut go) = ([0; 2], [0; 2]);
    assert_eq!(unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    assert_eq!(unsafe { libc::pipe2(go.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (go_r, go_w, ready_w) = (go[0], go[1], ready[1]);
    let child = std::thread::spawn(move || {
        let mut command = Command::new("true");
        unsafe {
            command.pre_exec(move || {
                libc::close(go_w);
                libc::write(ready_w, [0u8].as_ptr().cast(), 1);
                libc::read(go_r, [0u8].as_mut_ptr().cast(), 1); // until the test closes go_w
                Ok(())
            });
        }
        assert!(command.status().unwrap().success());
    });
    let mut forked = unsafe { std::fs::File::from_raw_fd(ready[0]) };
    forked.read_exact(&mut [0u8]).unwrap();
    unsafe { libc::close(ready_w) };
    drop(gate);
    t.write(6, 5);
    let caps = (t.cap("a"), t.cap("b"));
    unsafe { libc::close(go_w) };
    child.join().unwrap();
    unsafe { libc::close(go_r) };
    assert_eq!(caps, (6, 5));
}
#[test]
fn test_the_starting_fleet_waits_for_its_own_gate() {
    // Another holds the starting fleet's gate for 0.3 s: its cap is written once it is free.
    let t = CapWrite::set_up();
    let (held, is_held) = std::sync::mpsc::channel();
    let t = &t;
    let begun = std::thread::scope(|scope| {
        scope.spawn(move || {
            let _gate = multiplet_meter::authority::gate(Path::new(t.work("a"))).unwrap();
            held.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
        });
        is_held.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let begun = std::time::Instant::now();
        admission::write_caps(&t.members, &[("a".into(), 4), ("b".into(), 4)], Some("a")).unwrap();
        begun
    });
    assert_eq!(t.cap("a"), 4);
    assert!(begun.elapsed() >= std::time::Duration::from_millis(200), "it did not wait for the gate");
}

#[test]
fn test_a_refusal_parks_the_fleet_once_and_says_so() {
    // Run in a child so its stderr (the operator's line) can be read.
    const NAME: &str = "test_a_refusal_parks_the_fleet_once_and_says_so";
    if std::env::var_os("RESOURCES_REFUSAL_CHILD").is_none() {
        let output = Command::new(std::env::current_exe().unwrap()).args(["--exact", NAME, "--nocapture"])
            .env("RESOURCES_REFUSAL_CHILD", "1").output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        let lines: Vec<Value> = stderr.lines().filter(|line| line.starts_with('{')).map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.iter().map(|l| (l["reason"].as_str().unwrap(), l["fleet"].as_str().unwrap())).collect::<Vec<_>>(),
                   [("cap-refused", "a")]); // once: the second pass says nothing
        assert!(lines[0]["error"].as_str().unwrap().contains("dependencies changed"));
        return;
    }
    let t = CapWrite::set_up();
    t.write(3, 5);
    authorize(Path::new(t.work("a")), "a", &"2".repeat(64)); // a's layout changed
    t.write(4, 4);
    assert_eq!(t.cap("a"), 0);
    t.freeze("a"); // already 0: no rewrite
    t.write(4, 4);
    assert_eq!(t.cap("a"), 0);
}

// ---- Rank placement ----

#[test]
fn test_least_loaded_with_round_robin_ties() {
    let ids: Vec<String> = (0..20).map(|i| format!("a{i}")).collect();
    let pqr: Vec<String> = ["p", "q", "r"].iter().map(|s| s.to_string()).collect();
    let rank = |placed: &Map<String, Value>, agent: &str| placed[agent].as_i64().unwrap();
    let ranks = admission::place_ranks(&ids, 8, None, None, "x", None).unwrap();
    let mut counts: Vec<usize> = (0..8).map(|r| ranks.values().filter(|v| **v == json!(r)).count()).collect();
    counts.sort();
    assert_eq!(counts, [2, 2, 2, 2, 3, 3, 3, 3]);
    // Consecutive agents land on consecutive ranks (the earlier i % ranks, rotated).
    assert!((0..19).all(|i| (rank(&ranks, &format!("a{}", i + 1)) - rank(&ranks, &format!("a{i}"))).rem_euclid(8) == 1));
    // A loaded endpoint: new agents fill its emptiest ranks first.
    let load: Vec<Value> = [5, 5, 5, 0, 5, 5, 1, 5].iter().map(|n| json!(n)).collect();
    let sorted = |mut ranks: Vec<i64>| { ranks.sort(); ranks };
    let placed = admission::place_ranks(&pqr, 8, None, Some(&load), "", None).unwrap();
    assert_eq!(sorted(placed.values().map(|v| v.as_i64().unwrap()).collect()), [3, 3, 6]);
    // A rank an agent already holds is kept, even on a busier rank; a stale one is not.
    let kept = admission::place_ranks(&pqr, 8, Some(&json!({"p": 0, "q": 9, "r": true})), Some(&load), "", None).unwrap();
    assert_eq!(rank(&kept, "p"), 0);
    assert_eq!(sorted(vec![rank(&kept, "q"), rank(&kept, "r")]), [3, 6]);
    // One rank: everything is rank 0.
    assert!(admission::place_ranks(&ids, 1, None, None, "", None).unwrap().values().all(|v| *v == json!(0)));
}
