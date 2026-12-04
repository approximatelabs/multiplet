#![allow(dead_code)]
pub mod peak;

use multiplet_spec::json;

pub fn load_json_text(text: &str) -> serde_json::Value {
    json::parse(text.as_bytes()).unwrap_or_else(|e| panic!("invalid JSON fixture ({e}): {text}"))
}
