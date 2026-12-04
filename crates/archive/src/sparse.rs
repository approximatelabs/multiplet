//! The on-disk `multiplet-sparse/v1` encoding used for run files and VM disks.

use crate::cache;
use multiplet_spec::datasets::SPARSE;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

pub(crate) struct Sparse {
    pub size: u64,
    pub ranges: Vec<(u64, u64)>,
}

fn seek(source: &File, offset: u64, mode: libc::c_int) -> io::Result<u64> {
    let offset =
        i64::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
    loop {
        let result = unsafe { libc::lseek(source.as_raw_fd(), offset, mode) };
        if result >= 0 {
            return Ok(result as u64);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl Sparse {
    pub fn scan(source: &File) -> io::Result<Self> {
        let size = source.metadata()?.len();
        let (mut at, mut ranges) = (0, Vec::new());
        while at < size {
            let start = match seek(source, at, libc::SEEK_DATA) {
                Ok(start) if start >= size => break,
                Ok(start) => start,
                Err(err) if err.raw_os_error() == Some(libc::ENXIO) => break,
                Err(err) if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) => {
                    ranges.push((at, size - at));
                    break;
                }
                Err(err) => return Err(err),
            };
            let end = seek(source, start, libc::SEEK_HOLE)?.min(size);
            if start < at || end <= start {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-progressing sparse extent",
                ));
            }
            ranges.push((start, end - start));
            at = end;
        }
        Ok(Self { size, ranges })
    }

    pub fn allocated(&self) -> u64 {
        self.ranges.iter().map(|(_, length)| length).sum()
    }

    pub fn header(&self) -> multiplet_spec::Result<Vec<u8>> {
        let extents: Vec<[u64; 2]> = self.ranges.iter().map(|&(at, n)| [at, n]).collect();
        let header = serde_json::json!({"format": SPARSE, "size": self.size, "extents": extents});
        let mut bytes = multiplet_spec::json::write(&header, false, true, false).into_bytes();
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub fn payload(
        &self,
        source: &File,
        output: &mut impl Write,
        progress: impl Fn(),
    ) -> io::Result<()> {
        let mut buffer = vec![0u8; 1 << 20];
        let mut cache = cache::Reading::new(source.as_raw_fd());
        let result = (|| {
            for &(start, length) in &self.ranges {
                let mut at = start;
                let end = at + length;
                while at < end {
                    let count = (end - at).min(buffer.len() as u64) as usize;
                    source.read_exact_at(&mut buffer[..count], at)?;
                    output.write_all(&buffer[..count])?;
                    at += count as u64;
                    cache.advance(at);
                    progress();
                }
            }
            if source.metadata()?.len() != self.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sparse file changed length while packing",
                ));
            }
            Ok(())
        })();
        cache.close();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_payload_and_a_trailing_hole() {
        let file = tempfile::tempfile().unwrap();
        let size = 96 << 20;
        file.set_len(size).unwrap();
        file.write_all_at(b"saved", 1 << 20).unwrap();
        let sparse = Sparse::scan(&file).unwrap();
        assert!(sparse.allocated() < size);
        let mut bytes = sparse.header().unwrap();
        sparse.payload(&file, &mut bytes, || {}).unwrap();
        let mut restored = tempfile::tempfile().unwrap();
        multiplet_spec::datasets::sparse_decode(&mut &bytes[..], &mut restored).unwrap();
        assert_eq!(restored.metadata().unwrap().len(), size);
        let mut sample = [0; 5];
        restored.read_exact_at(&mut sample, 1 << 20).unwrap();
        assert_eq!(&sample, b"saved");
        restored.read_exact_at(&mut sample, size - 5).unwrap();
        assert_eq!(sample, [0; 5]);
    }
}
