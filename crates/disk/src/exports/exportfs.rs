//! Every directory a fleet's file server exports is a filesystem of its own.
//!
//! The server opens files by handle and does not confine a handle to the exported
//! directory (sealed): what a guest can reach is the whole filesystem an export is on.
//! So an export is never a directory of the node's data filesystem. It is an XFS image,
//! loop-mounted on the export's own path; every other part of the node keeps using that
//! path. With the sealed start of the server (sealed, nfs), everything in the
//! server's mount namespace is something the fleet's guests may reach.
//!
//! **What is an image.** A fleet's registry `fleet/` (read-only to guests); each
//! writable volume `volumes/<name>`; each dataset version of the node's cache
//! (`<controlRoot>/datasets/<digest>`), which a read-only volume (or an image build's
//! seed) exports and several fleets may export at once; and, in a fleet with private
//! volumes (scope `vm`), each VM's `volumes/<name>/vms/<id>` and `fleet/vms/<id>`,
//! the only exports of those that VM has. Those are images inside the volume's and the
//! registry's images (a loop file in a loop-mounted filesystem), mounted on their
//! directories there; nothing exports the fleet-wide images they are in. An image on the
//! data filesystem is about 64 MiB of real disk when empty (mkfs.xfs's smallest log for a
//! filesystem this size, which it writes); one inside another image costs that image
//! about 2.5 MiB of written blocks (the rest of its log is allocated but never written
//! there), so a private fleet's two images per VM cost the node about 2.5 MiB each,
//! counted in its limits as below.
//!
//! **The image file** is `<directory>/export.img`, inside the directory it is mounted
//! over, so it is hidden while mounted. It therefore belongs to the XFS project that
//! directory already has (the fleet's tenant project for its volumes, its overhead
//! project for `fleet/`): no label changes, and removing the workspace once it
//! is unmounted removes the image. It is a sparse file of `SIZE_MIB` (the largest
//! disk quota a fleet may have), made with a 64 MiB log (about 65 MiB allocated when
//! empty), attached through a loop device with direct I/O and mounted `OPTIONS`:
//! `discard` returns deleted blocks to the data filesystem; `nosuid,nodev` as the
//! workspaces' own mount, since guests write it as root. Only an image this module made
//! is ever mounted: it carries the extended attribute `MARK`, which neither a guest
//! (over NFS) nor the unprivileged controller can set, so a file a tenant named
//! `export.img` is content, never a filesystem the node would mount.
//!
//! **Limits.** The data filesystem's project quota still bounds the fleet's total: its
//! VM disks plus the allocated blocks of its images. When that outer limit is reached
//! first, writers get ENOSPC, the image stays mounted and readable, and it unmounts
//! cleanly. Inside an image the root directory has the project label of the directory it
//! covers (same id, inheriting), and the fleet's block and inode limits are applied to
//! that project (`limit`; disk_quota.Quotas sets both together): a guest sees its
//! quota in `df`, and the inode limit, which the outer quota cannot see through one
//! file, holds. An image inside another (a VM's, in a private volume's image) has
//! the same limits inside it, while its file in the outer image carries no project: it
//! would otherwise count the 64 MiB its log has allocated (unwritten) against the outer
//! image's limit once per VM. What it really writes is counted by the data filesystem's
//! project, the bound on the fleet's total.
//!
//! **ensure(path)** makes `path` the mount of its image and is idempotent: nothing to do
//! when it is; an image already there is mounted; a directory without one gets one
//! (`build`), holding whatever the directory held.
//!
//! **A directory becomes an image in place** (`build`; "adoption" when it has content:
//! a seed the controller copied, a restored volume). Nothing of the fleet runs. The
//! directory itself is never renamed or moved by this module: with project quotas XFS
//! refuses a rename or link into an inheriting directory of another project (EXDEV), and
//! `volumes/` (the tenant project) lies in the workspace (the overhead project). Every
//! step stays inside the directory or makes something new:
//!
//! 1. the image is made in a file without a name, in the directory (so in its project);
//! 2. it is mounted aside, on the new empty directory `<name>.adopting` beside it, its
//!    root given the directory's label, and the content is copied in (owners, modes,
//!    times, extended attributes, hard links between regular files, holes; relative to
//!    directory descriptors, so no path length or nesting depth stops it), flushed, and
//!    unmounted;
//! 3. the image gets a name in the directory, `.export.img.<random>`: from this link on
//!    the image is the export (the commit);
//! 4. everything else in the directory is removed, the image is renamed `export.img`
//!    (within the directory), `<name>.adopting` is removed, and the image is mounted.
//!
//! A crash before step 3 leaves the directory exactly as it was (the nameless image is
//! gone, or its mount aside is undone); a crash after it leaves a complete image beside
//! what is still to be removed. `<name>.adopting` exists throughout and says which:
//! `settle_inner` (in every `ensure`; `settle` alone, which the driver runs before the
//! fleet's disk admission looks at the workspace) finishes step 4 when the directory holds
//! a marked `.export.img.*`, and otherwise only removes the leftover mount point.
//!
//! **Which images are mounted.** An image is unmounted only through the guard of
//! unmounts (an unmount can hang in the kernel, and every unmount on the machine after
//! it: the guard starts none while one is stuck or a writeback drain runs). Mounts are
//! held by their users: a fleet's start mounts its images and its stop releases them; a
//! job or a reader of a stopped fleet mounts what it reads under a hold (run_storage) and
//! the last holder to let go unmounts (`let_go`); `release` also runs before a directory
//! is removed (a release of the fleet's run data, a build's trim, a dataset version's
//! eviction, an archive snapshot's removal). When the service starts, mounts nobody holds
//! and no running fleet uses are released (`release_unheld`); nothing is mounted ahead of
//! a reader.
//!
//! **Unmounted images.** An image that is not mounted leaves `export.img` alone in its
//! directory; `unavailable`/`require` tell that state (and an adoption under way)
//! apart from the fleet's data, for everything that reads or archives a workspace:
//! nothing treats the directory underneath as the export's content.
//!
//! **Why one image per export is enough** (with nfs's server table): Ganesha refuses a
//! handle whose filesystem is not one of the export the handle names, and an export
//! whose CLIENT list does not hold the asking address; but it follows a LOOKUP across a
//! mount boundary into any filesystem in its table, within one request. So no export may
//! be a directory of a filesystem holding another export's files, and the server's table
//! (its /etc/mtab, nfs mtab) lists the exports' filesystems alone: the directories the
//! mounts sit in, the configuration and the program root are unknown to it and
//! unreachable. Held by tests/test_export_isolation.rs (VM A forging VM B's handles).
//!
//! Fleet lifecycle operations run under the fleet's lifecycle lock; `ensure` and
//! `release` also take a lock of their own per export path (under `locks`), so the
//! node's start, a reader's mount and a release never decide about one image at once,
//! and many images can be made or mounted side by side. Making an image (`build`)
//! runs outside that lock: only a lifecycle operation of the fleet makes one, and the
//! others skip a directory being made (its `<name>.adopting` is there).

use crate::exports::errors::{finally, Error, Result};
use crate::exports::paths;
use crate::exports::sealed;
use crate::exports::system;
use crate::exports::unmounts::{Options, Unmounts};
use indexmap::IndexMap;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::ffi::{CStr, CString, OsString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const IMAGE: &str = "export.img";
pub const MARK: &str = "trusted.multiplet.export";
/// `LIMITS["max_fleet_disk_mib"].default` (multiplet_spec.limit_registry).
pub const SIZE_MIB: u64 = 4_194_304;
pub const LOG: &str = "size=64m";
pub const OPTIONS: &str = "noatime,discard,prjquota,nosuid,nodev";
pub const ADOPTING: &str = ".adopting";
pub const PENDING: &str = ".export.img.";
/// A workspace's exports: these directories, each directory of VOLUMES, and in a fleet
/// with private volumes (PRIVATE: {"volumes": [names]}, written by driver.make_private)
/// each directory of fleet/VMS and of <volume>/VMS for each private volume.
pub const DIRECTORIES: [&str; 1] = ["fleet"];
pub const VOLUMES: &str = "volumes";
pub const PRIVATE: &str = "runtime/private-volumes.json";
pub const VMS: &str = "vms";
pub const LOCKS: &str = "/run/multiplet/export-locks"; // root's: one lock file per export path
pub const MOUNTINFO: &str = "/proc/self/mountinfo";
pub const MOUNTERS: usize = 16; // images mounted side by side at the node's start or for a reader
pub const LINKS_HELD: usize = 512;
pub const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
pub const FIFREEZE: u64 = 0xC004_5877; // _IOWR('X', 119, int)
pub const FITHAW: u64 = 0xC004_5878; // _IOWR('X', 120, int)

// XFS project labels (struct fsxattr: xflags, extsize, nextents, projid,
// cowextsize, 8 bytes of padding).
pub const FS_IOC_FSGETXATTR: u64 = 0x801C_581F;
pub const FS_IOC_FSSETXATTR: u64 = 0x401C_5820;
pub const PROJINHERIT: u32 = 0x200; // FS_XFLAG_PROJINHERIT

/// The XFS attributes of an open inode.
pub fn quota_attrs(fd: i32) -> Result<[u32; 5]> {
    let mut raw = [0u32; 7];
    if system::retry_eintr(|| unsafe { libc::ioctl(fd, FS_IOC_FSGETXATTR as _, raw.as_mut_ptr()) }) != 0 {
        return Err(Error::last_os(None));
    }
    Ok([raw[0], raw[1], raw[2], raw[3], raw[4]])
}

/// Assign the open file or directory to `project`
/// (a directory also the inherit flag, when `inherit`). Returns whether anything changed.
pub fn quota_label(fd: i32, project: u32, inherit: bool) -> Result<bool> {
    let attrs = quota_attrs(fd)?;
    let flags = if inherit { attrs[0] | PROJINHERIT } else { attrs[0] & !PROJINHERIT };
    if (attrs[0], attrs[3]) == (flags, project) {
        return Ok(false);
    }
    let raw = [flags, attrs[1], attrs[2], project, attrs[4], 0, 0];
    if system::retry_eintr(|| unsafe { libc::ioctl(fd, FS_IOC_FSSETXATTR as _, raw.as_ptr()) }) != 0 {
        return Err(Error::last_os(None));
    }
    Ok(true)
}

/// Mark `fd` as an export image (the xattr only root sees).
fn mark_image(fd: i32) -> Result<()> {
    let name = CString::new(MARK).expect("constant xattr name");
    plain(unsafe { libc::fsetxattr(fd, name.as_ptr(), b"1".as_ptr().cast(), 1, 0) }).map_err(|e| e.with_fd(fd))
}

fn fsync(fd: i32) -> Result<()> {
    plain(system::retry_eintr(|| unsafe { libc::fsync(fd) }))
}

fn syncfs(fd: i32) -> Result<()> {
    if unsafe { libc::syncfs(fd) } != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(Error::os(errno, "syncfs"));
    }
    Ok(())
}

pub struct Exportfs {
    pub locks: PathBuf,
    pub mountinfo: PathBuf,
    /// `/sys/block`: where a loop device names its backing file.
    pub sys_block: PathBuf,
    pub size_mib: u64,
    pub busy_wait_s: f64,
    pub release_wait_s: f64,
    pub unmounts: Arc<Unmounts>,
}

/// The lock of one export path, released (unlocked, then closed) when dropped.
pub struct Locked(multiplet_kernel::fs::Locked);

impl Locked {
    pub fn close(self) -> Result<()> {
        self.0.finish().map_err(|e| Error::from_errno(e.errno.unwrap_or(libc::EIO), None))
    }
}

fn adopting(path: &Path) -> Result<PathBuf> {
    let name = paths::basename(&paths::display_path(path));
    if name.is_empty() {
        return Err(Error::Invalid(format!("{} has an empty name", paths::quote(&paths::display_path(path)))));
    }
    Ok(path.parent().unwrap_or(Path::new("")).join(crate::exports::text::fsencode(&(name + ADOPTING))?))
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::from_io(&e, Some(path))
}

use system::close_fd as close;

fn open(path: &Path, flags: i32, mode: u32) -> Result<i32> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Invalid("open: embedded null character in path".into()))?;
    let fd = system::retry_eintr(|| unsafe { libc::open(name.as_ptr(), flags, mode as libc::c_uint) });
    if fd < 0 {
        return Err(Error::last_os(Some(path)));
    }
    Ok(fd)
}

fn openat(dir: i32, name: &CStr, flags: i32, mode: u32) -> Result<i32> {
    let fd = system::retry_eintr(|| unsafe { libc::openat(dir, name.as_ptr(), flags, mode as libc::c_uint) });
    if fd < 0 {
        return Err(Error::last_os(Some(Path::new(OsStr::from_bytes(name.to_bytes())))));
    }
    Ok(fd)
}

fn at(result: i32, name: &CStr) -> Result<()> {
    if result != 0 {
        return Err(Error::last_os(Some(Path::new(OsStr::from_bytes(name.to_bytes())))));
    }
    Ok(())
}

fn link_at(source: &CStr, dir: i32, dest: &CStr) -> Result<()> {
    if unsafe { libc::linkat(libc::AT_FDCWD, source.as_ptr(), dir, dest.as_ptr(), libc::AT_SYMLINK_FOLLOW) } == 0 { return Ok(()); }
    Err(Error::two_paths(&std::io::Error::last_os_error(), Path::new(OsStr::from_bytes(source.to_bytes())), Path::new(OsStr::from_bytes(dest.to_bytes()))))
}

fn plain(result: i32) -> Result<()> {
    if result != 0 {
        return Err(Error::last_os(None));
    }
    Ok(())
}

/// Directory entry names in filesystem order.
pub fn listdir(path: &Path) -> Result<Vec<OsString>> {
    paths::check_path(path, "listdir")?;
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    let stream = unsafe { libc::opendir(name.as_ptr()) };
    if stream.is_null() { return Err(Error::last_os(Some(path))); }
    let result = directory_entries(stream, |s| unsafe { libc::readdir(s) });
    // Ignore closedir's result so it cannot mask a read error.
    unsafe { libc::closedir(stream); }
    Ok(result.map_err(io(path))?.into_iter().map(|n| OsStr::from_bytes(n.as_bytes()).to_owned()).collect())
}

fn duplicate(fd: i32) -> Result<i32> {
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 { Err(Error::last_os(None)) } else { Ok(copy) }
}

/// Read directory entry names from an open directory descriptor.
fn listdir_fd(fd: i32) -> Result<Vec<CString>> {
    read_names(fd, |stream| unsafe { libc::readdir(stream) })
}

fn read_names(fd: i32, mut next: impl FnMut(*mut libc::DIR) -> *mut libc::dirent) -> Result<Vec<CString>> {
    let copy = duplicate(fd)?;
    let stream = unsafe { libc::fdopendir(copy) };
    if stream.is_null() {
        let error = Error::last_os(None).with_fd(fd);
        let _ = close(copy);
        return Err(error);
    }
    let result = directory_entries(stream, &mut next);
    unsafe { libc::rewinddir(stream); libc::closedir(stream); }
    result.map_err(|e| Error::from_io(&e,None).with_fd(fd))
}

fn directory_entries(stream: *mut libc::DIR, mut next: impl FnMut(*mut libc::DIR) -> *mut libc::dirent) -> std::io::Result<Vec<CString>> {
    let mut names = Vec::new();
    loop {
        unsafe { *libc::__errno_location() = 0 };
        let entry = next(stream);
        if entry.is_null() {
            let errno = unsafe { *libc::__errno_location() };
            return if errno == 0 { Ok(names) } else { Err(std::io::Error::from_raw_os_error(errno)) };
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." { names.push(name.to_owned()); }
    }
}

fn read_xattr(initial: usize, mut read: impl FnMut(&mut [u8]) -> isize) -> Result<Vec<u8>> {
    // A small buffer first, then Linux's full xattr limit on ERANGE.
    for size in [initial, 65536] {
        let mut buffer = vec![0; size];
        let n = read(&mut buffer);
        if n >= 0 { buffer.truncate(n as usize); return Ok(buffer); }
        if size == 65536 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) {
            return Err(Error::last_os(None));
        }
    }
    unreachable!()
}

pub(crate) fn fstat(fd: i32) -> Result<libc::stat> {
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    plain(system::retry_eintr(|| unsafe { libc::fstat(fd, &mut info) }))?;
    Ok(info)
}

fn times(info: &libc::stat) -> [libc::timespec; 2] {
    [
        libc::timespec { tv_sec: info.st_atime, tv_nsec: info.st_atime_nsec },
        libc::timespec { tv_sec: info.st_mtime, tv_nsec: info.st_mtime_nsec },
    ]
}

/// Decode the octal escapes used in Linux mountinfo fields.
pub fn unescape(field: &str) -> Result<String> {
    let mut parts = field.split('\\');
    let mut decoded = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let ch = match part.get(..3) {
            Some("040") => ' ',
            Some("011") => '\t',
            Some("012") => '\n',
            Some("134") => '\\',
            _ => return Err(Error::Invalid(format!("Invalid mountinfo escape in {field:?}"))),
        };
        decoded.push(ch);
        decoded.push_str(&part[3..]);
    }
    Ok(decoded)
}

fn malformed(_line: &str) -> Error {
    Error::Fault(crate::exports::errors::Fault::MissingIndex, "index out of bounds".into())
}

/// The names of the workspace's private volumes (`PRIVATE`), or
/// none.
pub fn private_volumes(work: &Path) -> Vec<String> {
    #[derive(Deserialize)]
    struct Record {
        volumes: Vec<VolumeName>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum VolumeName {
        Name(String),
        Unknown(serde::de::IgnoredAny),
    }
    let Some(record) = system::read_record::<Record>(&work.join(PRIVATE)).ok().flatten() else {
        return Vec::new();
    };
    record.volumes.into_iter().filter_map(|name| match name {
        VolumeName::Name(name) => Some(name),
        VolumeName::Unknown(_) => None,
    }).collect()
}

/// The directories in `path` that are exports of their own: not one
/// being made, nor a hidden one (a private volume's copy under way, `.<id>.partial`).
fn children(path: &Path) -> Result<Vec<PathBuf>> {
    if !paths::real_dir(path) {
        return Ok(Vec::new());
    }
    let mut names: Vec<OsString> = listdir(path)?.into_iter().filter(|name| !name.as_bytes().ends_with(ADOPTING.as_bytes()) && !name.as_bytes().starts_with(b".")).collect();
    names.sort_by_cached_key(|n| paths::filename_key(n));
    Ok(names.into_iter().map(|name| path.join(name)).collect())
}

fn name_of(path: &Path) -> String {
    path.file_name().map(crate::exports::text::fsdecode).unwrap_or_default()
}

/// The private exports inside the export `path` (its `vms/<id>`: the
/// registry's, and a private volume's), which are seen once `path` itself is mounted.
pub fn private(path: &Path) -> Result<Vec<PathBuf>> {
    let path = &paths::path(path);
    let parent = path.parent().unwrap_or(Path::new("/"));
    if name_of(parent) == VOLUMES {
        if !private_volumes(parent.parent().unwrap_or(Path::new("/"))).contains(&name_of(path)) {
            return Ok(Vec::new());
        }
    } else if !DIRECTORIES.contains(&name_of(path).as_str()) || private_volumes(parent).is_empty() {
        return Ok(Vec::new());
    }
    Ok(children(&path.join(VMS))?.into_iter().filter(|child| paths::real_dir(child)).collect())
}

/// The workspace's top-level export directories that exist (`fleet`, each
/// volume), not the private exports inside them: what a reader without root may look
/// at (it never lists inside a guest-written directory).
pub fn roots(work: &Path) -> Result<Vec<PathBuf>> {
    let work = &paths::path(work);
    let mut found: Vec<PathBuf> = DIRECTORIES.iter().map(|name| work.join(name)).collect();
    found.extend(children(&work.join(VOLUMES))?);
    Ok(found.into_iter().filter(|path| paths::real_dir(path)).collect())
}

/// The export directories of the workspace `work` that exist, each
/// before the private exports inside it.
pub fn exports(work: &Path) -> Result<Vec<PathBuf>> {
    let mut found = roots(work)?;
    for path in found.clone() {
        found.extend(private(&path)?);
    }
    Ok(found)
}

impl Exportfs {
    pub fn new(unmounts: Arc<Unmounts>) -> Self {
        Exportfs {
            locks: PathBuf::from(LOCKS),
            mountinfo: PathBuf::from(MOUNTINFO),
            sys_block: PathBuf::from("/sys/block"),
            size_mib: SIZE_MIB,
            busy_wait_s: multiplet_config::get().volumes.busy_unmount_wait_s,
            release_wait_s: multiplet_config::get().volumes.release_unmount_wait_s,
            unmounts,
        }
    }

    fn tool(&self, words: &[&str], paths: &[&Path], timeout: f64, check: bool) -> Result<String> {
        let argv: Vec<OsString> = words.iter().map(OsString::from).chain(paths.iter().map(|p| p.as_os_str().to_owned())).collect();
        system::run(&argv, timeout as i64, check)
    }

    fn mount_table(&self, mut row: impl FnMut(&str) -> Result<()>) -> Result<()> {
        use std::io::BufRead;
        let file = std::fs::File::open(&self.mountinfo).map_err(io(&self.mountinfo))?;
        let mut reader = std::io::BufReader::new(file);
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes).map_err(io(&self.mountinfo))? != 0 {
            let line = crate::exports::text::fsdecode(std::ffi::OsStr::from_bytes(&bytes));
            row(&line)?;
            bytes.clear();
        }
        Ok(())
    }

    /// `(filesystem type, source)` of the mount at exactly `path`
    /// (the one on top), or None.
    pub fn mount_of(&self, path: &Path) -> Result<Option<(String, String)>> {
        paths::check_path(path,"lstat")?;
        let wanted = paths::display_path(&paths::realpath(path));
        let mut found = None;
        self.mount_table(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if unescape(fields.get(4).ok_or_else(|| malformed(line))?)? == wanted {
                let dash = fields.iter().position(|f| *f == "-").ok_or_else(|| Error::Invalid("list.index(x): x not in list".into()))?;
                let (kind, source) = (fields.get(dash + 1), fields.get(dash + 2));
                found = Some((kind.ok_or_else(|| malformed(line))?.to_string(), unescape(source.ok_or_else(|| malformed(line))?)?));
            }
            Ok(())
        })?;
        Ok(found)
    }

    /// The file behind a loop device, as the kernel names it
    /// (`... (deleted)` for one without a name), or None.
    pub fn backing(&self, device: &str) -> Result<Option<String>> {
        let encoded = crate::exports::text::fsencode(device)?;
        let name = Path::new(&encoded).file_name().unwrap_or_default();
        match system::read_text(&self.sys_block.join(name).join("loop/backing_file")) {
            Ok(text) => Ok(Some(text.trim_end_matches('\n').into())),
            Err(e) if e.is_os() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The backing file's name when an XFS filesystem on a loop
    /// device is mounted at `path`, else None.
    pub fn image_mount(&self, path: &Path) -> Result<Option<String>> {
        paths::check_path(path,"lstat")?;
        let found = if sealed::mount_point(path) { self.mount_of(path)? } else { None };
        match found {
            Some((kind, source)) if kind == "xfs" && source.starts_with("/dev/loop") => self.backing(&source),
            _ => Ok(None),
        }
    }

    /// Whether `path` is the mount of its own image.
    pub fn mounted(&self, path: &Path) -> Result<bool> {
        Ok(self.image_mount(path)? == Some(paths::display_path(&paths::realpath(path).join(IMAGE))))
    }

    /// The loop devices through which a filesystem on `image`
    /// is still mounted somewhere: a device `mount` attached is detached right after
    /// the mount (autoclear), so it stays only while a superblock holds it, whether in
    /// this namespace, in a file server's sealed namespace that has not been torn down
    /// yet, or in an unmount still shutting the filesystem down. XFS refuses a second
    /// mount of that filesystem (its UUID) until it is gone. A device attached and not
    /// cleared on close (a crash between attach and mount) holds no filesystem and is
    /// not listed.
    pub fn still_mounted(&self, image: &Path) -> Result<Vec<String>> {
        Ok(self.held_images()?.remove(&paths::display_path(&paths::realpath(image))).unwrap_or_default())
    }

    /// Every image a filesystem is still mounted from, with its loop devices: one pass
    /// over the machine's loop devices, however many images are then looked up.
    fn held_images(&self) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let mut held: std::collections::HashMap<String, Vec<String>> = Default::default();
        let Ok(entries) = std::fs::read_dir(&self.sys_block) else { return Ok(held) };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let autoclear = || system::read_text(&self.sys_block.join(&name).join("loop/autoclear")).is_ok_and(|t| t.trim() == "1");
            if name.starts_with("loop") && autoclear() {
                let device = format!("/dev/{name}");
                if let Some(image) = self.backing(&device)? {
                    held.entry(image).or_default().push(device);
                }
            }
        }
        held.values_mut().for_each(|devices| devices.sort());
        Ok(held)
    }

    /// None when every image of the workspace `work` can be
    /// mounted here; else why not: one not mounted here whose filesystem is still
    /// mounted somewhere (`still_mounted`: after a stop, until the file server's
    /// namespace and the stop's unmount have let go of it). Whatever mounts a stopped
    /// fleet's images (a pack) waits for this instead of failing on the mount.
    pub fn let_go_pending(&self, work: &Path) -> Result<Option<String>> {
        let held = self.held_images()?;
        for path in exports(work)? {
            let image = path.join(IMAGE);
            if sealed::mount_point(&path) || !paths::lexists(&image) {
                continue;
            }
            if let Some(devices) = held.get(&paths::display_path(&paths::realpath(&image))) {
                return Ok(Some(format!(
                    "another mount of the storage image of {} exists ({}): its file server or an unmount has not let go of it yet",
                    name_of(&path),
                    devices.join(", ")
                )));
            }
        }
        Ok(None)
    }

    /// Whether the directory `path` is in an export image (a
    /// private volume's VM directories, in its image; the registry's).
    fn within_image(&self, path: &Path) -> Result<bool> {
        let real = paths::realpath(path);
        let mut above = real.parent().unwrap_or(Path::new("/")).to_path_buf();
        while !sealed::mount_point(&above) {
            match above.parent() {
                Some(parent) => above = parent.to_path_buf(),
                None => break,
            }
        }
        self.mounted(&above)
    }

    /// Mount the image of `path` on it. One inside
    /// another image first loses its project there (module doc, Limits): only now, once
    /// named, since XFS refuses to link or rename a file of another project into the
    /// inheriting directory it is in.
    fn mount_image(&self, path: &Path, read_only: bool) -> Result<()> {
        if self.within_image(path)? {
            let fd = open(&path.join(IMAGE), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0)?;
            let labelled = quota_label(fd, 0, false);
            close(fd)?;
            labelled?;
        }
        self.mount(&path.join(IMAGE), path, read_only)
    }

    /// Whether `image` is a regular file this module made (root only:
    /// nobody else reads the attribute).
    pub fn ours(&self, image: &Path) -> Result<bool> {
        paths::check_path(image, "lstat")?;
        let Ok(info) = std::fs::symlink_metadata(image) else { return Ok(false) };
        if !info.file_type().is_file() {
            return Ok(false);
        }
        let filename = CString::new(image.as_os_str().as_bytes()).unwrap();
        let name = CString::new(MARK).expect("constant xattr name");
        Ok(read_xattr(128, |buf| unsafe {
            libc::lgetxattr(filename.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
        }).is_ok_and(|value| !value.is_empty()))
    }

    /// None, or why the directory `path` must not be read as the
    /// export's content: its image is not mounted (`export.img` alone in it), or it is
    /// being adopted. Needs no privilege: as root only a file with `MARK` counts as an
    /// image; without the right to read that attribute (the controller), a file of that
    /// name alone in its directory does, and the controller then asks the host service
    /// (Controller.exports_readable), whose answer is root's. A directory that never had
    /// an image is its own content.
    pub fn unavailable(&self, path: &Path) -> Result<Option<String>> {
        let path = &paths::path(path);
        if paths::lexists(&adopting(path)?) {
            // or was, until a crash: settled at its next start
            return Ok(Some(format!("{} is being moved into its storage image", name_of(path))));
        }
        paths::check_path(path,"lstat")?;
        if sealed::mount_point(path) {
            // And each private export inside it: a reader of a private volume reads vms/<id> too.
            for child in private(path).unwrap_or_default() {
                if let Some(issue) = self.unavailable(&child)? { return Ok(Some(issue)); }
            }
            return Ok(None);
        }
        let image = path.join(IMAGE);
        if !paths::lexists(&image) || (unsafe { libc::geteuid() } == 0 && !self.ours(&image)?) {
            return Ok(None);
        }
        if listdir(path).is_ok_and(|names| names == [IMAGE]) {
            return Ok(Some(format!(
                "the storage image of {} is not mounted (the node mounts it when it starts, a stopped fleet's when it is read; see the multiplet-host log)",
                name_of(path)
            )));
        }
        Ok(None)
    }

    /// For whatever reads or archives export directories: Unavailable
    /// when one is not there to be read (`unavailable`).
    pub fn require(&self, paths: &[&Path]) -> Result<()> {
        for path in paths {
            if let Some(problem) = self.unavailable(path)? {
                return Err(Error::Unavailable(format!("this fleet's files cannot be read now: {problem}")));
            }
        }
        Ok(())
    }

    /// The name of the lock file of `path` under `locks`.
    pub fn lock_name(path: &Path) -> Result<String> {
        if path.as_os_str().as_bytes().contains(&0) {
            return Err(Error::Invalid("lstat: embedded null character in path".into()));
        }
        Ok(hex::encode(Sha256::digest(paths::realpath(path).as_os_str().as_bytes()))[..32].to_string())
    }

    /// The lock of the export `path`: a file of its own under `locks`,
    /// named by the path, so exports are decided about one at a time each and side by
    /// side.
    pub fn locked(&self, path: &Path) -> Result<Locked> {
        system::private_dir(&self.locks).map_err(io(&self.locks))?;
        let file = self.locks.join(Exportfs::lock_name(path)?);
        let fd = open(&file, libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o600)?;
        let lock = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        loop {
            if unsafe { libc::flock(fd, libc::LOCK_EX) } == 0 {
                return Ok(Locked(multiplet_kernel::fs::Locked::held(lock)));
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return Err(Error::last_os(None)); // the error, then the close
            }
        }
    }

    fn with_lock<T>(&self, path: &Path, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock = self.locked(path)?;
        finally(body(), lock.close())
    }

    /// `(project id, inherits)` of an open directory; None without
    /// project labels.
    fn label_of(&self, fd: i32) -> Option<(u32, bool)> {
        let attrs = quota_attrs(fd).ok()?;
        Some((attrs[3], attrs[0] & PROJINHERIT != 0))
    }

    /// Attach `image` to a loop device and mount it at `point`.
    pub fn mount(&self, image: &Path, point: &Path, read_only: bool) -> Result<()> {
        let device = self.tool(&["losetup", "--find", "--show", "--direct-io=on"], &[image], multiplet_config::get().volumes.tool_timeout_s, true)?.trim().to_string();
        let options = format!("{OPTIONS}{}", if read_only { ",ro" } else { "" });
        let mounted = self.tool(&["mount", "-t", "xfs", "-o", &options, &device], &[point], multiplet_config::get().volumes.tool_timeout_s, true);
        // mount(8) names no cause ("wrong fs type, bad option, bad superblock..."); the
        // kernel's is in its log. The one the mount table can tell: the filesystem is
        // still mounted through another device (XFS: "duplicate UUID").
        let mounted = mounted.map_err(|error| match self.still_mounted(image).map(|d| d.into_iter().filter(|d| *d != device).collect::<Vec<_>>()) {
            Ok(others) if !others.is_empty() && error.is_control() => Error::control(format!(
                "{error} [another mount of this filesystem exists ({}): XFS refuses a second mount of it until that one is gone]",
                others.join(", ")
            )),
            _ => error,
        });
        // The mount holds the device; detached now, it is freed with the unmount.
        let detached = self.tool(&["losetup", "--detach", &device], &[], multiplet_config::get().volumes.tool_timeout_s, false);
        finally(mounted, detached.map(|_| ())).map(|_| ())
    }

    /// Unmount `path` (unmounts: refused while an
    /// unmount is stuck, never lazily), trying again for `wait` seconds while it is busy:
    /// something on a host may open a new mount for a moment (measured: an unmount
    /// straight after the mount failed "target is busy" about once in thirty).
    fn unmount(&self, path: &Path, wait: f64) -> Result<String> {
        let deadline = multiplet_kernel::clock::monotonic() + wait;
        loop {
            match self.unmounts.unmount(path, &Options::default()) {
                Ok(out) => return Ok(out),
                Err(error) => {
                    if !error.is_control() || !error.to_string().contains("busy") || multiplet_kernel::clock::monotonic() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(std::time::Duration::from_secs_f64(0.1));
                }
            }
        }
    }

    /// Give the directory `path` (no image yet) its image, holding all
    /// the directory holds, up to the commit (module doc, steps 1 to 3): the image has a
    /// name in the directory, `.export.img.<random>`, and everything else is still there
    /// too. `settle_inner` does the rest. A failure before the commit leaves the
    /// directory as it was.
    pub fn build(&self, path: &Path) -> Result<()> {
        let path = &paths::path(path);
        let aside = adopting(path)?;
        let below = open(path, DIR_FLAGS, 0)?;
        let built = (|| {
            let image = open(path, libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC, 0o600)?;
            let made = (|| {
                mark_image(image)?;
                plain(system::retry_eintr(|| unsafe { libc::ftruncate(image, (self.size_mib << 20) as libc::off_t) }))?;
                let name = format!("/proc/{}/fd/{}", std::process::id(), image);
                self.tool(&["mkfs.xfs", "-q", "-l", LOG, &name], &[], multiplet_config::get().volumes.tool_timeout_s, true)?;
                std::fs::DirBuilder::new().mode(0o700).create(&aside).map_err(io(&aside))?;
                self.mount(Path::new(&name), &aside, false)?;
                let copied = (|| {
                    let top = open(&aside, DIR_FLAGS, 0)?;
                    let filled = (|| {
                        if let Some((project, inherit)) = self.label_of(below) {
                            if project != 0 {
                                quota_label(top, project, inherit)?; // before the content: it inherits
                            }
                        }
                        self.copy_tree(below, top)?; // with the directory's own owner, mode and times
                        syncfs(top)
                    })();
                    close(top)?;
                    filled
                })();
                finally(copied, self.unmount(&aside, self.busy_wait_s).map(|_| ()))?;
                fsync(image)?;
                let mut random = [0u8; 8];
                system::random_bytes(&mut random)?;
                let pending = CString::new(format!("{PENDING}{}", hex::encode(random))).unwrap();
                let source = CString::new(name).unwrap();
                // From here the image is the export.
                link_at(&source, below, &pending)?;
                fsync(below)
            })();
            close(image)?;
            made
        })();
        close(below)?;
        built
    }

    /// Owner, attributes, mode and times, in
    /// that order: a chown clears a file's capabilities (`security.capability`) and its
    /// set-id bits, so it comes first.
    fn copy_attributes(source: i32, target: i32, info: &libc::stat) -> Result<()> {
        plain(system::retry_eintr(|| unsafe { libc::fchown(target, info.st_uid, info.st_gid) }))?;
        let names = read_xattr(256, |buf| unsafe { libc::flistxattr(source, buf.as_mut_ptr().cast(), buf.len()) }).map_err(|e| e.with_fd(source))?;
        for name in names.split(|byte| *byte == 0).filter(|n| !n.is_empty()) {
            let name = CString::new(name).unwrap();
            let value = read_xattr(128, |buf| unsafe { libc::fgetxattr(source, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) }).map_err(|e| e.with_fd(source))?;
            plain(unsafe { libc::fsetxattr(target, name.as_ptr(), value.as_ptr().cast(), value.len(), 0) }).map_err(|e| e.with_fd(target))?;
        }
        plain(system::retry_eintr(|| unsafe { libc::fchmod(target, info.st_mode & 0o7777) }))?;
        plain(unsafe { libc::futimens(target, times(info).as_ptr()) }).map_err(|e|e.with_fd(target))
    }

    /// The data of a regular file, holes left as
    /// holes.
    fn copy_data(&self, source: i32, target: i32, size: u64) -> Result<()> {
        let size = size as libc::off_t;
        let mut offset: libc::off_t = 0;
        while offset < size {
            let mut start = unsafe { libc::lseek(source, offset, libc::SEEK_DATA) };
            if start < 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if errno != libc::ENXIO {
                    return Err(Error::from_errno(errno, None)); // ENXIO: a hole to the end
                }
                break;
            }
            offset = unsafe { libc::lseek(source, start, libc::SEEK_HOLE) };
            if offset < 0 || unsafe { libc::lseek(target, start, libc::SEEK_SET) } < 0 {
                return Err(Error::last_os(None));
            }
            while start < offset {
                let mut from = start;
                let count = std::cmp::min(offset - start, 1 << 30) as usize;
                let sent = system::retry_eintr(|| unsafe { libc::sendfile(target, source, &mut from, count) });
                if sent < 0 {
                    return Err(Error::last_os(None));
                }
                if sent == 0 {
                    return Err(Error::os(libc::EIO, "a file ended while it was copied"));
                }
                start += sent as libc::off_t;
            }
        }
        plain(system::retry_eintr(|| unsafe { libc::ftruncate(target, size) }))
    }

    /// Copy the directory open at `source` into the empty
    /// one at `target`: every entry with its owner, mode, times and extended attributes,
    /// holes as holes, and the names of one regular file as hard links of one copy (for
    /// at most `LINKS_HELD` such files at a time: each holds a descriptor until its last
    /// name is found; beyond that a name becomes a copy). Everything is opened relative
    /// to its directory's descriptor and never through a symlink, one level at a time
    /// without recursion and with two directories open however deep it goes: a
    /// guest-written tree may be nested deeper than a path can be long. The way back up
    /// is `..`: nothing changes the tree meanwhile. The directories' own attributes are
    /// set after their content.
    pub fn copy_tree(&self, source: i32, target: i32) -> Result<()> {
        // (device, inode) of a file with more names to come: (its copy, names left)
        let mut linked: indexmap::IndexMap<(u64, u64), (i32, u64)> = indexmap::IndexMap::new();
        let mut here = duplicate(source)?;
        let mut there = duplicate(target)?;
        let mut levels = vec![(fstat(source)?, listdir_fd(source)?.into_iter())];
        let copied = (|| {
            while let Some((info, names)) = levels.last_mut() {
                let Some(name) = names.next() else {
                    Exportfs::copy_attributes(here, there, info)?;
                    levels.pop();
                    if !levels.is_empty() {
                        // `_up`: the parent of each directory; the descriptor is consumed
                        // whether or not the parent opens. Preserve the outer EBADF
                        // without closing a descriptor another thread has since opened.
                        let above = openat(here, c"..", DIR_FLAGS, 0);
                        close(here)?;
                        here = -1;
                        here = above?;
                        let above = openat(there, c"..", DIR_FLAGS, 0);
                        close(there)?;
                        there = -1;
                        there = above?;
                    }
                    continue;
                };
                let mut found: libc::stat = unsafe { std::mem::zeroed() };
                at(unsafe { libc::fstatat(here, name.as_ptr(), &mut found, libc::AT_SYMLINK_NOFOLLOW) }, &name)?;
                let kind = found.st_mode & libc::S_IFMT;
                let key = (found.st_dev as u64, found.st_ino as u64);
                if kind == libc::S_IFDIR {
                    at(unsafe { libc::mkdirat(there, name.as_ptr(), 0o700) }, &name)?;
                    let below = openat(here, &name, DIR_FLAGS, 0)?;
                    close(here)?;
                    here = below;
                    let below = openat(there, &name, DIR_FLAGS, 0)?;
                    close(there)?;
                    there = below;
                    levels.push((found, listdir_fd(here)?.into_iter()));
                } else if kind == libc::S_IFREG && linked.contains_key(&key) {
                    let entry = linked.get_mut(&key).unwrap();
                    let copy = CString::new(format!("/proc/self/fd/{}", entry.0)).unwrap();
                    link_at(&copy, there, &name)?;
                    entry.1 -= 1;
                    if entry.1 == 0 {
                        close(linked.shift_remove(&key).unwrap().0)?;
                    }
                } else if kind == libc::S_IFREG {
                    let data = openat(here, &name, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0)?;
                    let made = (|| {
                        let copy = openat(there, &name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600)?;
                        let filled = self.copy_data(data, copy, found.st_size as u64).and_then(|()| Exportfs::copy_attributes(data, copy, &found));
                        if filled.is_err() {
                            close(copy)?;
                        }
                        filled.map(|()| copy)
                    })();
                    close(data)?;
                    let copy = made?;
                    if found.st_nlink > 1 && linked.len() < LINKS_HELD {
                        linked.insert(key, (copy, found.st_nlink as u64 - 1));
                    } else {
                        close(copy)?;
                    }
                } else {
                    if kind == libc::S_IFLNK {
                        let mut to = vec![0u8; libc::PATH_MAX as usize + 1];
                        let length = unsafe { libc::readlinkat(here, name.as_ptr(), to.as_mut_ptr() as *mut libc::c_char, to.len()) };
                        if length < 0 {
                            return Err(Error::last_os(Some(Path::new(OsStr::from_bytes(
                                name.to_bytes(),
                            )))));
                        }
                        let to = CString::new(&to[..length as usize]).unwrap();
                        if unsafe { libc::symlinkat(to.as_ptr(), there, name.as_ptr()) } != 0 {
                            return Err(Error::two_paths(&std::io::Error::last_os_error(), Path::new(OsStr::from_bytes(to.to_bytes())), Path::new(OsStr::from_bytes(name.to_bytes()))));
                        }
                    } else {
                        // a fifo, socket or device node: made, never opened
                        plain(system::retry_eintr(|| unsafe { libc::mknodat(there, name.as_ptr(), found.st_mode, found.st_rdev) }))?;
                        at(unsafe { libc::fchmodat(there, name.as_ptr(), found.st_mode & 0o7777, 0) }, &name)?;
                    }
                    at(unsafe { libc::fchownat(there, name.as_ptr(), found.st_uid, found.st_gid, libc::AT_SYMLINK_NOFOLLOW) }, &name)?;
                    at(unsafe { libc::utimensat(there, name.as_ptr(), times(&found).as_ptr(), libc::AT_SYMLINK_NOFOLLOW) }, &name)?;
                }
            }
            Ok(())
        })();
        for fd in [here, there] {
            close(fd)?;
        }
        for (copy, _) in linked.values() {
            close(*copy)?;
        }
        copied
    }

    /// Remove an export directory recursively without crossing filesystem boundaries.
    fn remove(&self, path: &Path) -> Result<()> {
        self.tool(&["rm", "-rf", "--one-file-system", "--"], &[path], multiplet_config::get().volumes.remove_timeout_s, true).map(|_| ())
    }

    /// Finish or undo what an interrupted `ensure` left at `path`
    /// (module doc): `<name>.adopting` beside it says there is something. With a
    /// committed image in the directory, everything else in it is removed and the image
    /// takes its name; without one the directory is as it always was. Then the mount
    /// point aside goes.
    fn settle_inner(&self, path: &Path) -> Result<()> {
        let aside = adopting(path)?;
        if !paths::lexists(&aside) {
            return Ok(());
        }
        if sealed::mount_point(&aside) {
            self.unmount(&aside, self.busy_wait_s)?;
        }
        if paths::real_dir(path) && !sealed::mount_point(path) {
            let names = listdir(path)?;
            let mut committed = Vec::new();
            for name in &names {
                if name.as_bytes().starts_with(PENDING.as_bytes()) && self.ours(&path.join(name))? { committed.push(name); }
            }
            if let Some(image) = committed.first() {
                for name in &names {
                    if name != *image {
                        self.remove(&path.join(name))?;
                    }
                }
                let (from, to) = (path.join(image), path.join(IMAGE));
                std::fs::rename(&from, &to).map_err(|e| Error::two_paths(&e, &from, &to))?;
                let fd = open(path, DIR_FLAGS, 0)?;
                let synced = fsync(fd);
                close(fd)?;
                synced?;
            }
        }
        std::fs::remove_dir(&aside).map_err(|e| Error::from_io(&e, Some(&aside)))
    }

    /// `settle_inner` under the export's lock, for a caller that is about
    /// to label or measure the workspace (Host.disk_admit). Nothing of the fleet runs.
    pub fn settle(&self, path: &Path) -> Result<()> {
        let normalized = crate::exports::text::fsencode(&paths::display_path(path))?;
        let path = Path::new(&normalized);
        if paths::lexists(&adopting(path)?) {
            self.with_lock(path, || self.settle_inner(path))?;
        }
        Ok(())
    }

    /// `settle` for every export of the workspace `work`, also one
    /// whose directory is under its other name just now.
    pub fn settle_all(&self, work: &Path) -> Result<()> {
        let mut names: BTreeSet<PathBuf> = DIRECTORIES.iter().map(|name| work.join(name)).collect();
        let mut parents = vec![work.join(VOLUMES)];
        parents.extend(DIRECTORIES.iter().map(|name| work.join(name).join(VMS)));
        for name in private_volumes(work) { parents.push(work.join(VOLUMES).join(crate::exports::text::fsencode(&name)?).join(VMS)); }
        for parent in parents {
            if paths::real_dir(&parent) {
                for name in listdir(&parent)? {
                    let base = OsStr::from_bytes(name.as_bytes().strip_suffix(ADOPTING.as_bytes()).unwrap_or(name.as_bytes()));
                    if base.is_empty() || base == "." {
                        return Err(Error::Invalid(format!("Invalid name {}", paths::path_label(Path::new(base)))));
                    }
                    names.insert(parent.join(base));
                }
            }
        }
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort_by_cached_key(|path| path.components().map(|c| paths::filename_key(c.as_os_str())).collect::<Vec<_>>());
        for path in names {
            self.settle(&path)?;
        }
        Ok(())
    }

    /// Make the directory `path` the mount of its image (module doc), read-only if asked.
    /// `adopt` false refuses a directory that has content and no image (something of the
    /// fleet runs, or the caller expects an empty one). Returns whether anything was
    /// mounted or changed. Root.
    pub fn ensure(&self, path: &Path, read_only: bool, adopt: bool) -> Result<bool> {
        let normalized = crate::exports::text::fsencode(&paths::display_path(path))?;
        let path = Path::new(&normalized);
        let mounted = self.with_lock(path, || {
            self.settle_inner(path)?;
            if !paths::real_dir(path) {
                return Err(Error::control(format!("{} is not a directory: it cannot be exported", paths::display_path(path))));
            }
            if sealed::mount_point(path) {
                if !self.mounted(path)? {
                    return Err(Error::control(format!("{} is a mount that is not its own storage image; inspect it", paths::display_path(path))));
                }
                if sealed::read_only(path)? == read_only {
                    return Ok(Some(false));
                }
                let how = format!("remount,{}", if read_only { "ro" } else { "rw" });
                self.tool(&["mount", "-o", &how], &[path], multiplet_config::get().volumes.tool_timeout_s, true)?;
                return Ok(Some(true));
            }
            if self.ours(&path.join(IMAGE))? {
                self.mount_image(path, read_only)?;
                return Ok(Some(true));
            }
            if !adopt && !listdir(path)?.is_empty() {
                return Err(Error::control(format!(
                    "{} holds files and is not a storage image yet; it becomes one at the fleet's next start from stopped (stop and resume the fleet)",
                    paths::display_path(path)
                )));
            }
            Ok(None)
        })?;
        if let Some(changed) = mounted { return Ok(changed); }
        // Made outside the lock (module doc): only the fleet's lifecycle operation gets here.
        let built = self.build(path);
        // Committed: the rest of the move; failed: the mount point aside.
        let settled = self.with_lock(path, || self.settle_inner(path));
        finally(built, settled)?;
        self.with_lock(path, || {
            if !sealed::mount_point(path) { self.mount_image(path, read_only)?; }
            Ok(true)
        })
    }

    /// The mount points at `path` or below it, the deepest
    /// first.
    pub fn mounts_at_or_below(&self, path: &Path) -> Result<Vec<String>> {
        paths::check_path(path,"lstat")?;
        let top = paths::display_path(&paths::realpath(path));
        let prefix = format!("{}/", top.trim_end_matches('/'));
        let mut points: Vec<String> = Vec::new();
        self.mount_table(|line| {
            let point = unescape(line.split_whitespace().nth(4).ok_or_else(|| malformed(line))?)?;
            if (point == top || point.starts_with(&prefix)) && !points.contains(&point) {
                points.push(point);
            }
            Ok(())
        })?;
        points.sort_by_key(|point| std::cmp::Reverse(point.matches('/').count()));
        Ok(points)
    }

    /// Unmount the images at `path` and below it (a private volume's VM
    /// images inside its image; a workspace's `volumes/`), the deepest first, before the
    /// directory is removed (module doc). Never lazily (unmounts): one still busy after
    /// `release_wait_s` (a reader's open file) raises, as does a refused unmount, and the
    /// caller tries again later. Returns whether anything was unmounted. Root.
    pub fn release(&self, path: &Path) -> Result<bool> {
        if !paths::lexists(path) {
            return Ok(false);
        }
        let mut unmounted = false;
        for point in self.mounts_at_or_below(path)? {
            let point = crate::exports::text::fsencode(&point)?;
            let point = Path::new(&point);
            unmounted |= self.with_lock(point, || {
                if !sealed::mount_point(point) { return Ok(false); }
                if self.image_mount(point)?.is_none() {
                    return Err(Error::control(format!("{} is a mount that is not a storage image; inspect it", paths::display_path(point))));
                }
                self.unmount(point, self.release_wait_s)?;
                Ok(true)
            })?;
        }
        Ok(unmounted)
    }

    /// A holder of the workspace's images let go (a job, a reader;
    /// run_storage). When nobody else holds them (`held` false) and its fleet is stopped,
    /// they are unmounted now (`release` of each top-level export, never lazily). Returns
    /// whether anything was unmounted. Root.
    pub fn let_go(&self, work: &Path, held: bool) -> Result<bool> {
        if held || !matches!(meter::authority::stopped_since(work), Ok(Some(_))) {
            return Ok(false);
        }
        let mut unmounted = false;
        for path in roots(work)? {
            unmounted |= self.release(&path)?;
        }
        Ok(unmounted)
    }

    /// The service starts: an image mounted under a
    /// fleet's workspace stays when its fleet is not stopped (its VMs use it) or someone
    /// holds it (`held`); every other one is unmounted. Only mounts are looked at, never
    /// every workspace. Returns `{workspace: error}` for those that could not be.
    pub fn release_unheld(&self, control_root: &Path, held: &dyn Fn(&Path) -> bool) -> Result<IndexMap<PathBuf, String>> {
        let projects = control_root.join("projects");
        let mut failed = IndexMap::new();
        if !projects.is_dir() {
            return Ok(failed);
        }
        let top = paths::realpath(&projects);
        let mut works = BTreeSet::new();
        for point in self.mounts_at_or_below(&projects)? {
            if let Ok(rest) = Path::new(&point).strip_prefix(&top) {
                if let Some(name) = rest.components().next() {
                    works.insert(projects.join(name.as_os_str()));
                }
            }
        }
        for work in works {
            if let Err(error) = self.let_go(&work, held(&work)) {
                eprintln!("storage images of {} not unmounted: {error}", paths::display_path(&work));
                failed.insert(work, error.to_string());
            }
        }
        Ok(failed)
    }

    /// How many storage images are mounted at or below `root`
    /// (the node's control root: fleets' exports and dataset versions), as this process's
    /// mount namespace has them: XFS on a loop device.
    pub fn mounted_images(&self, root: &Path) -> Result<usize> {
        paths::check_path(root,"lstat")?;
        let top = format!("{}/", paths::display_path(&paths::realpath(root)).trim_end_matches('/'));
        let mut count = 0;
        self.mount_table(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let rest = fields.iter().position(|f| *f == "-").map(|dash| &fields[dash + 1..]).unwrap_or(&[]);
            if rest.first() == Some(&"xfs")
                && rest.get(1).ok_or_else(|| malformed(line))?.starts_with("/dev/loop")
                && unescape(fields.get(4).ok_or_else(|| malformed(line))?)?.starts_with(&top)
            {
                count += 1;
            }
            Ok(())
        })?;
        Ok(count)
    }

    /// Hold the files of the image mounted at `path`
    /// to hard limits (0 lifts one): the project of its root directory, which everything
    /// in it inherits. Nothing to do for a directory that is not a mounted image or
    /// carries no project. Root.
    pub fn limit(&self, path: &Path, block_bytes: impl Into<num_bigint::BigInt>, inodes: impl Into<num_bigint::BigInt>) -> Result<bool> {
        if !self.mounted(path)? {
            return Ok(false);
        }
        let fd = open(path, DIR_FLAGS, 0)?;
        let label = self.label_of(fd);
        close(fd)?;
        let Some((project, _)) = label.filter(|(project, _)| *project != 0) else { return Ok(false) };
        use num_integer::Integer;
        let blocks = block_bytes.into().div_ceil(&1024.into());
        let inodes = inodes.into();
        let command = format!("limit -p bhard={blocks}k ihard={inodes} {project}");
        self.tool(&["xfs_quota", "-x", "-c", &command], &[path], multiplet_config::get().volumes.tool_timeout_s, true)?;
        Ok(true)
    }

    /// For a reader of the workspace `work` whose images are not
    /// mounted (a stopped fleet's, after a restart or a release): mount those that are
    /// images (`ensure`; nothing is made or adopted). They stay mounted (module doc).
    /// Returns how many were mounted. Root; without it nothing is an image this module
    /// can tell, and nothing happens.
    pub fn mount_workspace(&self, work: &Path) -> Result<usize> {
        self.mount_images(work, None)
    }

    /// Mount every image of the workspace `work` that is not mounted (`ensure`, nothing
    /// made), `MOUNTERS` at a time: the top-level exports, then the private ones inside
    /// them (seen once their parent is mounted). Returns how many were mounted; one that
    /// cannot be fails, or is kept in `failed` (`{path: error}`) and logged.
    fn mount_images(&self, work: &Path, failed: Option<&Mutex<IndexMap<PathBuf, String>>>) -> Result<usize> {
        let mut tried: HashSet<PathBuf> = HashSet::new();
        let one = |path: &Path| -> Result<usize> {
            match self.ensure(path, false, false) {
                Ok(_) => Ok(1),
                Err(error) if error.is_control() || error.is_os() => {
                    let Some(failed) = failed else { return Err(error) };
                    failed.lock().unwrap().insert(path.to_owned(), error.to_string());
                    eprintln!("storage image of {} could not be mounted: {error}", paths::display_path(path));
                    Ok(0)
                }
                Err(error) => Err(error),
            }
        };
        let mut count = 0;
        for _ in 0..2 {
            // the top level, then what it holds
            let mut batch = Vec::new();
            for path in exports(work)? {
                if !tried.contains(&path)
                        && !sealed::mount_point(&path)
                        && self.ours(&path.join(IMAGE))?
                        && !paths::lexists(&paths::sibling(&path, ADOPTING)) {
                    batch.push(path);
                }
            }
            tried.extend(batch.iter().cloned());
            if batch.is_empty() {
                continue;
            }
            let mounted = system::map_batch(&batch, MOUNTERS, |path| one(path), || {
            })?;
            count += mounted.into_iter().sum::<usize>();
        }
        Ok(count)
    }

    /// Freeze (`FIFREEZE`) or thaw (`FITHAW`) the filesystem
    /// mounted at `path`. False when it was not (thawing one that is not frozen).
    fn freeze(&self, path: &Path, how: u64) -> Result<bool> {
        let fd = open(path, DIR_FLAGS, 0)?;
        let result = unsafe { libc::ioctl(fd, how as _, 0) };
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        close(fd)?;
        if result == 0 {
            Ok(true)
        } else if errno == libc::EINVAL {
            Ok(false)
        } else {
            Err(Error::from_errno(errno, None))
        }
    }

    /// Thaw every mounted export of `work`: a snapshot (`snapshot`) whose
    /// process died while its filesystems were frozen left them so, and every writer
    /// would wait.
    pub fn thaw(&self, work: &Path) -> Result<()> {
        for path in exports(work)? {
            if sealed::mount_point(&path) {
                self.freeze(&path, FITHAW)?;
            }
        }
        Ok(())
    }

    /// The command of a snapshot's unmount: its own mount namespace, where the copy of
    /// the image's mount is unmounted and the image file under it cloned.
    pub fn snapshot_command(path: &Path, image_copy: &Path) -> Vec<OsString> {
        [
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "sh",
            "-c",
            "umount --recursive \"$1\" && cp --reflink=always -- \"$1/export.img\" \"$2\"",
            "snapshot",
        ]
        .iter()
        .map(OsString::from)
        .chain([path.into(), image_copy.into()])
        .collect()
    }

    /// A read-only copy of the export `path` at `dest`, for an
    /// archive snapshot (archive_job.snapshot): its image file cloned by reflink, so it
    /// costs metadata only and stays outside the fleet's view, then mounted read-only. A
    /// mounted image is frozen while it is cloned (its private images inside it first, so
    /// their writes reach it before it stops), which makes the copy consistent: mounted
    /// `norecovery` (a frozen filesystem has nothing to replay) and `nouuid` (it is the
    /// same filesystem). The file is hidden under its own mount, so it is cloned from a
    /// mount namespace of its own where that namespace's copy of the mount is unmounted
    /// (through unmounts, never lazily; the image stays mounted on the host, so no
    /// filesystem is shut down). Returns False for a directory that is no image (copied
    /// as files by the caller). Root.
    pub fn snapshot(&self, path: &Path, dest: &Path) -> Result<bool> {
        paths::check_path(path,"lstat")?;
        let dest = &paths::path(dest);
        let path = &paths::path(path);
        let mut children = Vec::new();
        if sealed::mount_point(path) {
            for child in private(path)? {
                if sealed::mount_point(&child) {
                    children.push(child.file_name().unwrap().to_owned());
                }
            }
        }
        if self.mounted(path)? {
            paths::mkdirs(dest)?;
            let mut frozen = Vec::new();
            let cloned = (|| {
                let mut all: Vec<PathBuf> = children.iter().map(|name| path.join(VMS).join(name)).collect();
                all.push(path.to_path_buf());
                for fs in all {
                    if self.freeze(&fs, FIFREEZE)? {
                        frozen.push(fs);
                    }
                }
                let command = Exportfs::snapshot_command(path, &dest.join(IMAGE));
                self.unmounts.unmount(path, &Options::command(command)).map(|_| ())
            })();
            let mut thawed = Ok(());
            for fs in frozen.iter().rev() {
                // the outer one first, then the images inside it
                if let Err(error) = self.freeze(fs, FITHAW) {
                    thawed = Err(error);
                    break;
                }
            }
            finally(cloned, thawed)?;
        } else if self.ours(&path.join(IMAGE))? {
            paths::mkdirs(dest)?;
            self.tool(&["cp", "--reflink=always", "--"], &[&path.join(IMAGE), &dest.join(IMAGE)], multiplet_config::get().volumes.tool_timeout_s, true)?;
        } else {
            return Ok(false);
        }
        self.mount_copy(dest)?;
        for name in &children {
            if dest.join(VMS).join(name).join(IMAGE).is_file() {
                self.mount_copy(&dest.join(VMS).join(name))?;
            }
        }
        Ok(true)
    }

    /// Mount the image copy in `point` on it, read-only
    /// (`snapshot`).
    fn mount_copy(&self, point: &Path) -> Result<()> {
        let image = point.join(IMAGE);
        let device = self.tool(&["losetup", "--find", "--show", "--read-only", "--direct-io=on"], &[&image], multiplet_config::get().volumes.tool_timeout_s, true)?.trim().to_string();
        let mounted =
            self.tool(&["mount", "-t", "xfs", "-o", "ro,norecovery,nouuid,nosuid,nodev,noexec", &device], &[point], multiplet_config::get().volumes.tool_timeout_s, true);
        let detached = self.tool(&["losetup", "--detach", &device], &[], multiplet_config::get().volumes.tool_timeout_s, false);
        finally(mounted, detached.map(|_| ())).map(|_| ())
    }

}

#[cfg(test)]
mod directory_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn growing_attribute() {
        let mut queried = false;
        let value = read_xattr(128, |buf| {
            if !queried && buf.is_empty() { queried = true; return 0; }
            let value = b"new value";
            if buf.len() >= value.len() { buf[..value.len()].copy_from_slice(value); }
            value.len() as isize
        }).unwrap();
        assert_eq!(value, b"new value");
    }

    #[test]
    fn adoption_enumeration_error() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.path().join(name), []).unwrap();
        }
        let source = std::fs::File::open(dir.path()).unwrap();
        let mut returned_name = false;
        let result = read_names(source.as_raw_fd(), |stream| unsafe {
            if returned_name {
                *libc::__errno_location() = libc::EIO;
                return std::ptr::null_mut();
            }
            let entry = libc::readdir(stream);
            if !entry.is_null() {
                returned_name = !matches!(CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes(), b"." | b"..");
            }
            entry
        });
        let error = result.unwrap_err();
        assert!(error.is_os());
        assert_eq!(error.errno(), Some(libc::EIO));
    }
}

#[cfg(test)]
#[test]
fn open_rejects_embedded_nul() {
    let e = open(Path::new("work\0tail"), libc::O_RDONLY, 0).unwrap_err();
    assert!(e.to_string().contains("null"), "{e}");
}
