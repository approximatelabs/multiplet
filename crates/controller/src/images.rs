//! The node's image store kept within its budget (imagestore.rs holds the records):
//! evictions that have begun are finished on every tick; every `images.store_check_s` the store is
//! measured and images idle past `images.idle_s`, then over `images.store_bytes` the
//! least recently used, are evicted, never one that is held.
use nodecore::storage::Database;
use crate::effects::{FleetBuilds, HostImages};
use crate::Controller;
use kernel::Result;
use nodecore::imagestore::{Candidate, EvictionNote, ImageStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

const EVICTIONS_PER_PASS: usize = 8;

/// Setting `image_store`: the last measurement, for the operator (also kernel::metrics IMAGE_STORE_*).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ImageStoreStatus {
    pub at: f64,
    pub bytes: u64,
    pub limit_bytes: u64,
    pub images: usize,
    pub held_bytes: u64,
    pub held_images: usize,
    pub evicting: usize,
    pub evicted: usize,
    pub full: bool,
    pub idle_days: f64,
}

/// What a fleet's prepared image record (`images/<name>/image.json`) says it was built from.
#[derive(Deserialize)]
struct PreparedImage {
    #[serde(default)]
    tag: Option<String>,
}

/// The `image.json` records under `dir/*/images/*/` (`fleets`) or `dir/images/*/`.
fn image_records(dir: &Path, fleets: bool) -> Vec<std::path::PathBuf> {
    fn children(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
            .unwrap_or_default()
    }
    let works = if fleets { children(dir) } else { vec![dir.to_owned()] };
    works
        .iter()
        .flat_map(|work| children(&work.join("images")))
        .map(|image| image.join("image.json"))
        .filter(|record| record.is_file())
        .collect()
}

fn prepared_tag(record: &Path) -> Option<String> {
    let text = std::fs::read_to_string(record).ok()?;
    serde_json::from_str::<PreparedImage>(&text).ok()?.tag
}

fn mtime(path: &Path) -> Option<f64> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some(m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
}

impl<E: HostImages + FleetBuilds<Database>> Controller<E> {
    /// The image tags that fleets on this node which are not stopped reference (a
    /// stopped fleet's resume builds or fetches what was evicted meanwhile). A prepared
    /// fleet's are the tags it was prepared from: it boots its own copy, so the pin only
    /// keeps the store from deleting bytes that copy still shares. A fleet not yet
    /// prepared resolves its tags as its build step will, and needs them: read in `db`,
    /// under the writer lock, so a fleet submitted meanwhile is seen. `prepared`: only
    /// those fleets, only the others, or all.
    pub fn image_pins(&self, db: Option<&Database>, prepared: Option<bool>) -> Result<BTreeSet<String>> {
        let rows = match db {
            Some(db) => ::store::fleets::inputs(db, prepared)?,
            None => self.connect(|db| Ok(::store::fleets::inputs(db, prepared)?))?,
        };
        let mut pins = BTreeSet::new();
        for ::store::fleets::Inputs { workspace, prepared, images, volumes } in rows {
            if prepared {
                let work = self.root().join(workspace);
                pins.extend(image_records(&work, false).iter().filter_map(|r| prepared_tag(r)));
                continue;
            }
            let resolved = (|| -> crate::Result<std::collections::BTreeMap<String, String>> {
                let images = serde_json::from_str(images.as_deref().unwrap_or("{}")).map_err(kernel::Error::from)?;
                let volumes: serde_json::Value = serde_json::from_str(volumes.as_deref().unwrap_or("{}")).map_err(kernel::Error::from)?;
                let spec = serde_json::json!({"volumes":volumes});
                self.effects.resolve_tags(crate::fleet::image_specs(&images)?, &self.effects.seeds_of(&spec)?)
            })();
            let tags = match resolved.map_err(kernel::Error::from) {
                Err(e) if e.is_common() => continue,
                r => r?,
            };
            pins.extend(tags.into_values());
        }
        Ok(pins)
    }
}

impl<E: HostImages> Controller<E> {
    /// Images stored before last use was recorded get it from what the
    /// node kept: the newest `image.json` a fleet wrote when it was prepared from the tag
    /// (stopped fleets' too), else when the image was built. Once per image: without it
    /// every older image would look idle since its build.
    fn backfill_image_use(&self, images: &ImageStore, candidates: &mut [Candidate]) -> Result<()> {
        let missing = candidates.iter().filter(|c| images.used_at(&c.tag).is_none()).count();
        if missing == 0 {
            return Ok(());
        }
        let records = image_records(&self.root().join("projects"), true);
        for c in candidates.iter_mut().filter(|c| images.used_at(&c.tag).is_none()) {
            for record in &records {
                if prepared_tag(record).as_deref() == Some(c.tag.as_str()) {
                    if let Some(at) = mtime(record) {
                        c.used = c.used.max(at);
                    }
                }
            }
            images.touch(&c.tag, Some(c.used));
        }
        Ok(())
    }

    /// The host service, asked about images; None (logged) when it cannot be reached or
    /// does not know how.
    fn ask_host<T>(&self, what: &str, ask: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
        match ask() {
            Err(e) if e.is_control() || e.is_os() => {
                self.log(&format!("image store {what}: {e}"))?;
                Ok(None)
            }
            r => r.map(Some),
        }
    }

    /// Delete an evicting tag's bytes and drop its record. False if it must be tried
    /// again (the host did not answer, or bytes remain). Again here: a stop after the
    /// marker and before the row left it built.
    pub fn finish_eviction(&self, images: &ImageStore, tag: &str, now: f64) -> Result<bool> {
        let note = images.eviction(tag).ok().flatten().unwrap_or_default();
        let Some(freed) = self.ask_host(&format!("evict {tag}"), || self.effects.evict_image(tag))? else {
            return Ok(false);
        };
        match images.finish_evict(tag) {
            Ok(false) => return Ok(true),
            Err(e) if e.is_control() => {
                self.log(&format!("image store evict {tag}: {e}"))?;
                return Ok(false);
            }
            r => r?,
        };
        self.write_lock(|| self.connect(|db| Ok(crate::orchestration::builds::mark_evicted(db, tag, now)?)))?;
        #[derive(Serialize)]
        struct Evicted<'a> {
            tag: &'a str,
            reason: Option<&'static str>,
            bytes: Option<u64>,
            freed_bytes: u64,
            last_used: Option<f64>,
        }
        let body = Evicted { tag, reason: note.reason.map(|r| r.as_str()), bytes: note.bytes, freed_bytes: freed, last_used: note.last_used };
        self.connect(|db| Ok(::store::events::append(db, None, "image.evicted", &body, now)?))?;
        let reason = note.reason.map_or("unknown", |r| r.as_str());
        let bytes = note.bytes.map_or("unknown".into(), |b| b.to_string());
        self.log(&format!("image store: evicted {tag} ({reason}, {bytes} bytes)"))?;
        Ok(true)
    }
}

impl<E: HostImages + FleetBuilds<Database>> Controller<E> {
    /// One pass of the image store's upkeep. A failure is counted and said
    /// (`upkeep_failed`); it never stops the tick.
    pub fn step_image_store(&self, now: f64) -> Result<()> {
        match self.reconcile_image_store(now) {
            Err(e) if e.is_common() => Ok(crate::storage::upkeep_failed("image store", &e)),
            r => r,
        }
    }

    /// The decision (marker and build row) is made under the writer lock, the lock a
    /// fleet's image demand is registered under; the bytes are deleted after it, off
    /// the lock. Held: the prepared fleets' references, the tags a build request named
    /// or a prebuilt image kept for `images.prebuilt_keep_s`, then (under the lock) the
    /// other fleets' tags, reservations and builds in progress.
    pub fn reconcile_image_store(&self, now: f64) -> Result<()> {
        let images = ImageStore::new(self.root())?;
        let setting = |key: &str| -> Result<Option<f64>> { self.connect(|db| Ok(::store::settings::get(db, key)?)).map_err(Into::into) };
        let set = |key: &str, value: f64| -> Result<()> { self.connect(|db| Ok(::store::settings::set(db, key, &value)?)).map_err(Into::into) };
        let pending = images.evicting()?;
        if !pending.is_empty() && now >= setting("image_store_retry_at")?.unwrap_or(0.0) {
            let mut all = true;
            for tag in &pending {
                all &= self.finish_eviction(&images, tag, now)?;
            }
            if !all {
                set("image_store_retry_at", now + multiplet_config::get().images.store_retry_s)?;
            }
        }
        if now - setting("image_store_checked_at")?.unwrap_or(0.0) < multiplet_config::get().images.store_check_s {
            return Ok(());
        }
        set("image_store_checked_at", now)?;
        let limit = nodecore::imagestore::budget(self.root())?;
        let config = &multiplet_config::get().images;
        let (idle, keep) = (config.idle_s as f64, config.prebuilt_keep_s as f64);
        let mut candidates = images
            .entries()?
            .into_iter()
            .map(|s| Candidate { tag: s.tag, bytes: s.bytes, used: s.used })
            .collect::<Vec<_>>();
        self.backfill_image_use(&images, &mut candidates)?;
        let mut held = self.image_pins(None, Some(true))?;
        let named: BTreeSet<String> = self.connect(|db| Ok(::store::builds::submitted_alone(db)?.into_iter().collect()))?;
        for c in &candidates {
            let at = images.prebuilt_at(&c.tag);
            if (at.is_some() || named.contains(&c.tag)) && now - c.used.max(at.unwrap_or(0.0)) < keep {
                held.insert(c.tag.clone());
            }
        }
        let plan = |held: &BTreeSet<String>| nodecore::imagestore::plan(&candidates, limit, held, now, idle);
        let other_pins = |db: Option<&Database>, held: &mut BTreeSet<String>| -> Result<()> {
            held.extend(self.image_pins(db, Some(false))?);
            held.extend(images.reserved(Some(now))?);
            Ok(())
        };
        let mut chosen = vec![];
        if !plan(&held).is_empty() && self.ask_host("status", || self.effects.image_host_ready())?.is_some() {
            self.write_lock(|| {
                self.connect(|db| {
                    other_pins(Some(db), &mut held)?;
                    use ::store::builds::BuildPhase::{Building, Queued};
                    held.extend(::store::builds::in_phases(db, &[Queued, Building])?.into_iter().map(|build| build.tag));
                    for (c, reason) in plan(&held).into_iter().take(EVICTIONS_PER_PASS) {
                        let note = EvictionNote { at: now, reason: Some(reason), bytes: Some(c.bytes), last_used: Some(c.used) };
                        if images.begin_evict(&c.tag, &note, Some(now))? {
                            crate::orchestration::builds::mark_evicted(db, &c.tag, now)?;
                            chosen.push(c.tag);
                        }
                    }
                    Ok(())
                })
            })?;
            for tag in &chosen {
                self.finish_eviction(&images, tag, now)?;
            }
        } else {
            other_pins(None, &mut held)?;
        }
        let evicting = images.evicting()?;
        let gone: BTreeSet<&String> = chosen.iter().filter(|t| !evicting.contains(*t)).collect();
        let left = candidates.iter().filter(|c| !gone.contains(&c.tag)).collect::<Vec<_>>();
        let bytes: u64 = left.iter().map(|c| c.bytes).sum();
        let kept = left.iter().filter(|c| held.contains(&c.tag)).collect::<Vec<_>>();
        let held_bytes: u64 = kept.iter().map(|c| c.bytes).sum();
        let full = bytes > limit && held_bytes >= bytes;
        let status = ImageStoreStatus {
            at: now,
            bytes,
            limit_bytes: limit,
            images: left.len(),
            held_bytes,
            held_images: kept.len(),
            evicting: evicting.len(),
            evicted: gone.len(),
            full,
            idle_days: idle / 86400.0,
        };
        kernel::metrics::IMAGE_STORE_BYTES.set(&[], bytes as f64);
        kernel::metrics::IMAGE_STORE_LIMIT.set(&[], limit as f64);
        kernel::metrics::IMAGE_STORE_FULL.set(&[], f64::from(u8::from(full)));
        let was_full = self.connect(|db| {
            let prev: Option<ImageStoreStatus> = ::store::settings::get(db, "image_store").ok().flatten();
            ::store::settings::set(db, "image_store", &status)?;
            Ok(prev.is_some_and(|p| p.full))
        })?;
        if full && !was_full {
            #[derive(Serialize)]
            struct Full {
                bytes: u64,
                limit_bytes: u64,
                images: usize,
                held_bytes: u64,
                held_images: usize,
            }
            let body = Full { bytes, limit_bytes: limit, images: status.images, held_bytes, held_images: status.held_images };
            self.connect(|db| Ok(::store::events::append(db, None, "image_store.full", &body, now)?))?;
            self.log(&format!("image store: {bytes} bytes, over its budget of {limit}, and every image is held"))?;
        }
        Ok(())
    }
}
