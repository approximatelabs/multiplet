//! Replay the actual validators and readers for spec validation.
use node::handlers as api;
use nodecore::backends;
use serde_json::Value as Node;
use serde_json::{json, Value};

/// A test document as the node reads it (numbers as the grammar writes them).
fn core(value: &Value) -> Node {
    nodecore::doc::loads(&spec::json::rewrite(&value.to_string(), false, true, true).unwrap()).unwrap()
}
/// A node document as JSON (numbers as the grammar writes them).
fn json_value(v: &Node) -> Value {
    serde_json::from_str(&spec::json::rewrite(&nodecore::doc::dumps(v), false, true, true).unwrap()).unwrap()
}

pub fn replay(call: &Value) -> Value {
    let a = &call["args"];
    match call["fn"].as_str().unwrap() {
        "normalize" => match nodecore::fleetfile::normalize(&core(&a[0]), true)
        {
            Ok(doc) => json!({"result": json_value(&doc)}),
            Err(e) => json!({"error": [e.class, e.to_string(), null]}),
        },
        "resources" => json!({"result":spec::fleet::resources(&a[0])}),
        "_vm_memory" => json!({"result": api::vm_memory(&a[0],&a[1],&a[2]).unwrap()}),
        "_check_vm" => match {
            // The limits a node without a configuration has.
            multiplet_config::set_thread(multiplet_config::from_platform(&Value::Null).0);
            api::check_vm(&a[0], &Value::Null)
        } {
            Ok(()) => json!({"result":null}),
            Err(api::Error::Api(e)) => json!({"error":["ApiError",e.message,null]}),
            Err(e) => panic!("{e:?}"),
        },
        "validate_capabilities" => match backends::validate_capabilities(
            &core(&a[0]),
            &serde_json::from_value(json!({"capabilities": core(&a[1])})).unwrap(),
        ) {
            Ok(()) => json!({"result":null}),
            Err(e) => json!({"error":[e.class,e.to_string(),null]}),
        },
        other => panic!("{other}"),
    }
}
