//! Native harness effects used by the scripted driver host.
use super::*;

/// A stand-in run that takes each message: one file per operation under
/// `agents/control/inbox` (what the tests read back), as a run would journal it.
pub fn mailbox(call: &driver::seam::Call<'_>) -> Result<Value> {
    let operation = call.get("operation").str();
    let path = call.path("work").join("agents/control/inbox").join(format!("{operation}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = serde_json::json!({"operation_id": operation, "targets": call.get("targets"), "payload": call.get("payload")});
    std::fs::write(path, body.to_string()).unwrap();
    Ok(Value::Null)
}

/// The real harness message: an event per target over the run's control socket.
pub fn post(call: &driver::seam::Call<'_>) -> Result<Value> {
    let operation = call.get("operation").str();
    let targets: Vec<String> = serde_json::from_value(call.get("targets")).unwrap();
    harness::harness::message(&call.path("work"), &operation, &targets, &call.get("payload")).unwrap();
    Ok(Value::Null)
}
