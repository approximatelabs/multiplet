//! Small pieces the network modules share: which addresses may be published, the jail's
//! uid leases of taps, and the egress logs' segments and bounds.

use crate::error::{Error, Result};
use crate::ip::Net;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

// --------------------------------------------------------------------------- publish addresses

/// One 10.<slot>.0.0/16 per fleet, slot 128-239 (`network::LEASE_SLOTS`),
/// with the group gateways and the NFS address.
pub const FLEET_NETWORKS: [&str; 1] = ["10.128.0.0/9"];

/// Why `value` can never be a published hostIP, or none when it can.
pub fn address_error(value: &str) -> Option<String> {
    let Ok(address) = value.parse::<Ipv4Addr>().map(u32::from) else {
        return Some("published port hostIP must be an explicit IPv4 address".into());
    };
    let octet = address >> 24;
    if address == 0 || (224..240).contains(&octet) || address == u32::MAX {
        return Some("published port hostIP must be an explicit unicast IPv4 address".to_string());
    }
    if octet == 127 {
        return Some(
            "published port hostIP cannot be a loopback address: it would capture the node's own local services"
                .to_string(),
        );
    }
    if address >> 16 == (169 << 8 | 254) {
        return Some("published port hostIP cannot be a link-local address".to_string());
    }
    if octet >= 240 || octet == 0 {
        return Some("published port hostIP cannot be a reserved address".to_string());
    }
    let ip = crate::ip::Ip::V4(address);
    if FLEET_NETWORKS.iter().any(|n| Net::parse(n, true).map(|n| n.contains(&ip)).unwrap_or(false)) {
        return Some(
            "published port hostIP cannot be in the node's fleet networks (guest and gateway addresses)".to_string(),
        );
    }
    None
}

// --------------------------------------------------------------------------- jail release

/// Jail state directory.
pub const JAIL_STATE: &str = "/run/multiplet-jail";

/// Free the jail's uid leases of removed taps (`JAIL_STATE/taps/<tap>` holds the id,
/// `JAIL_STATE/ids/<id>` the tap), under `JAIL_STATE/ids.lock`.
pub fn jail_release(names: &[String]) -> Result<()> {
    let state = Path::new(JAIL_STATE);
    let (ids, taps) = (state.join("ids"), state.join("taps"));
    if !taps.is_dir() {
        return Ok(());
    }
    let lock_path = state.join("ids.lock");
    let lock = crate::effects::lock(&lock_path)?;
    let released = (|| {
        for tap in names {
            let n = match crate::files::read_text(&taps.join(tap)) {
                Ok(n) => n,
                Err(Error::Os { errno: libc::ENOENT, .. }) => continue,
                Err(e) => return Err(e),
            };
            let id_path = ids.join(&n);
            match crate::files::read_text(&id_path) {
                Ok(owner) if &owner == tap => crate::error::unlink_missing_ok(&id_path)?,
                Ok(_) => {}
                Err(Error::Os { errno: libc::ENOENT, .. } | Error::UnicodeDecode(_) | Error::Value(_)) => {}
                Err(e) => return Err(e),
            }
            crate::error::unlink_missing_ok(&taps.join(tap))?;
        }
        Ok(())
    })();
    crate::error::finish(released, crate::files::close_file(lock))
}

// --------------------------------------------------------------------------- log segments

pub const MIB: u64 = 1024 * 1024;
/// Bytes in one log segment. Kept a constant: the proxy and the connection collector run
/// confined without the store; the proxy's only input is the policy file.
pub const LOG_SEGMENT_BYTES: u64 = 128 * MIB;
/// How many log segments to keep (a constant, as above).
pub const LOG_SEGMENTS_KEPT: usize = 4;
/// The request and response bodies the proxy stores per fleet, after which a request's
/// bodies are no longer stored. Kept a constant: runs confined without the store; its only input is the policy file.
pub const CONTENT_BUDGET_BYTES: u64 = 2048 * MIB;

/// Segment `number` of `path`. 0 is the one being written, 1 the one before it.
pub fn segment(path: &Path, number: usize) -> PathBuf {
    let path = crate::files::lexical_path(path);
    if number == 0 {
        return path.to_path_buf();
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{number}"));
    path.with_file_name(name)
}

/// Append whole lines to a log kept as at most `kept`
/// segments of `segment_bytes`. A line that would take the segment being written past
/// `segment_bytes` starts a new one: each older segment moves up a number and the
/// oldest kept is removed. When one is removed, the new segment begins with
/// `marker(bytes removed)`, so a reader sees where the log has a gap. One writer per log.
pub struct SegmentedLog {
    pub path: PathBuf,
    pub segment_bytes: u64,
    pub kept: usize,
}

impl SegmentedLog {
    pub fn new(path: &Path) -> SegmentedLog {
        SegmentedLog { path: crate::files::lexical_path(path), segment_bytes: LOG_SEGMENT_BYTES, kept: LOG_SEGMENTS_KEPT }
    }

    fn open(&self) -> Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        if self.path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(Error::Value("open: embedded null character in path".into()));
        }
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o644)
            .open(&self.path)
            .map_err(|e| Error::from_io(&e, Some(&self.path)))
    }

    /// Append a full record and sync the segment. A new segment starts with a
    /// marker when rotation drops the oldest segment.
    pub(crate) fn append(&self, line: &[u8], marker: impl FnOnce(u64) -> Result<Vec<u8>>) -> Result<()> {
        use std::io::Write;

        let io_error = |error| Error::from_io(&error, Some(&self.path));
        let mut file = self.open()?;
        let size = file.metadata().map_err(io_error)?.len();
        if size != 0 && size.saturating_add(line.len() as u64) > self.segment_bytes {
            crate::files::close_file(file)?;
            file = self.rotate(marker)?;
        }
        let written = file.write_all(line).and_then(|()| file.sync_all()).map_err(io_error);
        crate::error::finish(written, crate::files::close_file(file))
    }

    fn rotate(&self, marker: impl FnOnce(u64) -> Result<Vec<u8>>) -> Result<std::fs::File> {
        use std::io::Write;

        let number = self.kept.saturating_sub(1);
        let oldest = segment(&self.path, number);
        let dropped = if oldest.exists() {
            oldest.metadata().map_err(|e| Error::from_io(&e, Some(&oldest)))?.len()
        } else {
            0
        };
        crate::error::unlink_missing_ok(&oldest)?;
        for number in (0..number).rev() {
            let from = segment(&self.path, number);
            if from.exists() {
                crate::error::replace(&from, &segment(&self.path, number + 1))?;
            }
        }
        let mut file = self.open()?;
        if dropped != 0 {
            file.write_all(&marker(dropped)?).map_err(|e| Error::from_io(&e, Some(&self.path)))?;
        }
        Ok(file)
    }
}
