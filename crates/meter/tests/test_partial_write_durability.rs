//! Durability guards for partial log writes, short tail reads.

mod common;

use multiplet_meter::{
    effects::{
        fold,
        log::{self, EffectsLog},
        schema::Effect,
    },
};
use std::{path::Path, process::Command, sync::Arc};

#[test]
fn partial_write_and_short_tail_read() {
    let tmp = tempfile::tempdir().unwrap();
    if std::env::var_os("METER_FAULT_CHILD").is_none() {
        let lib = tmp.path().join("fault.so");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/writer_fault.c");
        assert!(Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&lib)
            .arg(src)
            .status()
            .unwrap()
            .success());
        assert!(Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "partial_write_and_short_tail_read"])
            .env("METER_FAULT_CHILD", "1")
            .env("LD_PRELOAD", lib)
            .status()
            .unwrap()
            .success());
        return;
    }

    // Partial write leaves a torn prefix; the next append repairs it and writes valid frames.
    let partial = tmp.path().join("partial_write");
    log::use_clock(&partial, "test", Arc::new(|| 77));
    log::use_wall(&partial, Arc::new(|| 1.));
    let writer = EffectsLog::new(&partial, true);
    std::env::set_var("METER_WRITE_FAULT", "partial_write");
    let err = writer.append(&[Effect::Heartbeat]).unwrap_err();
    std::env::remove_var("METER_WRITE_FAULT");
    assert_eq!(err.errno, Some(libc::EIO));
    let torn_len = std::fs::metadata(&partial).unwrap().len();
    assert!(torn_len > 0);
    let seq = writer.append(&[Effect::Heartbeat]).unwrap();
    assert_eq!(seq, 2.into());
    assert_eq!(writer.stats().repaired_bytes, torn_len);
    assert_eq!(fold::replay(&partial).unwrap().seq, 2.into());

    // Short pread during tail scan still recovers the existing log and appends cleanly.
    let short = tmp.path().join("short_pread");
    log::use_clock(&short, "test", Arc::new(|| 77));
    log::use_wall(&short, Arc::new(|| 1.));
    EffectsLog::new(&short, true)
        .append(&[Effect::Heartbeat])
        .unwrap();
    let writer = EffectsLog::new(&short, true);
    std::env::set_var("METER_WRITE_FAULT", "short_pread");
    let seq1 = writer.append(&[Effect::Heartbeat]).unwrap();
    std::env::remove_var("METER_WRITE_FAULT");
    assert_eq!(seq1, 2.into());
    let seq2 = writer.append(&[Effect::Heartbeat]).unwrap();
    assert_eq!(seq2, 3.into());
    assert_eq!(fold::replay(&short).unwrap().seq, 3.into());
}

