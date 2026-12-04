//! SR-03 latency of the node controller itself: submission to `running` and stop to
//! `stopped` through the node's own reconciler (`api::make_server`), with a fake
//! host driver behind the host socket answering the way the host driver does. A host job
//! (build, start, stop) takes a fixed time; a dispatch waits for it up to
//! `driver.quick_result_s` and otherwise answers pending, and the result is written when
//! the job ends. The node also keeps stopped fleets, as a real one does, which every
//! full pass reads. The time above the host's own is the controller's.
//!
//! `cargo test -p multiplet-node --test lifecycle_latency -- --ignored --nocapture`
use driver::doc::Value;
use driver::doc::DocExt as _;
use nodecore::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[path = "../../nodecore/tests/support/fake_host.rs"]
mod fake_host;

/// How long the host works on each job, as measured on a node (seconds).
const BUILD_S: f64 = 1.5;
const START_S: f64 = 3.0;
const STOP_S: f64 = 1.5;
const QUICK_RESULT_S: f64 = 1.0;

/// Host jobs by operation id: None while running, then the result.
#[derive(Default)]
struct Jobs {
    results: Mutex<HashMap<String, Option<Value>>>,
    /// The host's log of ended jobs (``await``).
    ended: Mutex<Vec<String>>,
    landed: Condvar,
}
impl Jobs {
    fn wait(&self, id: &str, seconds: f64) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        let mut results = self.results.lock().unwrap();
        loop {
            if let Some(Some(result)) = results.get(id) {
                return Some(result.clone());
            }
            let now = Instant::now();
            if now >= deadline || !results.contains_key(id) {
                return None;
            }
            results = self.landed.wait_timeout(results, deadline - now).unwrap().0;
        }
    }
}

fn serve(control: PathBuf, socket: PathBuf, jobs: Arc<Jobs>) {
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (control, jobs) = (control.clone(), jobs.clone());
            std::thread::spawn(move || {
                let _ = nodecore::host_socket::serve_connection(client.unwrap(), &control.clone(), |_| unreachable!(), move |request| {
                    answer(&jobs, request)
                });
            });
        }
    });
}

fn answer(jobs: &Arc<Jobs>, request: &Value) -> Result<Value> {
    let operation = request.item("operation")?.str();
    if operation == "capabilities" {
        return Ok(fake_host::advertised(&["start", "stop", "reconcile", "recover", "message", "messages", "observe", "cold_stop", "setup_internet", "build", "connection_logging", "network_isolation", "job_ended"]));
    }
    if operation == "await" {
        // the ids of the jobs that ended after entry `after` of the log, waiting for one
        let after = request.item("after")?.number().unwrap_or(-1.0);
        let deadline = Instant::now() + Duration::from_secs_f64(request.item("wait_s")?.number().unwrap_or(0.0));
        loop {
            let ended = jobs.ended.lock().unwrap();
            if after < 0.0 {
                return Ok(serde_json::json!({"ended" : Value::list(), "next" : ended.len() as i64}));
            }
            if ended.len() > after as usize || Instant::now() >= deadline {
                let fresh: Vec<Value> = ended[(after as usize).min(ended.len())..].iter().map(|id| Value::String(id.as_str().into())).collect();
                return Ok(serde_json::json!({"ended" : Value::Array(fresh), "next" : ended.len() as i64}));
            }
            drop(ended);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let seconds = match operation.as_str() {
        "build" => BUILD_S,
        "start" | "reconcile" | "recover" => START_S,
        "stop" => STOP_S,
        "observe" => {
            // a busy host: sampling a fleet takes this long, and a full pass waits for it
            std::thread::sleep(Duration::from_secs_f64(env("LATENCY_OBSERVE_S", 0.0)));
            return fake_host::call(request);
        }
        _ => return fake_host::call(request),
    };
    let id = request.item("operation_id")?.str();
    let launched = {
        let mut results = jobs.results.lock().unwrap();
        match results.get(&id) {
            Some(Some(result)) => return Ok(result.clone()),
            Some(None) => false,
            None => {
                results.insert(id.clone(), None);
                true
            }
        }
    };
    if launched {
        let (worker, request, job) = (jobs.clone(), request.clone(), id.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(seconds));
            let (jobs, id) = (worker, job);
            let result = fake_host::call(&request).unwrap_or_else(|e| serde_json::json!({"error" : e.to_string(), "code" : "failed"}));
            jobs.results.lock().unwrap().insert(id.clone(), Some(result));
            jobs.ended.lock().unwrap().push(id);
            jobs.landed.notify_all();
        });
        // the host's dispatch waits a moment for a short job
        if let Some(result) = jobs.wait(&id, QUICK_RESULT_S) {
            return Ok(result);
        }
    }
    Ok(serde_json::json!({"status" : "pending", "operation_id" : id.as_str(), "detail" : format!("{operation} in progress")}))
}

fn env(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn manifest(name: &str, agents: usize, state: &str) -> Value {
    let vms: Vec<_> = (0..agents).map(|i| serde_json::json!({"id": format!("vm-{i}"), "image": "worker", "vcpu": 1, "memoryMiB": 512})).collect();
    let members: Vec<_> = (0..agents).map(|i| serde_json::json!({"id": format!("a-{i}"), "vm": format!("vm-{i}")})).collect();
    serde_json::json!({"apiVersion": "fleet/v1alpha1", "kind": "Fleet", "metadata": {"name": name, "labels": {}},
        "spec": {"command": "Reply with one word.", "state": state, "lifetime": {"seconds": 3600}, "priority": 0,
                 "images": {"worker": {"base": "golden"}}, "vms": vms, "agents": members}})
}

struct Node {
    _dir: tempfile::TempDir,
    control: PathBuf,
    _server: Arc<nodecore::api::Server>,
}
impl Node {
    fn new(retained: usize) -> Self {
        let dir = tempfile::tempdir_in(std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)).unwrap();
        let control = dir.path().join("control");
        let host = dir.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        let platform = dir.path().join("platform.json");
        let capacity = serde_json::json!({"cpu": 256, "memoryMiB": 262144, "vms": 256});
        std::fs::write(&platform, serde_json::json!({"hostRoot": host, "controlRoot": control, "capacity": capacity}).to_string()).unwrap();
        let store = nodecore::storage::Store::new(&control, controller::orchestration::intents::SCHEMA).unwrap();
        store.set("backend", &serde_json::json!({"kind" : "command", "platform" : platform.as_path()})).unwrap();
        store.set("capacity", &capacity).unwrap();
        serve(control.clone(), host.join("control.sock"), Arc::default());
        let c = node::env::controller(node::env::NodeEnv::open(&control).unwrap());
        let run = |action: &str, payload: Value| {
            c.command(action, Some(&payload), Some("local")).unwrap_or_else(|e| panic!("{action}: {}", e.error));
        };
        run("hold", serde_json::json!({"enabled" : false}));
        // the node's history: fleets that ran here and stopped
        for i in 0..retained {
            run("submit", serde_json::json!({"manifest" : manifest(&format!("old-{i}"), 1, "stopped")}));
        }
        let server = Arc::new(nodecore::api::make_server(Arc::new(node::serve::NodeHost), &control, "127.0.0.1", 0, true, nodecore::api::LIMITS).unwrap());
        let node = Node { _dir: dir, control, _server: server };
        // the golden image built once, as on a node that ran fleets before
        node.command("submit", serde_json::json!({"manifest" : manifest("warm", 1, "running")}));
        node.until("warm", "running", Instant::now());
        node.command("stop", serde_json::json!({"name" : "warm", "reason" : "requested"}));
        node.until("warm", "stopped", Instant::now());
        node
    }
    fn controller(&self) -> controller::Controller<node::env::NodeEnv> {
        node::env::controller(node::env::NodeEnv::open(&self.control).unwrap())
    }
    fn command(&self, action: &str, payload: Value) {
        self.controller().command(action, Some(&payload), Some("local")).unwrap_or_else(|e| panic!("{action}: {}", e.error));
    }
    fn phase(&self, name: &str) -> String {
        self.controller().fleet(name).unwrap().phase.as_str().to_owned()
    }
    fn until(&self, name: &str, phase: &str, started: Instant) -> f64 {
        let mut seen = String::new();
        loop {
            let now = self.phase(name);
            if now != seen {
                if std::env::var_os("LATENCY_TRACE").is_some() {
                    println!("    {:.2} s {name} {now}", started.elapsed().as_secs_f64());
                }
                seen = now;
            }
            if seen == phase {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(600), "{name} never reached {phase}");
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed().as_secs_f64()
    }
}

fn measure(agents: usize, retained: usize) -> (f64, f64) {
    let node = Node::new(retained);
    // other fleets running here, each observed in turn by the full pass
    for i in 0..env("LATENCY_RUNNING", 0.0) as usize {
        let name = format!("busy-{i}");
        node.command("submit", serde_json::json!({"manifest" : manifest(&name, 1, "running")}));
        node.until(&name, "running", Instant::now());
    }
    let name = format!("bench-{agents}");
    let started = Instant::now();
    node.command("submit", serde_json::json!({"manifest" : manifest(&name, agents, "running")}));
    let up = node.until(&name, "running", started);
    let started = Instant::now();
    node.command("stop", serde_json::json!({"name" : name.as_str(), "reason" : "requested"}));
    let down = node.until(&name, "stopped", started);
    (up, down)
}

#[test]
#[ignore = "a latency measurement: run it with --ignored --nocapture"]
fn submission_to_running_and_stop_to_stopped() {
    let retained = env("LATENCY_RETAINED", 50.0) as usize;
    let host_up = BUILD_S + START_S;
    for agents in [8, 64] {
        let (up, down) = measure(agents, retained);
        println!("agents={agents} retained={retained} running={} observe={} s: ", env("LATENCY_RUNNING", 0.0), env("LATENCY_OBSERVE_S", 0.0));
        println!("  submit->running {up:.2} s (host {host_up:.1} s, controller {:.2} s); stop->stopped {down:.2} s (host {STOP_S:.1} s, controller {:.2} s)",
                 up - host_up, down - STOP_S);
    }
}
