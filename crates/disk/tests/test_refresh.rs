mod common;
use common::{decode, Node};
use multiplet_disk::disk_quota::Amount;
use std::sync::Arc;
use multiplet_disk::exports::system::atomic_json;
use serde_json::{json,Value};

#[test]
fn refresh_reads_status_after_clock_and_surfaces_growth_start_failure() {
    // Under a preloaded pthread_create that refuses while DISK_THREAD_FAULT is set.
    if std::env::var_os("THREAD_TEST_CHILD").is_none() {
        let temp = tempfile::tempdir().unwrap();
        let lib = temp.path().join("fault.so");
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/disk_fault.c");
        assert!(std::process::Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(&lib).arg(source).arg("-ldl").status().unwrap().success());
        let child = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "refresh_reads_status_after_clock_and_surfaces_growth_start_failure"])
            .env("LD_PRELOAD", lib).env("THREAD_TEST_CHILD", "1").status().unwrap();
        assert!(child.success());
        return;
    }
    let n = Node::new();
    n.quotas.save(&decode(json!({"fleets":{"f":{"state":"released","project":3,"work":n.root,"assigned":true,"applied":[0,0]}},"builds":{}}))).unwrap();
    for case in ["bad","clock","spawn"] {
        let path = n.quotas.root.join("status.json");
        // Null is an absent timestamp and loads. A non-number is corrupt and is left in place.
        atomic_json(&path, &json!({"at": if case == "bad" { json!("nope") } else { json!(0) }})).unwrap();
        let status = path.clone();
        n.quotas.set_clock(Arc::new(move || {
            if case == "clock" { atomic_json(&status,&json!({"at":1000,"clock_wrote":true})).unwrap(); }
            Amount::from_float(1000.0).unwrap()
        }));
        if case == "spawn" { std::env::set_var("DISK_THREAD_FAULT", "1"); }
        let got = n.quotas.refresh("f");
        std::env::remove_var("DISK_THREAD_FAULT");
        let status: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        match case {
            "bad" => {
                assert!(got.is_err());
                assert_eq!(status["at"], "nope");
            }
            "clock" => {
                assert!(got.unwrap().is_none());
                assert_eq!(status["clock_wrote"], true);
            }
            _ => {
                assert!(got.is_err());
                assert_eq!(status["ready"], true);
                assert_eq!(status["at"].as_f64(), Some(1000.));
            }
        }
    }
}

#[test]
fn integer_refresh_boundary() {
    let n = Node::new();
    n.quotas.save(&decode(json!({"fleets":{"f":{"state":"released","project":3,"work":n.root,"assigned":true,"applied":[0,0]}},"builds":{}}))).unwrap();
    let path = n.quotas.root.join("status.json");
    atomic_json(&path,&json!({"at": (1u64<<53)+1})).unwrap();
    n.quotas.set_clock(Arc::new(|| decode(json!((1i64<<53)+30))));
    assert!(n.quotas.refresh("f").unwrap().is_none());
    let status: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(status["at"].as_u64(), Some((1u64 << 53) + 1));
}
