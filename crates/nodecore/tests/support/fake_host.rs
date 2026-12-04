//! A fake host driver for tests that need a host but no VMs. It answers the driver protocol
//! the way the host service does: one result per operation id, kept as its receipt and
//! answered again on a repeat, with an execution receipt. A start, stop or message changes
//! only a small state record in the workspace (`runtime/state.json`); nothing runs.
//!
//! Shared by tests of several crates (`#[path]`): it uses only `nodecore` and `serde_json`.
#![allow(dead_code)]
use nodecore::{authority, Error, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What a start or stop tells the execution meter: `(workspace, spec while running,
/// running, permission)`.
pub type Meter = fn(&Path, Option<&Value>, bool, &Value) -> Result<()>;

/// The host's clock and execution gates, as `authority` reads them.
pub struct Host;
impl authority::Host for Host {
    fn time(&self) -> Result<f64> {
        Ok(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64())
    }
    fn request_pause(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    fn meter_view(&self, _: &Path, _: bool) -> Result<Option<authority::UsageView>> {
        Ok(None)
    }
}

/// The `capabilities` answer: these capabilities, the session app and execution authority.
pub fn advertised(capabilities: &[&str]) -> Value {
    json!({
        "apps": [nodecore::apps::SESSION.clone()],
        "execution_authority": {"version": 1, "runtime_control": true},
        "capabilities": capabilities,
    })
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str> {
    request.get(key).and_then(Value::as_str).ok_or_else(|| Error::new("MissingKey", key.to_owned()))
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| Error::io(e, Some(path))
}

/// One driver operation, as the host service runs it.
pub fn call(request: &Value) -> Result<Value> {
    call_with(request, &Host, None)
}

/// `call`, with the host's gates and meter view from `host` and starts and stops told
/// to `meter`.
pub fn call_with(request: &Value, host: &dyn authority::Host, meter: Option<Meter>) -> Result<Value> {
    let work = PathBuf::from(text(request, "workspace")?);
    let runtime = work.join("runtime");
    std::fs::create_dir_all(&runtime).map_err(io(&runtime))?;
    let lock_path = runtime.join("fake-host.lock");
    let lock = std::fs::OpenOptions::new().append(true).create(true).open(&lock_path).map_err(io(&lock_path))?;
    lock.lock().map_err(io(&lock_path))?;

    let id = text(request, "operation_id")?;
    let receipt_path = work.join("driver-receipts").join(format!("{id}.json"));
    if let Ok(bytes) = std::fs::read(&receipt_path) {
        let kept: Value = serde_json::from_slice(&bytes).map_err(|e| Error::new("InvalidValue", e.to_string()))?;
        if let Some(executed) = kept.get("execution_receipt").filter(|e| !e.is_null()) {
            authority::validate_receipt(request, executed)?;
        }
        return Ok(kept);
    }
    let state_path = runtime.join("state.json");
    let mut state: Value = std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({"status": "stopped", "agents": {}}));
    let spec = &request["spec"]["spec"];
    let operation = text(request, "operation")?;
    let run_meter = |running: bool| -> Result<()> {
        let Some(meter) = meter else { return Ok(()) };
        let permission = match request.get("permission") {
            Some(p) if !p.is_null() && p != &json!({}) => p.clone(),
            _ => json!({"uid": request.get("fleet_uid").cloned().unwrap_or(Value::Null), "workspace": work}),
        };
        meter(&work, running.then_some(spec), running, &permission)
    };
    match operation {
        "build" => {}
        "start" | "reconcile" => {
            if operation == "start" {
                let record = nodecore::run_storage::read(&work)?;
                if record.local.released() {
                    return Err(Error::unavailable(format!(
                        "waiting_restore: the run data is {}",
                        nodecore::run_storage::tier(&record)
                    )));
                }
            }
            let wanted: Vec<&str> = spec["agents"].as_array().into_iter().flatten().filter_map(|a| a["id"].as_str()).collect();
            let agents = state["agents"].as_object_mut().unwrap();
            agents.retain(|name, _| wanted.contains(&name.as_str()));
            for name in wanted {
                agents.entry(name).or_insert_with(|| json!({"history": []}));
            }
            state["status"] = "running".into();
            run_meter(true)?;
        }
        "stop" => {
            state["status"] = "stopped".into();
            run_meter(false)?;
        }
        "message" | "messages" => {
            let batch = if operation == "messages" {
                request["payload"]["messages"].as_array().cloned().unwrap_or_default()
            } else {
                let mut message = request["payload"].clone();
                message["operation_id"] = id.into();
                vec![message]
            };
            for message in batch {
                for target in message["targets"].as_array().into_iter().flatten() {
                    let name = target.as_str().unwrap_or_default();
                    let agent = state["agents"].get_mut(name).ok_or_else(|| Error::new("MissingKey", name.to_owned()))?;
                    if !agent["history"].is_array() {
                        agent["history"] = json!([]);
                    }
                    let history = agent["history"].as_array_mut().unwrap();
                    if !history.iter().any(|h| h["operation_id"] == message["operation_id"]) {
                        let mut entry = json!({"text": message["text"], "operation_id": message["operation_id"]});
                        if message.get("request_id").is_some_and(|r| !r.is_null() && r != "") {
                            entry["request_id"] = message["request_id"].clone();
                        }
                        history.push(entry);
                    }
                }
            }
        }
        other => return Err(Error::new("Unsupported", format!("operation {other} is unsupported"))),
    }
    let mut result = json!({"status": state["status"], "operation_id": id});
    nodecore::storage::atomic_json(&state_path, &state)?;
    let receipt = authority::receipt(host, request, result.as_object().unwrap())?;
    result["execution_receipt"] = serde_json::to_value(receipt).map_err(|e| Error::value(e.to_string()))?;
    nodecore::storage::atomic_json(&receipt_path, &result)?;
    Ok(result)
}
