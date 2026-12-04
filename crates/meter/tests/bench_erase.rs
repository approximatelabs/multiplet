//! Delete time on a node with a large effects history (docs/deletion.md). Ignored by
//! default; run with `ERASE_BENCH_MB=2600 cargo test --release -p multiplet-meter --test
//! bench_erase -- --ignored --nocapture` (`ERASE_BENCH_DIR` for the scratch directory).
//!
//! The synthetic history is the shared log of an earlier release: frames of resource
//! samples for 20 running fleets of 300 and their model calls. It is split once (the
//! upgrade), then one fleet is erased, and the other fleets' fold is caught up after it.

use multiplet_meter::effects::{
    capture, fleets,
    log::encode_line,
    schema::{Effect, Frame, ModelCall, VmResourceSample},
};
use std::io::Write;
use std::time::Instant;

const FLEETS: usize = 300;

fn fleet(n: usize) -> String {
    format!("01900000-0000-7000-8000-{n:012x}")
}

/// Write a shared log of about `mb` MB under `root`; returns its frames.
pub fn synthetic(root: &std::path::Path, mb: usize) -> usize {
    let path = capture::log_path(root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&path).unwrap());
    let (mut written, mut seq) = (0usize, 0u64);
    while written < mb << 20 {
        seq += 1;
        let running: Vec<usize> = (0..20).map(|k| (seq as usize / 5000 * 7 + k * 13) % FLEETS).collect();
        let mut effects = vec![Effect::ResourceSampleBatch {
            samples: running.iter().map(|n| VmResourceSample {
                cpu_usage_ns: Some(seq * 1_000_000), memory_rss_bytes: Some(512 << 20),
                ..VmResourceSample::new(&format!("projects/{}", fleet(*n)), "box")
            }).collect(),
            ticks: vec![],
        }];
        effects.extend(running.iter().take(3).map(|n| Effect::ModelCall(ModelCall {
            fleet: format!("projects/{}", fleet(*n)), agent: "agent".into(), request_id: format!("r{seq}"), mark_ns: seq,
            model: "default".into(), usage: true, input_tokens: 1000, output_tokens: 100, latency_ns: 1_000_000, ..ModelCall::default()
        })));
        let line = encode_line(&Frame { seq: seq.into(), boot: "bench".into(), mono_ns: (seq * 1_000_000_000).into(), wall: seq as f64, effects, v: 1.into() }).unwrap();
        out.write_all(&line).unwrap();
        written += line.len();
    }
    out.flush().unwrap();
    seq as usize
}

#[test]
#[ignore]
fn erase_one_fleet_on_a_large_node() {
    let mb: usize = std::env::var("ERASE_BENCH_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(256);
    let base = std::env::var("ERASE_BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    let tmp = tempfile::tempdir_in(base).unwrap();
    let root = tmp.path();
    let t = Instant::now();
    let frames = synthetic(root, mb);
    let size = std::fs::metadata(capture::log_path(root)).unwrap().len();
    eprintln!("synthetic shared log: {frames} frames, {:.2} GB in {:.1} s", size as f64 / 1e9, t.elapsed().as_secs_f64());
    multiplet_meter::effects::log::use_clock(&capture::log_path(root), "bench", std::sync::Arc::new(|| 0));

    // The earlier release keeps a saved fold of its shared log; the split cuts it per fleet.
    let t = Instant::now();
    let mut saved = multiplet_meter::effects::fold::Folder::new(&capture::log_path(root), Some(&root.join(fleets::NODE_FOLD))).unwrap();
    saved.catch_up().unwrap();
    saved.save().unwrap();
    eprintln!("the earlier release's full fold (for scale): {:.2} s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    assert!(fleets::split(root).unwrap());
    eprintln!("split once (upgrade): {:.2} s", t.elapsed().as_secs_f64());
    let t = Instant::now();
    let before = multiplet_meter::execution_meter::projection(root).unwrap().snapshot();
    eprintln!("first node fold after the split (from the cut saved folds): {:.3} s, {} counters", t.elapsed().as_secs_f64(), before.works.len());

    let gone = fleet(7);
    let t = Instant::now();
    let preview = fleets::erase(root, &gone, true).unwrap();
    let previewed = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let erased = fleets::erase(root, &gone, false).unwrap();
    let took = t.elapsed().as_secs_f64();
    assert_eq!(preview, erased);
    eprintln!("erase one fleet: preview {previewed:.3} s, erase {took:.3} s ({} records, {:.1} MB)", erased.0, erased.1 as f64 / 1e6);
    let t = Instant::now();
    let after = multiplet_meter::execution_meter::projection(root).unwrap().snapshot();
    eprintln!("node fold after the erase: {:.3} s", t.elapsed().as_secs_f64());
    assert!(!after.works.contains_key(&format!("projects/{gone}")));
    assert_eq!(after.works.len() + 1, before.works.len());
    assert!(!fleets::dir(root, &gone).exists());
}
