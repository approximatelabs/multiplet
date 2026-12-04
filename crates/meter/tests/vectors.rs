//! Native Rust guards for durable log fold/cache, frame validation,
//! and authority gate enforcement.

mod common;

use common::{Json, World};
use serde_json::json;
use multiplet_meter::authority::{self, Permission};
use multiplet_meter::effects::log::{self as effects_log, EffectsLog};
use multiplet_meter::effects::schema::{AgentRef, Effect, Frame, VmUnit};
use multiplet_meter::effects::fold;
use multiplet_meter::execution_meter;
use std::sync::{Arc, Mutex};

/// The check's scope for an effect on the whole fleet at a fixed time.
fn at(now: f64) -> authority::Scope {
    authority::Scope { now: Some(now), ..Default::default() }
}

#[test]
fn fold_replay_and_incremental_cache_match_raw_log() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("effects.log");
    let cache = tmp.path().join("cache.json");

    let mono = Arc::new(Mutex::new(10_000_000_000i128));
    let m = mono.clone();
    effects_log::use_clock(&path, "boot-1", Arc::new(move || *m.lock().unwrap()));
    effects_log::use_wall(&path, Arc::new(|| common::WALL0));

    let log = EffectsLog::new(&path, true);
    let vm = VmUnit {
        id: "vm-0".into(),
        cpu_units: 100.into(),
        memory_mib: 2048.into(),
    };
    log.append(&[
        Effect::VmStarted {
            fleet: "projects/f".into(),
            counter: "u:u1".into(),
            vms: vec![vm],
            uid: Some("u1".into()),
        },
        Effect::HarnessStarted {
            fleet: "projects/f".into(),
            counter: "u:u1".into(),
            agents: vec![AgentRef::new("agent-0", "vm-0")],
            uid: Some("u1".into()),
        },
    ])
    .unwrap();

    // 10s not ready (Multiplet time), then 25s ready (billable time).
    *mono.lock().unwrap() += 10_000_000_000;
    log.append(&[Effect::Ready {
        fleet: "projects/f".into(),
        counter: "u:u1".into(),
        ready: true,
    }])
    .unwrap();

    *mono.lock().unwrap() += 25_000_000_000;
    log.append(&[
        Effect::HarnessExited {
            fleet: "projects/f".into(),
            counter: "u:u1".into(),
            cause: "stopped".into(),
        },
        Effect::VmExited {
            fleet: "projects/f".into(),
            counter: "u:u1".into(),
            vms: vec!["vm-0".into()],
            cause: "stopped".into(),
        },
    ])
    .unwrap();

    let replayed = fold::replay(&path).unwrap();
    assert_eq!(fold::decode(&fold::encode(&replayed)).unwrap(), replayed);

    let usage = fold::usage(&replayed, "projects/f#u:u1", "boot-1", 45_000_000_000i64).unwrap();
    assert_eq!(usage.active_ns, 35_000_000_000i64.into());
    assert_eq!(usage.multiplet_ns, 10_000_000_000i64.into());
    assert_eq!(usage.billable_ns(), 25_000_000_000i64.into());
    assert!(!usage.running);

    // Incremental folding with cache reload matches full replay byte-for-byte.
    let raw = std::fs::read_to_string(&path).unwrap();
    let partial = tmp.path().join("partial.log");
    std::fs::write(&partial, b"").unwrap();
    for line in raw.split_inclusive('\n') {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&partial)
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
        let mut folder = fold::Folder::new(&partial, Some(&cache)).unwrap();
        folder.catch_up().unwrap();
        folder.save().unwrap();
    }
    let mut folder = fold::Folder::new(&partial, Some(&cache)).unwrap();
    assert_eq!(
        fold::encode(&folder.catch_up().unwrap().snapshot()),
        fold::encode(&replayed)
    );
}

#[test]
fn torn_log_tail_is_repaired_on_next_append() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("effects.log");
    effects_log::use_clock(&path, "boot-z", Arc::new(|| 77));
    effects_log::use_wall(&path, Arc::new(|| common::WALL0));

    let valid = effects_log::encode_line(&Frame {
        seq: 1.into(),
        boot: "boot-z".into(),
        mono_ns: 77.into(),
        wall: common::WALL0,
        effects: vec![Effect::Boot],
        v: 1.into(),
    })
    .unwrap();
    let mut damaged = valid.clone();
    damaged.extend_from_slice(b"deadbeef {\"seq\":2,\"torn");
    std::fs::write(&path, &damaged).unwrap();

    // Replay ignores the torn tail; writer truncates and appends cleanly.
    assert_eq!(fold::replay(&path).unwrap().seq, 1.into());
    let writer = EffectsLog::new(&path, true);
    let seq = writer.append(&[Effect::Heartbeat]).unwrap();
    assert_eq!(seq, 2.into());
    let stats = writer.stats();
    assert_eq!(stats.repairs, 1);
    assert_eq!(stats.repaired_bytes, b"deadbeef {\"seq\":2,\"torn".len() as u64);
    assert_eq!(fold::replay(&path).unwrap().seq, 2.into());
}

#[test]
fn frame_decode_rejects_bad_crc_and_malformed_frames() {
    let valid = effects_log::encode_line(&Frame {
        seq: 1.into(),
        boot: "b".into(),
        mono_ns: 2.into(),
        wall: 1.0,
        effects: vec![Effect::Heartbeat],
        v: 1.into(),
    })
    .unwrap();
    let line = valid.strip_suffix(b"\n").unwrap();
    assert!(effects_log::decode_line(line).is_some());

    // Tampered CRC.
    let mut bad_crc = line.to_vec();
    bad_crc[0] = if bad_crc[0] == b'0' { b'1' } else { b'0' };
    assert!(effects_log::decode_line(&bad_crc).is_none());

    // Truncated / non-JSON / non-finite numbers.
    assert!(effects_log::decode_line(b"00000000 {broken").is_none());
    assert!(effects_log::decode_line(b"00000000 {\"seq\":1,\"boot\":\"b\",\"mono_ns\":0,\"wall\":NaN,\"effects\":[],\"v\":1}").is_none());
}

#[test]
fn authority_gate_enforces_permission_constraints_and_deadline() {
    let mut world = World::new(true);
    let work = world.work("f");
    let work_str = work.to_string_lossy().into_owned();

    // Held projection updates in place when new log frames arrive.
    let held = execution_meter::projection(&world.root).unwrap();
    EffectsLog::new(&world.log("f"), false)
        .append(&[Effect::Heartbeat])
        .unwrap();
    let current = execution_meter::projection(&world.root).unwrap();
    assert!(Arc::ptr_eq(&held, &current));
    assert_eq!(current.snapshot().seq, 2.into());

    let perm = |epoch: u64, uid: &str| Permission { epoch, generation: 1, version: 1, uid: uid.into(), workspace: work.clone(), layout_digest: None };
    let snap = |effective: &str, requested: &str, constraints: Json, budget: Json| {
        json!({"budget": budget, "constraints": constraints, "effective": effective, "epoch": 1, "generation": 1, "mode": "managed",
               "requested": requested, "sequence": 1, "uid": "u", "version": 1, "workspace": work_str})
    };

    // Valid managed start allowed; missing/revoked/wrong-uid permission rejected.
    world.write_raw_authority(&work, &snap("running", "running", json!([]), json!({})));
    assert!(authority::check(&work, "start", Some(&perm(1, "u")), &at(10.)).unwrap().is_some());
    assert_eq!(authority::check(&work, "start", None, &at(10.)).unwrap_err().class(), "PermissionStale");
    assert_eq!(authority::check(&work, "start", Some(&perm(2, "u")), &at(10.)).unwrap_err().class(), "PermissionStale");
    assert_eq!(authority::check(&work, "start", Some(&perm(1, "other")), &at(10.)).unwrap_err().class(), "PermissionStale");

    // Mismatched effective/requested rejected.
    world.write_raw_authority(&work, &snap("stopped", "running", json!([]), json!({})));
    assert_eq!(authority::check(&work, "start", Some(&perm(1, "u")), &at(10.)).unwrap_err().class(), "ControlError");

    // Active runtime constraint blocks harness with control_policy.
    let constraint: Json = serde_json::from_str(r#"[{"cause":"paused","clear_authority":"owner","created_at":null,"key":"k","latched":false,"owner":"owner","request_id":null,"scope":"runtime","version":1}]"#).unwrap();
    world.write_raw_authority(&work, &snap("running", "running", constraint, json!({})));
    let err = authority::check(&work, "harness", Some(&perm(1, "u")), &at(10.)).unwrap_err();
    assert_eq!((err.class(), err.cause.as_deref()), ("GateRefused", Some("control_policy")));

    // Expired deadline blocks start with authorization_exhausted.
    world.write_raw_authority(&work, &snap("running", "running", json!([]), json!({"deadline": 9})));
    let err = authority::check(&work, "start", Some(&perm(1, "u")), &at(10.)).unwrap_err();
    assert_eq!((err.class(), err.cause.as_deref()), ("GateRefused", Some("authorization_exhausted")));

    // Stopped fleet allows retire without permission.
    world.write_raw_authority(&work, &snap("stopped", "stopped", json!([]), json!({})));
    assert!(authority::check(&work, "retire", None, &at(10.)).unwrap().is_some());

    // An effect on one VM, or for one agent on it: the VM must be a member, no constraint
    // may hold that VM, and the agent must be bound to it. The same rules whoever asks
    // (the node's callers and the resource governor's grow decide through this one check).
    let on = |vm: &str, agent: Option<&str>| authority::Scope { vm: Some(vm.into()), agent: agent.map(str::to_owned), now: Some(10.) };
    let mut members = snap("running", "running", json!([]), json!({}));
    members["vms"] = json!(["vm-0", "vm-1"]);
    members["bindings"] = json!({"amy": "vm-0", "zed": null});
    world.write_raw_authority(&work, &members);
    assert!(authority::check(&work, "grow", Some(&perm(1, "u")), &on("vm-0", None)).unwrap().is_some());
    assert!(authority::check(&work, "exec", Some(&perm(1, "u")), &on("vm-0", Some("amy"))).unwrap().is_some());
    let err = authority::check(&work, "grow", Some(&perm(1, "u")), &on("vm-9", None)).unwrap_err();
    assert_eq!((err.class(), err.message.as_str()), ("PermissionStale", "VM membership was revoked"));
    let err = authority::check(&work, "exec", Some(&perm(1, "u")), &on("vm-1", Some("amy"))).unwrap_err();
    assert_eq!((err.class(), err.message.as_str()), ("PermissionStale", "agent binding was revoked"));
    let err = authority::check(&work, "exec", Some(&perm(1, "u")), &on("vm-0", Some("zed"))).unwrap_err();
    assert_eq!(err.message, "agent binding was revoked", "zed is bound to no VM");
    members["constraints"] = serde_json::from_str(r#"[{"cause":"paused","key":"k","latched":false,"owner":"owner","scope":"vm:vm-0"}]"#).unwrap();
    world.write_raw_authority(&work, &members);
    let err = authority::check(&work, "grow", Some(&perm(1, "u")), &on("vm-0", None)).unwrap_err();
    assert_eq!((err.class(), err.cause.as_deref()), ("GateRefused", Some("control_policy")), "a constraint holds that VM");
    assert!(authority::check(&work, "grow", Some(&perm(1, "u")), &on("vm-1", None)).unwrap().is_some(), "and no other");
    assert!(authority::check(&work, "stop", Some(&perm(1, "u")), &on("vm-0", None)).unwrap().is_some(), "a cleanup is always allowed");

}

/// Persisted shapes the controller and the host actually write: an unbound agent's
/// binding is null; a snapshot without constraints and a constraint with a null version
/// are refused (fail closed).
#[test]
fn persisted_authority_fixtures() {
    let mut world = World::new(true);
    let work = world.work("f");
    let perm = Permission { epoch: 1, generation: 1, version: 1, uid: "u".into(), workspace: work.clone(), layout_digest: None };
    let snap = || json!({"version": 1, "mode": "managed", "epoch": 1, "sequence": 1, "generation": 1, "uid": "u", "workspace": work,
        "requested": "running", "effective": "running", "constraints": [], "vms": ["vm-0"],
        "bindings": {"agent-0": "vm-0", "agent-1": null}, "budget": {}});

    world.write_raw_authority(&work, &snap());
    let read = authority::read(&work).unwrap().unwrap();
    assert_eq!(read.bindings.get("agent-1"), Some(&None));
    assert!(authority::check(&work, "start", Some(&perm), &at(10.)).unwrap().is_some());

    let mut missing = snap();
    missing.as_object_mut().unwrap().remove("constraints");
    world.write_raw_authority(&work, &missing);
    assert_eq!(authority::check(&work, "start", Some(&perm), &at(10.)).unwrap_err().class(), "ControlError");

    let mut null_version = snap();
    null_version["constraints"] = json!([{"key": "k", "owner": "o", "cause": "c", "scope": "runtime", "latched": false, "version": null}]);
    world.write_raw_authority(&work, &null_version);
    assert_eq!(authority::check(&work, "start", Some(&perm), &at(10.)).unwrap_err().class(), "ControlError");
}

#[test]
fn cpu_amounts_parse_exactly_and_refuse_overflow() {
    use multiplet_meter::effects::capture::cpu_units;
    assert_eq!(cpu_units("v", "+1.5").unwrap(), 150.into());
    assert_eq!(cpu_units("v", "0.001").unwrap(), 1.into());
    assert!(cpu_units("v", "++1").is_err());
    assert!(cpu_units("v", "1e2147483647").is_err());
    assert!(cpu_units("v", "1e-2147483648").is_err());
}
