//! Content-addressed submission inputs, stored under ``<root>/assets/<sha256>``; no
//! server-side caller-selected paths.

use kernel::{Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// Asset bytes sent in a request (inline base64, PUT /assets). Larger assets are pulled
/// from object storage (``transfers::pull_asset``).
pub const MAX_INLINE: usize = 64 << 20;

/// The lowercase hex sha256 of the file's bytes.
pub fn file_sha(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).map_err(|e| Error::os(&e, Some(path)))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hash.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::os(&e, Some(path))),
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// The decoded inline assets of a request, including every rejection.
#[derive(Debug, Default)]
pub struct InlineAssets {
    bytes: BTreeMap<String, Vec<u8>>,
    errors: Vec<String>,
}

/// The request's ``assets`` (sha256 -> base64 content): the assets that check out, by
/// digest, and a message for each that does not.
pub fn decode_assets(supplied: &Value) -> Result<InlineAssets> {
    let mut assets = InlineAssets::default();
    let entries = match supplied {
        Value::Null => return Ok(assets),
        Value::Object(entries) => entries,
        _ => return Err(Error::control("assets must map sha256 to base64 content")),
    };
    for (digest, encoded) in entries {
        let Some(encoded) = encoded.as_str().filter(|_| crate::digest_hex(digest)) else {
            assets.errors.push("assets must map lower-case hex sha256 to base64 content".into());
            continue;
        };
        let Ok(data) = crate::image_validation::b64decode(encoded) else {
            assets.errors.push(format!("asset {digest} is not valid base64"));
            continue;
        };
        if data.len() > MAX_INLINE {
            assets.errors.push(format!("asset {digest} exceeds 64 MiB; larger assets are pulled from object storage"));
        } else if format!("{:x}", Sha256::digest(&data)) != *digest {
            assets.errors.push(format!("asset content does not match its sha256 {digest}"));
        } else {
            assets.bytes.insert(digest.clone(), data);
        }
    }
    Ok(assets)
}

/// 32 random lowercase hex digits (a version 4 UUID without dashes).
pub fn uuid4_hex() -> Result<String> {
    let mut b = [0; 16];
    getrandom::getrandom(&mut b).map_err(|e| Error::errno(e.raw_os_error().unwrap_or(libc::EIO), None))?;
    b[6] = (b[6] & 15) | 0x40;
    b[8] = (b[8] & 63) | 0x80;
    Ok(b.iter().map(|v| format!("{v:02x}")).collect())
}

impl InlineAssets {
    pub fn into_parts(self) -> (BTreeMap<String, Vec<u8>>, Vec<String>) {
        (self.bytes, self.errors)
    }

    /// Store the request's inline assets (all of them or none: any bad one refuses the request).
    pub fn store(self, root: &Path) -> Result<()> {
        let Self { bytes, errors } = self;
        if let Some(e) = errors.into_iter().next() {
            return Err(Error::control(e));
        }
        if bytes.values().map(Vec::len).sum::<usize>() > MAX_INLINE {
            return Err(Error::control("assets exceed 64 MiB in total"));
        }
        let target = root.join("assets");
        fs::create_dir_all(&target).map_err(|e| Error::os(&e, Some(&target)))?;
        for (digest, data) in bytes {
            write_asset(&target, &digest, &data)?;
        }
        Ok(())
    }
}

/// Store one binary upload if its bytes have the named digest.
pub fn put_asset(root: &Path, digest: &str, data: &[u8]) -> Result<bool> {
    if data.len() > MAX_INLINE {
        return Err(Error::control("asset exceeds 64 MiB"));
    }
    if format!("{:x}", Sha256::digest(data)) != digest {
        return Ok(false);
    }
    let target = root.join("assets");
    fs::create_dir_all(&target).map_err(|e| Error::os(&e, Some(&target)))?;
    write_asset(&target, digest, data)?;
    Ok(true)
}

fn write_asset(target: &Path, digest: &str, data: &[u8]) -> Result<()> {
    let path = target.join(digest);
    if path.exists() {
        return Ok(());
    }
    // Concurrent uploads of one asset stage under different names.
    let tmp = path.with_file_name(format!(".{digest}.{}.tmp", uuid4_hex()?));
    let write = fs::write(&tmp, data).map_err(|e| Error::os(&e, Some(&tmp)))
        .and_then(|_| fs::rename(&tmp, &path).map_err(|e| Error::os(&e, Some(&tmp))));
    hostbase::system::unlink_missing_ok(&tmp)?;
    write
}

/// The stored asset ``digest``, checked against its sha256.
pub fn asset_path(root: &Path, digest: &str) -> Result<PathBuf> {
    let missing = || Error::control(format!("missing or corrupted asset {digest}"));
    if !crate::digest_hex(digest) {
        return Err(missing());
    }
    let p = root.join("assets").join(digest);
    if !p.is_file() || file_sha(&p)? != digest {
        return Err(missing());
    }
    Ok(p)
}
