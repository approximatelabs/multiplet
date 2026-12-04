//! VM utilization (reserved against used): cgroup sampling in `observe` and bounded storage
//! over fake cgroup directories.
//!
//! The recorder forwards sampling and storage calls to `nodecore::utilization`.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;
use std::path::PathBuf;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const MIB: i64 = 1048576;

/// "A VM cgroup directory with the files observe reads."
struct FakeCgroup {
    path: PathBuf,
}

impl FakeCgroup {
    fn new(path: PathBuf) -> FakeCgroup {
        mkdirs(&path);
        write(&path.join("memory.events"), "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n");
        write(&path.join("memory.max"), &(2048 * MIB).to_string());
        write(&path.join("memory.current"), &(900 * MIB).to_string());
        let group = FakeCgroup { path };
        group.set(0, 0, 0, 0, 0);
        group
    }

    fn set(&self, usage_usec: i64, throttled_usec: i64, periods: i64, throttled: i64, anon_mib: i64) {
        let file_mib = 500;
        write(
            &self.path.join("cpu.stat"),
            &format!(
                "usage_usec {usage_usec}\nuser_usec {}\nsystem_usec {}\nnr_periods {periods}\nnr_throttled {throttled}\nthrottled_usec {throttled_usec}\nnr_bursts 0\nburst_usec 0\n",
                usage_usec / 2,
                usage_usec / 2
            ),
        );
        // file (page cache) is reclaimable and must not count as resident.
        write(&self.path.join("memory.stat"), &format!("anon {}\nfile {}\nkernel {}\nshmem 0\n", anon_mib * MIB, file_mib * MIB, 4 * MIB));
    }
}

struct Fixture {
    world: World,
    work: PathBuf,
    cgroups: PathBuf,
    spec: Value,
    clock: Arc<Mutex<f64>>,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    observer(&world.rec);
    let base = world.root();
    let (work, cgroups) = (base.join("projects/work"), base.join("cgroup/multiplet/fleet"));
    // normalize(doc([("vm-0", {"cpuQuota": 0.5, "vcpu": 2}), ("vm-1", {})]))
    let spec = json(specs::SPEC_UTILIZATION_TWO);
    for vm_id in ["vm-0", "vm-1"] {
        let root = work.join("vms").join(vm_id);
        mkdirs(&root);
        vm_state(&work, vm_id, Some(r#"{"pid": 1}"#), Some(dict(vec![("cgroup", Value::String(s(&cgroups.join(vm_id))))])));
        FakeCgroup::new(cgroups.join(vm_id));
    }
    let clock = Arc::new(Mutex::new(1_000_000.0));
    // Stub liveness check: only pid 1 is reported alive.
    world.rec.on("alive", |call| {
        let identity = call.get("identity");
        Ok(Value::Bool(identity.truthy() && identity.find("pid")?.map_or(false, |pid| *pid == Value::int(1))))
    });
    // Stub wall clock using the test's advancing clock.
    let now = clock.clone();
    world.rec.on("wall_clock", move |_| Ok(Value::float(*now.lock().unwrap())));
    Fixture { world, work, cgroups, spec, clock }
}

impl Fixture {
    fn group(&self, vm_id: &str) -> FakeCgroup { FakeCgroup { path: self.cgroups.join(vm_id) } }
    fn observe(&self) -> Value { observe(&self.world, &dict(vec![("workspace", Value::String(s(&self.work))), ("spec", self.spec.clone())])) }
    fn lines(&self, name: &str) -> Vec<Value> { json_lines(&utilization_folder(&self.work).join(name)) }
    fn advance(&self, seconds: f64) { *self.clock.lock().unwrap() += seconds }
}

#[test]
fn test_samples_running_vm_cgroups_at_most_every_interval() {
    let f = fixture();
    f.group("vm-0").set(1_000_000, 0, 10, 0, 300);
    f.observe();
    let first = f.lines(UTILIZATION_CURRENT);
    assert_eq!(first.len(), 1);
    // anon + shmem + kernel, never the 500 MiB page cache.
    assert_eq!(*at(&first[0], &["v", "vm-0"]), json("[1000000.0, 0.0, 10.0, 0.0, 304.0, null]"));
    // The sample is taken at the observation's own clock.
    assert_eq!(*at(&first[0], &["at"]), Value::float(1_000_000.0));
    // Within the interval the next observation (every ~5 s) writes nothing.
    f.advance(5.0);
    f.observe();
    assert_eq!(f.lines(UTILIZATION_CURRENT).len(), 1);
    f.advance(10.0);
    f.observe();
    let second = f.lines(UTILIZATION_CURRENT);
    assert_eq!(second.len(), 2);
    assert_eq!(*at(&second[1], &["at"]), Value::float(1_000_015.0));
}

#[test]
fn test_stopped_vm_is_not_sampled_and_a_missing_cgroup_is_skipped() {
    let f = fixture();
    vm_state(&f.work, "vm-1", Some(r#"{"pid": 2}"#), None); // not alive
    std::fs::remove_dir_all(f.cgroups.join("vm-0")).unwrap(); // removed when the VM stopped
    let observation = f.observe();
    assert_eq!(observation.item("vms").unwrap().len().unwrap(), 2);
    assert_eq!(f.lines(UTILIZATION_CURRENT), Vec::<Value>::new());
}

#[test]
fn test_balloon_guest_available_is_recorded_for_preemptible_vms() {
    let mut f = fixture();
    // normalize(doc([("vm-0", {"memoryLimitMiB": 2048})]))
    f.spec = json(specs::SPEC_UTILIZATION_BURST);
    let socket = f.work.join("jail/run/api.sock");
    let answer = vmm(&socket, r#"{"available_memory": 734003200}"#);
    let boot = json(r#"{"at": 1.0, "socket": "", "jail": {"id": "j", "uid": 1, "chroot": "/c", "netns": "/n"},
        "address": {"ip": "10.1.0.2", "gateway": "10.1.0.1", "mac": "06:00:00:00:00:01", "tap": "t0"}, "console_offset": 0,
        "disk_model": "clone", "readiness": "ssh", "boot_nonce": "n", "launch_seconds_cumulative": {},
        "host_operation": {"slot": 0, "limit": 1, "wait_seconds": 0.0}, "memory_events_at_start": {}}"#);
    let mut incarnation = boot;
    incarnation["cgroup"] = Value::String(s(&f.cgroups.join("vm-0")));
    incarnation["socket"] = Value::String(s(&socket));
    vm_state(&f.work, "vm-0", None, Some(incarnation));
    f.observe();
    assert_eq!(*f.lines(UTILIZATION_CURRENT)[0].item("v").unwrap().item("vm-0").unwrap().index(5).unwrap(), Value::float(700.0));
    // The VMM asked is the one at the incarnation's socket.
    assert_eq!(answer.1.load(Ordering::SeqCst), 1);
    write(&f.work.join("vms/vm-0/memory.json"), r#"{"preemptions": 2, "reclaims": 3, "reclaimed_mib_total": 512, "burst_mib_s": 1.5, "ballooned_mib_s": 7}"#);
    f.advance(100.0);
    *answer.0.lock().unwrap() = r#"{"target_mib": 256, "actual_mib": 128, "available_memory": 123456789}"#;
    let report = f.observe();
    let memory = at(&report, &["vms"]).index(0).unwrap().item("memory").unwrap();
    assert_eq!(memory.item("balloon_actual_mib").unwrap(), &Value::int(128));
    assert_eq!(memory.item("balloon_target_mib").unwrap(), &Value::int(256));
}

#[test]
fn test_storage_is_bounded_by_two_segments() {
    let f = fixture();
    let rounds = (2.5 * multiplet_config::get().usage.utilization_window_s / SAMPLE_INTERVAL_S) as usize;
    for _ in 0..rounds {
        f.observe();
        f.advance(SAMPLE_INTERVAL_S);
    }
    let (current, previous) = (f.lines(UTILIZATION_CURRENT), f.lines(UTILIZATION_PREVIOUS));
    let per_segment = (multiplet_config::get().usage.utilization_window_s / SAMPLE_INTERVAL_S) as usize;
    assert!(current.len() <= per_segment);
    assert_eq!(previous.len(), per_segment);
    let mut names: Vec<String> = std::fs::read_dir(utilization_folder(&f.work)).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, vec![UTILIZATION_CURRENT, UTILIZATION_PREVIOUS]);
    let samples = nodecore::utilization::read(&f.work, 3600.);
    let ats: Vec<f64> = samples.iter().map(|s| s.at).collect();
    let mut sorted = ats.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(ats, sorted);
    assert_eq!(ats.len(), current.len() + previous.len());
}

#[test]
fn test_unwritable_store_does_not_fail_the_observation() {
    let f = fixture();
    // A file where the sample folder belongs: every write to the store fails.
    write(&utilization_folder(&f.work), "not a folder");
    assert!(f.observe().contains("healthy").unwrap());
    assert!(utilization_folder(&f.work).is_file());
}

/// A VMM's API socket at `path` that answers each request with the JSON body it is set to
/// (HTTP 200), and the number of requests it answered.
fn vmm(path: &Path, body: &'static str) -> (Arc<Mutex<&'static str>>, Arc<AtomicUsize>) {
    mkdirs(path.parent().unwrap());
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    let (answer, served) = (Arc::new(Mutex::new(body)), Arc::new(AtomicUsize::new(0)));
    let (body, count) = (answer.clone(), served.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buffer).unwrap();
                if n == 0 { break; }
                request.extend_from_slice(&buffer[..n]);
            }
            let body = *body.lock().unwrap();
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            stream.write_all(reply.as_bytes()).unwrap();
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (answer, served)
}
