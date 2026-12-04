//! Keep the page cache for active data, not for archive bytes read once.
use std::os::fd::RawFd;

/// Bytes read between two drops.
pub const WINDOW: u64 = 8 << 20;

/// The kernel asked to drop ``fd``'s cached pages in
/// ``[offset, offset + length)`` (0: to the end). Best effort.
pub fn drop(fd: RawFd, offset: u64, length: u64) {
    // SAFETY: advice on an open descriptor; a failure changes nothing but memory.
    unsafe { libc::posix_fadvise(fd, offset as i64, length as i64, libc::POSIX_FADV_DONTNEED) };
}

/// Read front to back once (a larger readahead).
pub fn sequential(fd: RawFd) {
    // SAFETY: as above.
    unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
}

/// A file read once; ``advance(position)`` drops what lies behind every
/// ``WINDOW``, ``close()`` the rest.
pub struct Reading {
    fd: RawFd,
    dropped: u64,
}

impl Reading {
    pub fn new(fd: RawFd) -> Reading {
        sequential(fd);
        Reading { fd, dropped: 0 }
    }
    pub fn advance(&mut self, position: u64) {
        if position - self.dropped >= WINDOW {
            drop(self.fd, self.dropped, position - self.dropped);
            self.dropped = position;
        }
    }
    pub fn close(self) {
        drop(self.fd, 0, 0);
    }
}
