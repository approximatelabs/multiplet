//! `populate` and `check`: a tree with what a
//! guest leaves in a volume, and that a copy of it kept everything.
#![allow(dead_code)]

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const MIB: u64 = 1 << 20;
pub const DEPTH: usize = 3000; // nested deeper than a path can be long (PATH_MAX is 4096)

pub fn c(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).unwrap()
}

pub fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Set access and modification timestamps on `path` in nanoseconds.
pub fn utime(path: &Path, atime_ns: i64, mtime_ns: i64) {
    let spec = |ns: i64| libc::timespec { tv_sec: ns / 1_000_000_000, tv_nsec: ns % 1_000_000_000 };
    let times = [spec(atime_ns), spec(mtime_ns)];
    assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c(path).as_ptr(), times.as_ptr(), 0) }, 0);
}

pub fn setxattr(path: &Path, name: &str, value: &[u8]) -> bool {
    let name = CString::new(name).unwrap();
    unsafe { libc::setxattr(c(path).as_ptr(), name.as_ptr(), value.as_ptr() as *const libc::c_void, value.len(), 0) == 0 }
}

pub fn getxattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let name = CString::new(name).unwrap();
    let mut value = vec![0u8; 256];
    let size = unsafe { libc::getxattr(c(path).as_ptr(), name.as_ptr(), value.as_mut_ptr() as *mut libc::c_void, value.len()) };
    (size >= 0).then(|| value[..size as usize].to_vec())
}

pub fn mtime_ns(info: &std::fs::Metadata) -> i64 {
    info.mtime() * 1_000_000_000 + info.mtime_nsec()
}

pub fn atime_ns(info: &std::fs::Metadata) -> i64 {
    info.atime() * 1_000_000_000 + info.atime_nsec()
}

/// A descriptor for the directory `depth` levels of `name` below `top`.
pub fn descend(top: &Path, depth: usize, make: bool) -> i32 {
    let name = CString::new("d").unwrap();
    let mut fd = unsafe { libc::open(c(top).as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(fd >= 0);
    for _ in 0..depth {
        if make {
            assert_eq!(unsafe { libc::mkdirat(fd, name.as_ptr(), 0o777) }, 0);
        }
        let below = unsafe { libc::openat(fd, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) };
        assert!(below >= 0);
        unsafe { libc::close(fd) };
        fd = below;
    }
    fd
}

/// A tree with what a guest leaves in a volume; returns what must survive a copy
/// (whether extended attributes could be set).
pub fn populate(root: &Path) -> bool {
    use std::io::{Seek, SeekFrom, Write};
    std::fs::create_dir_all(root.join("dir/sub")).unwrap();
    std::fs::write(root.join("dir/file.txt"), "content\n").unwrap();
    chmod(&root.join("dir/file.txt"), 0o640);
    utime(&root.join("dir/file.txt"), 1_600_000_000_123_456_789, 1_500_000_000_987_654_321);
    std::fs::hard_link(root.join("dir/file.txt"), root.join("dir/sub/same-file")).unwrap();
    std::fs::hard_link(root.join("dir/file.txt"), root.join("third-name")).unwrap();
    let mut sparse = std::fs::File::create(root.join("sparse")).unwrap();
    sparse.seek(SeekFrom::Start(64 * MIB)).unwrap();
    sparse.write_all(b"end").unwrap();
    drop(sparse);
    std::os::unix::fs::symlink("/etc/passwd", root.join("link-out")).unwrap();
    std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c(&root.join("fifo")).as_ptr(), 0o600) }, 0);
    std::fs::write(root.join("export.img"), "a tenant's own file of that name\n").unwrap();
    std::fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
    chmod(&root.join("run.sh"), 0o4755);
    chmod(&root.join("dir/sub"), 0o700);
    utime(&root.join("dir"), 1_400_000_000_000_000_000, 1_300_000_000_000_000_001);
    let xattr = setxattr(&root.join("dir/file.txt"), "user.note", b"kept");
    let deep = descend(root, DEPTH, true);
    let name = CString::new("bottom.txt").unwrap();
    let file = unsafe { libc::openat(deep, name.as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o644) };
    assert!(file >= 0);
    assert_eq!(unsafe { libc::write(file, b"deep\n".as_ptr() as *const libc::c_void, 5) }, 5);
    unsafe {
        libc::close(file);
        libc::close(deep);
    }
    xattr
}

pub fn check(root: &Path, xattr: bool) {
    use std::io::{Read, Seek, SeekFrom};
    let info = std::fs::metadata(root.join("dir/file.txt")).unwrap();
    assert_eq!(std::fs::read_to_string(root.join("dir/file.txt")).unwrap(), "content\n");
    assert_eq!((info.mode() & 0o7777, info.nlink()), (0o640, 3));
    assert_eq!((atime_ns(&info), mtime_ns(&info)), (1_600_000_000_123_456_789, 1_500_000_000_987_654_321));
    assert_eq!(std::fs::metadata(root.join("dir/sub/same-file")).unwrap().ino(), info.ino());
    assert_eq!(std::fs::metadata(root.join("third-name")).unwrap().ino(), info.ino());
    let sparse = std::fs::metadata(root.join("sparse")).unwrap();
    assert_eq!(sparse.size(), 64 * MIB + 3);
    assert!(sparse.blocks() * 512 < MIB); // the hole is a hole
    let mut handle = std::fs::File::open(root.join("sparse")).unwrap();
    handle.seek(SeekFrom::Start(64 * MIB)).unwrap();
    let mut end = Vec::new();
    handle.read_to_end(&mut end).unwrap();
    assert_eq!(end, b"end");
    assert_eq!(std::fs::read_link(root.join("link-out")).unwrap(), PathBuf::from("/etc/passwd"));
    assert_eq!(std::fs::read_link(root.join("dangling")).unwrap(), PathBuf::from("missing"));
    let fifo = std::fs::symlink_metadata(root.join("fifo")).unwrap();
    assert_eq!(fifo.mode() & libc::S_IFMT, libc::S_IFIFO);
    assert_eq!(fifo.mode() & 0o7777, 0o600);
    assert_eq!(std::fs::read_to_string(root.join("export.img")).unwrap(), "a tenant's own file of that name\n");
    assert_eq!(std::fs::metadata(root.join("run.sh")).unwrap().mode() & 0o7777, 0o4755);
    assert_eq!(std::fs::metadata(root.join("dir/sub")).unwrap().mode() & 0o7777, 0o700);
    assert_eq!(mtime_ns(&std::fs::metadata(root.join("dir")).unwrap()), 1_300_000_000_000_000_001); // set after its content
    if xattr {
        assert_eq!(getxattr(&root.join("dir/file.txt"), "user.note").as_deref(), Some(&b"kept"[..]));
    }
    let deep = descend(root, DEPTH, false);
    let name = CString::new("bottom.txt").unwrap();
    let file = unsafe { libc::openat(deep, name.as_ptr(), libc::O_RDONLY) };
    assert!(file >= 0);
    let mut text = [0u8; 16];
    let size = unsafe { libc::read(file, text.as_mut_ptr() as *mut libc::c_void, text.len()) };
    assert_eq!(&text[..size as usize], b"deep\n");
    unsafe {
        libc::close(file);
        libc::close(deep);
    }
}

/// `rm -rf -- path`: deeper than a recursive removal in the test process goes.
pub fn remove(path: &Path) {
    assert!(std::process::Command::new("rm").arg("-rf").arg("--").arg(path).status().unwrap().success());
}

/// A scratch directory removed with `remove` when dropped.
pub struct Base(pub PathBuf);

impl Base {
    pub fn new(under: Option<&Path>, prefix: &str) -> Base {
        let mut builder = tempfile::Builder::new();
        builder.prefix(prefix);
        let directory = match under {
            Some(under) => builder.tempdir_in(under),
            None => builder.tempdir(),
        };
        Base(directory.unwrap().keep().canonicalize().unwrap())
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        remove(&self.0);
    }
}

/// The descriptors this process has open.
pub fn open_descriptors() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}
