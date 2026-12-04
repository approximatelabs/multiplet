//! Usage ingestion and sampling windows: no lost or doubled calls, no billing drift from
//! overhead spans, and bounded volume. Each workspace here is its own node root (no `projects/`
//! above it), so its fleet key is `.`.

use multiplet_meter::effects::schema::{Effect, OverheadSpan, VmResourceSample, VmUnit};
use multiplet_meter::effects::{fold, ingest, log};
use multiplet_meter::execution_meter::{clear_cache, projection};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

fn capture(work: &Path, rid: &str, status: u16, tokens: u64) {
    let dir = work.join("requests/a");
    std::fs::create_dir_all(&dir).unwrap();
    let body = format!(r#"{{"agent":"a","data":{{"seconds":1.0,"result":{{"Ok":[{status},{{"usage":{{"prompt_tokens":{tokens},"completion_tokens":1}}}}]}}}}}}"#);
    let tmp = dir.join(format!(".{rid}.tmp"));
    std::fs::write(&tmp, body).unwrap();
    std::fs::rename(&tmp, dir.join(format!("{rid}.response.json"))).unwrap();
}

fn calls(work: &Path) -> Vec<(String, u64, Option<i64>)> {
    ingest::model_calls(work, work, None, 1000).unwrap().0.into_iter().map(|c| (c.request_id, c.input_tokens, c.status)).collect()
}

#[test]
fn a_failed_append_loses_no_call_and_a_rewritten_capture_is_a_second_attempt() {
    let d = tempfile::tempdir().unwrap();
    let work = d.path();
    capture(work, "r1", 400, 10);
    // The log cannot be written (its directory is a file): nothing is remembered as read.
    std::fs::write(work.join("effects"), "").unwrap();
    assert!(ingest::ingest_workspace(work, work, true).is_err());
    std::fs::remove_file(work.join("effects")).unwrap();
    clear_cache(work);
    assert_eq!(ingest::ingest_workspace(work, work, true).unwrap(), 1);
    assert_eq!(ingest::ingest_workspace(work, work, true).unwrap(), 0, "taken once");
    // The harness resends a refused session under the same id and rewrites the capture.
    std::thread::sleep(std::time::Duration::from_millis(20));
    capture(work, "r1", 200, 30);
    assert_eq!(ingest::ingest_workspace(work, work, true).unwrap(), 1);
    assert_eq!(calls(work), [("r1".into(), 10, Some(400)), ("r1".into(), 30, Some(200))]);
    let p = projection(work).unwrap().snapshot();
    let a = &p.works["."].agents["a"];
    assert_eq!((a.calls.calls, a.calls.input_tokens, a.calls.errors), (2, 40, 1));
}

#[test]
fn a_trace_truncated_in_place_is_read_again() {
    let d = tempfile::tempdir().unwrap();
    let work = d.path();
    let trace = work.join("agents/a/trace.jsonl");
    std::fs::create_dir_all(trace.parent().unwrap()).unwrap();
    let tool = r#"{"t":"tool","tool":"shell","ms":5}"#;
    std::fs::write(&trace, format!("{tool}\n{tool}\n{tool}\n")).unwrap();
    ingest::ingest_workspace(work, work, false).unwrap();
    // Truncated in place (same inode), then one new line.
    std::fs::OpenOptions::new().write(true).truncate(true).open(&trace).unwrap();
    std::fs::write(&trace, format!("{tool}\n")).unwrap();
    assert_eq!(ingest::ingest_workspace(work, work, false).unwrap(), 1);
    assert_eq!(ingest::ingest_workspace(work, work, false).unwrap(), 0, "and not again every tick");
    let p = projection(work).unwrap().snapshot();
    assert_eq!(p.works["."].agents["a"].tools["shell"].calls, 4);
    assert_eq!(p.ignored, 0.into());
}

#[test]
fn a_span_between_a_start_and_its_retraction_charges_nothing() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("effects/effects.log");
    let now = Arc::new(AtomicI64::new(1_000_000_000));
    let clock = now.clone();
    log::use_clock(&path, "boot", Arc::new(move || clock.load(Ordering::SeqCst) as i128));
    let l = log::EffectsLog::for_path(&path, false);
    let vm = VmUnit { id: "v".into(), cpu_units: 100.into(), memory_mib: 256.into() };
    l.append(&[Effect::VmStarted { fleet: ".".into(), counter: "u:x".into(), vms: vec![vm], uid: Some("x".into()) }]).unwrap();
    now.fetch_add(5_000_000_000, Ordering::SeqCst);
    l.append(&[Effect::OverheadSpan(OverheadSpan { fleet: ".".into(), kind: "reclaim_kill".into(), duration_ns: 1_000_000_000, vm: None })]).unwrap();
    now.fetch_add(5_000_000_000, Ordering::SeqCst);
    l.append(&[Effect::VmExited { fleet: ".".into(), counter: "u:x".into(), vms: vec!["v".into()], cause: "never_ran".into() }]).unwrap();
    let p = fold::replay(&path).unwrap();
    assert_eq!(p.fleets[".#u:x"].active_ns, 0.into(), "a retracted start is not billed, whatever span fell inside it");
}

#[test]
fn a_retried_stop_records_once_and_samples_are_summarized_per_window() {
    let d = tempfile::tempdir().unwrap();
    let work = d.path();
    let stop = || ingest::record_lifecycle(work, work, "stop", "requested", Some("op".into()), 1_000, Vec::new()).unwrap();
    stop();
    stop();
    // Two ticks of one VM in one window: one record with the peak, sum and count.
    let mut window = ingest::SampleWindow::default();
    let tick = |rss: u64| vec![VmResourceSample { cpu_usage_ns: Some(rss), memory_rss_bytes: Some(rss << 20), ..VmResourceSample::new(".", "v") }];
    window.add(tick(100));
    window.add(tick(300));
    assert!(window.take_due().is_none(), "not before the window ends");
    let mut config = multiplet_config::Config::default();
    config.usage.sample_window_s = 5.0;
    config.usage.frame_records = 16;
    multiplet_config::set_thread(Arc::new(config));
    std::thread::sleep(std::time::Duration::from_secs(5));
    let batch = window.take_due().expect("due");
    // A backlog bigger than a frame is several appends.
    let many: Vec<_> = (0..40).map(|i| Effect::OverheadSpan(OverheadSpan { fleet: ".".into(), kind: format!("k{i}"), duration_ns: 1, vm: None })).collect();
    ingest::append(work, &[batch]).unwrap();
    let before = log::read(&work.join("effects/effects.log"), 0).count();
    ingest::append(work, &many).unwrap();
    assert_eq!(log::read(&work.join("effects/effects.log"), 0).count() - before, 3);
    let p = projection(work).unwrap().snapshot();
    let w = &p.works["."];
    assert_eq!(w.lifecycle_counts["stop:requested"], 1);
    let v = &w.vms["v"];
    assert_eq!((v.samples, v.rss_bytes_max, v.rss_mib_sum, v.rss_bytes_last), (2, 300 << 20, 400, 300 << 20));
    assert_eq!((w.ticks, w.memory_mib_tick_sum, w.memory_bytes_max), (2, 400, 300 << 20));
}

/// A sample batch larger than a frame splits between fleets, each part with its fleets'
/// ticks, so no fleet gets a partial one-tick memory entry.
#[test]
fn a_split_sample_batch_keeps_each_fleets_ticks() {
    use multiplet_meter::effects::schema::FleetTicks;
    let d = tempfile::tempdir().unwrap();
    let work = d.path();
    let mut config = multiplet_config::Config::default();
    config.usage.frame_records = 16;
    multiplet_config::set_thread(Arc::new(config));
    let vms = |fleet: &str| (0..10).map(|i| VmResourceSample { memory_rss_bytes: Some(1 << 20), ..VmResourceSample::new(fleet, &format!("v{i}")) }).collect::<Vec<_>>();
    let ticks = |fleet: &str| FleetTicks { fleet: fleet.into(), ticks: 3, memory_mib_sum: 30, memory_bytes_max: 10 << 20 };
    let batch = Effect::ResourceSampleBatch { samples: [vms("."), vms("other")].concat(), ticks: vec![ticks("."), ticks("other")] };
    ingest::append(work, &[batch]).unwrap();
    assert_eq!(log::read(&work.join("effects/effects.log"), 0).count(), 3, "boot, then one frame per fleet");
    let p = projection(work).unwrap().snapshot();
    for fleet in [".", "other"] {
        let w = &p.works[fleet];
        assert_eq!((w.ticks, w.memory_mib_tick_sum, w.memory_bytes_last), (3, 30, 10 << 20), "{fleet}");
    }
}

/// A layout migration undoing its appends on a node that never had a log: nothing to cut,
/// and no folder is made.
#[test]
fn cutting_back_a_log_that_does_not_exist_does_nothing() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("effects/effects.log");
    log::EffectsLog::for_path(&path, true).truncate(0).unwrap();
    assert!(!d.path().join("effects").exists());
}
