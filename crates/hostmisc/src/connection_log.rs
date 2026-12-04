//! A fleet's connection log: conntrack's events for its VMs, one per line, as conntrack
//! prints them, except that the node's own addresses read `node`.
//!
//! A connection a VM opens to the internet leaves through the node, so each event's reply
//! half names the address the node sent it from (`src=1.1.1.1 dst=<the node's address>`).
//! The log is part of the run (it is packed and shown), and the node's addresses on its own
//! networks are not the fleet's to know (`exposure::own_addresses`).
//!
//! A VM decides how many events it causes, so the log is kept as rotating segments
//! (`log_bounds::SegmentedLog`): `connections.log`, then `connections.log.1` and older. A
//! segment that follows a dropped one begins with a line saying how many bytes were dropped.
//!
//! Run as `connection_log <source network> <log>`: this process becomes conntrack (the
//! collector the driver records and stops), its output piped through a child that rewrites
//! the addresses, writes the log and ends when conntrack does.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::log_bounds::{SegmentedLog, LOG_SEGMENTS_KEPT, LOG_SEGMENT_BYTES};
use multiplet_kernel::{Error, Result};

pub const NODE: &[u8] = b"node";

fn address_byte(byte: u8) -> bool {
    byte.is_ascii_hexdigit() || byte == b'.' || byte == b':'
}

/// `line` with each of `addresses` as a whole address replaced by `NODE`; another address
/// that merely contains one is left as it is. At each place the longest address that
/// matches wins.
pub fn rewriter(addresses: &[String]) -> impl Fn(&[u8]) -> Vec<u8> + Send + Sync {
    let mut ordered: Vec<Vec<u8>> = addresses.iter().filter(|a| !a.is_empty()).map(|a| a.as_bytes().to_vec()).collect();
    ordered.sort_by_key(|a| std::cmp::Reverse(a.len()));
    move |line: &[u8]| {
        let mut out = Vec::with_capacity(line.len());
        let mut at = 0;
        while at < line.len() {
            let starts = at == 0 || !address_byte(line[at - 1]);
            let found = ordered.iter().find(|address| {
                starts && line[at..].starts_with(address) && line.get(at + address.len()).is_none_or(|next| !address_byte(*next))
            });
            match found {
                Some(address) => {
                    out.extend_from_slice(NODE);
                    at += address.len();
                }
                None => {
                    out.push(line[at]);
                    at += 1;
                }
            }
        }
        out
    }
}

/// The line that begins a segment written after an older one was dropped.
pub fn dropped(size: u64) -> Vec<u8> {
    format!(
        "[multiplet] {size} bytes of older events were dropped: this log keeps its newest {LOG_SEGMENTS_KEPT} segments of {LOG_SEGMENT_BYTES} bytes\n"
    )
    .into_bytes()
}

/// Copy the lines of `source` to `log` through `rewriter`, each line written as it
/// arrives, until `source` ends.
pub fn copy(source: OwnedFd, log: &SegmentedLog, addresses: &[String]) -> Result<()> {
    let rewrite = rewriter(addresses);
    let mut lines = BufReader::with_capacity(128 * 1024, File::from(source));
    let mut line = Vec::new();
    loop {
        line.clear();
        match lines.read_until(b'\n', &mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => log.append(&rewrite(&line), false)?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::os(&e, None)),
        }
    }
}

/// The collector (`connection_log <source network> <log>`): fork the rewriting child, then
/// become conntrack. Returns only on an error.
pub fn main_os(argv: &[std::ffi::OsString], addresses: &[String]) -> Result<()> {
    let [_, network, path] = argv else { return Err(Error::invalid("usage: connection_log <source network> <log>")) };
    let mut pipe = [0 as RawFd; 2];
    // Close-on-exec, so that conntrack's only copy of its end is its stdout.
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(Error::last_os(None));
    }
    let (events, output) = unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(Error::last_os(None));
    }
    if child == 0 {
        drop(output);
        let code = match copy(events, &SegmentedLog::new(path, dropped), addresses) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("connection_log: {error}");
                1
            }
        };
        unsafe { libc::_exit(code) };
    }
    drop(events);
    if unsafe { libc::dup2(output.as_raw_fd(), 1) } < 0 {
        return Err(Error::last_os(None));
    }
    drop(output);
    let error = Command::new("conntrack").args(["-E", "-o", "timestamp,extended", "--orig-src"]).arg(network).exec();
    Err(Error::os(&error, Some(std::path::Path::new("conntrack"))))
}
