//! A node whose host service refuses what reaches it (no operation runs), with a real
//! dataset cache under its directory and every capability a fleet document can ask for.
#![allow(dead_code)]
use controller::orchestration::builds::Seeds;
use std::collections::BTreeMap;
use ::controller::effects::*;
use ::controller::{Controller, Error};
use hostbase::hostops::{Operation, OperationResult};
use nodecore::storage::Database;
use serde_json::{json, Value};
use std::path::Path;

pub struct Node;
fn refused<T>() -> controller::Result<T> {
    Err(Error::control("not on this node"))
}
impl ColdStore for Node {
    fn storage(&self, _: StorageAction, _: &Path, _: &str) -> kernel::Result<StorageAnswer> {
        Ok(StorageAnswer { wait: None })
    }
}
impl Backend for Node {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(CAPS.iter().map(|c| c.to_string()).collect())
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        Ok(serde_json::from_value(json!({"capabilities": CAPS, "models": [{"name": "default"}, {"name": "other"}]})).unwrap())
    }
    fn observe(&self, _: &hostbase::hostops::Observe) -> controller::Result<Value> {
        refused()
    }
}
impl OperationDriver for Node {
    fn call(&self, _: &Operation) -> Result<OperationResult, DriverError> {
        Err(Error::control("not on this node").into())
    }
}
impl FleetBuilds<Database> for Node {
    fn digests(&self) -> controller::Result<Value> {
        Ok(Value::Null)
    }
    fn seeds_of(&self, _: &Value) -> controller::Result<Seeds> {
        Ok(Seeds::new())
    }
    /// As the node's build queue answers: each image's tag (a reference names its own;
    /// building a base+setup image is refused here).
    fn enqueue_fleet(&self, _: &Database, _: &str, images: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        let mut tags = BTreeMap::new();
        for (name, image) in images {
            match image.get("image") {
                Some(tag) => tags.insert(name.clone(), tag.as_str().unwrap().to_owned()),
                None => return refused(),
            };
        }
        Ok(tags)
    }
    fn resolve_tags(&self, _: &serde_json::Map<String, Value>, _: &Seeds) -> controller::Result<BTreeMap<String, String>> {
        refused()
    }
    fn requeue(&self, _: &Database, _: &str, _: Option<&str>, _: f64) -> controller::Result<bool> {
        refused()
    }
    fn build_tick(&self, _: f64) -> controller::Result<()> {
        Ok(())
    }
}
impl Images<Database> for Node {
    fn build_status(&self, _: &str, _: Option<&Database>) -> controller::Result<controller::orchestration::builds::BuildStatus> {
        refused()
    }
    fn shared_reason(&self, error: &str, _: bool) -> String {
        error.into()
    }
    fn redrive_at(&self, _: Option<&str>, _: i64, _: f64) -> Option<f64> {
        None
    }
    fn reflink_payload(&self, _: &BTreeMap<String, String>) -> controller::Result<Value> {
        refused()
    }
}
impl HostImages for Node {
    fn evict_image(&self, _: &str) -> kernel::Result<u64> {
        Ok(0)
    }
    fn image_host_ready(&self) -> kernel::Result<()> {
        Ok(())
    }
    fn dataset_images(&self) -> std::sync::Arc<nodecore::datasets::ImageFn> {
        std::sync::Arc::new(|_, _| Err(kernel::Error::control("no dataset image here").into()))
    }
}
impl Exports for Node {
    fn mount_exports(&self, _: &Path) -> kernel::Result<std::collections::BTreeMap<String, String>> {
        Ok(Default::default())
    }
    fn let_go(&self, _: &Path) -> Box<dyn FnOnce() + Send> {
        Box::new(|| ())
    }
}


pub const CAPS: &[&str] = &["cold_stop", "vm_ports", "vm_startup", "setup_internet", "volumes", "resize", "connection_logging", "network_isolation", "message", "agent_apps", "agent_models", "app_config"];

/// A node that publishes ports on one address.
pub fn node(dir: &Path) -> Controller<Node> {
    let store = crate::store::node(dir);
    crate::store::platform(&store, json!({"publish": {"addresses": ["192.0.2.5"]}}));
    Controller::new(store, Node)
}
