//! A real node state directory for API tests: the node's own store, platform file and
//! configuration, opened by `node::api::handle` exactly as the services open it. A test
//! host service answers the node's driver on its socket when a test asks for one: with
//! capabilities only, as a test tells it, or running fleets (`with_fleet_host`).
#![allow(dead_code)]
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub struct TestNode {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub host: PathBuf,
    /// What the fleet host delivered: fleet id -> agent id -> message request ids, in order.
    pub mailboxes: Mailboxes,
    /// Every request the test host service received, in order, as it arrived.
    pub requests: Requests,
}

pub type Requests = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

pub type Mailboxes = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, std::collections::BTreeMap<String, Vec<String>>>>>;

/// The node's configuration store is one per process, bound to the state a test opens:
/// tests that open a node take turns.
pub fn serial() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl TestNode {
    pub fn new() -> Self {
        Self::with_platform(json!({}))
    }

    /// A node whose platform.json has `platform` (plus its roots and a small capacity).
    pub fn with_platform(mut platform: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("control");
        let host = dir.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        let file = dir.path().join("platform.json");
        platform["controlRoot"] = json!(root);
        platform["hostRoot"] = json!(host);
        if platform.get("capacity").is_none() {
            platform["capacity"] = json!({"cpu": 8, "memoryMiB": 16384, "vms": 8});
        }
        std::fs::write(&file, platform.to_string()).unwrap();
        let store = nodecore::storage::Store::new(&root, controller::orchestration::intents::SCHEMA).unwrap();
        store.set("backend", &serde_json::json!({"kind" : "command", "platform" : file.as_path()})).unwrap();
        store.set("capacity", &driver::doc::loads(&platform["capacity"].to_string()).unwrap()).unwrap();
        node::env::import_node(&root, false).unwrap();
        TestNode { _dir: dir, root, host, mailboxes: Mailboxes::default(), requests: Requests::default() }
    }

    /// One `/node/v1` request: (status, JSON body or null, raw body).
    pub fn send(&self, method: &str, path: &str, query: &str, body: Option<&Value>) -> (u16, Value, Vec<u8>) {
        let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        let (status, _, data) = node::api::handle(&self.root, method, &format!("/node/v1{path}"), query, &bytes, "application/json")
            .unwrap_or_else(|e| panic!("{method} {path}: {e:?}"));
        (status, serde_json::from_slice(&data).unwrap_or(Value::Null), data)
    }

    pub fn get(&self, path: &str) -> (u16, Value) {
        let (status, v, _) = self.send("GET", path, "", None);
        (status, v)
    }

    pub fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        let (status, v, _) = self.send("POST", path, "", Some(body));
        (status, v)
    }
}

/// A fleet file the node accepts: one agent on an inline model endpoint.
pub fn fleet_file(agents: u64) -> Value {
    json!({"apiVersion": "fleet/v1", "kind": "Fleet",
           "spec": {"command": "Wait.", "lifetime": {"seconds": 600},
                    "model": {"url": "https://models.example/v1", "model": "m-1", "context": 32768},
                    "agents": [{"name": "a", "count": agents, "vm": {"memoryMiB": 512}}]}})
}

/// The capabilities the test host service advertises (what a command host advertises).
pub const CAPABILITIES: &[&str] = &["start", "stop", "reconcile", "recover", "message", "messages", "observe",
    "cold_stop", "build", "volumes", "connection_logging", "network_isolation", "setup_internet"];

impl TestNode {
    /// Serve the host-service socket with capabilities only: the node can describe itself
    /// (`/info`, validation), and any execution request fails as an unreachable host would.
    pub fn with_host_service(self) -> Self {
        self.with_host_advertising(json!({}))
    }

    /// `with_host_service` whose capabilities receipt also has the fields of `extra` (models, storage).
    pub fn with_host_advertising(self, extra: Value) -> Self {
        self.with_host(move |request| {
            use driver::doc::DocExt as _;
            if request.item("operation")?.str() != "capabilities" {
                return Err(driver::errors::Error::new("HostUnavailable", "the test host service runs no VMs"));
            }
            Ok(receipt(&extra))
        })
    }

    /// Serve the host-service socket with `answer` for every request.
    pub fn with_host(self, answer: impl Fn(&Value) -> driver::errors::Result<Value> + Send + Sync + 'static) -> Self {
        let answer = std::sync::Arc::new(answer);
        let requests = self.requests.clone();
        let socket = self.host.join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let control = self.root.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                let control = control.clone();
                let answer = answer.clone();
                let requests = requests.clone();
                std::thread::spawn(move || {
                    // Guest-written files are read as the host service reads them, confined to the
                    // exports; a test volume is a plain directory, not a mounted storage image.
                    let guest = |request: &_| nodecore::guest_files::serve(request, &control, false);
                    let _ = nodecore::host_socket::serve_connection(client, &control, guest, |request| {
                        requests.lock().unwrap().push(request.clone());
                        answer(request)
                    });
                });
            }
        });
        self
    }
}

impl TestNode {
    /// Create a fleet of `agents` agents through the API: its id.
    pub fn create_fleet(&self, n: u8, agents: u64) -> String {
        let id = format!("0190aaaa-0000-7000-8000-0000000000{n:02x}");
        let body = json!({"request_id": format!("0190bbbb-0000-7000-8000-0000000000{n:02x}"), "fleet_id": id,
                          "lifetime_s": 600, "spec": fleet_file(agents)});
        let (status, v) = self.post("/fleets", &body);
        assert_eq!(status, 202, "{v}");
        id
    }
}

/// A capabilities receipt as a command host gives it, with the fields of `extra`.
pub fn receipt(extra: &Value) -> Value {
    let mut receipt = json!({"apps": [nodecore::apps::SESSION.clone()],
                             "execution_authority": {"version": 1, "runtime_control": true},
                             "capabilities": CAPABILITIES});
    for (k, v) in extra.as_object().unwrap() {
        receipt[k] = v.clone();
    }
    receipt
}

impl TestNode {
    /// A node state another process created: requests go to it, nothing is cleaned up here.
    pub fn open(root: &Path) -> Self {
        TestNode { _dir: tempfile::tempdir().unwrap(), root: root.to_owned(), host: root.join("../host"), mailboxes: Mailboxes::default(), requests: Requests::default() }
    }
}

impl TestNode {
    /// Serve a host service that runs fleets as a command host answers the driver: builds,
    /// starts and stops succeed with their effect receipts, observation finds every VM
    /// alive and ready, and each message lands once in its targets' mailboxes
    /// (`self.mailboxes`). Starts and stops are metered as a host meters them, so run time
    /// accrues in real time. Nothing boots: there are no VMs, agents or run files.
    pub fn with_fleet_host(self) -> Self {
        self.with_fleet_host_refusing(&[])
    }

    /// `with_fleet_host` whose host refuses the `refused` operations (a failing batch delivery).
    pub fn with_fleet_host_refusing(self, refused: &'static [&'static str]) -> Self {
        self.with_fleet_host_answering(move |request| {
            let operation = request["operation"].as_str().unwrap_or_default();
            refused.contains(&operation)
                .then(|| Err(driver::errors::Error::new("HostRefused", format!("the host refused {operation}"))))
        })
    }

    /// `with_fleet_host` whose host answers a request as `answer` says, when it says (a stop the
    /// host finds superseded, a start it refuses).
    pub fn with_fleet_host_answering(self, answer: impl Fn(&Value) -> Option<driver::errors::Result<Value>> + Send + Sync + 'static) -> Self {
        // The host service's meter heartbeat, every 100 ms until the node's directory goes:
        // metered run time advances as on a node.
        let (mut heartbeat, root) = (multiplet_meter::effects::heartbeat::Recorder::new(&self.root, false), self.root.clone());
        std::thread::spawn(move || while root.exists() && heartbeat.beat().is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        });
        self.with_fleet_host_without_heartbeat(answer)
    }

    /// `with_fleet_host_answering` without the meter's heartbeat: no thread writes a fleet's
    /// effects log on its own (a test that holds a log for the folds reading it).
    pub fn with_fleet_host_without_heartbeat(self, answer: impl Fn(&Value) -> Option<driver::errors::Result<Value>> + Send + Sync + 'static) -> Self {
        let mailboxes = self.mailboxes.clone();
        self.with_host(move |request| {
            if let Some(answered) = answer(request) {
                return answered;
            }
            let operation = request["operation"].as_str().unwrap_or_default();
            Ok(match operation {
                "capabilities" => {
                    let mut capabilities = CAPABILITIES.to_vec();
                    capabilities.push("message_batch");
                    receipt(&json!({"capabilities": capabilities}))
                }
                "observe" => {
                    let vms: Vec<Value> = request["spec"]["spec"]["vms"].as_array().into_iter().flatten()
                        .map(|vm| json!({"id": vm["id"], "process_alive": true, "ready": true})).collect();
                    json!({"healthy": true, "vms": vms, "issues": []})
                }
                "message" | "messages" => {
                    let fleet = request["spec"]["metadata"]["name"].as_str().unwrap_or_default().to_owned();
                    let mut single = request["payload"].clone();
                    single["operation_id"] = request["operation_id"].clone();
                    let batch = if operation == "messages" { request["payload"]["messages"].clone() } else { json!([single]) };
                    let mut boxes = mailboxes.lock().unwrap();
                    for message in batch.as_array().unwrap() {
                        // Agents see the request id (the one they answer with), the operation id otherwise.
                        let id = message["request_id"].as_str().or(message["operation_id"].as_str()).unwrap().to_owned();
                        for agent in message["targets"].as_array().unwrap() {
                            let mailbox = boxes.entry(fleet.clone()).or_default().entry(agent.as_str().unwrap().into()).or_default();
                            if !mailbox.contains(&id) {
                                mailbox.push(id.clone());
                            }
                        }
                    }
                    effect(request, "running")
                }
                "start" | "reconcile" | "recover" => meter(request, true)?,
                "stop" => meter(request, false)?,
                _ if request.get("operation_id").is_some() => effect(request, "running"),
                _ => json!({}),
            })
        })
    }

    /// One reconciler tick of the node's own controller, as the node service runs it.
    pub fn tick(&self) {
        let controller = node::env::controller(node::env::NodeEnv::open(&self.root).unwrap());
        controller.tick().unwrap();
    }

    /// Tick until the fleet is prepared, observed and running (a few ticks at most): its view.
    pub fn run(&self, fleet: &str) -> Value {
        for _ in 0..5 {
            self.tick();
            let (status, view) = self.get(&format!("/fleets/{fleet}"));
            assert_eq!(status, 200, "{view}");
            if view["phase"] == "running" && view["observed_generation"].as_u64() > Some(0) {
                return view;
            }
        }
        panic!("fleet {fleet} did not reach running: {}", self.get(&format!("/fleets/{fleet}")).1)
    }

    /// The message request ids the fleet host delivered to one agent of a fleet, in order.
    pub fn mailbox(&self, fleet: &str, agent: &str) -> Vec<String> {
        self.mailboxes.lock().unwrap().get(fleet).and_then(|f| f.get(agent)).cloned().unwrap_or_default()
    }
}

/// A driver result in `status` with its effect receipt, as the host service stamps it; a stop
/// the host completed says the fleet's VMs are verified gone.
pub fn effect(request: &Value, status: &str) -> Value {
    let mut result = json!({"status": status, "operation_id": request["operation_id"]});
    if request["operation"] == "stop" && status == "stopped" {
        result["retirement_verified"] = json!(true);
    }
    let digest = nodecore::control::plan_digest(request).unwrap();
    result["execution_receipt"] = json!({"version": nodecore::control::VERSION, "operation_id": request["operation_id"],
        "action": request["operation"], "uid": request["fleet_uid"], "input_digest": digest,
        "permission": request.get("permission").cloned().unwrap_or(Value::Null), "effect": result.clone(), "at": 0.0});
    result
}

/// A start (its VMs up and its agents at work, so run time is billable) or a stop, metered in
/// the fleet's workspace as the host and harness meter it: its result with the effect receipt.
fn meter(request: &Value, running: bool) -> driver::errors::Result<Value> {
    use multiplet_meter::execution_meter::{Meter, Update};
    let work = Path::new(request["workspace"].as_str().unwrap_or_default());
    let spec = &request["spec"]["spec"];
    let mut update = json!({"running": running, "permission": request["permission"], "ready": running});
    if running {
        update["spec"] = spec.clone();
        update["vms"] = spec["vms"].clone();
        update["agents"] = spec["agents"].clone();
    }
    let failed = |e: String| driver::errors::Error::new("MeterError", e);
    let update = Update::from_json(update).map_err(|e| failed(format!("{e:?}")))?;
    Meter::new().update(work, update).map_err(|e| failed(format!("{e:?}")))?;
    Ok(effect(request, if running { "running" } else { "stopped" }))
}
