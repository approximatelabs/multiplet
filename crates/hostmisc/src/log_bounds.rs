//! The bounds on the node's records that a fleet's agents drive, and the rotating log writer.
//!
//! A fleet's overhead disk project has no limit (disk_quota: a journal write must never fail
//! on a quota that captures filled), so each record an agent can grow is bounded where it is
//! written instead. Every bound is one constant here, sized well above what busy fleets
//! produce, so a normal fleet never reaches one:
//!
//! - the connection log (`network/connections.log`) and the egress proxy's connection and
//!   request logs (`network/egress/`): a log is a series of segments of at most
//!   `LOG_SEGMENT_BYTES`, of which the newest `LOG_SEGMENTS_KEPT` are kept. The busiest
//!   connection log on a node held 84 MB (470,000 events), within one segment.
//! - the request and response bodies the proxy stores (`capture: content`):
//!   `CONTENT_BUDGET_BYTES` per fleet, after which a request's bodies are no longer
//!   stored and its record says so (egress.EgressLog).
//! - command records (`executions/<key>/result.json`, up to 16 MiB of output each): the
//!   newest `EXECUTIONS_KEPT_WHOLE` outputs per agent above `EXECUTION_TAIL_BYTES` keep
//!   every byte; an older one keeps its last `EXECUTION_TAIL_BYTES` (vm_exec). Of 54,000
//!   command records on a node, 99.9 % were under 57 KB and the largest 1.3 MB.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use multiplet_kernel::{fs::close_file, Error, Result};

pub const MIB: i128 = 1024 * 1024;
// The three log bounds are kept constants: the connection collector and the egress proxy
// write these logs and run confined without the store (the proxy's only input is its
// policy file).
pub const LOG_SEGMENT_BYTES: i128 = 128 * MIB;
pub const LOG_SEGMENTS_KEPT: i64 = 4;
pub const CONTENT_BUDGET_BYTES: i128 = 2048 * MIB;
pub const EXECUTIONS_KEPT_WHOLE: i64 = 64;
pub const EXECUTION_TAIL_BYTES: i128 = 64 * 1024;

/// Segment `number` of the log at `path`: 0 is the one being written (`path`
/// itself), 1 the one before it (`<path>.1`), and so on.
pub fn segment(path: &Path, number: i64) -> PathBuf {
    if number == 0 { path.to_owned() } else { multiplet_kernel::fs::sibling(path, &format!(".{number}")) }
}

/// The log's segments that exist, oldest first: the order to read it in.
pub fn segments(path: &Path, kept: i64) -> Vec<PathBuf> {
    (0..kept).rev().map(|number| segment(path, number)).filter(|candidate| candidate.exists()).collect()
}

/// Append whole lines to a log kept as at most `kept` segments of `segment_bytes`.
///
/// A line that would take the segment being written past `segment_bytes` starts a new
/// one: each older segment moves up a number and the oldest kept is removed. When one
/// is removed, the new segment begins with `marker(bytes removed)`, so a reader sees
/// where the log has a gap. One writer per log (the proxy, the connection collector).
pub struct SegmentedLog {
    pub path: PathBuf,
    pub marker: Box<dyn Fn(u64) -> Vec<u8> + Send + Sync>,
    pub segment_bytes: i128,
    pub kept: i64,
}

impl SegmentedLog {
    /// A log with the module's bounds.
    pub fn new(path: impl AsRef<Path>, marker: impl Fn(u64) -> Vec<u8> + Send + Sync + 'static) -> Self {
        Self::with(path, marker, LOG_SEGMENT_BYTES, LOG_SEGMENTS_KEPT)
    }

    pub fn with(path: impl AsRef<Path>, marker: impl Fn(u64) -> Vec<u8> + Send + Sync + 'static, segment_bytes: i128, kept: i64) -> Self {
        SegmentedLog { path: path.as_ref().to_owned(), marker: Box::new(marker), segment_bytes, kept }
    }

    /// Append `line` (bytes, one whole line); fsync it when `sync`.
    pub fn append(&self, line: &[u8], sync: bool) -> Result<()> {
        let mut file = self.open()?;
        let size = file.metadata().map_err(|e| Error::os(&e, Some(&self.path)))?.len();
        if size != 0 && size as i128 + line.len() as i128 > self.segment_bytes {
            close_file(file)?;
            file = self.rotate()?;
        }
        let written = file.write_all(line).and_then(|()| if sync { file.sync_all() } else { Ok(()) });
        close_file(file).and(written.map_err(|e| Error::os(&e, Some(&self.path))))
    }

    fn open(&self) -> Result<File> {
        OpenOptions::new().append(true).create(true).mode(0o644).open(&self.path).map_err(|e| Error::os(&e, Some(&self.path)))
    }

    /// Start a new segment, opened for appending.
    fn rotate(&self) -> Result<File> {
        let oldest = segment(&self.path, self.kept - 1);
        let dropped = fs::metadata(&oldest).map_or(0, |meta| meta.len());
        match fs::remove_file(&oldest) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::os(&e, Some(&oldest))),
            _ => {}
        }
        for number in (0..self.kept - 1).rev() {
            let from = segment(&self.path, number);
            if from.exists() {
                fs::rename(&from, segment(&self.path, number + 1)).map_err(|e| Error::os(&e, Some(&from)))?;
            }
        }
        let mut file = self.open()?;
        if dropped != 0 {
            if let Err(e) = file.write_all(&(self.marker)(dropped)) {
                return close_file(file).and(Err(Error::os(&e, Some(&self.path))));
            }
        }
        Ok(file)
    }
}
