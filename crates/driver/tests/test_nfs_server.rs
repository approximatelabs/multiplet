//! Observer test for reporting a lost NFS supervisor process.
//!
//! The test writes the three files `observe` inspects for the supervisor:
//! `network/nfs/plan.json` (serve), `supervisor.json` (the supervisor's start-time
//! identity) and `stop` (nfs.stop: "the supervisor loop must not restart the server"). A
//! live supervisor is a real process (a `cat` this test started), a lost one the same
//! process after it ended: closed standard input, no signal.

mod common;

use common::group_a::*;
use common::*;
use driver::doc::Value;
use driver::system::{atomic_json, pid_identity, RealKernel};

#[test]
fn test_observation_reports_a_lost_supervisor() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/fleet");
    mkdirs(&work);
    let state = work.join("network/nfs");
    let request = dict(vec![("workspace", Value::String(s(&work))), ("spec", json(r#"{"spec": {"vms": [], "agents": []}}"#))]);
    let reported = || kinds(&observe(&world, &request)).contains(&"nfs-server-exited".to_string());
    assert!(!reported());
    // Start a fake supervisor process and record its identity.
    let supervisor = Idle::new();
    let identity = pid_identity(supervisor.pid()).expect("the supervisor's identity");
    atomic_json(&state.join("plan.json"), &json(r#"{"mounts": []}"#)).unwrap();
    atomic_json(&state.join("supervisor.json"), &identity).unwrap();
    assert!(!reported());
    // Kill the supervisor and confirm it is no longer alive.
    drop(supervisor);
    assert!(!driver::system::alive(&RealKernel, &identity));
    assert!(reported());
    // Mark the NFS server stopped.
    write(&state.join("stop"), "");
    assert!(!reported());
}
