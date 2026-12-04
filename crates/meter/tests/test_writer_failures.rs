//! Effects log durability on I/O failures and replacement replay.

use multiplet_meter::{
    effects::{
        capture, fold,
        log::{self, EffectsLog},
        schema::{Effect, Frame},
    },
    execution_meter,
};
use std::sync::Arc;

#[test]
fn meter_durable_failures_and_large_cache_recovery() {
    let temp = tempfile::tempdir().unwrap();
    if std::env::var_os("METER_FAULT_CHILD").is_none() {
        let lib = temp.path().join("fault.so");
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/writer_fault.c");
        assert!(std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&lib)
            .arg(source)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "meter_durable_failures_and_large_cache_recovery"])
            .env("LD_PRELOAD", lib)
            .env("METER_FAULT_CHILD", "1")
            .status()
            .unwrap()
            .success());
        return;
    }

    for (name, expected_next_seq) in [
        ("write", 2i64),
        ("ftruncate", 2i64),
        ("fdatasync", 3i64),
        ("fsync", 3i64),
    ] {
        let root = temp.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let path = root.join("effects.log");
        if name == "ftruncate" {
            std::fs::write(&path, b"torn").unwrap();
        }
        log::use_clock(&path, "test", Arc::new(|| 77));
        log::use_wall(&path, Arc::new(|| 1.));
        let writer = EffectsLog::new(&path, true);
        std::env::set_var("METER_WRITE_FAULT", name);
        let err = writer.append(&[Effect::Heartbeat]).unwrap_err();
        std::env::remove_var("METER_WRITE_FAULT");
        assert_eq!(err.errno, Some(libc::EIO), "{name}");
        let next_seq = writer.append(&[Effect::Heartbeat]).unwrap();
        assert_eq!(next_seq, expected_next_seq.into(), "{name}");
        assert_eq!(fold::replay(&path).unwrap().seq, expected_next_seq.into(), "{name}");
    }

    // Large log (> 1 MiB) persists its cached fold projection on disk.
    let log = capture::log_path(temp.path());
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let line = log::encode_line(&Frame {
        seq: 1.into(),
        boot: "x".repeat(1000),
        mono_ns: 0.into(),
        wall: 1.,
        effects: vec![Effect::Heartbeat],
        v: 1.into(),
    })
    .unwrap();
    let copies = 1 + (1 << 20) / line.len();
    let expected_bytes = line.len() * copies;
    std::fs::write(&log, line.repeat(copies)).unwrap();
    let p = execution_meter::projection(temp.path()).unwrap().snapshot();
    assert_eq!(p.offset, expected_bytes.into());
    assert_eq!(
        std::fs::read(temp.path().join("projections/usage-fold.json")).unwrap(),
        fold::encode(&fold::replay(&log).unwrap())
    );
}

#[test]
fn folder_replays_replaced_effects_log_from_the_start() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("effects.log");
    let replacement = temp.path().join("effects.tmp");
    let line = |seq: u64, boot: &str| {
        log::encode_line(&Frame {
            seq: seq.into(),
            boot: boot.into(),
            mono_ns: seq.into(),
            wall: seq as f64,
            effects: vec![Effect::Heartbeat],
            v: 1.into(),
        })
        .unwrap()
    };
    std::fs::write(&path, [line(1, "removed"), line(2, "surviving")].concat()).unwrap();
    let mut folder = fold::Folder::new(&path, None).unwrap();
    let live = folder.catch_up().unwrap();
    assert_eq!(live.snapshot().seq, 2.into());

    std::fs::write(
        &replacement,
        [line(2, "surviving"), line(3, "surviving"), line(4, "surviving")].concat(),
    )
    .unwrap();
    std::fs::rename(&replacement, &path).unwrap();

    folder.catch_up().unwrap();
    let actual = live.snapshot();
    assert_eq!(actual.seq, 4.into());
    assert_eq!(fold::encode(&actual), fold::encode(&fold::replay(&path).unwrap()));
}
