//! Readers skip a damaged line that verified frames follow and report it, but only
//! after reading it again: a line that verifies on the second read was a race with a
//! writer cutting a torn tail. A reader never starts inside a line.

use multiplet_meter::effects::{
    capture, fold,
    log::{self, EffectsLog, Frames},
    schema::Effect,
};
use std::io::Write;

fn released(uid: &str) -> Effect {
    Effect::Released { uid: uid.to_string() }
}

fn seqs(frames: impl Iterator<Item = multiplet_meter::errors::Result<(multiplet_meter::effects::schema::Frame, u64)>>) -> Vec<u64> {
    frames.map(|f| u64::try_from(f.unwrap().0.seq).unwrap()).collect()
}

#[test]
fn interior_damage_is_skipped_and_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let path = capture::log_path(tmp.path());
    let writer = EffectsLog::for_path(&path, false);
    for i in 0..10 {
        writer.append(&[released(&format!("u{i}"))]).unwrap();
    }
    let mut data = std::fs::read(&path).unwrap();
    let third = data.iter().enumerate().filter(|(_, b)| **b == b'\n').nth(1).unwrap().0 + 1;
    data[third + 20] ^= 0x01;
    std::fs::write(&path, &data).unwrap();

    let p = fold::replay(&path).expect("damage does not refuse the fold");
    assert_eq!(p.seq, 11.into(), "a boot frame and ten appends");
    let damage = log::damage(&path);
    assert_eq!(damage.len(), 1);
    assert_eq!(damage[0].offset, third as u64);
    let q = log::quarantined(&path);
    assert_eq!((q.damaged, q.torn), (1, 0));
    // Appends continue after it; the damaged line stays as it is.
    writer.append(&[Effect::Heartbeat]).unwrap();
    assert_eq!(fold::replay(&path).unwrap().seq, 12.into());
    assert!(std::fs::read(&path).unwrap().windows(10).any(|w| w == &data[third..third + 10]));
}

#[test]
fn damage_notes_are_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let path = capture::log_path(tmp.path());
    let writer = EffectsLog::for_path(&path, false);
    for i in 0..(2 * log::MAX_DAMAGE) {
        writer.append(&[released(&format!("u{i}"))]).unwrap();
    }
    // Damage every other line (each followed by a good one).
    let data = std::fs::read(&path).unwrap();
    let mut out = Vec::new();
    for (i, line) in data.split_inclusive(|b| *b == b'\n').enumerate() {
        let mut line = line.to_vec();
        if i % 2 == 1 {
            line[0] ^= 0x01;
        }
        out.extend(line);
    }
    std::fs::write(&path, &out).unwrap();
    fold::replay(&path).unwrap();
    fold::replay(&path).unwrap();
    assert_eq!(log::damage(&path).len(), log::MAX_DAMAGE);
    let q = log::quarantined(&path);
    assert_eq!(q.damaged, log::MAX_DAMAGE, "once per line, at most MAX_DAMAGE");
    assert_eq!(q.damaged_notes.len(), log::MAX_NOTES);
}

/// The race a second read closes: a reader buffered a torn tail, then a writer cut it
/// and appended in its place. Read on from the old end, the torn bytes and the end of
/// the new frame look like one bad line followed by good frames.
#[test]
fn a_torn_tail_replaced_under_a_reader_is_not_damage() {
    let tmp = tempfile::tempdir().unwrap();
    let path = capture::log_path(tmp.path());
    let writer = EffectsLog::for_path(&path, false);
    for i in 0..5 {
        writer.append(&[released(&format!("u{i}"))]).unwrap();
    }
    std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"0badf00d {\"seq\":7,\"bo").unwrap();

    let (mut frames, _) = Frames::open(&path, 0).unwrap().unwrap();
    // The reader takes the good frames, and has the torn bytes buffered.
    let first: Vec<u64> = (&mut frames).take(6).map(|f| u64::try_from(f.unwrap().0.seq).unwrap()).collect();
    assert_eq!(first, vec![1, 2, 3, 4, 5, 6]);
    // Another writer cuts the torn tail and appends two acknowledged frames.
    let other = EffectsLog::new(&path, false);
    other.append(&[released("acknowledged-1"), released("with-a-longer-line-than-the-torn-bytes")]).unwrap();
    other.append(&[released("acknowledged-2")]).unwrap();

    assert_eq!(seqs(frames), vec![7, 8], "both acknowledged frames are read");
    assert!(log::damage(&path).is_empty());
    assert_eq!(log::quarantined(&path).damaged, 0);
    assert_eq!(log::quarantined(&path).torn, 1);
}

/// A stale offset (a page cursor kept across a `forget` rewrite) is refused, not read
/// as damage.
#[test]
fn a_reader_never_starts_inside_a_line() {
    let tmp = tempfile::tempdir().unwrap();
    let path = capture::log_path(tmp.path());
    let writer = EffectsLog::for_path(&path, false);
    for i in 0..5 {
        writer.append(&[released(&format!("u{i}"))]).unwrap();
    }
    let data = std::fs::read(&path).unwrap();
    let boundary = data.iter().position(|b| *b == b'\n').unwrap() as u64 + 1;
    assert_eq!(seqs(Frames::open(&path, boundary).unwrap().unwrap().0), vec![2, 3, 4, 5, 6]);
    let err = Frames::open(&path, boundary + 7).err().expect("refused");
    assert!(err.to_string().contains("not a frame boundary"), "{err}");
    assert!(Frames::open(&path, data.len() as u64 + 10).is_err());
    assert!(log::damage(&path).is_empty());
    assert_eq!(log::quarantined(&path).damaged, 0);
}

