//! Content-addressed image store for the BUILD lifecycle.
//!
//! An image's identity is the hash of everything that determines its bytes: its base
//! image, its setup script, and the relevant build config. Two fleets that submit the
//! same base + setup therefore resolve to the same tag, and the build runs only once
//! -- the second launch reuses the stored image and is instant.
//!
//! The store is a flat directory plus a JSON manifest. Every access goes through
//! ``has``/``get``/``put``/``tags`` so that an OCI-style registry or an object store
//! (S3) can replace the backing without touching the controller.
//!
//! On a real node the built ext4 image bytes live under ``<tag>/`` next to the
//! manifest, and reuse reflinks that disk into a fleet workspace. The controller's
//! skip-rebuild decision is driven entirely by the manifest and is exercised in unit tests.
//!
//! **Eviction.** The store is a cache of builds for fleets that are yet to be
//! prepared, and nothing else reads it: a prepared fleet boots its own copy
//! (``<workspace>/images/<name>/prepared.ext4``, a reflink of the stored image with the
//! fleet's key), which stays with the fleet through a stop and cold storage and which a
//! restore requires unchanged (the VM layer checks the inode an overlay disk was made over).
//! So evicting a stored image never touches a fleet that has it; the only cost is that
//! the next fleet with the same base and setup builds it again.
//!
//! - Budget: config ``images.store_bytes``, default 15% of the filesystem that
//!   holds the node's state (``budget``). Over it, least recently used images go first.
//! - Idle: an image nothing used for ``images.idle_s`` (default 30 days; 0: never for
//!   idleness alone) goes even under the budget. A tag hashes the node's golden image
//!   and guest files, so after a platform change no base+setup fleet can ever resolve
//!   to the old tags again: the budget alone would keep them until the disk filled.
//! - Last use (``.used/<tag>``, its mtime): when the image is built, when a fleet is
//!   prepared from it, and when a build request names it.
//! - Never evicted (``plan``'s ``held``): an image a fleet that is not stopped
//!   references (one that is not yet prepared still needs the
//!   bytes, and for one that is, its copy shares the blocks so nothing would be
//!   freed), a tag with a build queued or running, a tag a build request or resolve
//!   was answered ``built`` for within ``RESERVE_S`` (``.reserved/<tag>``: the fleet
//!   that asked is created after the answer), and an image a build request named
//!   (``.prebuilt/<tag>``) until it has been unused for ``images.prebuilt_keep_s``
//!   (default 30 days): a tenant references such a tag by name, and a fleet that names an
//!   evicted tag is refused with the reason instead of being rebuilt behind its back.
//!   The golden image is not in the store; ``remove_bytes`` deletes only
//!   ``img-sha256-*`` directories and refuses one that contains it.
//! - Order (crash safety): ``begin_evict`` writes ``.evicting/<tag>`` under the
//!   manifest lock, one atomic step after which ``has`` is false; then the bytes are
//!   deleted (``remove_bytes``, as root in the host service; it also deletes the build
//!   workspace's reflink of the image, without which no block is freed);
//!   then ``finish_evict`` drops the manifest entry and the marker. A process that
//!   stops in between leaves the marker, and the next pass finishes from it. A build
//!   of the tag waits while the marker exists (ImageBuilds.tick), so a rebuild never
//!   publishes into a directory that is being deleted.

/// How long an answer "built" holds the tag: far longer than the caller takes from
/// that answer to creating its fleet (as ``datasets::RESERVE_S``).
pub const RESERVE_S: f64 = 3600.0;

/// The name of the one image in a standalone build's workspace.
pub const BUILD_IMAGE_NAME: &str = "image";

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The image store's budget: config images.store_bytes, else 15% of the state filesystem.
pub fn budget(root: &Path) -> Result<u64> {
    share_of(root, multiplet_config::get().images.store_bytes, 0.15)
}
/// ``set``, else ``share`` of the filesystem that holds ``root``.
pub(crate) fn share_of(root: &Path, set: Option<u64>, share: f64) -> Result<u64> {
    if let Some(n) = set {
        return Ok(n);
    }
    let fs = crate::statvfs(root)?;
    Ok(((u128::from(fs.f_blocks) * u128::from(fs.f_frsize)) as f64 * share) as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Idle,
    Budget,
}
impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Idle => "idle",
            Reason::Budget => "budget",
        }
    }
}

/// A stored image the eviction plan may take: its tag, bytes and last use.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub tag: String,
    pub bytes: u64,
    pub used: f64,
}

/// Which images to evict, oldest use first: every one idle ``idle_s`` (0: never for
/// idleness alone), then while the total is over ``limit``; never one in ``held``.
pub fn plan(entries: &[Candidate], limit: u64, held: &BTreeSet<String>, now: f64, idle_s: f64) -> Vec<(Candidate, Reason)> {
    let mut total: u64 = entries.iter().map(|e| e.bytes).sum();
    let mut rows: Vec<&Candidate> = entries.iter().collect();
    rows.sort_by(|a, b| a.used.total_cmp(&b.used).then_with(|| a.tag.cmp(&b.tag)));
    let mut chosen = Vec::new();
    for row in rows {
        if held.contains(&row.tag) {
            continue;
        }
        let idle = idle_s > 0.0 && now - row.used >= idle_s;
        if idle || total > limit {
            total = total.saturating_sub(row.bytes);
            chosen.push((row.clone(), if idle { Reason::Idle } else { Reason::Budget }));
        }
    }
    chosen
}

pub fn build_workspace(control_root: &Path, tag: &str) -> PathBuf {
    kernel::fs::normalize(control_root.join("projects"))
        .join(format!("_build-{}", tag.strip_prefix("img-sha256-").unwrap_or("")))
}

/// The bytes allocated under ``path`` (symlinks not followed).
fn allocated(path: &Path) -> u64 {
    let mut stack = vec![path.to_owned()];
    let mut total = 0;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if !p.is_symlink() {
                    stack.push(p)
                }
            } else if let Ok(m) = p.symlink_metadata() {
                total += m.blocks() * 512;
            }
        }
    }
    total
}
fn tag_ok(v: &str) -> bool {
    v.strip_prefix("img-sha256-").is_some_and(crate::digest_hex)
}

/// What ``remove_bytes`` deleted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Removed {
    pub tag: String,
    pub freed_bytes: u64,
}

/// Delete an image marked for eviction: its directory in the store and the build
/// workspace's copy (as root in the host service). Never the golden image.
pub fn remove_bytes(control_root: &Path, tag: &str, golden: Option<&Path>) -> Result<Removed> {
    if !tag_ok(tag) {
        return Err(Error::control("image eviction needs a content tag"));
    }
    let root = kernel::fs::resolve(control_root)?;
    let store = root.join("image-store");
    let marker = store.join(".evicting").join(tag);
    let marked = || {
        if marker.is_file() {
            Ok(())
        } else {
            Err(Error::control(format!("image {tag} is not marked for eviction")))
        }
    };
    marked()?;
    let target = store.join(tag);
    if target.is_symlink() || (target.exists() && !target.is_dir()) {
        return Err(Error::control(format!("image store entry {tag} is not a directory")));
    }
    if let Some(g) = golden.filter(|g| !g.as_os_str().is_empty()) {
        if let (Ok(a), Ok(b)) = (kernel::fs::resolve(g), kernel::fs::resolve(&target)) {
            if a.starts_with(b) {
                return Err(Error::control(format!("image store entry {tag} holds the golden image")));
            }
        }
    }
    let work = build_workspace(&root, tag).join("images").join(BUILD_IMAGE_NAME);
    let _guard = ImageStore::new(&root)?.locked()?;
    marked()?;
    let mut freed = 0;
    if kernel::fs::resolve(&work)?.starts_with(root.join("projects")) {
        for file in ["prepared.json", "prepared.ext4"] {
            let path = work.join(file);
            if path.is_symlink() || path.is_file() {
                freed += path.symlink_metadata().map_err(|e| Error::os(&e, Some(&path)))?.blocks() * 512;
                fs::remove_file(&path).map_err(|e| Error::os(&e, Some(&path)))?;
            }
        }
    }
    if target.is_dir() {
        freed += allocated(&target);
        fs::remove_dir_all(&target).map_err(|e| Error::os(&e, Some(&target)))?;
    }
    Ok(Removed { tag: tag.into(), freed_bytes: freed })
}

/// The fields of a fleet spec's image that decide its tag.
#[derive(Clone, Debug, Deserialize)]
pub struct TagSource {
    #[serde(default = "golden")]
    pub base: Value,
    #[serde(default)]
    pub setup: Value,
    #[serde(default, rename = "sizeMiB")]
    pub size_mib: Value,
}
fn golden() -> Value {
    Value::from("golden")
}

/// The canonical JSON a tag hashes: sorted keys, compact, every character outside
/// printable ASCII escaped. Tags stored on nodes and named by tenants depend on it.
fn hashed_text(value: &Value) -> Result<String> {
    use std::fmt::Write;
    let text = kernel::json::canonical_text(value)?;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\x7f' || !c.is_ascii() {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// An image's content tag: the hash of its base, setup script asset, the build config,
/// the seeds its setup reads (by volume), its size and the platform inputs.
pub fn image_tag(image: &TagSource, config: &Value, seeds: &BTreeMap<String, String>, platform: &Value) -> Result<String> {
    let setup = image.setup.get("asset").filter(|_| image.setup.is_object()).cloned().unwrap_or(Value::Null);
    let mut material = serde_json::Map::new();
    material.insert("base".into(), image.base.clone());
    let truthy = multiplet_spec::json::truthy;
    material.insert("config".into(), if truthy(config) { config.clone() } else { Value::Object(Default::default()) });
    if truthy(&setup) && !seeds.is_empty() {
        let seed = match seeds.get("shared") {
            Some(shared) if seeds.len() == 1 => Value::from(shared.as_str()),
            _ => serde_json::to_value(seeds)?,
        };
        material.insert("seed".into(), seed);
    }
    material.insert("setup".into(), setup);
    if truthy(&image.size_mib) {
        material.insert("sizeMiB".into(), image.size_mib.clone());
    }
    if truthy(platform) {
        material.insert("platform".into(), platform.clone());
    }
    let text = hashed_text(&Value::Object(material))?;
    Ok(format!("img-sha256-{:x}", Sha256::digest(text.as_bytes())))
}

/// A stored image's record in ``manifest.json``.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageRecord {
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub setup: Option<String>,
    /// The node's image build configuration when it was built (free-form).
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub built_by: Option<String>,
    /// When it was built.
    #[serde(default)]
    pub at: Option<f64>,
}

/// Why and when an image is being evicted (``.evicting/<tag>``).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EvictionNote {
    #[serde(default)]
    pub at: f64,
    #[serde(default)]
    pub reason: Option<Reason>,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub last_used: Option<f64>,
}

/// A stored image: tag, bytes, last use and record.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredImage {
    pub tag: String,
    pub bytes: u64,
    pub used: f64,
    pub record: ImageRecord,
}


pub struct ImageStore {
    pub root: PathBuf,
    pub manifest_path: PathBuf,
}

fn seconds(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

impl ImageStore {
    pub fn new(root: &Path) -> Result<Self> {
        let root = kernel::fs::normalize(root.join("image-store"));
        kernel::fs::mkdirs(&root)?;
        Ok(Self { manifest_path: root.join("manifest.json"), root })
    }
    fn manifest(&self) -> Result<BTreeMap<String, ImageRecord>> {
        Ok(kernel::fs::read(&self.manifest_path)?.unwrap_or_default())
    }
    fn write_manifest(&self, manifest: &BTreeMap<String, ImageRecord>) -> Result<()> {
        kernel::fs::atomic_json(&self.manifest_path, &serde_json::to_value(manifest)?)
    }
    /// The manifest lock, held until dropped.
    pub fn locked(&self) -> Result<kernel::fs::Locked> {
        kernel::fs::locked(&self.manifest_path.with_extension("lock"))
    }
    pub fn has(&self, tag: &str) -> Result<bool> {
        Ok(self.manifest()?.contains_key(tag) && !self.mark("evicting", tag).exists())
    }
    pub fn get(&self, tag: &str) -> Result<Option<ImageRecord>> {
        if self.mark("evicting", tag).exists() {
            return Ok(None);
        }
        Ok(self.manifest()?.remove(tag))
    }
    pub fn tags(&self) -> Result<Vec<String>> {
        let evicting = self.evicting()?;
        Ok(self.manifest()?.into_keys().filter(|k| !evicting.contains(k)).collect())
    }
    fn mark(&self, kind: &str, tag: &str) -> PathBuf {
        self.root.join(format!(".{kind}")).join(tag)
    }
    /// Create the marker and set its time (``at``, else now); best effort.
    fn stamp(&self, kind: &str, tag: &str, at: Option<f64>) {
        let path = self.mark(kind, tag);
        let _ = (|| -> std::io::Result<()> {
            fs::create_dir_all(path.parent().unwrap())?;
            let f = fs::OpenOptions::new().create(true).append(true).open(&path)?;
            let t = at.map_or_else(SystemTime::now, |s| UNIX_EPOCH + Duration::from_secs_f64(s.max(0.0)));
            f.set_times(fs::FileTimes::new().set_accessed(t).set_modified(t))
        })();
    }
    fn marked_at(&self, kind: &str, tag: &str) -> Option<f64> {
        self.mark(kind, tag).metadata().ok().and_then(|m| m.modified().ok()).map(seconds)
    }
    pub fn touch(&self, tag: &str, at: Option<f64>) {
        self.stamp("used", tag, at)
    }
    pub fn used_at(&self, tag: &str) -> Option<f64> {
        self.marked_at("used", tag)
    }
    pub fn mark_prebuilt(&self, tag: &str, at: Option<f64>) {
        self.stamp("prebuilt", tag, at)
    }
    pub fn prebuilt_at(&self, tag: &str) -> Option<f64> {
        self.marked_at("prebuilt", tag)
    }
    pub fn reserve(&self, tag: &str, at: Option<f64>) {
        self.stamp("reserved", tag, at)
    }
    /// Reserve a stored image for a fleet about to be created; false if it is not stored.
    pub fn hold(&self, tag: &str, at: Option<f64>) -> Result<bool> {
        let _guard = self.locked()?;
        if !self.has(tag)? {
            return Ok(false);
        }
        self.reserve(tag, at);
        Ok(true)
    }
    /// The tags reserved within ``RESERVE_S`` of ``now``; older reservations are dropped.
    pub fn reserved(&self, now: Option<f64>) -> Result<BTreeSet<String>> {
        let now = now.unwrap_or_else(|| kernel::clock::wall_time());
        let base = self.root.join(".reserved");
        let mut out = BTreeSet::new();
        let Ok(entries) = base.read_dir() else {
            return Ok(out);
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::os(&e, Some(&base)))?;
            if let Some(at) = entry.path().metadata().ok().and_then(|m| m.modified().ok()).map(seconds) {
                if now - at < RESERVE_S {
                    out.insert(entry.file_name().to_string_lossy().into_owned());
                } else {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(out)
    }
    pub fn size(&self, tag: &str) -> u64 {
        allocated(&self.root.join(tag))
    }
    /// Every stored image that is not being evicted, by tag.
    pub fn entries(&self) -> Result<Vec<StoredImage>> {
        let evicting = self.evicting()?;
        Ok(self
            .manifest()?
            .into_iter()
            .filter(|(tag, _)| !evicting.contains(tag))
            .map(|(tag, record)| StoredImage {
                used: self.used_at(&tag).or(record.at).unwrap_or(0.0),
                bytes: self.size(&tag),
                tag,
                record,
            })
            .collect())
    }
    pub fn evicting(&self) -> Result<BTreeSet<String>> {
        let base = self.root.join(".evicting");
        let Ok(entries) = base.read_dir() else {
            return Ok(BTreeSet::new());
        };
        entries
            .map(|e| e.map(|d| d.file_name().to_string_lossy().into_owned()).map_err(|e| Error::os(&e, Some(&base))))
            .collect()
    }
    /// Mark ``tag`` for eviction (after which ``has`` is false); false if it is not
    /// stored, already marked, or reserved.
    pub fn begin_evict(&self, tag: &str, note: &EvictionNote, now: Option<f64>) -> Result<bool> {
        let _guard = self.locked()?;
        let marker = self.mark("evicting", tag);
        if !self.manifest()?.contains_key(tag) || marker.exists() {
            return Ok(false);
        }
        if let Some(held) = self.marked_at("reserved", tag) {
            if now.unwrap_or_else(|| kernel::clock::wall_time()) - held < RESERVE_S {
                return Ok(false);
            }
        }
        kernel::fs::mkdirs(marker.parent().unwrap())?;
        let note = EvictionNote { at: kernel::clock::wall_time(), ..note.clone() };
        kernel::fs::atomic_json(&marker, &serde_json::to_value(note)?)?;
        Ok(true)
    }
    pub fn eviction(&self, tag: &str) -> Result<Option<EvictionNote>> {
        Ok(kernel::fs::read(&self.mark("evicting", tag)).ok().flatten())
    }
    /// Drop the evicted image's record and markers once its bytes are gone.
    pub fn finish_evict(&self, tag: &str) -> Result<bool> {
        let _guard = self.locked()?;
        if !self.mark("evicting", tag).exists() {
            return Ok(false);
        }
        if self.root.join(tag).exists() {
            return Err(Error::control(format!("image {tag} still has bytes in the store")));
        }
        let mut manifest = self.manifest()?;
        if manifest.remove(tag).is_some() {
            self.write_manifest(&manifest)?;
        }
        for kind in ["used", "prebuilt", "reserved", "evicting"] {
            match fs::remove_file(self.mark(kind, tag)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::os(&e, Some(&self.mark(kind, tag)))),
                _ => {}
            }
        }
        Ok(true)
    }
    /// Record a built image (the first record of a tag wins); it is used and reserved now.
    pub fn put(&self, tag: &str, record: &ImageRecord) -> Result<ImageRecord> {
        {
            let _guard = self.locked()?;
            let mut manifest = self.manifest()?;
            if let Some(existing) = manifest.get(tag) {
                return Ok(existing.clone());
            }
            manifest.insert(tag.into(), record.clone());
            self.write_manifest(&manifest)?;
        }
        self.touch(tag, record.at);
        self.reserve(tag, record.at);
        Ok(record.clone())
    }
    /// A deleted fleet is no longer named as the builder of ``tags``.
    pub fn forget_builder(&self, fleet: &str, tags: &[String]) -> Result<()> {
        let _guard = self.locked()?;
        let mut manifest = self.manifest()?;
        let mut changed = false;
        for tag in tags {
            if let Some(record) = manifest.get_mut(tag).filter(|r| r.built_by.as_deref() == Some(fleet)) {
                record.built_by = None;
                changed = true;
            }
        }
        if changed {
            self.write_manifest(&manifest)?;
        }
        Ok(())
    }
    pub fn path(&self, tag: &str) -> PathBuf {
        self.root.join(tag)
    }
}
