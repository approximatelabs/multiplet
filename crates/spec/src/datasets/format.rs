//! The manifest format: what a version may hold, checked and normalized (`check`), its
//! identity (`canonical`, `digest`) and how a large version is cut into parts (`split`,
//! `with_part_limits`). spec/DATASETS.md is the format's description.
use super::wire::{self, Blob, Part};
use super::{FORMAT, FORMAT_V2, INLINE, MAX_MANIFEST, MAX_PATH, PART_FILES, RUN, ZSTD};
use crate::errors::{repr, spec, Error, Result};
use crate::inputs::sha as hex_digest;
use num_bigint::BigInt;
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { File, Sparse, Symlink, Deleted, Opaque, Special }

impl Kind {
    fn parse(text: Option<&str>, label: &str) -> Result<Self> {
        match text {
            Some("file") => Ok(Self::File),
            Some("sparse") => Ok(Self::Sparse),
            Some("symlink") => Ok(Self::Symlink),
            Some("deleted") => Ok(Self::Deleted),
            Some("opaque") => Ok(Self::Opaque),
            Some("special") => Ok(Self::Special),
            _ => Err(spec(format!("{label}.kind must be one of file, sparse, symlink, deleted, opaque, special"))),
        }
    }
}

/// The kinds whose bytes the version holds.
pub const DATA_KINDS: [&str; 2] = ["file", "sparse"];
/// A pushed file's modes: 0644 and 0755 (a run version keeps every permission bit).
pub const MODES: [u32; 2] = [420, 493];

/// The keys an entry of `kind` must have (v2; a v1 entry is exactly a file's), sorted.
fn required(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::File => &["data", "mode", "path", "sha256", "size"],
        Kind::Sparse => &["data", "kind", "mode", "path", "sha256", "size", "stored"],
        Kind::Symlink => &["kind", "path", "target"],
        _ => &["kind", "path"],
    }
}

/// The keys an entry of `kind` may also have, sorted.
fn optional(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::File | Kind::Sparse => &["mtime"],
        _ => &["mode", "mtime"],
    }
}

/// `['a', 'b']`: names as the format's messages list them.
fn listed(names: &[&str]) -> String {
    let names: Vec<_> = names.iter().map(|name| repr(name)).collect();
    format!("[{}]", names.join(", "))
}

/// The integer a JSON number is, or None (a fraction, an exponent, or not a number).
pub(super) fn integer(number: &Number) -> Option<BigInt> {
    number.as_str().parse().ok()
}

/// `value` as an integer from `low` to `high` (no upper bound when None).
pub(super) fn int_in(value: Option<&Number>, label: &str, low: impl Into<BigInt>, high: Option<BigInt>) -> Result<BigInt> {
    let low = low.into();
    match value.and_then(integer) {
        Some(n) if n >= low && high.as_ref().is_none_or(|high| n <= *high) => Ok(n),
        _ => {
            let high = high.map_or(String::new(), |high| format!(" to {high}"));
            Err(spec(format!("{label} must be an integer from {low}{high}")))
        }
    }
}

/// `value` as a lower-case hex sha256.
pub(super) fn sha_of<'a>(value: Option<&'a str>, label: &str) -> Result<&'a str> {
    value.filter(|text| crate::seeds::is_digest(text))
        .ok_or_else(|| spec(format!("{label} must be lower-case hex")))
}

/// A pushed or pulled manifest, checked: returns it normalized (exactly the keys of the
/// format) or a SpecError. `private`: it seeds a volume of scope `vm`, so the tree must not
/// have a top-level `vms` entry (the per-VM folders live there). `max_blob`: the largest
/// blob allowed (a push: `MAX_BLOB`, what one upload may be; a reader sets none: an older
/// run archive's blobs may be larger). `max_files`: the most entries allowed (a push:
/// `MAX_FILES`). A version in parts is checked at its top here; each part is checked when it
/// is read (`check_part`).
pub fn check(manifest: &Value, private: bool, max_blob: Option<i64>, max_files: Option<i64>) -> Result<Value> {
    let fields = manifest.as_object().ok_or_else(|| spec("manifest must be a mapping"))?;
    let format = fields.get("format");
    let v2 = format == Some(&json!(FORMAT_V2));
    let files = fields.contains_key("files");
    if v2 {
        const KEYS: &[&str] = &["format", "blobs", "files", "parts", "kind"];
        if !fields.contains_key("blobs") || files == fields.contains_key("parts") || fields.keys().any(|key| !KEYS.contains(&key.as_str())) {
            return Err(spec("a v2 manifest must be {format, kind?, blobs, files or parts}"));
        }
        if fields.get("kind").is_some_and(|kind| kind != RUN) {
            return Err(spec("a v2 manifest's kind must be run (or absent for a plain dataset)"));
        }
    } else {
        let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
        keys.sort_unstable();
        if keys != ["blobs", "files", "format"] {
            return Err(spec("manifest must be {format, files, blobs}"));
        }
        if format != Some(&json!(FORMAT)) {
            return Err(spec(format!("manifest format must be {FORMAT} or {FORMAT_V2}")));
        }
    }
    let run = fields.get("kind").is_some_and(|kind| kind == RUN);
    let blobs = wire::checked_blobs(&fields["blobs"], max_blob)?;
    let mut out = Map::from_iter([("format".to_string(), format.cloned().unwrap_or_default())]);
    if run {
        out.insert("kind".into(), json!(RUN));
    }
    if files {
        let files = &fields["files"];
        if let (Some(most), Some(list)) = (max_files, files.as_array()) {
            if list.len() as i64 > most {
                return Err(spec(format!("a version holds at most {most} files (this one has {})", list.len())));
            }
        }
        let mut checker = Checker::new(v2, run, &blobs, private);
        let files = checker.entries(files, "files", None, None)?;
        if let Some((blob, _)) = blobs.iter().zip(&checker.used).find(|(_, used)| !**used) {
            return Err(spec(format!("blob {} is not used by any file", blob.sha256)));
        }
        out.insert("files".into(), Value::Array(files));
    } else {
        let parts = wire::checked_parts(&fields["parts"], &blobs)?;
        let count: u128 = parts.iter().map(|part| u128::from(part.files.as_u64().expect("part file count is bounded"))).sum();
        if max_files.is_some_and(|most| count > most as u128) {
            return Err(spec(format!("a version holds at most {} files", max_files.unwrap())));
        }
        out.insert("parts".into(), wire::encode(parts));
    }
    out.insert("blobs".into(), Blob::encode_table(&blobs));
    let out = Value::Object(out);
    if canonical(&out).len() > MAX_MANIFEST as usize {
        return Err(spec(format!("the manifest is over {MAX_MANIFEST} bytes; split the dataset")));
    }
    Ok(out)
}

/// The decoded entries of part `part` (labelled `label`) of a run version whose blob table
/// is `blobs`, checked against what the version's top says of them.
pub(super) fn check_part(part: &Part, label: &str, entries: &Value, run: bool, blobs: &[Blob]) -> Result<Vec<Value>> {
    let mut checker = Checker::new(true, run, blobs, false);
    let out = checker.entries(entries, label, (!part.from.is_empty()).then_some(part.from.as_str()), part.to.as_deref())?;
    let total: BigInt = out.iter().filter_map(|e| e["size"].as_number().and_then(integer)).sum();
    if part.files.as_u64() != Some(out.len() as u64) || total.to_string() != part.bytes.as_str() {
        return Err(spec(format!("{label} does not hold the entries its top says")));
    }
    Ok(out)
}

/// `(entries, bytes)` of a checked manifest.
pub fn totals(manifest: &Value) -> (Value, Value) {
    let sum = |values: &mut dyn Iterator<Item = &Value>| crate::json::number(&values.filter_map(|v| v.as_number().and_then(integer)).sum());
    if let Some(parts) = manifest.get("parts").and_then(Value::as_array) {
        return (sum(&mut parts.iter().map(|p| &p["files"])), sum(&mut parts.iter().map(|p| &p["bytes"])));
    }
    let files = manifest.get("files").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    (json!(files.len()), sum(&mut files.iter().filter_map(|f| f.get("size"))))
}

/// One part of a version cut by `split`: its paths run from `from` (`""`: the start) up to,
/// not including, `to` (None: the end).
pub struct Cut<'a> {
    pub from: &'a str,
    pub to: Option<&'a str>,
    pub entries: &'a [Value],
}

/// None (inline: at most `INLINE` entries) or the sorted `entries` cut into parts of at most
/// `PART_FILES`, `.multiplet/` entries in parts of their own (a viewer reads its map with
/// one part).
pub fn split(entries: &[Value]) -> Option<Vec<Cut<'_>>> {
    split_at_limits(entries, INLINE as usize, PART_FILES as usize)
}

pub fn split_at_limits(entries: &[Value], inline: usize, part_files: usize) -> Option<Vec<Cut<'_>>> {
    if entries.len() <= inline {
        return None;
    }
    let prefix = format!("{}/", super::RESERVED);
    let reserved = |e: &Value| e["path"].as_str().unwrap_or_default().starts_with(&prefix);
    let mut cuts = Vec::new();
    let mut start = 0;
    let mut from = "";
    for index in 1..=entries.len() {
        if index == entries.len() || index - start >= part_files || reserved(&entries[index]) != reserved(&entries[start]) {
            let to = entries.get(index).map(|e| e["path"].as_str().unwrap_or_default());
            cuts.push(Cut { from, to, entries: &entries[start..index] });
            from = to.unwrap_or_default();
            start = index;
        }
    }
    Some(cuts)
}

/// The canonical bytes of a manifest (or a part's entries), from which its digest is taken.
pub fn canonical(manifest: &Value) -> Vec<u8> {
    crate::json::write(manifest, true, false, true).into_bytes()
}

/// A version's identity: the sha256 of its manifest's canonical bytes.
pub fn digest(manifest: &Value) -> String {
    format!("{:x}", Sha256::digest(canonical(manifest)))
}

/// A part's blob: its entries' canonical bytes as one zstd frame.
pub fn frame_part(entries: &[Value]) -> Result<Vec<u8>> {
    let entries = Value::Array(entries.to_vec());
    zstd::bulk::compress(&canonical(&entries), 3).map_err(|e| Error::new("ZstdError", e.to_string()))
}

/// Where `with_part_limits` puts each part's blob (`sha256`, bytes).
pub trait StoreBlob {
    fn store_blob(&mut self, sha: &str, data: &[u8]) -> Result<()>;
}
impl<F: FnMut(&str, &[u8]) -> Result<()>> StoreBlob for F {
    fn store_blob(&mut self, sha: &str, data: &[u8]) -> Result<()> {
        self(sha, data)
    }
}

/// The checked manifest of `head` (its format and kind) with sorted `entries` and the blob
/// table `blobs`: inline, or cut into parts (`split_at_limits`) each stored as a blob.
pub fn with_part_limits(
    head: &Value,
    entries: Vec<Value>,
    mut blobs: Vec<Value>,
    store: &mut impl StoreBlob,
    inline: usize,
    part_files: usize,
) -> Result<Value> {
    let mut out = head.as_object().cloned().unwrap_or_default();
    match split_at_limits(&entries, inline, part_files) {
        None => {
            out.insert("files".into(), Value::Array(entries.clone()));
        }
        Some(cuts) => {
            let mut parts = Vec::with_capacity(cuts.len());
            for cut in cuts {
                let frame = frame_part(cut.entries)?;
                let sha = hex_digest(&frame);
                store.store_blob(&sha, &frame)?;
                blobs.push(json!({"sha256": sha, "size": frame.len()}));
                let bytes: BigInt = cut.entries.iter().map(|e| e.get("size").and_then(Value::as_number).and_then(integer).unwrap_or_default()).sum();
                let bytes = crate::json::number(&bytes);
                parts.push(json!({"from": cut.from, "to": cut.to, "sha256": sha, "size": frame.len(), "files": cut.entries.len(), "bytes": bytes}));
            }
            out.insert("parts".into(), Value::Array(parts));
        }
    }
    out.insert("blobs".into(), Value::Array(blobs));
    check(&Value::Object(out), false, None, None)
}

/// The checks of one version's entries: the format, the kind of version, its blob table and
/// which blobs the entries use.
struct Checker<'a> {
    v2: bool,
    run: bool,
    private: bool,
    blobs: &'a [Blob],
    used: Vec<bool>,
}

impl<'a> Checker<'a> {
    fn new(v2: bool, run: bool, blobs: &'a [Blob], private: bool) -> Self {
        Self { v2, run, private, blobs, used: vec![false; blobs.len()] }
    }

    /// Validate one entry and return its path and kind.
    fn entry<'e>(&mut self, entry: &'e Value, label: &str) -> Result<(&'e str, Kind)> {
        let fields = entry.as_object().ok_or_else(|| spec(format!("{label} must be a mapping")))?;
        let given_kind = if self.v2 { fields.get("kind") } else { None };
        let kind = given_kind.map(|v| Kind::parse(v.as_str(), label)).transpose()?.unwrap_or(Kind::File);
        let kind_name = given_kind.and_then(Value::as_str).unwrap_or("file");
        if kind != Kind::File && !self.run {
            return Err(spec(format!("{label}: only a run version has entries of kind {kind_name}")));
        }
        if given_kind.is_some() && kind == Kind::File {
            return Err(spec(format!("{label}: a file has no kind (it is the default)")));
        }
        let has = |key: &&str| fields.contains_key(*key);
        if !self.v2 {
            if fields.len() != 5 || !required(Kind::File).iter().all(has) {
                return Err(spec(format!("{label} must be {{path, size, mode, sha256, data}}")));
            }
        } else {
            let (must, may) = (required(kind), optional(kind));
            if !must.iter().all(has) || fields.keys().any(|k| !must.contains(&k.as_str()) && !may.contains(&k.as_str())) {
                return Err(spec(format!("{label} ({kind_name}) must have {} and may have {}", listed(must), listed(may))));
            }
        }

        let path = crate::seeds::check_path(fields["path"].as_str(), &format!("{label}.path"), self.run)?;
        if self.private && path.split('/').next() == Some("vms") {
            return Err(spec(format!("{label}.path: a volume of scope vm keeps each VM's files in vms/, so its seed must not have a top-level vms entry")));
        }
        if let Some(mode) = fields.get("mode") {
            if self.run {
                int_in(mode.as_number(), &format!("{label}.mode"), 0, Some(4095.into()))?;
            } else if !mode.as_f64().is_some_and(|m| MODES.iter().any(|&allowed| m == f64::from(allowed))) {
                return Err(spec(format!("{label}.mode must be 420 (0644) or 493 (0755)")));
            }
        }
        if let Some(mtime) = fields.get("mtime") {
            if !self.run {
                return Err(spec(format!("{label}: only a run version keeps modification times")));
            }
            let bound = BigInt::from(1u64 << 63);
            int_in(mtime.as_number(), &format!("{label}.mtime (nanoseconds)"), -bound.clone(), Some(bound - 1))?;
        }
        if kind == Kind::Symlink {
            let most = 4 * MAX_PATH as usize;
            fields["target"].as_str().filter(|t| !t.is_empty() && !t.contains('\0') && t.len() <= most)
                .ok_or_else(|| spec(format!("{label}.target must be a link target of 1..{most} characters")))?;
            return Ok((path, kind));
        }
        if !matches!(kind, Kind::File | Kind::Sparse) {
            return Ok((path, kind));
        }

        let mut decoded = int_in(fields["size"].as_number(), &format!("{label}.size"), 0, None)?;
        if kind == Kind::Sparse {
            decoded = int_in(fields["stored"].as_number(), &format!("{label}.stored"), 1, None)?;
        }
        sha_of(fields["sha256"].as_str(), &format!("{label}.sha256"))?;
        let data = fields["data"].as_array().ok_or_else(|| spec(format!("{label}.data must be a list of extents")))?;
        let mut total = BigInt::default();
        let mut raw = true;
        for extent in data {
            let fields = extent.as_array().map_or(&[][..], Vec::as_slice);
            let zstd = fields.len() == 4 && fields[3] == ZSTD;
            if !extent.is_array() || !(fields.len() == 3 || zstd) || (zstd && !self.v2) {
                let alternative = if self.v2 { " or [blob, offset, length, \"zstd\"]" } else { "" };
                return Err(spec(format!("{label}.data entries must be [blob, offset, length]{alternative}")));
            }
            if self.blobs.is_empty() {
                return Err(spec(format!("{label}.data names a blob but the manifest has none")));
            }
            let blob = int_in(fields[0].as_number(), &format!("{label}.data blob"), 0, Some((self.blobs.len() - 1).into()))?;
            let offset = int_in(fields[1].as_number(), &format!("{label}.data offset"), 0, None)?;
            let length = int_in(fields[2].as_number(), &format!("{label}.data length"), 1, None)?;
            let blob = usize::try_from(blob).expect("a blob index is in its table");
            let record = &self.blobs[blob];
            let size: BigInt = record.size.as_str().parse().map_err(|_| spec("invalid blob size"))?;
            if &offset + &length > size {
                return Err(spec(format!("{label}.data extent runs past the end of blob {blob}")));
            }
            self.used[blob] = true;
            total += &length;
            raw = raw && !zstd;
        }
        let zero = BigInt::default();
        if (raw && total != decoded) || (decoded != zero && data.is_empty()) || (decoded == zero && !data.is_empty()) {
            let what = if kind == Kind::Sparse { "stored" } else { "size" };
            return Err(spec(format!("{label}.data covers {total} bytes, not its {what} {decoded}")));
        }
        Ok((path, kind))
    }

    /// A list of entries labelled `label`, normalized: sorted by path, each once, inside
    /// `[low, high)` when given, and no path both a file and a directory.
    fn entries(&mut self, files: &Value, label: &str, low: Option<&str>, high: Option<&str>) -> Result<Vec<Value>> {
        let files = files.as_array().ok_or_else(|| spec(format!("{label} must be a list")))?;
        let mut out = Vec::with_capacity(files.len());
        let mut previous = None;
        let mut dirs = HashSet::new();
        let mut leaves = Vec::new();
        for (index, entry) in files.iter().enumerate() {
            let (path, kind) = self.entry(entry, &format!("{label}[{index}]"))?;
            if previous.is_some_and(|previous| path <= previous) {
                return Err(spec(format!("{label}[{index}].path: entries must be sorted by path, each once")));
            }
            if low.is_some_and(|low| path < low) || high.is_some_and(|high| path >= high) {
                return Err(spec(format!("{label}[{index}].path is outside its part")));
            }
            for (at, _) in path.match_indices('/') {
                dirs.insert(&path[..at]);
            }
            if kind != Kind::Opaque {
                leaves.push(path);
            }
            previous = Some(path);
            let keys = ["path", "kind", "mode", "mtime", "target", "size", "stored", "sha256", "data"];
            let record = keys.into_iter().filter_map(|key| entry.get(key).map(|v| (key.to_owned(), v.clone()))).collect();
            out.push(Value::Object(record));
        }
        if let Some(clash) = leaves.iter().find(|leaf| dirs.contains(*leaf)) {
            return Err(spec(format!("{} is both a file and a directory", repr(clash))));
        }
        Ok(out)
    }
}
