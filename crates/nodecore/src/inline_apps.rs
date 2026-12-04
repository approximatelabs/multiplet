//! Fleet-local TSX from the manifest, alongside a current Affordance library.
//!
//! No customer path is opened on the host. The import grammar is the fleet
//! file's (multiplet_spec.inline_apps); this rewrites @affordance/<path> imports to
//! the currently installed library.

use kernel::{Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// An app's sources by file name.
pub type Files = BTreeMap<String, String>;

/// The app's sources, with library imports pointing into the current library, written once
/// under ``runtime/inline-apps/<digest>``: the path of its ``app.tsx``. `library` is the
/// installed Affordance library's views root.
pub fn materialize(work: &Path, app: &Value, library: &Path) -> Result<PathBuf> {
    multiplet_spec::inline_apps::validate(app).map_err(spec_error)?;
    let listed = multiplet_spec::inline_apps::sources(app);
    let files: Files = serde_json::from_value(Value::Object(listed.clone()))?;
    let sdk = kernel::fs::resolve(library)?;
    let identity = serde_json::json!({"files": files, "current_library": sdk});
    let digest = format!("{:x}", Sha256::digest(kernel::json::canonical_text(&identity)?));
    let parent = work.join("runtime/inline-apps");
    let target = parent.join(digest);
    let entry = target.join("source/app.tsx");
    if target.exists() {
        if kernel::fs::read::<Files>(&target.join("sources.json"))?.as_ref() != Some(&files) {
            return Err(Error::control("inline application snapshot differs from its manifest"));
        }
        return Ok(entry);
    }
    kernel::fs::mkdirs(&parent)?;
    let temp = tempfile::Builder::new().prefix(".app-").rand_bytes(8).tempdir_in(&parent).map_err(|e| Error::os(&e, Some(&parent)))?;
    for (name, original) in &files {
        let mut source: Vec<char> = original.chars().collect();
        if name.ends_with(".tsx") {
            for import in multiplet_spec::inline_apps::imports(original, name, &listed).map_err(spec_error)?.into_iter().rev().filter(|i| i.library) {
                let library = sdk.join(&import.target);
                if !library.is_file() {
                    return Err(Error::control(format!("{name}: current Affordance library has no {}", import.target)));
                }
                let (a, b) = (import.start.min(source.len()), import.end.min(source.len()));
                source = [&source[..a], &library.to_string_lossy().chars().collect::<Vec<_>>(), &source[b..]].concat();
            }
        }
        let path = temp.path().join("source").join(name);
        kernel::fs::mkdirs(path.parent().unwrap_or(temp.path()))?;
        fs::write(&path, source.into_iter().collect::<String>()).map_err(|e| Error::os(&e, Some(&path)))?;
    }
    let manifest = temp.path().join("sources.json");
    fs::write(&manifest, serde_json::to_vec(&files)?).map_err(|e| Error::os(&e, Some(&manifest)))?;
    match fs::rename(temp.path(), &target) {
        Err(e) if e.raw_os_error() != Some(libc::EEXIST) && e.raw_os_error() != Some(libc::ENOTEMPTY) => Err(Error::os(&e, Some(&target))),
        _ => Ok(entry),
    }
}

fn spec_error(e: multiplet_spec::Error) -> Error {
    hostbase::Error::from(e).into()
}
