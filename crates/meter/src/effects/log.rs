//! The effects log file: framed, append-only, crash-safe, with torn-tail repair.
//!
//! One line per frame:
//!
//! ```text
//! <crc32 of payload, 8 lowercase hex> <payload: the Frame as JSON>\n
//! ```
//!
//! An append is acknowledged when `EffectsLog::append` returns: the line is written
//! with one `write(2)` under the writer lock (an flock on `<log>.lock`) and, when
//! `durable`, `fdatasync`-ed after the lock is released. A writer killed mid-append leaves at most a torn last
//! line; the next writer finds it (the file is longer than any frame it knows, or ends
//! without a newline or with a bad checksum) and truncates the file back to the end of
//! the last good frame before appending, keeping the cut bytes in `<log>.quarantine`.
//! A writer or fold that continues from an offset it knows first checks that the
//! frame it last saw (sequence and checksum) still ends there (`frame_at`): `forget`
//! replaces the file and a later file can get the same inode number, and a layout
//! migration can cut the log back and append again. Readers never repair: they stop before an
//! incomplete or unverifiable last line. A bad line that good lines follow is damage,
//! not a torn append, once a second read of it still does not verify (the first may
//! have raced a writer cutting a torn tail and appending in its place). Readers skip it
//! and record it (`damage`, and a note in `<log>.quarantine` for node health); its
//! bytes stay in the log. A reader starts only at a frame boundary (`Frames::open`).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::SeekFrom;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, LazyLock, OnceLock};

use super::schema::{decode_frame, encode_frame, Effect, Frame, VERSION};
use crate::errors::{Error, Kind, Result};
use crate::system;

const TAIL_CHUNK: u64 = 1 << 16;

pub type NsClock = Arc<dyn Fn() -> i128 + Send + Sync>;
pub type WallClock = Arc<dyn Fn() -> f64 + Send + Sync>;

// A log's clock: the kernel's boot id and CLOCK_MONOTONIC, unless one is set for
// that log (`use_clock`): tests run a node on the
// controller's clock, and so write and fold its log on it.
static CLOCKS: LazyLock<Mutex<HashMap<PathBuf, (String, NsClock)>>> = LazyLock::new(Default::default);

// Wall clock for a log's frames, replaceable per log for deterministic tests.
static WALLS: LazyLock<Mutex<HashMap<PathBuf, WallClock>>> = LazyLock::new(Default::default);

/// The effects directory of a fleet's log (`<effects>/fleets/<id>/<log>`), None for a
/// node's own log.
fn fleet_log_effects_dir(path: &Path) -> Option<&Path> {
    let fleets = path.parent()?.parent()?;
    (fleets.file_name()? == super::fleets::FLEETS).then(|| fleets.parent()).flatten()
}

/// A fleet's log runs on its node's clock: the one set for `<effects>/<log>`.
fn clock_key(path: &Path) -> PathBuf {
    let path = multiplet_kernel::fs::normalize(path);
    match (fleet_log_effects_dir(&path), path.file_name()) {
        (Some(effects), Some(name)) => effects.join(name),
        _ => path,
    }
}

/// The control root whose owner a log's files get: the directory above `effects`.
pub fn control_root(path: &Path) -> &Path {
    let effects = fleet_log_effects_dir(path).or_else(|| path.parent()).unwrap_or(Path::new("."));
    effects.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(effects)
}

pub fn use_clock(path: &Path, boot: &str, ns: NsClock) {
    CLOCKS.lock().unwrap().insert(multiplet_kernel::fs::normalize(path), (boot.to_string(), ns));
}

/// Tests: the wall time written into the frames of the log at `path`.
pub fn use_wall(path: &Path, wall: WallClock) {
    WALLS.lock().unwrap().insert(multiplet_kernel::fs::normalize(path), wall);
}

pub fn wall(path: Option<&Path>) -> f64 {
    let set = path.and_then(|p| WALLS.lock().unwrap().get(&clock_key(p)).cloned());
    match set {
        Some(clock) => clock(),
        None => multiplet_kernel::clock::wall_time(),
    }
}

/// The boot id of the log at `path` (its set clock's), else the kernel's.
pub fn boot_id(path: Option<&Path>) -> Result<String> {
    static BOOT: OnceLock<String> = OnceLock::new();
    if let Some(path) = path {
        if let Some((boot, _)) = CLOCKS.lock().unwrap().get(&clock_key(path)) {
            return Ok(boot.clone());
        }
    }
    if let Some(boot) = BOOT.get() {
        return Ok(boot.clone());
    }
    let boot = multiplet_kernel::fs::read_text(Path::new("/proc/sys/kernel/random/boot_id"))?.trim().to_string();
    Ok(BOOT.get_or_init(|| boot).clone())
}

pub fn monotonic_ns(path: Option<&Path>) -> num_bigint::BigInt {
    let set = path.and_then(|p| CLOCKS.lock().unwrap().get(&clock_key(p)).map(|(_, ns)| ns.clone()));
    match set {
        Some(ns) => ns().into(),
        None => multiplet_kernel::clock::monotonic_ns().into(),
    }
}

/// zlib.crc32.
/// Eight bytes a step (slicing-by-8): a quarter of a fold's time was this checksum.
pub fn crc32(data: &[u8]) -> u32 {
    static TABLES: OnceLock<[[u32; 256]; 8]> = OnceLock::new();
    let t = TABLES.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for i in 0..256 {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            t[0][i] = c;
        }
        for i in 0..256 {
            for k in 1..8 {
                t[k][i] = (t[k - 1][i] >> 8) ^ t[0][(t[k - 1][i] & 0xff) as usize];
            }
        }
        t
    });
    let mut crc = !0u32;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(lo & 0xff) as usize] ^ t[6][((lo >> 8) & 0xff) as usize] ^ t[5][((lo >> 16) & 0xff) as usize] ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize] ^ t[2][((hi >> 8) & 0xff) as usize] ^ t[1][((hi >> 16) & 0xff) as usize] ^ t[0][(hi >> 24) as usize];
    }
    for b in chunks.remainder() {
        crc = t[0][((crc ^ *b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod crc_tests {
    #[test]
    fn crc32_is_zlibs() {
        assert_eq!(super::crc32(b""), 0);
        assert_eq!(super::crc32(b"123456789"), 0xCBF4_3926);
        let long: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let bytewise = |d: &[u8]| { let mut c = !0u32; for b in d { c ^= *b as u32; for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; } } !c };
        for n in 0..40 {
            assert_eq!(super::crc32(&long[n..]), bytewise(&long[n..]));
        }
    }
}

pub fn encode_line(frame: &Frame) -> Result<Vec<u8>> {
    let payload = encode_frame(frame);
    let mut out = format!("{:08x} ", crc32(payload.as_bytes())).into_bytes();
    out.extend_from_slice(payload.as_bytes());
    out.push(b'\n');
    Ok(out)
}

/// The payload of one line (without its newline) if its checksum verifies: a complete
/// frame as a writer wrote it. A torn append cannot verify.
pub fn verify_line(line: &[u8]) -> Option<&[u8]> {
    if line.len() < 10 || line[8] != b' ' {
        return None;
    }
    let payload = &line[9..];
    // Parse hex prefix leniently (sign, underscores, and surrounding whitespace).
    let head = std::str::from_utf8(&line[..8]).ok()?;
    let head = head.trim_matches([' ', '\t', '\x0b', '\x0c', '\r', '\n']);
    let negative = head.starts_with('-');
    let digits = head.strip_prefix(['+', '-']).unwrap_or(head);
    let digits = match digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        Some(hex) => hex.strip_prefix('_').unwrap_or(hex),
        None => digits,
    };
    if digits.split('_').any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_hexdigit())) { return None; }
    let sum = i64::from_str_radix(&digits.replace('_', ""), 16).ok()? * if negative { -1 } else { 1 };
    (sum == crc32(payload) as i64).then_some(payload)
}

fn decode_payload(payload: &[u8]) -> std::result::Result<Frame, String> {
    decode_frame(std::str::from_utf8(payload).map_err(|e| e.to_string())?)
}

/// The frame of one line without its newline, or None if it does not verify or decode.
pub fn decode_line(line: &[u8]) -> Option<Frame> {
    decode_payload(verify_line(line)?).ok()
}

/// The checksum field of a line: the first 8 bytes.
pub type LineCrc = [u8; 8];

/// Whether the verified frame `seq` with checksum `crc` spans `[tail, end)` of `file`:
/// the place a writer or a fold last saw is still a frame boundary of the same log.
/// An empty prefix always is.
pub fn frame_at(file: &File, tail: u64, end: u64, seq: &num_bigint::BigInt, crc: &LineCrc) -> bool {
    if end == 0 {
        return true;
    }
    if tail >= end {
        return false;
    }
    let mut data = vec![0u8; (end - tail) as usize];
    if file.read_exact_at(&mut data, tail).is_err() { return false; }
    let Some(line) = data.strip_suffix(b"\n") else { return false };
    if line.contains(&b'\n') || !line.starts_with(crc) {
        return false;
    }
    verify_line(line).and_then(|payload| header(payload, tail).ok()).is_some_and(|(s, _)| &s == seq)
}

/// The checksum field of the line at `tail` of `file`, if it can be read.
pub fn crc_at(file: &File, tail: u64) -> Option<LineCrc> {
    let mut crc = [0u8; 8];
    file.read_exact_at(&mut crc, tail).ok().map(|_| crc)
}

/// Where a writer keeps the torn tails it cuts from the log at `path`.
pub fn quarantine_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".quarantine");
    PathBuf::from(name)
}

/// A damaged line of a log: bad bytes that verified frames follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Damage {
    pub offset: u64,
    pub len: u64,
}

/// At most this many damaged lines are recorded per log and process.
pub const MAX_DAMAGE: usize = 64;

static DAMAGED: LazyLock<Mutex<HashMap<PathBuf, Vec<Damage>>>> = LazyLock::new(Default::default);

fn record_damage(path: &Path, offset: u64, len: u64) {
    let mut all = DAMAGED.lock().unwrap();
    let seen = all.entry(path.to_path_buf()).or_default();
    if seen.len() >= MAX_DAMAGE || seen.iter().any(|d| d.offset == offset) {
        return;
    }
    seen.push(Damage { offset, len });
    eprintln!("effects log {}: skipping the damaged line at offset {offset} ({len} bytes): it does not verify and verified frames follow it", path.display());
    multiplet_kernel::metrics::EFFECTS_QUARANTINED.inc(&["damaged"]);
    // Kept for the operator, whichever process read it; a reader that may not write there
    // (a user's CLI) has still said so above.
    let _ = note(path, &format!("damaged line at offset {offset}, {len} bytes, left in the log"), &[], false);
}

/// The damaged lines this process's readers skipped in the log at `path`.
pub fn damage(path: &Path) -> Vec<Damage> {
    DAMAGED.lock().unwrap().get(&multiplet_kernel::fs::normalize(path)).cloned().unwrap_or_default()
}

/// The notes in `<log>.quarantine` of the log at `path`: how many damaged lines and
/// torn tails it records, and the first `MAX_NOTES` of each.
#[derive(Default)]
pub struct Quarantined {
    pub damaged: usize,
    pub torn: usize,
    pub damaged_notes: Vec<String>,
    pub torn_notes: Vec<String>,
}

pub const MAX_NOTES: usize = 10;

pub fn quarantined(path: &Path) -> Quarantined {
    use std::io::BufRead;
    let mut q = Quarantined { damaged: 0, torn: 0, damaged_notes: Vec::new(), torn_notes: Vec::new() };
    let Ok(file) = File::open(quarantine_path(path)) else { return q };
    for line in std::io::BufReader::new(file).split(b'\n').map_while(|l| l.ok()) {
        let line = String::from_utf8_lossy(&line);
        let (count, notes) = if let Some(note) = line.strip_prefix("# damaged ") {
            (&mut q.damaged, (&mut q.damaged_notes, note))
        } else if let Some(note) = line.strip_prefix("# torn tail ") {
            (&mut q.torn, (&mut q.torn_notes, note))
        } else {
            continue;
        };
        *count += 1;
        if notes.0.len() < MAX_NOTES {
            notes.0.push(notes.1.to_string());
        }
    }
    q
}

/// A complete (verified) frame this version cannot read: damage to fail closed on,
/// never a torn tail to repair.
fn undecodable(offset: u64, why: &str) -> Error {
    Error::new(Kind::Corrupt, format!("the frame at offset {offset} verifies but does not decode ({why})"))
}

/// `(seq, boot)` of a verified frame: all a writer needs to append after it.
fn header(payload: &[u8], offset: u64) -> Result<(num_bigint::BigInt, String)> {
    #[derive(serde::Deserialize)]
    struct Head {
        #[serde(with = "super::schema::serde_bigint")]
        seq: num_bigint::BigInt,
        boot: String,
    }
    // Writers already checked the checksum. Reading the header must not
    // allocate every effect in the preceding frame on every append.
    serde_json::from_slice::<Head>(payload).map(|h| (h.seq, h.boot))
        .map_err(|e| undecodable(offset, &e.to_string()))
}

/// Verified frames in order from a frame boundary, streamed a line at a time. A later
/// good frame proves that a bad line was interior damage (`CorruptLog`, after the
/// frames before it); an incomplete or unverifiable last line ends the stream.
pub struct Frames {
    path: PathBuf,
    /// The checksum field of the last frame read.
    last: Option<LineCrc>,
    reader: Option<std::io::BufReader<File>>,
    position: u64,
    /// Bad bytes `[from, to)` read since the last good frame.
    bad: Option<(u64, u64)>,
    /// Times the bad bytes were read again and verified (bounded).
    rereads: u32,
    failed: Option<Error>,
    line: Vec<u8>,
}

impl Frames {
    fn empty(failed: Option<Error>) -> Self {
        Frames { path: PathBuf::new(), last: None, reader: None, position: 0, bad: None, rereads: 0, failed, line: Vec::new() }
    }

    /// The frames of the file at `path` from `offset`, and the opened file's
    /// `(dev, ino)`; None if there is no file. `offset` must be a frame boundary: 0 or
    /// just after a newline (a stale offset into a rewritten log is refused, never
    /// read as damage).
    pub fn open(path: &Path, offset: u64) -> Result<Option<(Self, (u64, u64))>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::os(&e, Some(path))),
        };
        let st = file.metadata().map_err(|e| Error::os(&e, Some(path)))?;
        let reader = Some(std::io::BufReader::with_capacity(TAIL_CHUNK as usize, file));
        let mut frames = Frames { path: multiplet_kernel::fs::normalize(path), reader, ..Self::empty(None) };
        frames.skip_to(offset)?;
        Ok(Some((frames, (st.dev(), st.ino()))))
    }

    /// Continue from `offset`, a frame boundary of the opened file (0, or just after a
    /// newline).
    pub fn skip_to(&mut self, offset: u64) -> Result<()> {
        use std::io::Seek;
        let Some(reader) = &mut self.reader else { return Ok(()) };
        let mut before = [0u8];
        if offset > 0 && (reader.get_ref().read_exact_at(&mut before, offset - 1).is_err() || before[0] != b'\n') {
            return Err(Error::new(Kind::Corrupt, format!("offset {offset} is not a frame boundary of {}", self.path.display())));
        }
        reader.seek(SeekFrom::Start(offset)).map_err(|e| Error::os(&e, None))?;
        (self.position, self.bad) = (offset, None);
        Ok(())
    }

    /// Whether any whole line in the bad bytes `[from, to)` verifies when read again:
    /// the first read raced a writer that cut a torn tail and appended in its place.
    fn verifies_now(&self, from: u64, to: u64) -> bool {
        let Some(reader) = &self.reader else { return false };
        let mut data = vec![0u8; (to - from) as usize];
        let Ok(n) = reader.get_ref().read_at(&mut data, from) else { return false };
        data[..n].split_inclusive(|b| *b == b'\n').any(|l| l.strip_suffix(b"\n").and_then(verify_line).is_some())
    }

    /// Whether the opened file still holds the verified frame `seq` (checksum `crc`)
    /// at `[tail, end)` (`frame_at`).
    pub fn continues(&self, tail: u64, end: u64, seq: &num_bigint::BigInt, crc: &LineCrc) -> bool {
        self.reader.as_ref().is_some_and(|r| frame_at(r.get_ref(), tail, end, seq, crc))
    }

    /// The checksum field of the last frame this stream returned.
    pub fn last_crc(&self) -> Option<LineCrc> {
        self.last
    }


}

impl Iterator for Frames {
    type Item = Result<(Frame, u64)>;

    fn next(&mut self) -> Option<Self::Item> {
        use std::io::BufRead;
        if let Some(error) = self.failed.take() {
            return Some(Err(error));
        }
        loop {
            self.line.clear();
            let reader = self.reader.as_mut()?;
            let n = match reader.read_until(b'\n', &mut self.line) {
                Ok(n) => n,
                Err(e) => {
                    self.reader = None;
                    return Some(Err(Error::os(&e, None)));
                }
            };
            if n == 0 || self.line.last() != Some(&b'\n') {
                self.reader = None;
                return None;
            }
            let start = self.position;
            self.position += n as u64;
            let Some(payload) = verify_line(&self.line[..n - 1]) else {
                let (from, _) = self.bad.unwrap_or((start, start));
                self.bad = Some((from, self.position));
                continue;
            };
            if let Some((from, to)) = self.bad.take() {
                if self.rereads < 3 && self.verifies_now(from, start.max(to)) {
                    // Read it again from where the bad bytes began.
                    self.rereads += 1;
                    let reader = self.reader.as_mut().expect("open");
                    if let Err(e) = std::io::Seek::seek(reader, SeekFrom::Start(from)) {
                        self.reader = None;
                        return Some(Err(Error::os(&e, None)));
                    }
                    self.position = from;
                    continue;
                }
                record_damage(&self.path, from, to - from);
            }
            let decoded = decode_payload(payload).map_err(|why| undecodable(start, &why));
            if decoded.is_err() {
                self.reader = None;
            } else {
                let mut crc = [0; 8];
                crc.copy_from_slice(&self.line[..8]);
                self.last = Some(crc);
            }
            return Some(decoded.map(|frame| (frame, self.position)));
        }
    }
}

/// Every verified frame from `offset` (a frame boundary) to the end.
pub fn read(path: &Path, offset: u64) -> Frames {
    match Frames::open(path, offset) {
        Ok(Some((frames, _))) => frames,
        Ok(None) => Frames::empty(None),
        Err(error) => Frames::empty(Some(error)),
    }
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub appends: u64,
    pub repaired_bytes: u64,
    pub repairs: u64,
    pub last_hold_ns: u128,
    pub max_hold_ns: u128,
}

struct State {
    ino: Option<u64>,
    /// The start and checksum of the last frame known (it ends at `end`).
    tail: u64,
    crc: LineCrc,
    end: u64,
    seq: num_bigint::BigInt,
    boot: Option<String>,
    stats: Stats,
}

/// The writer. One instance per process and file (`for_path`) keeps the end of
/// the file it last wrote, so an append normally reads nothing first; a file that
/// another process grew is read from that point, a new process reads only the tail.
pub struct EffectsLog {
    pub path: PathBuf,
    pub lock_path: PathBuf,
    pub durable: bool,
    state: Mutex<State>,
}

static OPEN: LazyLock<Mutex<HashMap<(PathBuf, bool), Arc<EffectsLog>>>> = LazyLock::new(Default::default);

impl EffectsLog {
    pub fn new(path: &Path, durable: bool) -> Self {
        let path = multiplet_kernel::fs::normalize(path);
        EffectsLog {
            lock_path: multiplet_kernel::fs::sibling(&path, ".lock"),
            path,
            durable,
            state: Mutex::new(State { ino: None, tail: 0, crc: [0; 8], end: 0, seq: 0.into(), boot: None, stats: Stats::default() }),
        }
    }

    /// Existing callers pass capture::log_path(root), which always has a filename.
    pub fn for_path(path: &Path, durable: bool) -> Arc<EffectsLog> {
        let key = (multiplet_kernel::fs::normalize(path), durable);
        OPEN.lock().unwrap().entry(key).or_insert_with(|| Arc::new(Self::new(path, durable))).clone()
    }

    /// Drop this process's writers of the logs under `dir` (an erased fleet's).
    pub fn forget_writers(dir: &Path) {
        let dir = multiplet_kernel::fs::normalize(dir);
        OPEN.lock().unwrap().retain(|(path, _), _| !path.starts_with(&dir));
    }

    pub fn stats(&self) -> Stats {
        self.state.lock().unwrap().stats.clone()
    }

    /// Append one frame of `effects`, preceded by a Boot frame when it is the
    /// first append of this boot; with no effects, only that Boot frame (if due).
    /// Returns the sequence number of the last frame once it is durable.
    ///
    /// The lock covers the write only. `fdatasync` runs after it is released: it
    /// flushes every byte written to the file before it, so concurrent writers share
    /// flushes and the durable part of the log is always a prefix.
    pub fn append(&self, effects: &[Effect]) -> Result<num_bigint::BigInt> {
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        // The host service (root) and the node service (the control root's owner) both append.
        let control = control_root(&self.path);
        let (file, seq, created) = {
            let lock = self.open_lock(parent, control)?;
            system::share(&self.lock_path, control);
            if let Err(error) = multiplet_kernel::fs::flock(&lock, libc::LOCK_EX) {
                return multiplet_kernel::fs::close_file(lock).and(Err(error));
            }
            let held = std::time::Instant::now();
            let mut state = self.state.lock().unwrap();
            let written = self.write(&mut state, effects);
            let took = held.elapsed().as_nanos();
            state.stats.last_hold_ns = took;
            state.stats.max_hold_ns = state.stats.max_hold_ns.max(took);
            if let Err(close) = multiplet_kernel::fs::release(lock) {
                // Release the lock before returning; do not drop the newly opened descriptor on lock-close failure.
                if let Ok((Some(file), _, _)) = written {
                    use std::os::fd::IntoRawFd;
                    let _ = file.into_raw_fd();
                }
                return Err(close);
            }
            written?
        };
        system::share(&self.path, control);
        if let Some(file) = file {
            let synced = (|| {
                if self.durable {
                    multiplet_kernel::fs::sync(&file, true)?;
                    if created { multiplet_kernel::fs::fsync_dir(parent)?; }
                }
                Ok(())
            })();
            multiplet_kernel::fs::close_file(file).and(synced)?;
        }
        Ok(seq)
    }

    /// The writer lock, opened. A node's log: its folder made and the lock created if
    /// absent. A fleet's: its folder made only by `fleets::make_dir` (under the fleet's
    /// deletion fence) and the lock only opened here, so a folder the fleet's erasure
    /// removed stays removed: Conflict (`fleet_fence::REFUSED`), as the fence refuses a writer.
    fn open_lock(&self, parent: &Path, control: &Path) -> Result<File> {
        let Some(fleet) = fleet_log_effects_dir(&self.path).and(parent.file_name()).and_then(|n| n.to_str()) else {
            multiplet_kernel::fs::mkdirs(parent)?;
            system::share(parent, control);
            return multiplet_kernel::fs::open_append(&self.lock_path);
        };
        if !self.lock_path.exists() {
            super::fleets::make_dir(control, fleet)?;
        }
        match OpenOptions::new().append(true).open(&self.lock_path) {
            Ok(lock) => Ok(lock),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::conflict(multiplet_kernel::fleet_fence::REFUSED)),
            Err(e) => Err(Error::os(&e, Some(&self.lock_path))),
        }
    }

    /// Under the lock: (open file to flush or None, last seq, file created).
    fn write(&self, state: &mut State, effects: &[Effect]) -> Result<(Option<File>, num_bigint::BigInt, bool)> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o644)
            .custom_flags(libc::O_CLOEXEC)
            .open(&self.path)
            .map_err(|e| Error::os(&e, Some(&self.path)))?;
        let result = (|| {
            let st = loop {
                match file.metadata() {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => break result.map_err(|e| Error::os(&e, None))?,
                }
            };
            let created = st.size() == 0 && state.ino != Some(st.ino());
            if Some(st.ino()) == state.ino && !frame_at(&file, state.tail, state.end, &state.seq, &state.crc) {
                // Not the file last written, though it has its inode number (a rewrite
                // by `forget` reused it), or cut behind this writer: read it again.
                state.ino = None;
            }
            if Some(st.ino()) != state.ino || st.size() != state.end {
                self.resync(state, &file, st.ino(), st.size())?;
            }
            let (boot, mono, wall) = (boot_id(Some(&self.path))?, monotonic_ns(Some(&self.path)), wall(Some(&self.path)));
            let mut out = Vec::new();
            if Some(&boot) != state.boot.as_ref() {
                state.seq += 1;
                out.push(Frame { seq: state.seq.clone(), boot: boot.clone(), mono_ns: mono.clone(), wall, effects: vec![Effect::Boot], v: VERSION.into() });
            }
            if !effects.is_empty() {
                state.seq += 1;
                out.push(Frame { seq: state.seq.clone(), boot: boot.clone(), mono_ns: mono, wall, effects: effects.to_vec(), v: VERSION.into() });
            }
            if out.is_empty() {
                return Ok((false, state.seq.clone(), false));
            }
            let mut data = Vec::new();
            let mut last = 0;
            for frame in &out { last = data.len(); data.extend(encode_line(frame)?); }
            let mut view = &data[..];
            while !view.is_empty() {
                let wrote = unsafe { libc::write(std::os::unix::io::AsRawFd::as_raw_fd(&file), view.as_ptr().cast(), view.len()) };
                if wrote < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(Error::os(&error, None));
                }
                view = &view[wrote as usize..];
            }
            state.tail = state.end + last as u64;
            state.crc.copy_from_slice(&data[last..last + 8]);
            state.end += data.len() as u64;
            state.boot = Some(boot);
            state.stats.appends += 1;
            Ok((true, state.seq.clone(), created))
        })();
        match result {
            Ok((true, seq, created)) => Ok((Some(file), seq, created)),
            Ok((false, seq, _)) => { multiplet_kernel::fs::close_file(file)?; Ok((None, seq, false)) },
            Err(error) => {
                state.ino = None; // unknown state: read the tail again next time
                multiplet_kernel::fs::close_file(file)?;
                Err(error)
            }
        }
    }

    /// Cut the log back to `len` (a frame boundary it had before this process appended),
    /// under the writer lock: a layout migration undoing its own appends. No log (nothing
    /// was ever appended, not even its folder made): nothing to cut.
    pub fn truncate(&self, len: u64) -> Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let lock = multiplet_kernel::fs::open_append(&self.lock_path)?;
        multiplet_kernel::fs::flock(&lock, libc::LOCK_EX)?;
        let mut state = self.state.lock().unwrap();
        state.ino = None; // read the tail again before the next append
        let cut = (|| {
            let file = match OpenOptions::new().write(true).open(&self.path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                r => r.map_err(|e| Error::os(&e, Some(&self.path)))?,
            };
            if file.metadata().map_err(|e| Error::os(&e, None))?.len() > len {
                file.set_len(len).map_err(|e| Error::os(&e, None))?;
                multiplet_kernel::fs::sync(&file, false)?;
            }
            Ok(())
        })();
        multiplet_kernel::fs::release(lock).and(cut)
    }

    /// Find the end of the last good frame; truncate a torn tail after it.
    fn resync(&self, state: &mut State, file: &File, ino: u64, size: u64) -> Result<()> {
        if Some(ino) == state.ino && size > state.end {
            // Others appended: only their last frame is read (a torn line can only be last).
            let (tail, crc, end, seq, boot) = last_good(file, size, state.end)?;
            if end > state.end {
                (state.tail, state.crc, state.end) = (tail, crc, end);
                state.seq = seq;
                state.boot = boot;
            }
        } else {
            let (tail, crc, end, seq, boot) = last_good(file, size, 0)?;
            (state.tail, state.crc, state.end) = (tail, crc, end);
            state.seq = seq;
            state.boot = boot;
        }
        state.ino = Some(ino);
        if size > state.end {
            self.quarantine(file, state.end, size)?;
            file.set_len(state.end).map_err(|e| Error::os(&e, None))?;
            if self.durable {
                multiplet_kernel::fs::sync(file, false)?;
            }
            state.stats.repairs += 1;
            state.stats.repaired_bytes += size - state.end;
        }
        Ok(())
    }
}

impl EffectsLog {
    /// Keep the torn tail `[from, to)` about to be cut, with where it was, in
    /// `<log>.quarantine`, and say so: a cut is never silent.
    fn quarantine(&self, file: &File, from: u64, to: u64) -> Result<()> {
        let mut data = vec![0u8; (to - from) as usize];
        let mut filled = 0;
        while filled < data.len() {
            match file.read_at(&mut data[filled..], from + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::os(&e, Some(&self.path))),
            }
        }
        data.truncate(filled);
        quarantine_torn(&self.path, from, &data, self.durable)
    }
}

/// Keep a torn tail `data` at `from` of the log at `path`, about to be cut (by a writer,
/// or left out of a `forget` rewrite), in `<log>.quarantine`, and say so.
pub fn quarantine_torn(path: &Path, from: u64, data: &[u8], durable: bool) -> Result<()> {
    multiplet_kernel::metrics::EFFECTS_QUARANTINED.inc(&["torn"]);
    eprintln!("effects log {}: cutting a torn tail of {} bytes at offset {from}; kept in {}", path.display(), data.len(), quarantine_path(path).display());
    note(path, &format!("torn tail cut at offset {from}, {} bytes", data.len()), data, durable)
}

/// Add a note (and the bytes it is about) to `<log>.quarantine`, kept until an operator
/// moves the file away (metric multiplet_effects_log_quarantined_total counts them).
fn note(path: &Path, note: &str, data: &[u8], durable: bool) -> Result<()> {
    use std::io::Write;
    let target = quarantine_path(path);
    let created = !target.exists();
    let mut out = OpenOptions::new().append(true).create(true).mode(0o644).custom_flags(libc::O_CLOEXEC)
        .open(&target).map_err(|e| Error::os(&e, Some(&target)))?;
    let mut record = format!("# {note}, wall {}\n", multiplet_kernel::clock::wall_time()).into_bytes();
    if !data.is_empty() {
        record.extend(data);
        record.push(b'\n');
    }
    let written = out.write_all(&record).map_err(|e| Error::os(&e, Some(&target)));
    let synced = if durable { multiplet_kernel::fs::sync(&out, false) } else { Ok(()) };
    if path.parent().and_then(Path::parent).is_some() {
        system::share(&target, control_root(path));
    }
    let closed = multiplet_kernel::fs::close_file(out).and(written).and(synced);
    match target.parent().filter(|dir| created && !dir.as_os_str().is_empty()) {
        Some(dir) => closed.and(multiplet_kernel::fs::fsync_dir(dir)),
        None => closed,
    }
}

fn rfind(data: &[u8], end: usize) -> Option<usize> {
    data[..end].iter().rposition(|b| *b == b'\n')
}

/// (start, checksum, end, seq, boot) of the last verified frame after `floor` (a frame
/// boundary), reading back from the end only as far as needed; (floor, 0s, floor, 0,
/// None) if there is none. Lines after it are a torn tail (the caller truncates them).
fn last_good(file: &File, size: u64, floor: u64) -> Result<(u64, LineCrc, u64, num_bigint::BigInt, Option<String>)> {
    let mut end = size;
    while end > floor {
        // The last complete line ends at the last newline at or before `end`.
        let mut chunk = TAIL_CHUNK;
        let (start, data, previous, last) = loop {
            let start = floor.max(end.saturating_sub(chunk));
            let mut data = vec![0u8; (end - start) as usize];
            // os.pread returns the available prefix, even when the read is short.
            let filled = loop {
                match file.read_at(&mut data, start) {
                    Ok(n) => break n,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(Error::os(&error, None)),
                }
            };
            data.truncate(filled);
            let Some(last) = rfind(&data, data.len()) else {
                if start == floor {
                    return Ok((floor, [0; 8], floor, 0.into(), None));
                }
                chunk *= 2;
                continue;
            };
            let previous = rfind(&data, last);
            if previous.is_none() && start > floor {
                chunk *= 2;
                continue;
            }
            break (start, data, previous, last);
        };
        let line_start = previous.map_or(0, |p| p + 1);
        // A verified line is a complete frame, whether or not this version can read
        // it: the tail ends there and nothing before it is ever truncated.
        if let Some(payload) = verify_line(&data[line_start..last]) {
            let (seq, boot) = header(payload, start + line_start as u64)?;
            let mut crc = [0; 8];
            crc.copy_from_slice(&data[line_start..line_start + 8]);
            return Ok((start + line_start as u64, crc, start + last as u64 + 1, seq, Some(boot)));
        }
        end = start + line_start as u64; // drop the bad last line and look before it
    }
    Ok((floor, [0; 8], floor, 0.into(), None))
}
