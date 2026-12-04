//! Capabilities receipt lists the node's advertised apps.

mod common;

use common::group_d::*;
use driver::doc::DocExt as _;
use common::*;
use driver::dispatch::dispatch;
use driver::doc::{self, Value};
use std::path::Path;

/// `CONFIG`.
const CONFIG: &str = r#"{
    "appView": "/app/views/agents/session.tsx",
    "tokenizer": "glm.json",
    "maxNewTokens": 2048,
    "models": {"default": {"url": "http://127.0.0.1:1/v1", "name": "glm"}},
    "apps": {
        "reviewer": {"view": "/app/views/reviewer.tsx", "machine": "none", "description": "Reads and comments."},
        "builder": {"view": "/app/views/builder.tsx", "entry": "Builder", "machine": "required"}
    }
}"#;

#[test]
fn test_driver_receipt_lists_apps_and_capability() {
    let world = World::new();
    let root = world.root();
    let config = with(&json(CONFIG), vec![("hostRoot", Value::String(s(&root)))]);
    let path = root.join("platform.json");
    write(&path, &doc::dumps(&config));
    capabilities_node(&world.rec);
    let request = dict(vec![("protocol", serde_json::json!(driver::driver::PROTOCOL)), ("operation", serde_json::json!("capabilities"))]);
    // capabilities never reads the launcher path.
    let receipt = dispatch(&request, &path, Path::new(""), &world.deps()).unwrap();
    assert!(receipt.item("capabilities").unwrap().as_list().unwrap().contains(&serde_json::json!("agent_apps")));
    let names: Vec<String> = receipt.item("apps").unwrap().as_list().unwrap().iter().map(|a| a.item("name").unwrap().str()).collect();
    assert_eq!(names, ["builder", "reviewer", "session"]);
    assert!(!doc::dumps(receipt.item("apps").unwrap()).contains(".tsx"));
    assert_eq!(receipt.item("models").unwrap(), &json(r#"[{"name": "default", "model": "glm", "backend": "local-sglang"}]"#));
}
