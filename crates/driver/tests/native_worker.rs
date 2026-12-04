//! One executable serves as both the dispatch caller and the native --work entry.
mod common;
use common::{group_d::sample_request, World};
use driver::doc::DocExt as _;
use driver::{dispatch, driver::RealOs, system};
use std::sync::Arc;

fn main() {
    let argv: Vec<_> = std::env::args_os().collect();
    let world = World::new();
    let mut deps = world.deps();
    deps.os = Arc::new(RealOs::default());
    if argv.get(2).is_some_and(|v| v == "--work") {
        let config = system::read(std::path::Path::new(&argv[1])).unwrap().unwrap_or(serde_json::Value::Null);
        let host = driver::host::Host::new(config, deps.clone()).unwrap();
        let job = std::path::Path::new(&argv[3]);
        let request = system::read(&job.join("request.json")).unwrap().unwrap_or(serde_json::Value::Null);
        dispatch::work(&host, job, &request).unwrap();
        return;
    }
    dispatch_enters_native_worker(&world, &deps);
}

fn dispatch_enters_native_worker(world: &World, deps: &driver::seam::Deps) {
    let root = world.root().join("native-worker");
    std::fs::create_dir(&root).unwrap();
    let config = root.join("platform.json");
    system::atomic_json(&config, &serde_json::json!({
        "hostRoot" : serde_json::json!(root.join("host").as_path()),
        "controlRoot" : serde_json::json!(root.as_path()),
    })).unwrap();
    let request = sample_request(vec![("workspace", serde_json::json!(world.root().join("projects/other").as_path()))]);
    // dispatch's host, waiting for the worker's result for up to a minute rather than the
    // configured second: the worker is this test executable started again, which on a loaded
    // machine took longer than a second to answer, and the answer was then "pending". The wait
    // ends when the worker does.
    let mut host = driver::host::Host::new(system::read_platform(&config).unwrap().unwrap(), deps.clone()).unwrap();
    host.tunables.quick_result_s = 60.;
    let result = dispatch::dispatch_with(&host, &request, &config, &std::env::current_exe().unwrap()).unwrap();
    assert_eq!(
        result.item("execution_receipt").unwrap().item("effect").unwrap(),
        &serde_json::json!({
            "code" : "provider_failure",
            "error" : "workspace must be inside the configured project root",
            "operation_id" : "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        })
    );
    let job = root.join("host/jobs").join(request.item("operation_id").unwrap().str());
    let failed = job
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().as_encoded_bytes().starts_with(b"failure-"))
        .unwrap();
    assert_eq!(system::read(&failed).unwrap(), Some(result));
    // The worker's identity is recorded after the spawn; a worker that already finished (this
    // one fails at once) leaves null there, which is fine once its result is final.
    let identity = system::read(&job.join("process.json")).unwrap().unwrap();
    assert!(identity.is_none() || identity.item("pid").unwrap().as_i64().unwrap() > 0);
}
