//! What the run view's requests cost on a live run of realistic size.
mod support;

use multiplet_viewer::viewer::{respond, Query, Viewer};
use std::path::Path;
use std::time::Instant;
use support::Shape;

fn query(pairs: &[(&str, String)]) -> Query {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

fn ask(viewer: &Viewer, name: &str, q: &Query) -> (u16, Vec<u8>, f64) {
    let started = Instant::now();
    let r = respond(viewer, name, q, false).unwrap();
    (r.status, r.body, started.elapsed().as_secs_f64())
}

fn open(root: &Path) -> Viewer {
    let viewer = Viewer::open_live(root, vec![], None).unwrap();
    assert!(viewer.live.as_ref().unwrap().wait_ready(1800.0));
    viewer
}

/// The fleet map's text of one agent over one chunk, as fleet.js asks for it.
fn chunk_query(agent: &str, c: usize, chunks: usize) -> Query {
    let t0 = if c == 0 { -1e9 } else { c as f64 * 900.0 };
    let t1 = if c + 1 < chunks { (c + 1) as f64 * 900.0 } else { 1e12 };
    query(&[("agent", agent.into()), ("t0", t0.to_string()), ("t1", t1.to_string()), ("brief", "1".into())])
}

fn shape_from_env() -> Shape {
    let given = std::env::var("VIEW_COSTS_SHAPE").unwrap_or_else(|_| "27,800,9000,80,9".into());
    let v: Vec<f64> = given.split(',').map(|x| x.parse().unwrap()).collect();
    Shape { agents: v[0] as usize, calls: v[1] as usize, tool_bytes: v[2] as usize, reset_every: v[3] as usize, spacing: v[4], variety: false }
}

/// Measures the reads on a large generated run (``VIEW_COSTS_RUN``: its folder, generated
/// there when missing, ``VIEW_COSTS_SHAPE``: agents,calls,tool bytes,reset,spacing), then
/// while the run grows. Run with ``--ignored --nocapture`` in a release build.
#[test]
#[ignore]
fn measure_large_run() {
    let root = std::path::PathBuf::from(std::env::var("VIEW_COSTS_RUN").expect("VIEW_COSTS_RUN"));
    let shape = shape_from_env();
    if !root.join("agents/run.json").exists() {
        let started = Instant::now();
        support::write_run(&root, &shape);
        eprintln!("generated in {:.1} s", started.elapsed().as_secs_f64());
    }
    eprintln!("journals {:.0} MB, captures {:.0} MB", support::size_of(&root.join("agents")) as f64 / 1e6,
              support::size_of(&root.join("requests")) as f64 / 1e6);
    let started = Instant::now();
    let viewer = open(&root);
    eprintln!("opened (caught up) in {:.1} s", started.elapsed().as_secs_f64());
    let agent = support::name(5);
    let chunks = ((shape.calls as f64 * shape.spacing) / 900.0) as usize + 1;
    let (_, body, took) = ask(&viewer, "map/summary", &Query::new());
    eprintln!("map/summary: {} bytes {took:.3} s", body.len());
    for round in 0..2 {
        let mut worst: f64 = 0.0;
        let mut total = 0.0;
        for c in 0..chunks {
            let (status, body, took) = ask(&viewer, "map/transcript", &chunk_query(&agent, c, chunks));
            assert_eq!(status, 200);
            worst = worst.max(took);
            total += took;
            if c == 1 { eprintln!("  chunk {c}: {} bytes {took:.3} s", body.len()); }
        }
        eprintln!("transcript brief by chunk (round {round}): {chunks} chunks, mean {:.3} s, worst {worst:.3} s, read {} bytes so far", total / chunks as f64, viewer.live.as_ref().unwrap().transcript_bytes());
        for lo in [1usize, 301, 601] {
            let q = query(&[("agent", support::name(7 + round)), ("seq0", lo.to_string()), ("seq1", (lo + 59).to_string())]);
            let (status, body, took) = ask(&viewer, "map/transcript", &q);
            assert_eq!(status, 200);
            eprintln!("transcript seq {lo}..{} (round {round}): {} bytes {took:.3} s", lo + 59, body.len());
        }
    }
    // once every call is indexed (in the background), agents not asked before
    let run = viewer.live.as_ref().unwrap();
    let started = Instant::now();
    while run.indexed_calls() < shape.agents * shape.calls && started.elapsed().as_secs() < 1200 {
        // a page is open: it polls
        ask(&viewer, "live", &query(&[("since", "0".into()), ("wait", "0".into())]));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    eprintln!("indexed {} calls in {:.1} s", run.indexed_calls(), started.elapsed().as_secs_f64());
    let before = run.transcript_bytes();
    let (mut worst, mut total): (f64, f64) = (0.0, 0.0);
    for c in 0..chunks {
        let (_, _, took) = ask(&viewer, "map/transcript", &chunk_query(&support::name(11), c, chunks));
        worst = worst.max(took);
        total += took;
    }
    eprintln!("indexed: transcript brief by chunk: mean {:.4} s, worst {worst:.4} s, read {} bytes", total / chunks as f64, run.transcript_bytes() - before);
    for lo in [1usize, 301, 601] {
        let before = run.transcript_bytes();
        let q = query(&[("agent", support::name(12)), ("seq0", lo.to_string()), ("seq1", (lo + 59).to_string())]);
        let (_, body, took) = ask(&viewer, "map/transcript", &q);
        eprintln!("indexed: transcript seq {lo}..{}: {} bytes {took:.4} s, read {} bytes", lo + 59, body.len(), run.transcript_bytes() - before);
    }
    let (_, body, took) = ask(&viewer, "live", &query(&[("since", "0".into()), ("wait", "0".into())]));
    eprintln!("live wait=0: {} bytes {took:.3} s", body.len());
    // the run grows: one call per agent a second, the page polling and asking for texts
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            // after the calls already written (a run measured before has grown)
            let mut k = std::fs::read_dir(root.join("requests").join(support::folder(0))).unwrap().count() / 2;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let t = Instant::now();
                std::thread::scope(|w| for a in 0..shape.agents { let root = &root; w.spawn(move || support::write_calls(root, &shape, a, k, k + 1)); });
                k += 1;
                std::thread::sleep(std::time::Duration::from_secs_f64((1.0 - t.elapsed().as_secs_f64()).max(0.0)));
            }
        });
        let mut since = 0i64;
        let mut polls = vec![];
        let started = Instant::now();
        while started.elapsed().as_secs_f64() < 40.0 {
            let (_, body, took) = ask(&viewer, "live", &query(&[("since", since.to_string()), ("wait", "10".into())]));
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            since = v["version"].as_i64().unwrap();
            polls.push(took);
            if polls.len() % 5 == 0 {
                let (_, _, s_took) = ask(&viewer, "map/summary", &Query::new());
                let (_, b, t_took) = ask(&viewer, "map/transcript", &chunk_query(&support::name(polls.len() % shape.agents), chunks, chunks + 1));
                eprintln!("  growing: summary {s_took:.3} s, last chunk transcript {} bytes {t_took:.3} s", b.len());
            }
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        polls.sort_by(f64::total_cmp);
        eprintln!("live wait=10 while growing: {} polls, median {:.3} s, max {:.3} s", polls.len(), polls[polls.len() / 2], polls[polls.len() - 1]);
    });
    viewer.close();
}

/// Bytes read for a transcript page once its calls are indexed: what the calls added
/// (their new messages, their replies), not their whole prompts. Two runs whose calls add
/// the same but whose contexts grow 8 times longer read about the same.
#[test]
fn indexed_transcript_reads_what_the_calls_added() {
    let read = |reset_every: usize| {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("run");
        let shape = Shape { agents: 2, calls: 64, tool_bytes: 2000, reset_every, spacing: 60.0, variety: false };
        support::write_run(&root, &shape);
        let viewer = open(&root);
        let run = viewer.live.as_ref().unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        while run.indexed_calls() < shape.agents * shape.calls {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let captures = support::size_of(&root.join("requests"));
        let before = run.transcript_bytes();
        let agent = support::name(1);
        let (_, brief, _) = ask(&viewer, "map/transcript", &chunk_query(&agent, 1, 5));
        let (_, page, _) = ask(&viewer, "map/transcript", &query(&[("agent", agent), ("seq0", "33".into()), ("seq1", "62".into())]));
        let bytes = run.transcript_bytes() - before;
        viewer.close();
        (bytes, captures, brief.len() + page.len())
    };
    let (short, short_captures, short_answer) = read(4);
    let (long, long_captures, long_answer) = read(32);
    eprintln!("read {short} of {short_captures} bytes (answers {short_answer}); with 8x longer contexts {long} of {long_captures} (answers {long_answer})");
    assert!(long_captures > 3 * short_captures, "the long run's prompts are not longer");
    assert!((long as f64) < 2.0 * short as f64, "read {short} then {long} bytes: the read grows with the prompts");
    assert!((long as f64) < 0.1 * long_captures as f64);
}

/// A ``live`` poll answers from what the last pass published: its work does not grow with
/// the run (8 times the calls costs about the same).
#[test]
fn live_poll_work_does_not_grow_with_the_run() {
    let cost = |calls: usize| {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("run");
        support::write_run(&root, &Shape { agents: 4, calls, tool_bytes: 500, reset_every: 16, spacing: 30.0, variety: false });
        let viewer = open(&root);
        let q = query(&[("since", "0".into()), ("wait", "0".into())]);
        let started = Instant::now();
        for _ in 0..200 {
            assert_eq!(ask(&viewer, "live", &q).0, 200);
        }
        let took = started.elapsed().as_secs_f64();
        viewer.close();
        took
    };
    let (small, large) = (cost(40), cost(320));
    eprintln!("200 polls: {small:.4} s at 160 calls, {large:.4} s at 1,280 calls");
    assert!(large < 2.0 * small.max(0.02), "{small:.4} s then {large:.4} s");
}
