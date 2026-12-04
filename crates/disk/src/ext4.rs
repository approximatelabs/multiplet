//! The read-only subset of multiplet_archive.ext4 used by images. All offsets
//! and walk sizes come from guest data. No path in the image is opened by the host.
use crate::errors::{Error, Result};

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

pub mod changes;

/// The root directory's inode number.
pub const ROOT_INO: u64 = 2;

/// One inode of an image: its number, mode, size and on-disk bytes (uid and gid are
/// read from them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    pub ino: u64,
    pub st_mode: u32,
    pub st_size: u64,
    pub raw: Vec<u8>,
}

fn os(errno: i32, msg: impl Into<String>) -> Error {
    Error::os(errno, msg)
}
fn corrupt(msg: impl std::fmt::Display) -> Error {
    os(
        libc::EUCLEAN,
        format!("Structure needs cleaning: corrupt ext4: {msg}"),
    )
}
fn checksum(msg: impl std::fmt::Display) -> Error {
    os(
        libc::EBADMSG,
        format!("Bad message: ext4 checksum mismatch: {msg}"),
    )
}
fn u16at(b: &[u8], o: usize) -> u64 {
    little_endian(b, o, 2)
}
fn u32at(b: &[u8], o: usize) -> u64 {
    little_endian(b, o, 4)
}
// Decode up to `width` little-endian bytes starting at `offset`, returning 0 for short/empty slices.
fn little_endian(bytes: &[u8], offset: usize, width: usize) -> u64 {
    bytes.get(offset..).unwrap_or_default().iter().take(width).rev()
        .fold(0, |value, byte| (value << 8) | u64::from(*byte))
}
// With FILETYPE the name length is a single indexed byte. Legacy dirents
// store it as a slice, which can be empty at the end of a directory block.
fn dir_name_len(block: &[u8], offset: usize, filetype: bool) -> Result<usize> {
    if filetype {
        block.get(offset + 6).copied().map(usize::from)
            .ok_or_else(|| Error::Fault(crate::errors::Fault::MissingIndex, "index out of range".into()))
    } else {
        Ok(u16at(block, offset + 6) as usize)
    }
}

fn crc(mut seed: u32, data: &[u8]) -> u32 {
    for &b in data {
        seed ^= b as u32;
        for _ in 0..8 {
            seed = (seed >> 1) ^ (0x82f63b78 & 0u32.wrapping_sub(seed & 1));
        }
    }
    seed
}
fn advise(f: &File, offset: u64, len: usize) {
    unsafe {
        libc::posix_fadvise(
            f.as_raw_fd(),
            offset as i64,
            len as i64,
            libc::POSIX_FADV_DONTNEED,
        )
    };
}
struct ImageFile(Option<File>);
impl std::ops::Deref for ImageFile {
    type Target = File;
    fn deref(&self) -> &File { self.0.as_ref().expect("open image") }
}
impl ImageFile {
    fn finish(&mut self) -> Result<()> {
        if let Some(file) = self.0.take() {
            advise(&file,0,0);
            crate::system::close_file(file)?;
        }
        Ok(())
    }
}
impl Drop for ImageFile {
    fn drop(&mut self) { let _ = self.finish(); }
}

/// An ext4 image open for reading.
pub struct Image {
    file: ImageFile,
    size: u64,
    sb: Vec<u8>,
    bs: u64,
    blocks: u64,
    first: u64,
    bpg: u64,
    ipg: u64,
    inodes: u64,
    first_ino: u64,
    inode_size: u64,
    desc: u64,
    compat: u64,
    incompat: u64,
    ro: u64,
    seed: Option<u32>,
    left: u128,
    cache: HashMap<u64, Arc<Vec<u8>>>,
    tables: HashMap<u64, u64>,
}
fn read_at(file: &File, size: u64, offset: u64, length: usize) -> Result<Vec<u8>> {
    if offset > size || length as u64 > size - offset {
        return Err(corrupt(format!(
            "read of {length} bytes at {offset} is past the image's end ({size})"
        )));
    }
    let mut out = vec![0; length];
    let read = loop {
        match file.read_at(&mut out, offset) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => break result.map_err(|e| Error::from_io(&e, None))?,
        }
    };
    if read != length {
        return Err(os(
            libc::EIO,
            format!("short read at {offset} of the image"),
        ));
    }
    Ok(out)
}
impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        crate::exports::paths::check_path(path, "open")?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| Error::from_io(&e, Some(path)))?;
        let mut file = ImageFile(Some(file));
        let result = Self::from_file(&mut file, path);
        file.finish().and(result)
    }

    fn from_file(file: &mut ImageFile, path: &Path) -> Result<Self> {
        let st = file.metadata().map_err(|e| Error::from_io(&e, None))?;
        if !st.is_file() {
            return Err(os(
                libc::EINVAL,
                format!("{} is not a regular file", crate::exports::text::fsdecode(path.as_os_str())),
            ));
        }
        let sb = read_at(&file, st.len(), 1024, 1024)?;
        if u16at(&sb, 0x38) != 0xef53 {
            return Err(corrupt("no ext4 superblock"));
        }
        let log = 10 + u32at(&sb, 0x18);
        if log > 16 {
            return Err(corrupt(format!("block size 2^{log}")));
        }
        let bs = 1 << log;
        let rev = u32at(&sb, 0x4c) != 0;
        let (compat, incompat, ro) = (u32at(&sb, 0x5c), u32at(&sb, 0x60), u32at(&sb, 0x64));
        let unreadable = incompat
            & !(0x2 | 0x4 | 0x10 | 0x40 | 0x80 | 0x100 | 0x200 | 0x400 | 0x2000 | 0x4000 | 0x20000);
        if unreadable != 0 {
            return Err(os(
                libc::EOPNOTSUPP,
                format!("ext4 features this reader does not read: incompat {unreadable:#x}"),
            ));
        }
        let bit64 = incompat & 0x80 != 0;
        let blocks = u32at(&sb, 4) | if bit64 { u32at(&sb, 0x150) << 32 } else { 0 };
        let desc = if bit64 { u16at(&sb, 0xfe) } else { 32 };
        let inode_size = if rev { u16at(&sb, 0x58) } else { 128 };
        if !(128..=bs).contains(&inode_size) || !inode_size.is_power_of_two() {
            return Err(corrupt(format!("inode size {inode_size}")));
        }
        if !(32..=1024).contains(&desc) || !desc.is_power_of_two() {
            return Err(corrupt(format!("group descriptor size {desc}")));
        }
        let (bpg, ipg) = (u32at(&sb, 0x20), u32at(&sb, 0x28));
        if !(1..=8 * bs).contains(&bpg) || !(1..=8 * bs).contains(&ipg) {
            return Err(corrupt("blocks or inodes per group"));
        }
        if blocks == 0 || blocks > st.len() / bs {
            return Err(corrupt(format!(
                "{blocks} blocks in a {}-byte image",
                st.len()
            )));
        }
        let first = u32at(&sb, 0x14);
        if first >= blocks {
            return Err(corrupt("first data block"));
        }
        let inodes = u32at(&sb, 0);
        if inodes < 2 || inodes.div_ceil(ipg) > (blocks - first).div_ceil(bpg) {
            return Err(corrupt("inodes count"));
        }
        let seed = if ro & 0x400 == 0 {
            None
        } else {
            if sb[0x175] != 1 {
                return Err(corrupt(format!("checksum type {}", sb[0x175])));
            }
            if crc(u32::MAX, &sb[..0x3fc]) as u64 != u32at(&sb, 0x3fc) {
                return Err(checksum("superblock"));
            }
            Some(if incompat & 0x2000 != 0 {
                u32at(&sb, 0x270) as u32
            } else {
                crc(u32::MAX, &sb[0x68..0x78])
            })
        };
        let first_ino = if rev { u32at(&sb, 0x54).max(3) } else { 11 };
        Ok(Self {
            file: ImageFile(file.0.take()),
            size: st.len(),
            sb,
            bs,
            blocks,
            first,
            bpg,
            ipg,
            inodes,
            first_ino,
            inode_size,
            desc,
            compat,
            incompat,
            ro,
            seed,
            left: 4 * u128::from(blocks) * u128::from(bs) + (64u128 << 30),
            cache: HashMap::new(),
            tables: HashMap::new(),
        })
    }
    fn block(&mut self, n: u64) -> Result<Arc<Vec<u8>>> {
        if !(self.first..self.blocks).contains(&n) {
            return Err(corrupt(format!("block {n} is out of range")));
        }
        if let Some(b) = self.cache.get(&n) {
            return Ok(b.clone());
        }
        if self.cache.len() >= 4096 {
            self.cache.clear();
        }
        let b = Arc::new(read_at(
            &self.file,
            self.size,
            n * self.bs,
            self.bs as usize,
        )?);
        self.cache.insert(n, b.clone());
        Ok(b)
    }
    fn has_super(&self, group: u64) -> bool {
        if group == 0 {
            return true;
        }
        if self.compat & 0x200 != 0 {
            return [u32at(&self.sb, 0x24c), u32at(&self.sb, 0x250)].contains(&group);
        }
        if group <= 1 || self.ro & 1 == 0 {
            return true;
        }
        [3, 5, 7].into_iter().any(|base| {
            let mut n = group;
            while n % base == 0 {
                n /= base;
            }
            n == 1
        })
    }
    fn inode_table(&mut self, group: u64) -> Result<u64> {
        if let Some(table) = self.tables.get(&group) {
            return Ok(*table);
        }
        let per = self.bs / self.desc;
        let index = group / per;
        let n = if self.incompat & 0x10 == 0 || index < u32at(&self.sb, 0x104) {
            self.first + 1 + index
        } else {
            let g = index * per;
            g * self.bpg
                + self.first
                + u64::from(self.has_super(g))
                + u64::from(self.bs == 1024 && index == 0 && self.first == 0)
        };
        let b = self.block(n)?;
        let d = ((group % per) * self.desc) as usize;
        let table = u32at(&b, d + 8)
            | if self.desc >= 64 {
                u32at(&b, d + 0x28) << 32
            } else {
                0
            };
        let span = (self.ipg * self.inode_size).div_ceil(self.bs);
        if table <= self.first || table > self.blocks || span > self.blocks - table {
            return Err(corrupt(format!(
                "group {group}'s inode table at block {table}"
            )));
        }
        self.tables.insert(group, table);
        Ok(table)
    }
    fn inode_seed(&self, inode: &Inode) -> Option<u32> {
        self.seed.map(|seed| {
            crc(
                crc(seed, &(inode.ino as u32).to_le_bytes()),
                &inode.raw[0x64..0x68],
            )
        })
    }
    fn physical(&self, ino: u64, p: u64, n: u64) -> Result<()> {
        if n == 0 || p < self.first || p > self.blocks || n > self.blocks - p {
            return Err(corrupt(format!(
                "inode {ino}: blocks {p}+{n} are out of range"
            )));
        }
        Ok(())
    }
}
#[derive(Clone, Copy)]
struct Extent {
    logical: u64,
    physical: u64,
    count: u64,
    unwritten: bool,
}
struct Mapping<'a> {
    disk: &'a mut Image,
    inode: &'a Inode,
    visits: u64,
    extents: Vec<Extent>,
}
impl Mapping<'_> {
    fn add(&mut self, e: Extent) -> Result<()> {
        if self.extents.len() >= 1 << 20 {
            return Err(os(
                libc::EFBIG,
                format!("inode {}: more than 1048576 extents", self.inode.ino),
            ));
        }
        self.extents.push(e);
        Ok(())
    }
    fn tree(&mut self, b: &[u8], depth: Option<u64>) -> Result<()> {
        let ino = self.inode.ino;
        if u16at(b, 0) != 0xf30a {
            return Err(corrupt(format!("inode {ino}: bad extent header")));
        }
        let (entries, max, level) = (u16at(b, 2), u16at(b, 4), u16at(b, 6));
        if level > 5
            || depth.is_some_and(|d| d != level)
            || max > (b.len() as u64 - 12) / 12
            || entries > max
        {
            return Err(corrupt(format!(
                "inode {ino}: bad extent header (depth {level}, {entries}/{max})"
            )));
        }
        if let (Some(_), Some(seed)) = (depth, self.disk.inode_seed(self.inode)) {
            let t = 12 + 12 * max as usize;
            if t + 4 > b.len() || crc(seed, &b[..t]) as u64 != u32at(b, t) {
                return Err(checksum(format!("inode {ino}: extent block")));
            }
        }
        for i in 0..entries as usize {
            let e = 12 + 12 * i;
            let l = u32at(b, e);
            if level == 0 {
                let len = u16at(b, e + 4);
                let unwritten = len > 32768;
                let n = if unwritten { len - 32768 } else { len };
                let p = u16at(b, e + 6) << 32 | u32at(b, e + 8);
                self.disk.physical(ino, p, n)?;
                if self
                    .extents
                    .last()
                    .is_some_and(|prev| l < prev.logical + prev.count)
                {
                    return Err(corrupt(format!(
                        "inode {ino}: extents overlap or are out of order"
                    )));
                }
                if l + n > 1 << 32 {
                    return Err(corrupt(format!(
                        "inode {ino}: extent past the largest logical block"
                    )));
                }
                self.add(Extent {
                    logical: l,
                    physical: p,
                    count: n,
                    unwritten,
                })?;
            } else {
                let child = u16at(b, e + 8) << 32 | u32at(b, e + 4);
                self.disk.physical(ino, child, 1)?;
                self.visits += 1;
                if self.visits > 1 << 20 {
                    return Err(os(
                        libc::EFBIG,
                        format!("inode {ino}: extent tree too large"),
                    ));
                }
                let block = self.disk.block(child)?;
                self.tree(&block, Some(level - 1))?;
            }
        }
        Ok(())
    }
    fn direct(&mut self, l: u64, p: u64) -> Result<()> {
        if l >= self.inode.st_size.div_ceil(self.disk.bs) {
            return Ok(());
        }
        self.disk.physical(self.inode.ino, p, 1)?;
        if let Some(prev) = self.extents.last_mut() {
            if prev.logical + prev.count == l && prev.physical + prev.count == p {
                prev.count += 1;
                return Ok(());
            }
        }
        self.add(Extent {
            logical: l,
            physical: p,
            count: 1,
            unwritten: false,
        })
    }
    fn indirect(&mut self, p: u64, level: u32, first: u64) -> Result<()> {
        if first >= self.inode.st_size.div_ceil(self.disk.bs) {
            return Ok(());
        }
        self.disk.physical(self.inode.ino, p, 1)?;
        self.visits += 1;
        if self.visits > 1 << 20 {
            return Err(os(
                libc::EFBIG,
                format!("inode {}: too many indirect blocks", self.inode.ino),
            ));
        }
        let block = self.disk.block(p)?;
        let per = self.disk.bs / 4;
        for i in 0..per {
            let child = u32at(&block, i as usize * 4);
            if child == 0 {
                continue;
            }
            if level == 0 {
                self.direct(first + i, child)?;
            } else {
                self.indirect(child, level - 1, first + i * per.pow(level))?;
            }
        }
        Ok(())
    }
}
impl Image {
    fn map(&mut self, inode: &Inode) -> Result<Vec<Extent>> {
        let mut m = Mapping {
            disk: self,
            inode,
            visits: 0,
            extents: vec![],
        };
        let b = &inode.raw[0x28..0x64];
        if u32at(&inode.raw, 0x20) & 0x80000 != 0 {
            m.tree(b, None)?;
        } else {
            for i in 0..12 {
                let p = u32at(b, i * 4);
                if p != 0 {
                    m.direct(i as u64, p)?;
                }
            }
            let mut first = 12;
            for level in 0..3 {
                let p = u32at(b, 48 + level * 4);
                if p != 0 {
                    m.indirect(p, level as u32, first)?;
                }
                first += (m.disk.bs / 4).pow(level as u32 + 1);
            }
        }
        Ok(m.extents)
    }
    fn rec_len(&self, v: u64) -> u64 {
        if v == 0 || v == 65535 {
            self.bs
        } else {
            (v & 0xfffc) | ((v & 3) << 16)
        }
    }
}

impl Image {
    pub fn close(&mut self) -> Result<()> { self.file.finish() }
    pub fn inode(&mut self, ino: u64) -> Result<Inode> {
        if ino != ROOT_INO && !(self.first_ino..=self.inodes).contains(&ino) {
            return Err(corrupt(format!("inode {ino} is out of range or reserved")));
        }
        let offset = ((ino - 1) % self.ipg) * self.inode_size;
        let n = self.inode_table((ino - 1) / self.ipg)? + offset / self.bs;
        let block = self.block(n)?;
        let start = (offset % self.bs) as usize;
        let raw = block[start..start + self.inode_size as usize].to_vec();
        let extra = if self.inode_size > 128 {
            u16at(&raw, 0x80)
        } else {
            0
        };
        if 128 + extra > self.inode_size || extra & 3 != 0 {
            return Err(corrupt(format!("inode {ino}: bad extra_isize {extra}")));
        }
        let inode = Inode {
            ino,
            st_mode: u16at(&raw, 0) as u32,
            st_size: u32at(&raw, 4) | (u32at(&raw, 0x6c) << 32),
            raw,
        };
        let raw = &inode.raw;
        if let Some(seed) = self
            .inode_seed(&inode)
            .filter(|_| u32at(&self.sb, 0x48) == 0)
        {
            let mut data = raw.clone();
            let mut provided = u16at(raw, 0x7c);
            data[0x7c..0x7e].fill(0);
            let mask = if extra >= 4 {
                provided |= u16at(raw, 0x82) << 16;
                data[0x82..0x84].fill(0);
                u32::MAX
            } else {
                0xffff
            };
            if (crc(seed, &data) & mask) as u64 != provided {
                return Err(checksum(format!("inode {ino}")));
            }
        }
        if u16at(raw, 0x1a) == 0 {
            return Err(os(libc::ESTALE, format!("ext4 inode {ino} is deleted")));
        }
        if inode.st_size >= 1 << 63 {
            return Err(corrupt(format!("inode {ino}: negative size")));
        }
        let flags = u32at(raw, 0x20);
        if flags & 0x10000000 != 0 {
            return Err(corrupt(format!(
                "inode {ino}: inline data on a disk without the feature"
            )));
        }
        if flags & 0x800 != 0 {
            return Err(os(
                libc::EOPNOTSUPP,
                format!("ext4 inode {ino} is encrypted"),
            ));
        }
        Ok(inode)
    }
    pub fn pread(&mut self, inode: &Inode, n: usize, offset: u64) -> Result<Vec<u8>> {
        if inode.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(os(
                libc::EINVAL,
                format!("ext4 inode {} is not a regular file", inode.ino),
            ));
        }
        self.read_data(inode, n, offset)
    }
    /// The inode number of ``name`` in the directory ``inode``, or None.
    pub fn lookup(&mut self, inode: &Inode, name: &[u8]) -> Result<Option<u64>> {
        let mut result = None;
        self.visit_names(inode, |found, ino| {
            if result.is_none() && found == name {
                result = Some(ino);
            }
        })?;
        Ok(result)
    }
}

impl Image {
    fn read_data(&mut self, inode: &Inode, n: usize, offset: u64) -> Result<Vec<u8>> {
        let map = self.map(inode)?;
        let len = (n as u64).min(inode.st_size.saturating_sub(offset));
        if len == 0 {
            return Ok(vec![]);
        }
        self.left = self.left.checked_sub(len as u128).ok_or_else(|| {
            os(
                libc::EFBIG,
                "the disk's files read more than its read budget (shared or looping blocks)",
            )
        })?;
        let mut out = vec![0; len as usize];
        for e in map {
            let lo = e.logical * self.bs;
            let a = lo.max(offset);
            let b = ((e.logical + e.count) * self.bs).min(offset + len);
            if lo >= offset + len {
                break;
            }
            if a >= b || e.unwritten {
                continue;
            }
            let pos = e.physical * self.bs + (a - lo);
            let size = (b - a) as usize;
            let data = read_at(&self.file, self.size, pos, size)?;
            advise(&self.file, pos, size);
            out[(a - offset) as usize..(b - offset) as usize].copy_from_slice(&data);
        }
        Ok(out)
    }

    fn visit_names(&mut self, inode: &Inode, mut visit: impl FnMut(&[u8], u64)) -> Result<()> {
        let ino = inode.ino;
        if inode.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(os(
                libc::ENOTDIR,
                format!("ext4 inode {ino} is not a directory"),
            ));
        }
        let nblocks = inode.st_size.div_ceil(self.bs);
        if nblocks > 1 << 20 {
            return Err(os(
                libc::EFBIG,
                format!("directory inode {ino} has {nblocks} blocks"),
            ));
        }
        let indexed = self.compat & 0x20 != 0 && u32at(&inode.raw, 0x20) & 0x1000 != 0;
        let mut names = 0usize;
        for e in self.map(inode)? {
            for k in 0..e.count {
                let number = e.logical + k;
                if number >= nblocks {
                    break;
                }
                let b = if e.unwritten {
                    Arc::new(vec![0; self.bs as usize])
                } else {
                    self.block(e.physical + k)?
                };
                let dx = indexed
                    && (number == 0
                        || (u32at(&b, 0) == 0 && self.rec_len(u16at(&b, 4)) == self.bs));
                let mut end = b.len();
                if let Some(seed) = self.inode_seed(inode).filter(|_| !dx) {
                    end -= 12;
                    if u32at(&b, end) != 0
                        || self.rec_len(u16at(&b, end + 4)) != 12
                        || b[end + 6] != 0
                        || b[end + 7] != 0xde
                        || crc(seed, &b[..end]) as u64 != u32at(&b, end + 8)
                    {
                        if indexed {
                            return Err(checksum(format!("directory inode {ino} block {number}")));
                        }
                        continue;
                    }
                }
                let mut off = 0;
                while off < end {
                    let ent = u32at(&b, off);
                    let rec = self.rec_len(u16at(&b, off + 4)) as usize;
                    let len = dir_name_len(&b, off, self.incompat & 2 != 0)?;
                    if rec < 12
                        || rec % 4 != 0
                        || rec < (len + 8).next_multiple_of(4)
                        || off + rec > b.len()
                        || ent > self.inodes
                    {
                        break;
                    }
                    let text = &b[off + 8..off + 8 + len];
                    if ent != 0 && text != b"." && text != b".." {
                        if text.is_empty() || text.contains(&0) || text.contains(&b'/') {
                            return Err(corrupt(format!(
                                "directory inode {ino} holds the name {}",
                                format_args!("{text:?}")
                            )));
                        }
                        visit(text, ent);
                        names += 1;
                    }
                    off += rec;
                }
                if names > 1 << 24 {
                    return Err(os(
                        libc::EFBIG,
                        format!("directory inode {ino} has too many entries"),
                    ));
                }
            }
        }
        Ok(())
    }
}
/// The first ``limit`` bytes of the regular file at ``path`` in ``image``.
pub fn read_file(image: &Path, path: &str, limit: usize) -> Result<Vec<u8>> {
    let mut disk = Image::open(image)?;
    let result = (|| {
        let mut inode = disk.inode(ROOT_INO)?;
        for part in path.trim_matches('/').split('/') {
            if inode.st_mode & libc::S_IFMT != libc::S_IFDIR {
                return Err(os(libc::ENOTDIR, format!("{path}: not a directory in {}", crate::exports::text::fsdecode(image.as_os_str()))));
            }
            let ino = disk
                .lookup(&inode, part.as_bytes())?
                .ok_or_else(|| os(libc::ENOENT, format!("{path}: not in {}", crate::exports::text::fsdecode(image.as_os_str()))))?;
            inode = disk.inode(ino)?;
        }
        disk.pread(&inode, limit, 0)
    })();
    disk.close().and(result)
}

#[cfg(test)]
mod field_tests {
    #[test]
    fn d3_short_directory_fields() {
        let expected: serde_json::Value = serde_json::from_str(r#"{"fields":[[0,25185,1684234849],[1,25442,6579042],[2,25699,25699],[3,100,100],[4,0,0],[5,0,0]],"dir_tail":[[false,{"ok":[]}],[true,{"error":{"type":"OutOfBounds","control":false,"os":false,"text":"index out of range"}}]]}"#).unwrap();
        for row in expected["dir_tail"].as_array().unwrap() {
            let got = super::dir_name_len(&[0; 4096], 4092, row[0].as_bool().unwrap());
            match got {
                Ok(0) => assert_eq!(row[1]["ok"], serde_json::json!([])),
                Err(error) => assert_eq!(serde_json::json!([error.class(), error.to_string()]),
                    serde_json::json!([row[1]["error"]["type"], row[1]["error"]["text"]])),
                other => panic!("unexpected directory field {other:?}"),
            }
        }
        for row in expected["fields"].as_array().unwrap() {
            let offset = row[0].as_u64().unwrap() as usize;
            assert_eq!(serde_json::json!([offset, super::u16at(b"abcd", offset), super::u32at(b"abcd", offset)]), *row);
        }
    }
}
