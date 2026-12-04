//! An inotify-maintained count of the network leases the fleets hold.
//!
//! The driver, packer and cold store publish by rename, sometimes from another
//! process. Watch the directories before reading. Draining inotify at the start
//! of a request sees completed publications, including a previously absent file.
//! Lost notifications discard the index. Unsupported filesystems/platforms can
//! always answer from the original files.
use kernel::Result;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

// linux/inotify.h
const MODIFY: u32 = 0x02 | 0x04 | 0x08; // modify, attrib, close_write
const CHILD: u32 = 0x40 | 0x80 | 0x100 | 0x200; // moved_from/to, create, delete
const SELF: u32 = 0x400 | 0x800;
const OVERFLOW: u32 = 0x4000;
const IGNORED: u32 = 0x8000;
const ONLYDIR: u32 = 0x0100_0000;
const NOFOLLOW: u32 = 0x0200_0000;
const EVENT: usize = 16; // struct inotify_event without its name: i32 wd, u32 mask, cookie, len

/// ``Path.parent`` (the root is its own parent).
fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => path.to_path_buf(),
    }
}

/// ``Path.is_relative_to``.
fn relative_to(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

fn is_symlink(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
}

pub struct Watches {
    fd: i32,
    dirs: HashMap<i32, PathBuf>,
    paths: HashMap<PathBuf, i32>,
}

impl Drop for Watches {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
        }
    }
}

/// What a drain of the watch descriptor saw: the changed paths and the directories
/// whose watches were lost.
pub type Changes = (HashSet<PathBuf>, HashSet<PathBuf>);

impl Watches {
    pub fn new() -> Watches {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        Watches { fd: fd.max(-1), dirs: HashMap::new(), paths: HashMap::new() }
    }

    /// Watch the parent or nearest existing ancestor. Return the child whose next
    /// change invalidates this path (also for a missing parent).
    pub fn parent(&mut self, path: &Path) -> Option<PathBuf> {
        if self.fd < 0 {
            return None;
        }
        let directory = parent_of(path);
        if self.paths.contains_key(&directory) {
            return Some(path.to_path_buf());
        }
        if directory != parent_of(&directory) {
            let ancestor = self.parent(&directory);
            if ancestor.as_deref() != Some(directory.as_path()) {
                return ancestor;
            }
        }
        let name = CString::new(directory.as_os_str().as_bytes()).ok()?;
        let wd = unsafe { libc::inotify_add_watch(self.fd, name.as_ptr(), MODIFY | CHILD | SELF | ONLYDIR | NOFOLLOW) };
        if wd < 0 {
            let error = std::io::Error::last_os_error().raw_os_error();
            // A released archive can be a regular-file placeholder. A rename in its
            // parent can turn it back into a directory.
            if error == Some(libc::ENOENT) || (error == Some(libc::ENOTDIR) && !is_symlink(&directory)) {
                return Some(directory);
            }
            return None;
        }
        self.dirs.insert(wd, directory.clone());
        self.paths.insert(directory, wd);
        Some(path.to_path_buf())
    }

    /// Drain the pending events: None when there is no watch descriptor or the kernel
    /// queue overflowed (the caller discards its index).
    pub fn changes(&mut self) -> Result<Option<Changes>> {
        if self.fd < 0 {
            return Ok(None);
        }
        let mut changed = HashSet::new();
        let mut lost = HashSet::new();
        let mut buffer = vec![0u8; 65536];
        loop {
            let n = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if n < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EAGAIN) {
                    break;
                }
                return Err(kernel::Error::os(&error, None));
            }
            let data = &buffer[..n as usize];
            let mut pos = 0;
            while pos + EVENT <= data.len() {
                let field = |at: usize| u32::from_ne_bytes(data[pos + at..pos + at + 4].try_into().unwrap());
                let (wd, mask, size) = (field(0) as i32, field(4), field(12) as usize);
                pos += EVENT;
                let raw = &data[pos..pos + size];
                let name = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
                pos += size;
                if mask & OVERFLOW != 0 {
                    return Ok(None);
                }
                let Some(directory) = self.dirs.get(&wd) else { continue };
                if mask & (SELF | IGNORED) != 0 || (name.is_empty() && mask & 0x04 != 0) {
                    lost.insert(directory.clone());
                } else if !name.is_empty() {
                    changed.insert(directory.join(std::ffi::OsStr::from_bytes(name)));
                }
            }
        }
        // A moved subtree keeps its inode watches under the old names. Forget those
        // descriptors, including descendants that got no MOVE_SELF. The next lookup
        // registers the new paths.
        if !lost.is_empty() {
            let gone: Vec<(PathBuf, i32)> = self
                .paths
                .iter()
                .filter(|(path, _)| lost.iter().any(|parent| relative_to(path, parent)))
                .map(|(p, wd)| (p.clone(), *wd))
                .collect();
            for (path, wd) in gone {
                self.paths.remove(&path);
                self.dirs.remove(&wd);
                unsafe { libc::inotify_rm_watch(self.fd, wd) };
            }
        }
        Ok(Some((changed, lost)))
    }
}

impl Default for Watches {
    fn default() -> Self {
        Watches::new()
    }
}

struct LeasesState {
    watches: Watches,
    initialized: bool,
    held: HashSet<PathBuf>,
}

/// Count the fleets whose record's network section leases a slot. After seeding, a
/// publication reads only the affected record (`<controlRoot>/fleet-control/NAME/fleet.json`).
pub struct NetworkLeases {
    root: PathBuf,
    projects: PathBuf,
    lock: Mutex<LeasesState>,
}

impl NetworkLeases {
    pub fn new(root: &Path) -> NetworkLeases {
        NetworkLeases {
            root: root.to_path_buf(),
            projects: root.join(kernel::fleet_record::HOME),
            lock: Mutex::new(LeasesState { watches: Watches::new(), initialized: false, held: HashSet::new() }),
        }
    }

    /// `home`: a fleet's control directory, `fleet-control/NAME`.
    fn update(root: &Path, s: &mut LeasesState, work: &Path) -> Result<bool> {
        let path = work.join(kernel::fleet_record::NAME);
        let watched = s.watches.parent(&path);
        let fleet = root.join("projects").join(work.file_name().unwrap_or_default());
        let held = network::record::read(&fleet).is_ok_and(|n| n.lease == network::record::Lease::Leased);
        if held {
            s.held.insert(work.to_path_buf());
        } else {
            s.held.remove(work);
        }
        Ok(watched.is_some() && !is_symlink(&path))
    }

    pub fn count(&self) -> Result<usize> {
        let mut s = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let events = s.watches.changes()?;
        let reseed = match &events {
            None => true,
            Some((changed, lost)) => {
                !s.initialized
                    || changed.contains(&self.projects)
                    || lost.iter().any(|parent| relative_to(&self.projects, parent))
            }
        };
        if reseed {
            s.watches = Watches::new();
            s.held.clear();
            s.initialized = s.watches.parent(&self.projects.join("child")).is_some();
            let mut works: Vec<PathBuf> = match std::fs::read_dir(&self.projects) {
                Ok(entries) => entries.filter_map(|e| e.ok().map(|e| e.path())).collect(),
                Err(_) => vec![],
            };
            works.sort();
            for work in works {
                let watched = Self::update(&self.root, &mut s, &work)?;
                s.initialized &= watched;
            }
        } else {
            let (changed, lost) = events.unwrap();
            let mut dirty = HashSet::new();
            for path in changed.iter().chain(lost.iter()) {
                if let Ok(rest) = path.strip_prefix(&self.projects) {
                    let parts: Vec<&std::ffi::OsStr> = rest.iter().collect();
                    let tail: Vec<&[u8]> = parts.iter().skip(1).map(|p| p.as_bytes()).collect();
                    if parts.len() == 1 || tail == [kernel::fleet_record::NAME.as_bytes()] {
                        dirty.insert(self.projects.join(parts[0]));
                    }
                }
            }
            for work in dirty {
                let watched = Self::update(&self.root, &mut s, &work)?;
                s.initialized &= watched;
            }
        }
        Ok(s.held.len())
    }
}

/// The last four roots' indexes.
fn cached<T>(cache: &Mutex<Vec<(PathBuf, Arc<T>)>>, root: &Path, make: impl FnOnce() -> T) -> Arc<T> {
    let mut entries = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(i) = entries.iter().position(|(r, _)| r == root) {
        let hit = entries.remove(i);
        let value = hit.1.clone();
        entries.push(hit);
        return value;
    }
    let value = Arc::new(make());
    entries.push((root.to_path_buf(), value.clone()));
    if entries.len() > 4 {
        entries.remove(0);
    }
    value
}

static LEASES: LazyLock<Mutex<Vec<(PathBuf, Arc<NetworkLeases>)>>> = LazyLock::new(Default::default);

pub fn leases(root: &Path) -> Arc<NetworkLeases> {
    cached(&LEASES, root, || NetworkLeases::new(root))
}

/// A deleted fleet's lease is no longer counted.
pub fn forget(work: &Path) -> Result<()> {
    let root = parent_of(&parent_of(work));
    let network = leases(&root);
    let home = kernel::fleet_record::home(work)?;
    network.lock.lock().unwrap_or_else(|p| p.into_inner()).held.remove(&home);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_count_leased_sections_and_follow_publications() {
        let root = tempfile::tempdir().unwrap();
        let (a, b) = (root.path().join("projects/a"), root.path().join("projects/b"));
        network::record::hold(&a, "aaaaaaa0", 130, Default::default()).unwrap();
        network::record::update(&b, |n| Ok(n.slot = Some(131))).unwrap();
        let index = NetworkLeases::new(root.path());
        assert_eq!(index.count().unwrap(), 1, "a released section holds no lease");
        // A record's write (a rename) reaches the index through inotify.
        network::record::hold(&b, "bbbbbbb0", 131, Default::default()).unwrap();
        assert_eq!(index.count().unwrap(), 2);
        network::record::update(&a, |n| Ok(n.lease = network::record::Lease::Released)).unwrap();
        assert_eq!(index.count().unwrap(), 1);
    }

    #[test]
    fn a_missing_projects_directory_counts_nothing() {
        assert_eq!(NetworkLeases::new(Path::new("/nonexistent/fixture")).count().unwrap(), 0);
    }

}
