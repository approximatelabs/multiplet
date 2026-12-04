//! The effects log under concurrent writers in separate processes and writers killed
//! mid-append, underneath a long-lived fold; a file replaced under the same inode
//! number must not leave a fold (or a writer) continuing from an offset of the old file.

use multiplet_meter::effects::{
    capture, fold,
    log::{self, EffectsLog},
    schema::Effect,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ROLE: &str = "EFFECTS_STRESS_ROLE";
/// What a tearer leaves: half a line, no newline.
const TORN: &[u8] = b"0badf00d {\"seq\":99999999,\"boot\":\"torn";

fn reserved(uid: &str) -> Effect {
    Effect::Reserved(multiplet_meter::effects::schema::Reserved {
        uid: uid.to_string(), generation: 1.into(), slot: None, cpu: 1.0, memory_mib: 64.into(), vms: 1.into(), work: None,
    })
}

fn released(uid: &str) -> Effect {
    Effect::Released { uid: uid.to_string() }
}

/// Every line of the log: (seq, released uids), asserting each verifies.
fn lines(path: &Path) -> Vec<(u64, Vec<String>)> {
    let data = std::fs::read(path).unwrap();
    assert!(data.is_empty() || data.ends_with(b"\n"), "the log ends with a whole line");
    data.split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| {
            let frame = log::decode_line(l).unwrap_or_else(|| panic!("a line that does not verify: {}", String::from_utf8_lossy(l)));
            let uids = frame.effects.iter().filter_map(|e| match e { Effect::Released { uid } => Some(uid.clone()), _ => None }).collect();
            (u64::try_from(frame.seq).unwrap(), uids)
        })
        .collect()
}

fn child(role: &str, root: &Path, args: &[String]) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "concurrent_writers_kills_and_rewrites_across_processes", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .env("EFFECTS_STRESS_ROOT", root)
        .env("EFFECTS_STRESS_ARGS", args.join(","))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// The acknowledgements a child printed (one uid per line, after `append` returned).
fn acks(mut c: Child) -> Vec<String> {
    let mut out = String::new();
    c.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    c.wait().unwrap();
    // The test harness prints "test <name> ... " before the first one, on its line.
    out.lines().filter_map(|l| l.rfind("ack ").map(|i| l[i + 4..].to_string())).collect()
}

fn run_child(role: &str) {
    let root = std::path::PathBuf::from(std::env::var("EFFECTS_STRESS_ROOT").unwrap());
    let args: Vec<String> = std::env::var("EFFECTS_STRESS_ARGS").unwrap().split(',').map(str::to_string).collect();
    let path = capture::log_path(&root);
    let mut stdout = std::io::stdout().lock();
    match role {
        // Append `n` frames, acknowledging each once `append` returned.
        "writer" => {
            let (id, n): (&str, usize) = (&args[0], args[1].parse().unwrap());
            let log = EffectsLog::for_path(&path, false);
            for i in 0..n {
                let uid = format!("{id}-{i}");
                log.append(&[released(&uid), Effect::Heartbeat]).unwrap();
                writeln!(stdout, "ack {uid}").unwrap();
                stdout.flush().unwrap();
            }
        }
        // A writer killed in the middle of its append: half a line under the lock.
        "tearer" => {
            let log = EffectsLog::for_path(&path, false);
            let lock = std::fs::OpenOptions::new().append(true).create(true).open(&log.lock_path).unwrap();
            assert_eq!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) }, 0);
            let mut file = std::fs::OpenOptions::new().append(true).custom_flags(libc::O_CLOEXEC).open(&path).unwrap();
            file.write_all(TORN).unwrap();
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        }
        other => panic!("unknown role {other}"),
    }
}

#[test]
fn concurrent_writers_kills_and_rewrites_across_processes() {
    if let Ok(role) = std::env::var(ROLE) {
        return run_child(&role);
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = capture::log_path(root);
    let seed = EffectsLog::for_path(&path, false);
    for k in 0..12 {
        seed.append(&[released(&format!("seed-{k}")), Effect::Heartbeat]).unwrap();
    }
    let mut folder = fold::Folder::new(&path, None).unwrap();
    folder.catch_up().unwrap();

    let mut acked = BTreeSet::new();
    let mut tears = 0;
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    let mut next = |bound: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % bound
    };
    for round in 0..6 {
        let mut children: Vec<(bool, Child)> = (0..6).map(|w| (true, child("writer", root, &[format!("r{round}w{w}"), "150".into()]))).collect();
        let started = Instant::now();
        let mut killed = 0;
        let mut torn_this_round = false;
        while children.iter_mut().any(|(_, c)| c.try_wait().unwrap().is_none()) && started.elapsed() < Duration::from_secs(60) {
            // The long-lived fold (the node service's) keeps up the whole time.
            folder.catch_up().unwrap_or_else(|e| panic!("the fold refused the log: {e:?}"));
            // At least one tear a round: fast writers can finish in a few iterations.
            if !torn_this_round || next(4) == 0 {
                assert!(acks(child("tearer", root, &[])).is_empty());
                tears += 1;
                torn_this_round = true;
            }
            if killed < 2 && next(3) == 0 {
                let i = next(6) as usize;
                let _ = children[i].1.kill();
                killed += 1;
            }
            std::thread::sleep(Duration::from_millis(next(15)));
        }
        for (_, c) in children {
            acked.extend(acks(c));
        }
    }
    // A final append cuts a torn tail left by the last tear.
    EffectsLog::new(&path, false).append(&[Effect::Heartbeat]).unwrap();

    let all = lines(&path);
    let seqs: Vec<u64> = all.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>(), "one frame per sequence number, in order");
    let mut seen = BTreeMap::new();
    for uid in all.iter().flat_map(|(_, u)| u) {
        *seen.entry(uid.clone()).or_insert(0) += 1;
    }
    assert!(seen.values().all(|n| *n == 1), "no frame written twice");
    for uid in &acked {
        assert!(seen.contains_key(uid), "acknowledged append {uid} is in the log");
    }
    assert!(acked.len() > 1000, "the writers did their work ({} acknowledged)", acked.len());

    // Every torn tail a writer cut is kept. Count the torn bytes, not the cuts: two tears
    // with no append between them (the next round's writers not started yet) are one
    // torn tail, cut once.
    let quarantine = std::fs::read_to_string(log::quarantine_path(&path)).unwrap_or_default();
    assert!(quarantine.matches("# torn tail cut at offset").count() > 0, "the cuts are noted");
    let torn = quarantine.matches(std::str::from_utf8(TORN).unwrap()).count();
    assert!(tears > 0 && torn >= tears, "torn tails were cut and kept ({torn} of {tears})");

    // The fold that lived through it all agrees with a fold from scratch.
    let live = folder.catch_up().unwrap().snapshot();
    assert_eq!(fold::encode(&live), fold::encode(&fold::replay(&path).unwrap()));
}

/// Replacing the log twice between folds can reuse the original inode number; a fold
/// must detect the replacement and replay from the start instead of continuing from an
/// old offset mid-line and failing with `CorruptLog`. Rewriting in place behaves the same.
#[test]
fn a_rewrite_that_keeps_the_inode_is_folded_again_and_never_cut() {
    let tmp = tempfile::tempdir().unwrap();
    let path = capture::log_path(tmp.path());
    let writer = EffectsLog::for_path(&path, false);
    for i in 0..30 {
        writer.append(&[released(&format!("u{i}")), Effect::Heartbeat]).unwrap();
    }
    let mut folder = fold::Folder::new(&path, None).unwrap();
    folder.catch_up().unwrap();

    // What `forget` does to early frames (drop one's effects, keep its sequence),
    // written over the same inode.
    // Where the first writer last wrote.
    let end = std::fs::metadata(&path).unwrap().len();
    let rewritten: Vec<u8> = std::fs::read(&path)
        .unwrap()
        .split_inclusive(|b| *b == b'\n')
        .flat_map(|line| {
            let mut frame = log::decode_line(line.strip_suffix(b"\n").unwrap()).unwrap();
            if frame.seq < 10.into() {
                frame.effects.retain(|e| !matches!(e, Effect::Released { .. }));
            }
            log::encode_line(&frame).unwrap()
        })
        .collect();
    let ino = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap());
    std::fs::write(&path, &rewritten).unwrap();
    assert_eq!(ino, std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap()));
    // Another process appends to the rewritten file until it is just longer than the
    // first writer's end: that end is now inside the last line.
    let other = EffectsLog::new(&path, false);
    let mut i = 30;
    while std::fs::metadata(&path).unwrap().len() <= end {
        other.append(&[released(&format!("u{i}")), Effect::Heartbeat]).unwrap();
        i += 1;
    }

    let live = folder.catch_up().expect("the fold reads the rewritten log").snapshot();
    assert_eq!(fold::encode(&live), fold::encode(&fold::replay(&path).unwrap()));

    // The first writer appends after the other's frames and cuts nothing.
    let before = std::fs::read(&path).unwrap();
    let count = lines(&path).len();
    assert_eq!(writer.append(&[Effect::Heartbeat]).unwrap(), (count as u64 + 1).into());
    assert!(std::fs::read(&path).unwrap().starts_with(&before), "nothing cut");
    assert_eq!(lines(&path).len(), count + 1);
    assert!(!log::quarantine_path(&path).exists());
}

/// A layout migration cuts the log back and appends a frame of the same length and
/// sequence: the fold sees a different checksum and folds again.
#[test]
fn a_same_length_reappend_after_a_cut_is_folded_again() {
    let tmp = tempfile::tempdir().unwrap();
    let path = capture::log_path(tmp.path());
    log::use_wall(&path, std::sync::Arc::new(|| 1.0));
    log::use_clock(&path, "b", std::sync::Arc::new(|| 5));
    let writer = EffectsLog::for_path(&path, false);
    for i in 0..5 {
        writer.append(&[released(&format!("u{i}"))]).unwrap();
    }
    let before = std::fs::metadata(&path).unwrap().len();
    writer.append(&[reserved("uA")]).unwrap();
    let mut folder = fold::Folder::new(&path, None).unwrap();
    folder.catch_up().unwrap();
    let len = std::fs::metadata(&path).unwrap().len();

    let migration = EffectsLog::new(&path, false);
    migration.truncate(before).unwrap();
    migration.append(&[reserved("uB")]).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len, "same length, same sequence");

    let live = folder.catch_up().unwrap().snapshot();
    assert!(live.reservations.contains_key("uB") && !live.reservations.contains_key("uA"));
    assert_eq!(fold::encode(&live), fold::encode(&fold::replay(&path).unwrap()));
    // The first writer reads the new last frame and continues after it.
    assert_eq!(writer.append(&[released("uC")]).unwrap(), 8.into());
    assert_eq!(lines(&path).iter().flat_map(|(_, u)| u.clone()).filter(|u| u.len() == 2).count(), 6, "u0..u4, uC");
}
