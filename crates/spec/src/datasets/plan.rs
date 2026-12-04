//! A push's plan: which blobs a tree's files go into (packs of small files, a blob per
//! large file or piece of one) and the manifest that names them.
use super::local::{path_text, FileHash, RangeRead, Segment};
use super::{check, wire, Blob, Extent, FORMAT, MAX_FILES};
use crate::errors::{spec, Error, Result};
use crate::inputs::sha;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{hash_map::Entry, HashMap};
use std::path::PathBuf;

/// A file of the tree: its path in the version, where it is, its size and mode.
#[derive(Clone, Debug)]
pub struct PlanFile {
    pub path: String,
    pub source: PathBuf,
    pub size: u64,
    pub mode: u32,
}

/// The plan: the checked manifest and, for each blob, the local bytes it is made of.
#[derive(Debug)]
pub struct Planned {
    pub manifest: Value,
    pub sources: IndexMap<String, Vec<Segment>>,
}

/// The digest of each pack already read, by the files it holds.
pub type PackCache = IndexMap<String, String>;

#[derive(Serialize)]
struct File {
    path: String,
    size: u64,
    mode: u32,
    sha256: String,
    data: Vec<Extent>,
}

struct Pack<'a> {
    blobs: Vec<Blob>,
    ids: HashMap<String, usize>,
    sources: Vec<Vec<Segment>>,
    placed: HashMap<String, Vec<Extent>>,
    current: Vec<(usize, Segment)>,
    pending: HashMap<String, usize>,
    size: u64,
    keys: &'a mut PackCache,
}

impl Pack<'_> {
    fn add_blob(&mut self, digest: String, size: u64, sources: Vec<Segment>) -> usize {
        match self.ids.entry(digest.clone()) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let id = self.blobs.len();
                self.blobs.push(Blob { sha256: digest, size: size.into() });
                self.sources.push(sources);
                *entry.insert(id)
            }
        }
    }

    fn close(&mut self, files: &mut [File], read: &mut impl RangeRead) -> Result<()> {
        if self.current.is_empty() {
            return Ok(());
        }
        let key = self
            .current
            .iter()
            .map(|(id, _)| {
                let file = &files[*id];
                format!("{}:{};", file.sha256, file.size)
            })
            .collect::<String>();
        let key = sha(key.as_bytes());
        let digest = match self.keys.get(&key) {
            Some(digest) => digest.clone(),
            None => {
                let mut digest = Sha256::new();
                for (_, segment) in &self.current {
                    let data = read.read(&segment.source, 0, segment.length)?;
                    if data.len() as u64 != segment.length {
                        return Err(Error::new("IoError", format!("{} changed after it was hashed", path_text(&segment.source))));
                    }
                    digest.update(data);
                }
                let digest = format!("{:x}", digest.finalize());
                self.keys.insert(key, digest.clone());
                digest
            }
        };
        let (file_ids, sources): (Vec<_>, Vec<_>) = std::mem::take(&mut self.current).into_iter().unzip();
        let blob = self.add_blob(digest, self.size, sources);
        let mut offset = 0;
        for id in file_ids {
            let file = &mut files[id];
            file.data.push(Extent { blob, offset, length: file.size, zstd: false });
            self.placed.entry(file.sha256.clone()).or_insert_with(|| file.data.clone());
            offset += file.size;
        }
        self.size = 0;
        self.pending.clear();
        Ok(())
    }
}

/// Plan `files` (sorted by path) whose hashes are `hashes`: files under `small` bytes go into
/// packs of up to `pack_size` bytes, each larger one is a blob of its own, cut into `max_blob`
/// pieces (as hashed). `packs` remembers the digest of each pack read before.
pub fn plan_with_limits(
    files: &[PlanFile],
    hashes: &HashMap<String, FileHash>,
    packs: &mut PackCache,
    read: &mut impl RangeRead,
    small: u64,
    pack_size: u64,
    max_blob: u64,
) -> Result<Planned> {
    let mut pack = Pack {
        blobs: Vec::new(),
        ids: HashMap::new(),
        sources: Vec::new(),
        placed: HashMap::new(),
        current: Vec::new(),
        pending: HashMap::new(),
        size: 0,
        keys: packs,
    };
    let mut planned = Vec::with_capacity(files.len());
    let mut duplicates = Vec::new();
    for row in files {
        let hash = hashes.get(&row.path).ok_or_else(|| Error::new("MissingKey", crate::errors::repr(&row.path)))?;
        let mut file = File { path: row.path.clone(), size: row.size, mode: row.mode, sha256: hash.sha256.clone(), data: Vec::new() };
        if file.size == 0 {
            planned.push(file);
            continue;
        }
        let segment = |offset, length| Segment { source: row.source.clone(), offset, length };
        if let Some(extents) = pack.placed.get(&file.sha256) {
            file.data.clone_from(extents);
        } else if hash.pieces.is_some() || file.size >= small {
            match &hash.pieces {
                None => {
                    let id = pack.add_blob(file.sha256.clone(), file.size, vec![segment(0, file.size)]);
                    file.data.push(Extent { blob: id, offset: 0, length: file.size, zstd: false });
                }
                Some(pieces) => {
                    let mut offset = 0u64;
                    for piece in pieces {
                        let length = max_blob.min(file.size.saturating_sub(offset));
                        if length == 0 {
                            return Err(spec("file has more pieces than its length allows"));
                        }
                        let id = pack.add_blob(piece.clone(), length, vec![segment(offset, length)]);
                        file.data.push(Extent { blob: id, offset: 0, length, zstd: false });
                        offset += length;
                    }
                }
            }
            pack.placed.insert(file.sha256.clone(), file.data.clone());
        } else if let Some(&id) = pack.pending.get(&file.sha256) {
            duplicates.push((planned.len(), id));
        } else {
            if file.size > pack_size.saturating_sub(pack.size) {
                pack.close(&mut planned, read)?;
            }
            pack.current.push((planned.len(), segment(0, file.size)));
            pack.pending.insert(file.sha256.clone(), planned.len());
            pack.size += file.size;
        }
        planned.push(file);
    }
    pack.close(&mut planned, read)?;
    for (id, original) in duplicates {
        planned[id].data = planned[original].data.clone();
    }
    let sources = pack.blobs.iter().zip(pack.sources).map(|(blob, segments)| (blob.sha256.clone(), segments)).collect();
    let manifest = serde_json::json!({"format": FORMAT, "files": wire::encode(planned), "blobs": Blob::encode_table(&pack.blobs)});
    Ok(Planned { manifest: check(&manifest, false, None, Some(MAX_FILES))?, sources })
}
