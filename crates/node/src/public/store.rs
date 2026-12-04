//! The public API's catalog adapter backed by `control.sqlite` (`multiplet-store::public`).
//!
//! Display names and create request ids of fleets (`public_fleets`), registered models, secret
//! values (sealed at rest under `<state>/public/secrets.key`), the dataset catalog, uploads,
//! exports and which dataset versions each fleet was seeded from live inside `control.sqlite`
//! under `writer.lock` and `PRAGMA secure_delete=ON`. Blob files, upload staging and sealing
//! keys remain under `<state>/public/`.
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use ::store::public::{Fleet, Seed, Upload, UploadState, Version, VersionState};

pub type Result<T> = std::result::Result<T, String>;

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0., |d| d.as_secs_f64())
}

pub fn iso(t: f64) -> String {
    chrono::DateTime::from_timestamp_millis((t * 1000.) as i64)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// A fresh UUIDv7 (time-ordered: the list cursor and create order).
pub fn uuid7() -> String {
    let ms = (now() * 1000.) as u64;
    let mut b = [0u8; 16];
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    getrandom::getrandom(&mut b[6..]).expect("OS entropy");
    b[6] = b[6] & 0x0f | 0x70;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub struct Store {
    pub dir: PathBuf,
    control: ::store::storage::Store,
}

fn db_err(e: impl std::fmt::Display) -> String {
    format!("public store: {e}")
}

fn asset_lock_file(root: &Path) -> driver::errors::Result<std::fs::File> {
    let path = root.join("assets.lock");
    std::fs::OpenOptions::new().append(true).create(true).open(&path)
        .map_err(|err| driver::errors::Error::io(err, Some(&path)))
}

pub(crate) fn lock_assets(root: &Path) -> driver::errors::Result<kernel::fs::Locked> {
    let file = asset_lock_file(root)?;
    file.lock().map_err(|err| driver::errors::Error::io(err, None))?;
    Ok(kernel::fs::Locked::held(file))
}

pub(crate) fn try_lock_assets(root: &Path) -> driver::errors::Result<Option<kernel::fs::Locked>> {
    let file = asset_lock_file(root)?;
    Ok(driver::system::try_flock_file(&file)?.then(|| kernel::fs::Locked::held(file)))
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        let dir = root.join("public");
        std::fs::create_dir_all(dir.join("blobs")).map_err(|e| format!("{}: {e}", dir.display()))?;
        std::fs::create_dir_all(dir.join("uploads")).map_err(|e| format!("{}: {e}", dir.display()))?;
        let control = ::store::storage::Store::open(root).map_err(db_err)?;
        Ok(Self { dir, control })
    }

    fn read<T>(&self, f: impl FnOnce(&::store::storage::Database) -> kernel::Result<T>) -> Result<T> {
        self.control.connect(|db| Ok(f(db)?)).map_err(db_err)
    }

    fn write<T>(&self, f: impl FnOnce(&::store::storage::Database) -> kernel::Result<T>) -> Result<T> {
        if self.control.holds_writer() {
            self.control.connect(|db| Ok(f(db)?)).map_err(db_err)
        } else {
            self.control.locked(|| self.control.connect(|db| Ok(f(db)?))).map_err(db_err)
        }
    }

    pub fn blob_path(&self, sha: &str) -> PathBuf {
        self.dir.join("blobs").join(sha)
    }

    /// Whether the store holds `sha` whole: of `size` bytes when the caller knows it, else
    /// read back and hashed. A partial file never counts.
    pub fn has_blob(&self, sha: &str, size: Option<u64>) -> bool {
        let path = self.blob_path(sha);
        match size {
            Some(n) => std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == n),
            None => sha256_of(&path).is_ok_and(|got| got == sha),
        }
    }

    /// Put the file at `src` into the store as `sha` (of `size` bytes, when known): a hard
    /// link when the filesystems allow it, else a copy written beside the store, synced and
    /// renamed into place, so a reader never sees part of a blob. A blob already there whole
    /// is kept.
    pub fn put_blob(&self, src: &Path, sha: &str, size: Option<u64>) -> Result<()> {
        if self.has_blob(sha, size) {
            return Ok(());
        }
        let target = self.blob_path(sha);
        let tmp = self.dir.join("uploads").join(format!(".{sha}.{}", uuid7()));
        let placed = std::fs::hard_link(src, &tmp).or_else(|_| {
            let mut from = std::fs::File::open(src)?;
            let mut to = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            std::io::copy(&mut from, &mut to)?;
            to.sync_all()
        });
        let whole = |p: &Path| match size {
            Some(n) => std::fs::metadata(p).is_ok_and(|m| m.len() == n),
            None => sha256_of(p).is_ok_and(|got| got == sha),
        };
        let result = placed.map_err(|e| format!("blob {sha}: {e}")).and_then(|()| {
            if !whole(&tmp) {
                return Err(format!("blob {sha}: the file to place is not that blob"));
            }
            std::fs::rename(&tmp, &target).map_err(|e| format!("blob {sha}: {e}"))
        });
        let _ = std::fs::remove_file(&tmp);
        result
    }

    /// Blobs a registration is writing before its version row exists: a collection leaves
    /// them alone for an hour (a crashed registration's then go).
    pub fn reserve<'a>(&self, shas: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let shas: Vec<&str> = shas.into_iter().collect();
        self.write(|db| ::store::public::reserve(db, shas, now()))
    }
    pub fn release<'a>(&self, shas: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let shas: Vec<&str> = shas.into_iter().collect();
        self.write(|db| ::store::public::release(db, shas))
    }
    pub fn reserved(&self, sha: &str) -> Result<bool> {
        self.read(|db| ::store::public::reserved(db, sha, now()))
    }

    // ---- fleets
    pub fn fleet(&self, id: &str) -> Result<Option<Fleet>> {
        self.read(|db| ::store::public::fleet(db, id))
    }
    pub fn fleet_by_request(&self, rid: &str) -> Result<Option<Fleet>> {
        self.read(|db| ::store::public::fleet_by_request(db, rid))
    }
    pub fn fleet_by_name(&self, name: &str) -> Result<Option<Fleet>> {
        self.read(|db| ::store::public::fleet_by_name(db, name))
    }
    pub fn fleets(&self) -> Result<Vec<Fleet>> {
        self.read(::store::public::fleets)
    }
    pub fn add_fleet(&self, f: &Fleet) -> Result<()> {
        self.write(|db| ::store::public::add_fleet(db, f))
    }
    pub fn drop_fleet(&self, id: &str, tombstone: bool) -> Result<()> {
        self.write(|db| ::store::public::drop_fleet(db, id, tombstone, now()))
    }
    pub fn mark_deleted(&self, id: &str) -> Result<()> {
        self.write(|db| ::store::public::mark_deleted(db, id, now()))?;
        // Verification drained the WAL before this write. Flush the tombstone page
        // so the read-only audit can identify it by its on-disk owner.
        let _ = ::store::sqlite_file::truncate_wal(&self.control.root.join("control.sqlite")).map_err(db_err)?;
        Ok(())
    }
    pub fn deleted(&self, id: &str) -> Result<Option<f64>> {
        self.read(|db| ::store::public::deleted(db, id))
    }

    // ---- models
    pub fn models(&self) -> Result<Vec<(String, Value, f64)>> {
        let raw = self.read(::store::public::models)?;
        Ok(raw
            .into_iter()
            .map(|(n, e, t)| (n, serde_json::from_str(&e).unwrap_or(Value::Null), t))
            .collect())
    }
    pub fn set_model(&self, name: &str, endpoint: &Value) -> Result<()> {
        let json = endpoint.to_string();
        self.write(|db| ::store::public::set_model(db, name, &json, now()))
    }
    pub fn delete_model(&self, name: &str) -> Result<bool> {
        self.write(|db| ::store::public::delete_model(db, name))
    }

    // ---- secrets: AES-GCM under a key file kept under `<state>/public/secrets.key`, bound to the name
    fn secrets_key(&self) -> Result<Vec<u8>> {
        use multiplet_spec::sealed::Entropy;
        let key = nodecore::sealed::key_file(&self.dir.join("secrets.key"), || Ok(multiplet_spec::sealed::SystemEntropy.bytes(32)?))
            .map_err(|e| e.to_string())?
            .ok_or("secrets.key vanished")?;
        Ok(key)
    }
    pub fn set_secret(&self, name: &str, value: &str) -> Result<()> {
        use multiplet_spec::sealed::Entropy;
        let key = self.secrets_key()?;
        let mut sealed = multiplet_spec::sealed::SystemEntropy.bytes(12).map_err(|e| e.to_string())?;
        sealed.extend(multiplet_spec::sealed::encrypt(&key, &sealed, value, name).map_err(|e| e.to_string())?);
        self.write(|db| ::store::public::set_secret_sealed(db, name, &sealed, now()))
    }
    pub fn secret(&self, name: &str) -> Result<Option<String>> {
        let Some(sealed) = self.read(|db| ::store::public::secret_sealed(db, name))? else {
            return Ok(None);
        };
        let key = self.secrets_key()?;
        let (nonce, ct) = sealed.split_at(12.min(sealed.len()));
        multiplet_spec::sealed::decrypt(&key, nonce, ct, name)
            .map(Some)
            .map_err(|_| format!("secret {name} does not open with this node's secrets.key; set it again"))
    }
    pub fn secrets(&self) -> Result<Vec<(String, f64)>> {
        self.read(::store::public::secrets)
    }
    pub fn delete_secret(&self, name: &str) -> Result<bool> {
        self.write(|db| ::store::public::delete_secret(db, name))
    }

    // ---- datasets
    pub fn datasets(&self) -> Result<Vec<(String, f64)>> {
        self.read(::store::public::datasets)
    }
    pub fn dataset(&self, name: &str) -> Result<Option<f64>> {
        self.read(|db| ::store::public::dataset(db, name))
    }
    pub fn add_dataset(&self, name: &str) -> Result<()> {
        self.write(|db| ::store::public::add_dataset(db, name, now()))
    }
    pub fn delete_dataset(&self, name: &str) -> Result<()> {
        self.write(|db| ::store::public::delete_dataset(db, name))
    }
    pub fn versions(&self, name: &str) -> Result<Vec<Version>> {
        self.read(|db| ::store::public::versions(db, name))
    }
    pub fn version(&self, name: &str, digest: &str) -> Result<Option<Version>> {
        self.read(|db| ::store::public::version(db, name, digest))
    }
    pub fn add_version(&self, v: &Version) -> Result<()> {
        self.write(|db| ::store::public::add_version(db, v))
    }
    pub fn complete_version(&self, name: &str, digest: &str) -> Result<()> {
        self.write(|db| ::store::public::complete_version(db, name, digest, now()))
    }
    pub fn delete_version(&self, name: &str, digest: &str) -> Result<()> {
        self.write(|db| ::store::public::delete_version(db, name, digest))
    }
    pub fn tags(&self, name: &str) -> Result<BTreeMap<String, String>> {
        self.read(|db| ::store::public::tags(db, name))
    }
    pub fn set_tag(&self, name: &str, tag: &str, digest: &str) -> Result<()> {
        self.write(|db| ::store::public::set_tag(db, name, tag, digest, now()))
    }
    pub fn delete_tag(&self, name: &str, tag: &str) -> Result<bool> {
        self.write(|db| ::store::public::delete_tag(db, name, tag))
    }

    // ---- uploads
    pub fn upload(&self, id: &str) -> Result<Option<Upload>> {
        self.read(|db| ::store::public::upload(db, id))
    }
    pub fn add_upload(&self, id: &str, sha: &str, size: i64) -> Result<()> {
        self.write(|db| ::store::public::add_upload(db, id, sha, size, now()))
    }
    pub fn set_upload(&self, id: &str, state: UploadState, error: Option<&str>) -> Result<()> {
        self.write(|db| ::store::public::set_upload(db, id, state, error))
    }
    pub fn claim<'a>(&self, shas: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let shas: Vec<&str> = shas.into_iter().collect();
        self.write(|db| ::store::public::claim(db, shas))
    }
    /// A fleet consumes one verified upload. Identical uploads can have other callers.
    pub fn claim_asset(&self, sha: &str) -> Result<()> {
        self.write(|db| ::store::public::claim_asset(db, sha))
    }
    /// When the newest upload of `sha` that no version claimed was made.
    pub fn unclaimed_upload(&self, sha: &str) -> Result<Option<f64>> {
        self.read(|db| ::store::public::unclaimed_upload(db, sha))
    }

    // ---- seeds
    pub fn add_seed(&self, s: &Seed) -> Result<()> {
        self.write(|db| ::store::public::add_seed(db, s))
    }
    pub fn seeds_of(&self, fleet: &str) -> Result<Vec<Seed>> {
        self.read(|db| ::store::public::seeds_of(db, fleet))
    }
    pub fn seeds_from(&self, name: &str, digest: Option<&str>) -> Result<Vec<Seed>> {
        self.read(|db| ::store::public::seeds_from(db, name, digest))
    }

    // ---- exports
    pub fn export_by_request(&self, rid: &str) -> Result<Option<(String, String, Option<String>, Option<String>)>> {
        self.read(|db| ::store::public::export_by_request(db, rid))
    }
    pub fn export(&self, id: &str) -> Result<Option<(String, String, Option<String>, Option<String>)>> {
        self.read(|db| ::store::public::export(db, id))
    }
    pub fn exports_of(&self, fleet: &str) -> Result<Vec<String>> {
        self.read(|db| ::store::public::exports_of(db, fleet))
    }
    pub fn add_export(&self, id: &str, fleet: &str, rid: &str, dataset: Option<&str>, tag: Option<&str>) -> Result<()> {
        self.write(|db| ::store::public::add_export(db, id, fleet, rid, dataset, tag, now()))
    }

    // ---- local copies of saved runs (the node may release a fleet's data once confirmed)
    pub fn copy(&self, fleet: &str, n: i64) -> Result<Option<(String, Option<f64>)>> {
        self.read(|db| ::store::public::copy(db, fleet, n))
    }
    pub fn newest_copy(&self, fleet: &str) -> Result<Option<(i64, String)>> {
        self.read(|db| ::store::public::newest_copy(db, fleet))
    }
    pub fn set_copy(&self, fleet: &str, n: i64, digest: &str, confirmed: bool) -> Result<()> {
        self.write(|db| ::store::public::set_copy(db, fleet, n, digest, confirmed.then(now)))
    }
    /// The raw manifest of every kept run copy.
    pub fn copy_manifests(&self) -> Result<Vec<String>> {
        self.read(::store::public::copy_manifests)
    }
}

pub fn sha256_of(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
