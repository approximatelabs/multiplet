//! Which runtime binary a fleet runs, and the content-addressed views tree it imports.

use crate::doc::{BuildIdentity, NodeConfig};
use crate::errors::{Error, Result};
use crate::system;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Declared Affordance features of the selected binary. Empty unless `<binary>.build.json`
/// records the same digest as the file on disk.
pub fn runtime_features(config: &NodeConfig) -> Result<Vec<String>> {
    let found = (|| -> Result<Vec<String>> {
        let Some(binary) = config.harness_binary.as_deref().filter(|path| !path.is_empty()) else {
            return Ok(Vec::new());
        };
        let binary = system::normalized_path(Path::new(binary));
        let name = binary.file_name().ok_or_else(|| Error::invalid(format!("{} has an empty name", binary.display())))?;
        let mut sidecar = name.to_owned();
        sidecar.push(".build.json");
        let value: BuildIdentity = system::read_json(&binary.with_file_name(sidecar))?.unwrap_or_default();
        let digest = system::sha256_hex(&system::read_bytes(&binary)?);
        if value.binary_sha256.as_deref() != Some(digest.as_str()) {
            return Ok(Vec::new());
        }
        Ok(value.vendor.unwrap_or_default().runtime_features)
    })();
    match found {
        Err(error) if matches!(error.kind, crate::errors::Kind::Io | crate::errors::Kind::Invalid) => Ok(Vec::new()),
        other => other,
    }
}

pub fn supports_provider_options(config: &NodeConfig) -> Result<bool> {
    Ok(runtime_features(config)?.iter().any(|feature| feature == "model_provider_options"))
}

pub fn supports_feature(config: &NodeConfig, feature: &str) -> Result<bool> {
    Ok(runtime_features(config)?.iter().any(|item| item == feature))
}

/// Host-owned authority needs the configured Affordance binary on disk.
pub fn supports_execution_authority(config: &NodeConfig) -> Result<bool> {
    Ok(config.harness_binary.as_deref().is_some_and(|path| system::normalized_path(Path::new(path)).is_file()))
}

pub fn with_name(value: &Path, name: &str) -> Result<PathBuf> {
    let path = system::normalized_path(value);
    if path.file_name().is_none() && !path.ends_with("..") {
        return Err(Error::invalid(format!("{} has an empty name", path.display())));
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    Ok(system::normalized_path(&parent.join(name)))
}

/// The `views` directory an app view lives in.
pub fn views_root(app_view: &Path) -> Result<PathBuf> {
    let path = system::normalized_path(app_view);
    for parent in path.ancestors().skip(1) {
        if parent.file_name().is_some_and(|name| name == "views") {
            return Ok(parent.to_owned());
        }
    }
    Err(Error::invalid(format!("{} is not inside a views directory", path.display())))
}

/// The tokenizer the runtime ships, used when the node names none of its own.
pub fn bundled_tokenizer(config: &NodeConfig) -> Result<PathBuf> {
    let view = config.app_view.as_deref().unwrap_or("");
    let views = views_root(Path::new(view))?;
    Ok(views.parent().unwrap_or(Path::new(".")).join("affordance/assets/gpt2-tokenizer.json"))
}

/// Fill a missing tokenizer from the bundle and require the three inputs to be files.
pub fn resolve(config: &NodeConfig) -> Result<NodeConfig> {
    let mut config = config.clone();
    if config.tokenizer.as_deref().is_none_or(str::is_empty) {
        config.tokenizer = Some(system::path_str(&bundled_tokenizer(&config)?));
    }
    for (label, path) in [
        ("harnessBinary", config.harness_binary.as_deref().unwrap_or("")),
        ("appView", config.app_view.as_deref().unwrap_or("")),
        ("tokenizer", config.tokenizer.as_deref().unwrap_or("")),
    ] {
        if !system::normalized_path(Path::new(path)).is_file() {
            return Err(Error::control(format!("current runtime input is missing: {label} {path}")));
        }
    }
    Ok(config)
}

fn views_digest(tree: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    for path in system::files_under(tree)? {
        let data = system::read_bytes(&path)?;
        let relative = path.strip_prefix(tree).unwrap_or(&path);
        hash.update(relative.as_os_str().as_encoded_bytes());
        hash.update(format!("\0{}\0", data.len()));
        hash.update(data);
    }
    Ok(format!("{:x}", hash.finalize())[..16].to_owned())
}

fn copy_view_tree(source: &Path, target: &Path, errors: &mut Vec<String>) -> Result<()> {
    let entries = std::fs::read_dir(source).and_then(|read| read.collect::<std::io::Result<Vec<_>>>()).map_err(|error| crate::errors::io(&error, source))?;
    std::fs::create_dir(target).map_err(|error| crate::errors::io(&error, target))?;
    for entry in entries {
        let from = entry.path();
        let to = target.join(entry.file_name());
        let copied = if from.is_dir() { copy_view_tree(&from, &to, errors) } else { system::copy_file(&from, &to) };
        if let Err(error) = copied {
            if error.kind != crate::errors::Kind::Io {
                return Err(error);
            }
            errors.push(format!("{} -> {}: {error}", from.display(), to.display()));
        }
    }
    if let Err(error) = system::copy_metadata(source, target) {
        if error.kind == crate::errors::Kind::Io {
            errors.push(format!("{} -> {}: {error}", source.display(), target.display()));
        } else {
            return Err(error);
        }
    }
    Ok(())
}

fn install_tree(source: &Path, holder: &Path, digest: &str) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let parent = holder.parent().unwrap();
    system::mkdir_parents(parent)?;
    let mut dir = None;
    for _ in 0..libc::TMP_MAX {
        let suffix = format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = parent.join(format!(".{digest}-{suffix}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {
                dir = Some(std::path::absolute(&path).map_err(|error| crate::errors::io(&error, &path))?);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(crate::errors::io(&error, &path)),
        }
    }
    let temporary = dir.ok_or_else(|| Error::other("no usable temporary directory name found"))?;
    let installed = (|| {
        let mut errors = Vec::new();
        let copy = temporary.join("views");
        copy_view_tree(source, &copy, &mut errors)?;
        if !errors.is_empty() {
            return Err(Error::other(errors.join(", ")));
        }
        if views_digest(&copy)? != digest {
            return Err(Error::other(format!("views changed while they were copied from {}", source.display())));
        }
        system::chmod(&temporary, 0o755)?;
        match system::rename_paths(&temporary, holder) {
            Err(error) if error.kind == crate::errors::Kind::Io && holder.join("views").is_dir() => Ok(()),
            other => other,
        }
    })();
    let _ = std::fs::remove_dir_all(&temporary);
    installed
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Install `appView` and each platform app view under `<root>/app-views/<digest>/views`.
/// A tree whose digest no longer matches what is installed is left where it is.
pub fn installed_views(config: &NodeConfig, root: Option<&Path>) -> Result<NodeConfig> {
    let Some(root) = root.filter(|path| !path.as_os_str().is_empty()) else { return Ok(config.clone()) };
    let Some(view) = config.app_view.as_deref().filter(|path| !path.is_empty()) else { return Ok(config.clone()) };
    let source = match views_root(Path::new(view)).and_then(|path| system::resolve(&path)) {
        Ok(path) => path,
        Err(error) if error.kind == crate::errors::Kind::Invalid => return Ok(config.clone()),
        Err(error) => return Err(error),
    };
    let digest = views_digest(&source)?;
    let holder = system::normalized_path(root).join("app-views").join(&digest);
    let target = holder.join("views");
    if !target.is_dir() {
        install_tree(&source, &holder, &digest)?;
    } else if views_digest(&target)? != digest {
        return Ok(config.clone());
    }
    let relocate = |view: &str| -> Result<String> {
        match system::resolve(Path::new(view)) {
            Ok(path) => Ok(path.strip_prefix(&source).map(|rel| system::path_str(&target.join(rel))).unwrap_or_else(|_| view.to_owned())),
            Err(error) if error.kind == crate::errors::Kind::Invalid => Ok(view.to_owned()),
            Err(error) => Err(error),
        }
    };
    let mut output = config.clone();
    output.app_view = Some(relocate(view)?);
    for app in output.apps.values_mut() {
        if let Some(path) = app.get("view").and_then(|value| value.as_str()).map(str::to_owned) {
            if let Some(object) = app.as_object_mut() {
                object.insert("view".into(), serde_json::Value::String(relocate(&path)?));
            }
        }
    }
    Ok(output)
}
