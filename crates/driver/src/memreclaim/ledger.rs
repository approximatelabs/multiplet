//! The fleet's memory ledger (runtime/memory/ledger.jsonl): one sequence-numbered JSON
//! record per line, written by the reclaimer and the host's observation.

use crate::memreclaim::errors::ErrorKind;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use serde_json::{Map, Value};

use crate::memreclaim::errors::{Error, Result};
use crate::memreclaim::system::{append_file, fsync, open_file};

/// A ledger record.
pub type Record = Map<String, Value>;

/// Apply an advisory `flock(2)` operation to `file`, retrying on `EINTR`.
pub(crate) fn flock(file: &File, operation: i32) -> Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(Error::io(&error, None));
        }
    }
}

#[derive(serde::Deserialize, Default)]
struct Counter {
    #[serde(default)]
    seq: i64,
}

/// Append one sequence-numbered record to the fleet's memory ledger.
///
/// The reclaimer and the host observation (vm.out_of_memory) write it, under
/// ledger.lock. ``seq`` is 1-based and dense, so the controller's cursor (gates) and a
/// later per-run ledger can consume it.
pub fn ledger_append(work: &Path, record: Record) -> Result<Record> {
    append(work, |seq| {
        let mut numbered = Record::from_iter([("seq".into(), seq.into())]);
        numbered.extend(record.into_iter().filter(|(key, _)| key != "seq"));
        numbered
    })
}

pub(crate) fn append<T: serde::Serialize>(work: &Path, numbered: impl FnOnce(i64) -> T) -> Result<T> {
    let folder = crate::memreclaim::system::posix_path(work).join("runtime/memory");
    crate::memreclaim::system::mkdir_all(&folder)?;
    let counter = folder.join("seq.json");
    let ledger = folder.join("ledger.jsonl");
    // Two writers: the reclaimer and the host's observation (vm.out_of_memory).
    let lock_path = folder.join("ledger.lock");
    let (lock, _) = append_file(&lock_path)?;
    let appended = (|| {
        flock(&lock, libc::LOCK_EX)?;
        // The ledger line is fsynced before seq.json, so after a crash between the
        // two the counter is behind; the ledger itself is the authority (B29).
        let counted = crate::memreclaim::system::read_json::<Counter>(&counter).ok().flatten().unwrap_or_default().seq;
        let seq = counted.max(last_seq(&ledger)?) + 1;
        let numbered = numbered(seq);
        let (mut out, layout) = append_file(&ledger)?;
        let written = (|| {
            let mut line = serde_json::to_vec(&numbered).map_err(|e| Error::value(e.to_string()))?;
            line.push(b'\n');
            let size = out.stream_position().map_err(|error| Error::io(&error, None))?;
            if size != 0 && !ends_with_newline(&ledger)? {
                line.insert(0, b'\n'); // a crash left a torn line; never extend it
            }
            crate::memreclaim::system::buffered_write(&mut out, layout.buffer_size, &[&line])?;
            fsync(&out).map_err(|error| Error::io(&error, None))?;
            Ok(())
        })();
        crate::memreclaim::system::close(out).and(written)?;
        crate::memreclaim::system::atomic_json(&counter, &serde_json::json!({"seq": seq}))?;
        Ok(numbered)
    })();
    kernel::fs::unlock(&lock);
    crate::memreclaim::system::close(lock).and(appended)
}

fn ends_with_newline(path: &Path) -> Result<bool> {
    let (mut handle, _) = open_file(path, OpenOptions::new().read(true))?;
    let result = (|| {
        handle.seek(SeekFrom::End(-1)).map_err(|error| Error::io(&error, None))?;
        let mut last = [0u8; 1];
        let read = loop {
            match handle.read(&mut last) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break 0,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => break result.map_err(|e| Error::io(&e, None))?,
            }
        };
        Ok(read == 1 && last[0] == b'\n')
    })();
    crate::memreclaim::system::close(handle).and(result)
}

/// Parsed ledger records from the end of the file, oldest first.
///
/// Reads a growing tail until ``covers(records)`` is true or the whole file is
/// read; a torn or garbled line is skipped. A file that cannot be opened is empty.
fn ledger_records(path: &Path, covers: &dyn Fn(&[Record]) -> bool, mut chunk: u64) -> Result<Vec<Record>> {
    let io_error = |e| Error::io(&e, None);
    let attempt = || -> Result<Vec<Record>> {
        let (mut handle, _) = open_file(path, OpenOptions::new().read(true))?;
        let result = (|| {
            handle.seek(SeekFrom::End(0)).map_err(io_error)?;
            let size = handle.stream_position().map_err(io_error)?;
            loop {
                let start = size.saturating_sub(chunk);
                handle.seek(SeekFrom::Start(start)).map_err(io_error)?;
                let mut bytes = vec![0u8; (size - start) as usize];
                let mut filled = 0;
                while filled < bytes.len() {
                    let n = match handle.read(&mut bytes[filled..]) {
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        result => result.map_err(io_error)?,
                    };
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                bytes.truncate(filled);
                let text = String::from_utf8_lossy(&bytes);
                let mut lines: Vec<&str> = text.lines().collect();
                if start > 0 && !lines.is_empty() {
                    lines.remove(0); // the first line may be cut
                }
                let records: Vec<Record> = lines
                    .into_iter()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect();
                if start == 0 || covers(&records) {
                    return Ok(records);
                }
                chunk *= 4;
            }
        })();
        crate::memreclaim::system::close(handle).and(result)
    };
    let mut attempt = attempt;
    match attempt() {
        Err(e) if e.kind == ErrorKind::Os => Ok(vec![]),
        other => other,
    }
}

/// A record's ``seq`` when it is an integer.
fn int_seq(record: &Record) -> Option<i64> {
    record.get("seq")?.as_i64()
}

fn last_seq(path: &Path) -> Result<i64> {
    let records = ledger_records(path, &|r| !r.is_empty(), 64 * 1024)?;
    Ok(records.iter().filter_map(int_seq).max().unwrap_or(0))
}

/// The newest ``limit`` records, oldest first.
pub fn ledger_tail(work: &Path, limit: usize) -> Result<Vec<Record>> {
    let path = crate::memreclaim::system::posix_path(work).join("runtime/memory/ledger.jsonl");
    let records = ledger_records(&path, &|records| records.len() >= limit, 512 * 1024)?;
    Ok(records[records.len().saturating_sub(limit)..].to_vec())
}

pub const LEDGER_TAIL: usize = 200;
pub const LEDGER_PAGE: usize = 500;

/// Records with ``seq > after_seq``, oldest first, at most ``limit``.
///
/// The cursor read for the controller (observe ``memory_after_seq``): nothing is
/// lost however many records were written between two observations; a backlog
/// arrives over several observations, ``limit`` at a time.
pub fn ledger_since(work: &Path, after_seq: i64, limit: usize) -> Result<Vec<Record>> {
    let path = crate::memreclaim::system::posix_path(work).join("runtime/memory/ledger.jsonl");
    let covers = |records: &[Record]| records.iter().filter_map(int_seq).min().is_some_and(|least| least <= after_seq + 1);
    let mut fresh: Vec<Record> = ledger_records(&path, &covers, 512 * 1024)?
        .into_iter()
        .filter(|row| int_seq(row).is_some_and(|seq| seq > after_seq))
        .collect();
    fresh.sort_by_key(|row| int_seq(row).unwrap_or(0));
    fresh.truncate(limit);
    Ok(fresh)
}
