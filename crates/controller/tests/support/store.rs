//! A real node store (control.sqlite with the node's schema) in a directory.
#![allow(dead_code)]

/// The node store at `dir`, created with the node's schema.
pub fn node(dir: &std::path::Path) -> nodecore::storage::Store {
    nodecore::storage::Store::new(dir, nodecore::intents::SCHEMA).unwrap()
}

/// A platform file under the node directory, named by the `backend` setting as a node's
/// init records it.
pub fn platform(store: &nodecore::storage::Store, platform: serde_json::Value) {
    let path = store.root.join("platform.json");
    std::fs::write(&path, platform.to_string()).unwrap();
    store
        .connect(|db| {
            ::store::settings::set(db, "backend", &serde_json::json!({"platform": path}))?;
            Ok(())
        })
        .unwrap();
}
