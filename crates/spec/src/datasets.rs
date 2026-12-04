//! Datasets: versioned, content-addressed sets of files an organization owns
//! (``multiplet-dataset/v1`` and its superset ``multiplet-dataset/v2``; spec/DATASETS.md is
//! the format's description).
//!
//! A **version** is a manifest: every entry's path, size, mode and sha256, and where its
//! bytes are: ``data``, a list of extents ``[blob, offset, length]`` (raw bytes) or
//! ``[blob, offset, length, "zstd"]`` (one independent zstd frame) into the version's
//! ``blobs``. A blob is a content-addressed asset uploaded once per
//! organization and shared by every version that names it: one file, one piece of a
//! large file, or a **pack** of many small files laid end to end. The version's
//! identity, its **digest**, is the sha256 of the manifest's canonical bytes
//! (``canonical``): the same tree pushed twice is the same version.
//!
//! A **run version** (``kind: "run"``, v2) is a stopped fleet's run folder: it also holds
//! symlinks, sparse files, overlay whiteouts and special files, every permission bit and
//! modification times, and what the archive derives (the index, decoded calls, the fleet
//! map) under the reserved folder ``.multiplet/``. A large version keeps its entries in
//! **parts** (blobs of their own, each pinned by sha256 in the top manifest) instead of
//! inline ``files``.
//!
//! ``Reader`` is the one reader of every version: the CLI's pull and download, the
//! archive tools and viewer, the control plane's registrations and the node's restores.
//!
//! A fleet names a version by ``name@ref`` (``ref``: a tag such as ``latest`` or ``v3``,
//! or a digest); the control plane resolves it to a digest when the fleet is validated or
//! created, and the fleet keeps that digest for good.
mod format;
mod local;
mod plan;
mod reader;
mod wire;
pub use format::{
    canonical, check, digest, frame_part, split, split_at_limits, totals, with_part_limits, Cut, StoreBlob,
    DATA_KINDS, MODES,
};
pub use local::{
    hash_file, hash_file_with, path_text, read_file, read_segments, sparse_decode, sparse_decode_with, FileHash,
    Hasher, LocalReader, RangeRead, Segment, SparseTotals,
};
pub use plan::{plan_with_limits, PackCache, PlanFile, Planned};
pub use reader::{
    decode_extent, decompressor, local_blobs, norm, open_local, Bounded, ChunkReader, Chunks, Contents, Entries,
    Extent, LocalBlobs, OpenBlob, Reader, SeekRead, PART_CACHE,
};
pub use wire::Blob;

pub const FORMAT: &str = "multiplet-dataset/v1";
pub const FORMAT_V2: &str = "multiplet-dataset/v2";
pub const RUN: &str = "run";
pub const ZSTD: &str = "zstd";
// A dataset name and a tag. A tag is at most 63 characters, so no tag is a digest.
pub const NAME: &str = "[a-z0-9][a-z0-9._-]{0,62}";
pub const TAG: &str = "[a-z0-9][a-z0-9._-]{0,62}";
pub const DIGEST: &str = "[0-9a-f]{64}";
pub const DEFAULT_TAG: &str = "latest";
// What a push may hold (a run version, which a node writes, may hold more).
pub const MAX_FILES: i64 = 100000;
pub const MAX_BLOB: i64 = 1073741824;
pub const MAX_PATH: i64 = 4096;
pub const MAX_COMPONENT: i64 = 255;
// A manifest travels in one request body (the API's limit is 16 MiB).
pub const MAX_MANIFEST: i64 = 15728640;
// The packing (DATASETS.md "Packs"): files under SMALL go into packs of up to PACK
// bytes; a larger file is a blob of its own, cut into MAX_BLOB pieces.
pub const SMALL: i64 = 4194304;
pub const PACK: i64 = 67108864;
// A zstd-framed file is framed every FRAME decoded bytes, so it reads by range.
pub const FRAME: i64 = 67108864;
// Entries of one part at most; a version of more than INLINE entries is kept in parts.
pub const PART_FILES: i64 = 50000;
pub const INLINE: i64 = 2000;
// The folder at a run version's root that holds what the archive derives.
pub const RESERVED: &str = ".multiplet";
// Adjacent extents of one blob closer than this are fetched in one range read.
pub const MERGE_GAP: i64 = 262144;
pub const MERGE_SPAN: i64 = 67108864;
pub const SPARSE: &str = "multiplet-sparse/v1";
pub const CHUNK: i64 = 1048576;
// A writable volume's name (fleet.ID).
pub const VOLUME: &str = "[a-z][a-z0-9-]{0,62}";

pub use crate::inputs::MAX_ASSET;

use sha2::{Digest, Sha256};
/// The dataset a stopped fleet's volume `source` is registered as (`{fleet: ID, volume?}`
/// seeds): `fleet-<id>.<source>`, lower case; a name too long or not a valid dataset name
/// is cut and suffixed with 8 hex digits of its sha256. A numeric source (a run) is `run-N`.
pub fn fleet_dataset_name(fleet_id: &str, source: &str) -> String {
    let prefix = if !source.is_empty() && source.bytes().all(|byte| byte.is_ascii_digit()) { "run-" } else { "" };
    let name = format!("fleet-{fleet_id}.{prefix}{source}").to_lowercase();
    if name.len() <= 63 && crate::seeds::is_name(&name) {
        return name;
    }
    let hash = format!("{:x}", Sha256::digest(&name));
    let clean: String = name
        .chars()
        .take(54)
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || ".-_".contains(c) { c } else { '-' })
        .collect();
    format!("{}-{}", clean.trim_end_matches(['.', '-', '_']), &hash[..8])
}

/// Plan a push with the format's limits (`plan_with_limits`).
pub fn plan(
    files: &[PlanFile],
    hashes: &std::collections::HashMap<String, FileHash>,
    packs: &mut PackCache,
    read: &mut impl RangeRead,
) -> crate::Result<Planned> {
    plan_with_limits(files, hashes, packs, read, SMALL as u64, PACK as u64, MAX_BLOB as u64)
}
