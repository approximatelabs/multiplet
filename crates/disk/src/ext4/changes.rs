//! Walk a stopped guest's overlay or whole-root disk using the userspace reader.

use super::{crc, u16at, u32at, Image, Inode, ROOT_INO};
use crate::errors::Result;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

const MAX_ENTRIES: usize = 10_000_000;
const XATTR_MAGIC: u64 = 0xea02_0000;
type Names = Vec<(OsString, u64)>;

pub enum Kind {
    File(Inode),
    Link(OsString),
    Deleted,
    Opaque,
    Special,
    Unreadable(String),
}

pub struct Change {
    pub path: PathBuf,
    pub mode: u32,
    pub mtime_ns: i128,
    pub kind: Kind,
}

impl Change {
    fn new(path: PathBuf, inode: &Inode, kind: Kind) -> Self {
        let raw = &inode.raw;
        let extended = u16at(raw, 0x80) >= 12;
        let extra = if extended { u32at(raw, 0x88) } else { 0 };
        let seconds = i128::from(u32at(raw, 0x10) as i32) + (i128::from(extra & 3) << 32);
        Self {
            path,
            mode: inode.st_mode & 0o7777,
            mtime_ns: seconds * 1_000_000_000 + i128::from(extra >> 2),
            kind,
        }
    }

    fn unreadable(path: PathBuf, error: impl ToString) -> Self {
        Self {
            path,
            mode: 0,
            mtime_ns: 0,
            kind: Kind::Unreadable(error.to_string()),
        }
    }
}

fn names(disk: &mut Image, dir: &Inode) -> Result<Names> {
    let mut entries = Vec::new();
    disk.visit_names(dir, |name, ino| {
        entries.push((OsString::from_vec(name.to_vec()), ino))
    })?;
    entries.sort();
    entries.dedup_by(|a, b| a.0 == b.0);
    Ok(entries)
}

fn link(disk: &mut Image, inode: &Inode) -> Result<OsString> {
    let raw = &inode.raw;
    let flags = u32at(raw, 0x20);
    let acl = u32at(raw, 0x68) | u16at(raw, 0x76) << 32;
    let acl_blocks = if acl != 0 { disk.bs >> 9 } else { 0 };
    let mut blocks = u32at(raw, 0x1c);
    if disk.ro & 8 != 0 {
        blocks |= u16at(raw, 0x74) << 32;
        if flags & 0x40000 != 0 {
            blocks <<= disk.bs.trailing_zeros() - 9;
        }
    }
    let fast = if flags & 0x200000 != 0 {
        (1..60).contains(&inode.st_size)
    } else {
        blocks == acl_blocks
    };
    let mut target = if fast {
        raw[0x28..0x28 + inode.st_size.min(59) as usize].to_vec()
    } else {
        disk.read_data(inode, (disk.bs - 1) as usize, 0)?
    };
    if let Some(nul) = target.iter().position(|b| *b == 0) {
        target.truncate(nul);
    }
    Ok(OsString::from_vec(target))
}

fn xattr_value<'a>(
    region: &'a [u8],
    mut offset: usize,
    index: u8,
    name: &[u8],
) -> Option<&'a [u8]> {
    for _ in 0..1024 {
        let header = region.get(offset..offset + 16)?;
        if header[..4] == [0; 4] {
            return None;
        }
        let name_len = header[0] as usize;
        let key = region.get(offset + 16..offset + 16 + name_len)?;
        if header[1] == index && key == name {
            if u32at(header, 4) != 0 {
                return None;
            }
            let start = u16at(header, 2) as usize;
            let size = u32at(header, 8) as usize;
            return start
                .checked_add(size)
                .and_then(|end| region.get(start..end));
        }
        offset += (16 + name_len).next_multiple_of(4);
    }
    None
}

fn opaque(disk: &mut Image, inode: &Inode) -> bool {
    let raw = &inode.raw;
    let start = 128 + u16at(raw, 0x80) as usize;
    if u32at(raw, start) == XATTR_MAGIC
        && xattr_value(&raw[start + 4..], 0, 4, b"overlay.opaque") == Some(b"y")
    {
        return true;
    }
    let acl = u32at(raw, 0x68) | u16at(raw, 0x76) << 32;
    if acl == 0 {
        return false;
    }
    let Ok(block) = disk.block(acl) else {
        return false;
    };
    if u32at(&block, 0) != XATTR_MAGIC || u32at(&block, 8) != 1 {
        return false;
    }
    if let Some(seed) = disk.seed {
        let mut bytes = block.to_vec();
        bytes[0x10..0x14].fill(0);
        if u64::from(crc(crc(seed, &acl.to_le_bytes()), &bytes)) != u32at(&block, 0x10) {
            return false;
        }
    }
    xattr_value(&block, 32, 4, b"overlay.opaque") == Some(b"y")
}

pub struct ChangedFiles {
    disk: Image,
    stack: Vec<(PathBuf, Inode)>,
    remaining: std::vec::IntoIter<(OsString, u64)>,
    directory: PathBuf,
    seen: HashSet<u64>,
    count: usize,
    deferred: Option<Change>,
}

impl ChangedFiles {
    pub fn open(path: &Path) -> Result<Self> {
        let mut disk = Image::open(path)?;
        let root = disk.inode(ROOT_INO)?;
        let mut has_work = false;
        let mut upper = None;
        disk.visit_names(&root, |name, inode| match name {
            b"work" => has_work = true,
            b"root" if upper.is_none() => upper = Some(inode),
            _ => {}
        })?;
        let top = upper
            .filter(|_| has_work)
            .and_then(|ino| disk.inode(ino).ok())
            .filter(|inode| inode.st_mode & libc::S_IFMT == libc::S_IFDIR)
            .unwrap_or(root);
        let seen = HashSet::from([top.ino]);
        Ok(Self {
            disk,
            stack: vec![(PathBuf::new(), top)],
            remaining: Vec::new().into_iter(),
            directory: PathBuf::new(),
            seen,
            count: 0,
            deferred: None,
        })
    }

    pub fn file<'a>(&'a mut self, inode: &'a Inode) -> impl Read + 'a {
        File {
            disk: &mut self.disk,
            inode,
            offset: 0,
        }
    }
}

impl Iterator for ChangedFiles {
    type Item = Change;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(change) = self.deferred.take() {
            return Some(change);
        }
        loop {
            let (name, ino) = match self.remaining.next() {
                Some(entry) => entry,
                None => {
                    let (path, directory) = self.stack.pop()?;
                    match names(&mut self.disk, &directory) {
                        Ok(entries) => {
                            self.directory = path;
                            self.remaining = entries.into_iter();
                            continue;
                        }
                        Err(err) => return Some(Change::unreadable(path, err)),
                    }
                }
            };
            if self.directory.as_os_str().is_empty() && name == "lost+found" {
                continue;
            }
            let path = self.directory.join(name);
            self.count += 1;
            if self.count > MAX_ENTRIES {
                self.remaining = Vec::new().into_iter();
                self.stack.clear();
                return Some(Change::unreadable(path, "too many entries in the VM disk"));
            }
            let inode = match self.disk.inode(ino) {
                Ok(inode) => inode,
                Err(err) => return Some(Change::unreadable(path, err)),
            };
            let kind = match inode.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {
                    let opaque = opaque(&mut self.disk, &inode);
                    let invalid = if self.seen.contains(&ino) {
                        Some(format!("directory inode {ino} is linked twice (a loop)"))
                    } else if path.as_os_str().as_bytes().len() >= libc::PATH_MAX as usize {
                        Some("File name too long".into())
                    } else {
                        self.seen.insert(ino);
                        self.stack.push((path.clone(), inode.clone()));
                        None
                    };
                    if let Some(err) = invalid {
                        let entry = Change::unreadable(path.clone(), err);
                        if !opaque {
                            return Some(entry);
                        }
                        self.deferred = Some(entry);
                    }
                    if !opaque {
                        continue;
                    }
                    Kind::Opaque
                }
                libc::S_IFREG => Kind::File(inode.clone()),
                libc::S_IFLNK => match link(&mut self.disk, &inode) {
                    Ok(target) => Kind::Link(target),
                    Err(err) => return Some(Change::unreadable(path, err)),
                },
                libc::S_IFCHR if u32at(&inode.raw, 0x28) == 0 && u32at(&inode.raw, 0x2c) == 0 => {
                    Kind::Deleted
                }
                _ => Kind::Special,
            };
            return Some(Change::new(path, &inode, kind));
        }
    }
}

struct File<'a> {
    disk: &'a mut Image,
    inode: &'a Inode,
    offset: u64,
}

impl Read for File<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let data = self
            .disk
            .pread(self.inode, out.len(), self.offset)
            .map_err(io::Error::other)?;
        out[..data.len()].copy_from_slice(&data);
        self.offset += data.len() as u64;
        Ok(data.len())
    }
}
