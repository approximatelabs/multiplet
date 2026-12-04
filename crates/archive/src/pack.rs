//! Write the deployed v2 run version format. The run inventory and derived data
//! use this writer for both archived files and generated records.

use crate::previous::Previous;
use crate::restore::os_error;
use multiplet_spec::datasets as fmt;
use multiplet_spec::{Error, Result};
use serde_json::{json, Number, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const PACK_BYTES: usize = 8 << 20;
const COMPRESSION_LEVEL: i32 = 3;

pub struct Version {
    root: PathBuf,
    entries: BTreeMap<String, PackedEntry>,
    // Extents refer to these slots until the last shared blob is flushed.
    slots: Vec<usize>,
    blobs: Vec<fmt::Blob>,
    blob_ids: HashMap<String, usize>,
    verified_links: HashSet<usize>,
    pending: Vec<u8>,
    // Reused across every file so packing millions of small files does not allocate/free
    // a ~2 MiB ZSTD_CCtx per file.
    compressor: zstd::bulk::Compressor<'static>,
}

pub struct Written {
    pub digest: String,
    pub new_blobs: Vec<String>,
    pub blobs: usize,
    pub entries: usize,
    pub stored: u64,
}

#[derive(Clone, Copy, Default)]
pub struct Metadata {
    pub mode: Option<u32>,
    pub mtime_ns: Option<i128>,
}

pub struct Content {
    pub sha256: String,
    pub size: u64,
}

fn archive_error(message: impl Into<String>) -> Error {
    Error::new("DataError", message.into())
}

#[derive(Clone)]
pub(crate) struct PackedEntry {
    pub meta: Metadata,
    pub body: EntryBody,
}
#[derive(Clone)]
pub(crate) enum EntryBody {
    File { size: Number, stored: Option<Number>, sha256: String, data: Vec<fmt::Extent> },
    Link(String), Deleted, Opaque, Special,
}
impl PackedEntry {
    pub fn parse(entry: &Value, blobs: usize) -> Result<Self> {
        let body = match entry["kind"].as_str().unwrap_or("file") {
            "file" | "sparse" => EntryBody::File {
                size: entry["size"].as_number().cloned().ok_or_else(|| archive_error("invalid archive entry size"))?,
                stored: entry["stored"].as_number().cloned(), sha256: crate::text(crate::key(entry, "sha256")?),
                data: entry["data"].as_array().into_iter().flatten().map(|e| fmt::Extent::parse(e, blobs)).collect::<Result<_>>()?,
            },
            "symlink" => EntryBody::Link(crate::text(crate::key(entry, "target")?)),
            "deleted" => EntryBody::Deleted,
            "opaque" => EntryBody::Opaque,
            "special" => EntryBody::Special,
            kind => return Err(archive_error(format!("invalid archive entry kind {kind}"))),
        };
        Ok(Self { meta: Metadata { mode: entry["mode"].as_u64().and_then(|m| u32::try_from(m).ok()),
            mtime_ns: entry["mtime"].as_number().and_then(Number::as_i128) }, body })
    }
    pub fn extents(&self) -> &[fmt::Extent] {
        match &self.body { EntryBody::File { data, .. } => data, _ => &[] }
    }
    pub fn size(&self) -> Option<&Number> {
        match &self.body { EntryBody::File { size, .. } => Some(size), _ => None }
    }
    pub fn kind(&self) -> &'static str {
        match &self.body {
            EntryBody::File { stored: None, .. } => "file", EntryBody::File { .. } => "sparse",
            EntryBody::Link(_) => "symlink", EntryBody::Deleted => "deleted",
            EntryBody::Opaque => "opaque", EntryBody::Special => "special",
        }
    }
    pub fn target(&self) -> Option<&str> {
        match &self.body { EntryBody::Link(to) => Some(to), _ => None }
    }
    fn manifest(&self, path: &str, slots: &[usize]) -> Result<Value> {
        let mut entry = json!({"path":path});
        if self.kind() != "file" { entry["kind"] = self.kind().into(); }
        if let Some(mode) = self.meta.mode { entry["mode"] = mode.into(); }
        if let Some(time) = self.meta.mtime_ns { entry["mtime"] = time.into(); }
        if let Some(link) = self.target() { entry["target"] = link.into(); }
        if let EntryBody::File { size, stored, sha256, data } = &self.body {
            entry["size"] = Value::Number(size.clone());
            if let Some(stored) = stored { entry["stored"] = Value::Number(stored.clone()); }
            entry["sha256"] = Value::String(sha256.clone());
            let mut extents = Vec::with_capacity(data.len());
            for e in data {
                let blob = slots.get(e.blob).ok_or_else(|| archive_error("archive entry references an unknown blob slot"))?;
                extents.push(if e.zstd { json!([blob, e.offset, e.length, fmt::ZSTD]) } else { json!([blob, e.offset, e.length]) });
            }
            entry["data"] = Value::Array(extents);
        }
        Ok(entry)
    }
}

fn synced_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = File::create_new(path).map_err(|err| os_error(err, path))?;
    file.write_all(data).map_err(|err| os_error(err, path))?;
    file.sync_all().map_err(|err| os_error(err, path))
}

pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    multiplet_kernel::fs::fsync_dir(path).map_err(|err| Error::new(err.class(), err.message))
}

impl Version {
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// `root` is the empty, privately owned staging directory for one version.
    pub fn new(root: &Path) -> Result<Self> {
        let blobs = root.join("blobs");
        fs::create_dir(&blobs).map_err(|err| os_error(err, &blobs))?;
        Ok(Self {
            root: root.to_owned(),
            entries: BTreeMap::new(),
            slots: Vec::new(),
            blobs: Vec::new(),
            blob_ids: HashMap::new(),
            verified_links: HashSet::new(),
            pending: Vec::new(),
            compressor: zstd::bulk::Compressor::new(COMPRESSION_LEVEL)
                .map_err(|err| Error::new("ZstdError", err.to_string()))?,
        })
    }

    pub(crate) fn insert(&mut self, path: &str, entry: PackedEntry) -> Result<&PackedEntry> {
        match self.entries.entry(path.to_owned()) {
            Entry::Vacant(place) => {
                Ok(place.insert(entry))
            }
            Entry::Occupied(_) => Err(archive_error(format!("run version repeats path {path:?}"))),
        }
    }

    pub(crate) fn inherit(&mut self, path: &str, entry: &PackedEntry, prior: &Previous, progress: &dyn Fn()) -> Result<()> {
        self.flush()?;
        let mut entry = entry.clone();
        if let EntryBody::File { data, .. } = &mut entry.body {
            for extent in data {
                let blob = prior.archive.reader.blobs.get(extent.blob)
                    .ok_or_else(|| archive_error("previous archive references an unknown blob"))?;
                let id = self.inherit_blob(prior, blob, progress)?;
                extent.blob = self.slots.len();
                self.slots.push(id);
            }
        }
        self.insert(path, entry).map(|_| ())
    }

    fn inherit_blob(&mut self, prior: &Previous, blob: &fmt::Blob, progress: &dyn Fn()) -> Result<usize> {
        let digest = &blob.sha256;
        if let Some(&id) = self.blob_ids.get(digest) {
            return Ok(id);
        }
        let source = prior.root.join("blobs").join(digest);
        let dest = self.root.join("blobs").join(digest);
        let size = blob.byte_len().ok_or_else(|| archive_error("invalid previous blob size"))?;
        if !source
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == size)
        {
            return Err(archive_error(format!("{digest}: previous blob changed")));
        }
        let linked = match fs::hard_link(&source, &dest) {
            Ok(()) => true,
            Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                let mut input = File::options()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&source)
                    .map_err(|err| os_error(err, &source))?;
                if !input
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.len() == size)
                {
                    return Err(archive_error(format!("{digest}: previous blob changed")));
                }
                let mut out = File::create_new(&dest).map_err(|err| os_error(err, &dest))?;
                let mut buffer = vec![0; 4 << 20];
                loop {
                    progress();
                    let n = input
                        .read(&mut buffer)
                        .map_err(|err| os_error(err, &source))?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buffer[..n])
                        .map_err(|err| os_error(err, &dest))?;
                }
                out.sync_all().map_err(|err| os_error(err, &dest))?;
                false
            }
            Err(err) => return Err(os_error(err, &dest)),
        };
        let id = self.blobs.len();
        self.blobs.push(blob.clone());
        self.blob_ids.insert(digest.clone(), id);
        if linked && prior.sealed {
            self.verified_links.insert(id);
        }
        Ok(id)
    }

    /// `decoded` is the length of `source`. For a sparse file this is the size
    /// of the sparse encoding and `logical` is the file's size on disk.
    pub fn add_file(
        &mut self,
        path: &str,
        source: &mut impl Read,
        decoded: u64,
        logical: Option<u64>,
        compressed: bool,
        meta: Metadata,
        progress: impl Fn(),
    ) -> Result<Content> {
        let frame_bytes = fmt::FRAME as u64;
        let mut hash = Sha256::new();
        let mut remaining = decoded;
        let mut extents = Vec::new();
        let mut frame = Vec::with_capacity(decoded.min(frame_bytes) as usize);
        while remaining > 0 {
            progress();
            let count = remaining.min(frame_bytes);
            frame.clear();
            source
                .take(count)
                .read_to_end(&mut frame)
                .map_err(|err| os_error(err, Path::new(path)))?;
            if frame.len() as u64 != count {
                return Err(archive_error(format!("{path}: file shrank while packing")));
            }
            hash.update(&frame);
            let data = if compressed {
                Cow::Owned(
                    self.compressor
                        .compress(&frame)
                        .map_err(|err| Error::new("ZstdError", err.to_string()))?,
                )
            } else {
                Cow::Borrowed(frame.as_slice())
            };
            extents.push(self.place(&data, compressed && decoded <= frame_bytes, compressed)?);
            remaining -= count;
        }
        if source
            .read(&mut [0])
            .map_err(|err| os_error(err, Path::new(path)))?
            != 0
        {
            return Err(archive_error(format!("{path}: file grew while packing")));
        }
        let sha256 = format!("{:x}", hash.finalize());
        self.insert(path, PackedEntry {
            meta: Metadata { mode: Some(meta.mode.unwrap_or(0o644)), ..meta },
            body: EntryBody::File { size: logical.unwrap_or(decoded).into(), stored: logical.map(|_| decoded.into()), sha256: sha256.clone(), data: extents },
        })?;
        Ok(Content {
            sha256,
            size: decoded,
        })
    }

    fn register(&mut self, bytes: &[u8]) -> Result<usize> {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        if let Some(&id) = self.blob_ids.get(&sha256) {
            return Ok(id);
        }
        synced_file(&self.root.join("blobs").join(&sha256), bytes)?;
        let id = self.blobs.len();
        self.blobs.push(fmt::Blob {
            sha256: sha256.clone(),
            size: (bytes.len() as u64).into(),
        });
        self.blob_ids.insert(sha256, id);
        Ok(id)
    }

    fn flush(&mut self) -> Result<()> {
        if !self.pending.is_empty() {
            let mut buffer = std::mem::take(&mut self.pending);
            let blob = self.register(&buffer)?;
            self.slots.push(blob);
            buffer.clear();
            self.pending = buffer;
        }
        Ok(())
    }

    fn place(&mut self, bytes: &[u8], shared: bool, zstd: bool) -> Result<fmt::Extent> {
        if !shared || bytes.len() > PACK_BYTES {
            self.flush()?;
            let slot = self.slots.len();
            let blob = self.register(bytes)?;
            self.slots.push(blob);
            return Ok(fmt::Extent { blob: slot, offset: 0, length: bytes.len() as u64, zstd });
        }
        if self.pending.len() + bytes.len() > PACK_BYTES {
            self.flush()?;
        }
        let slot = self.slots.len();
        let offset = self.pending.len();
        self.pending.extend_from_slice(bytes);
        Ok(fmt::Extent { blob: slot, offset: offset as u64, length: bytes.len() as u64, zstd })
    }

    /// The validated manifest is written last. The caller publishes by renaming
    /// this staging directory and syncing its parent.
    pub fn finish(mut self) -> Result<Written> {
        self.flush()?;
        let entries = self.entries.iter().map(|(path, e)| e.manifest(path, &self.slots)).collect::<Result<Vec<_>>>()?;
        let mut manifest = serde_json::json!({"format": fmt::FORMAT_V2, "kind": fmt::RUN});
        match fmt::split(&entries) {
            None => manifest["files"] = Value::Array(entries),
            Some(cuts) => {
                let mut parts = Vec::with_capacity(cuts.len());
                for cut in cuts {
                    let bytes = fmt::frame_part(cut.entries)?;
                    let blob = self.register(&bytes)?;
                    let mut logical = 0u128;
                    for entry in cut.entries {
                        let size = entry.get("size").map_or(Some(0), |size| size.as_number().and_then(|n| n.as_str().parse().ok()));
                        logical += size.ok_or_else(|| archive_error("invalid archive entry size"))?;
                    }
                    parts.push(serde_json::json!({
                        "from": cut.from, "to": cut.to, "sha256": self.blobs[blob].sha256,
                        "size": bytes.len(), "bytes": logical, "files": cut.entries.len(),
                    }));
                }
                manifest["parts"] = Value::Array(parts);
            }
        }
        let new_blobs = self
            .blobs
            .iter()
            .enumerate()
            .filter(|(id, _)| !self.verified_links.contains(id))
            .map(|(_, blob)| blob.sha256.clone())
            .collect();
        let stored = self.blobs.iter().try_fold(0u64, |total, blob| {
            blob.byte_len().and_then(|size| total.checked_add(size))
                .ok_or_else(|| archive_error("invalid archive blob size"))
        })?;
        let blobs = self.blobs.len();
        manifest["blobs"] = fmt::Blob::encode_table(&self.blobs);
        let bytes = fmt::canonical(&fmt::check(&manifest, false, None, None)?);
        sync_directory(&self.root.join("blobs"))?;
        synced_file(&self.root.join("manifest.json"), &bytes)?;
        sync_directory(&self.root)?;
        Ok(Written {
            digest: format!("{:x}", Sha256::digest(&bytes)),
            new_blobs,
            blobs,
            entries: self.entries.len(),
            stored,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{reader::Archive, seal};

    #[test]
    fn finishing_with_an_unknown_blob_slot_returns_a_data_error() {
        let root = tempfile::tempdir().unwrap();
        let mut version = Version::new(root.path()).unwrap();
        let entry = PackedEntry::parse(&json!({"size":1, "sha256":"unused", "data":[[0, 0, 1]]}), 1).unwrap();
        version.insert("file", entry).unwrap();
        let error = version.finish().err().unwrap();
        assert_eq!((error.kind, error.message.as_str()), ("DataError", "archive entry references an unknown blob slot"));
    }

    #[test]
    fn writes_a_checked_version_with_shared_and_raw_blobs() {
        let out = tempfile::tempdir().unwrap();
        let mut writer = Version::new(out.path()).unwrap();
        for (name, data, compressed) in [
            ("agents/a", &b"sample"[..], true),
            ("agents/b", &b"other"[..], true),
            ("raw", &b"raw bytes"[..], false),
        ] {
            writer
                .add_file(
                    name,
                    &mut &*data,
                    data.len() as u64,
                    None,
                    compressed,
                    Metadata::default(),
                    || {},
                )
                .unwrap();
        }
        writer
            .insert("linked", PackedEntry { meta: Metadata::default(), body: EntryBody::Link("agents/a".into()) })
            .unwrap();
        let written = writer.finish().unwrap();
        assert_eq!(written.new_blobs.len(), 2);
        assert_eq!(
            seal::seal(out.path(), None, 2, None).unwrap()["digest"].as_str().unwrap(),
            written.digest
        );
        let archive = Archive::open_local(out.path()).unwrap();
        let file = archive.reader.require("agents/a").unwrap();
        assert_eq!(archive.reader.read(&file, None).unwrap(), b"sample");
        let raw = archive.reader.require("raw").unwrap();
        assert_eq!(archive.reader.read(&raw, None).unwrap(), b"raw bytes");
    }

    #[test]
    fn keeps_reserved_files_in_their_own_manifest_part() {
        let out = tempfile::tempdir().unwrap();
        let mut writer = Version::new(out.path()).unwrap();
        let data = b"{}";
        writer
            .add_file(
                crate::layout::RUN,
                &mut &data[..],
                2,
                None,
                true,
                Metadata::default(),
                || {},
            )
            .unwrap();
        let inline = fmt::INLINE as isize;
        for index in 0..inline {
            let path = format!("agents/{index:05}");
            writer
                .insert(&path, PackedEntry { meta: Metadata::default(), body: EntryBody::Link("elsewhere".into()) })
                .unwrap();
        }
        writer.finish().unwrap();
        let archive = Archive::open_local(out.path()).unwrap();
        assert_eq!(archive.manifest().unwrap(), json!({}));
        let last = archive
            .reader
            .require(&format!("agents/{:05}", inline - 1))
            .unwrap();
        assert_eq!(last["target"], "elsewhere");
    }
}
