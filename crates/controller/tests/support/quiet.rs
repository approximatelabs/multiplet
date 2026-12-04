//! A node whose host service answers storage calls and runs no operation, and fleets
//! recorded in its store as the node records them.
#![allow(dead_code)]
use ::controller::effects::*;
use hostbase::hostops::{Operation, OperationResult};
use std::path::Path;

pub struct Quiet;
impl ColdStore for Quiet {
    fn storage(&self, _: StorageAction, _: &Path, _: &str) -> kernel::Result<StorageAnswer> {
        Ok(StorageAnswer { wait: None })
    }
}
impl Backend for Quiet {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(vec![])
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        unreachable!("no fleet is admitted here")
    }
    fn observe(&self, _: &hostbase::hostops::Observe) -> controller::Result<serde_json::Value> {
        unreachable!("no fleet is observed here")
    }
}
impl OperationDriver for Quiet {
    fn call(&self, _: &Operation) -> Result<OperationResult, DriverError> {
        unreachable!("no operation runs here")
    }
}

/// Record fleet `name` (uid `u-<name>`, generation 1) with `spec`: to run and running
/// (`live`), to run and not started, or stopped.
pub fn fleet(db: &rusqlite::Connection, root: &Path, name: &str, requested: &str, observed: &str, spec: &serde_json::Value) {
    let uid = format!("u-{name}");
    db.execute(
        "INSERT INTO fleets(name,uid,generation,created,updated,workspace,observed) VALUES(?1,?2,1,0,0,'projects/'||?1,?3)",
        rusqlite::params![name, uid, observed],
    )
    .unwrap();
    db.execute("INSERT INTO revisions(fleet,generation,spec,at) VALUES(?1,1,?2,0)", rusqlite::params![name, spec.to_string()]).unwrap();
    db.execute(
        "UPDATE fleets SET intent=json_object('requested',?2,'effective',?2,'epoch',1,'constraints',json_object()) WHERE uid=?1",
        [&uid, requested],
    )
    .unwrap();
    std::fs::create_dir_all(root.join("projects").join(name)).unwrap();
}

/// A quiet node whose backend delivers external messages.
pub struct Messaging;
impl ColdStore for Messaging {
    fn storage(&self, a: StorageAction, w: &Path, k: &str) -> kernel::Result<StorageAnswer> {
        Quiet.storage(a, w, k)
    }
}
impl Backend for Messaging {
    fn name(&self) -> controller::Result<String> {
        Ok("test".into())
    }
    fn capabilities(&self) -> controller::Result<Vec<String>> {
        Ok(vec!["message".into()])
    }
    fn advertised(&self) -> controller::Result<hostbase::hostops::Capabilities> {
        unreachable!("no fleet is admitted here")
    }
    fn observe(&self, _: &hostbase::hostops::Observe) -> controller::Result<serde_json::Value> {
        unreachable!("no fleet is observed here")
    }
}
impl OperationDriver for Messaging {
    fn call(&self, o: &Operation) -> Result<OperationResult, DriverError> {
        Quiet.call(o)
    }
}
