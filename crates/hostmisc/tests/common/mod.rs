//! Temporary directories and file times for the tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// A temporary directory, its path resolved (removed when dropped).
pub struct Temp(tempfile::TempDir, pub PathBuf);

impl Temp {
    pub fn new() -> Temp {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        Temp(dir, path)
    }
    pub fn join(&self, rest: impl AsRef<Path>) -> PathBuf {
        self.1.join(rest)
    }
}

/// Set a file's access and modification times to `seconds` since the epoch.
pub fn set_times(path: &Path, seconds: f64) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(seconds);
    let times = std::fs::FileTimes::new().set_accessed(time).set_modified(time);
    std::fs::File::open(path).unwrap().set_times(times).unwrap();
}
