//! Verify, seal, and publish a local immutable release under `<root>/releases/<name>`.
use super::{
    config::{write_atomic, ReleaseName, Result},
    inventory::verify_release_binaries,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

pub const MARKER: &str = ".release.json";

/// Receiver-owned paths excluded from artifact hashing and release repair.
pub const EXCLUDES: &[&str] = &[
    ".state",
    ".runtime",
    "/runtime/tokenizers",
    "/build.json",
    "/.release.json",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseMarker {
    pub name: String,
    pub commit: Option<String>,
    pub sealed_at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishReceipt {
    pub sealed: String,
    pub path: PathBuf,
    pub commit: String,
    pub artifact: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BuildHeader {
    multiplet_commit: Option<String>,
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn visit(root: &Path, dir: &Path, hash: &mut Sha256) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let relative = path.strip_prefix(root)?;
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if EXCLUDES.iter().any(|rule| match rule.as_bytes() {
            [b'/', rest @ ..] => relative.as_os_str().as_bytes() == rest,
            [b'*', suffix @ ..] => bytes.ends_with(suffix),
            exact => bytes == exact,
        }) {
            continue;
        }
        if [b".py".as_slice(), b".pyc", b".pyo"]
            .iter()
            .any(|suffix| bytes.ends_with(suffix))
        {
            return Err(format!("unexpected source in Rust release: {}", relative.display()).into());
        }
        let meta = fs::symlink_metadata(&path)?;
        field(hash, relative.as_os_str().as_bytes());
        hash.update(meta.permissions().mode().to_be_bytes());
        if meta.is_dir() {
            visit(root, &path, hash)?;
        } else if meta.is_file() {
            hash.update(meta.len().to_be_bytes());
            if io::copy(&mut File::open(&path)?, hash)? != meta.len() {
                return Err(format!("release file changed while reading {}", path.display()).into());
            }
        } else if meta.is_symlink() {
            field(hash, path.read_link()?.as_os_str().as_bytes());
        } else {
            return Err(format!("unexpected release entry {}", path.display()).into());
        }
    }
    Ok(())
}

pub fn artifact(tree: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    visit(tree, tree, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn ensure_shared_tokenizers(root: &Path, tree: &Path) -> Result<()> {
    let shared = root.canonicalize()?.join("shared/runtime/tokenizers");
    if !shared.is_dir() {
        if shared.symlink_metadata().is_ok() {
            return Err(format!("expected an operator directory at {}", shared.display()).into());
        }
        let parent = shared.parent().unwrap();
        fs::create_dir_all(parent)?;
        let stage = tempfile::tempdir_in(parent)?;
        let dir = stage.path().join("tokenizers");
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        match fs::rename(&dir, &shared) {
            Ok(()) => (),
            Err(_) if shared.is_dir() => (),
            Err(e) => return Err(e.into()),
        }
    }
    let place = tree.join("runtime/tokenizers");
    if place.read_link().is_ok_and(|target| target == shared) {
        return Ok(());
    }
    let parent = place.parent().unwrap();
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let link = stage.path().join("tokenizers");
    symlink(&shared, &link)?;
    fs::rename(&link, &place)?;
    Ok(())
}

pub fn seal_dir(root: &Path, tree: &Path, name: &ReleaseName, digest: Option<&str>) -> Result<()> {
    let target = root.join("releases").join(name.as_str());
    if !tree.is_dir() || tree.is_symlink() {
        return Err(format!("no release tree at {}", tree.display()).into());
    }
    ensure_shared_tokenizers(root, tree)?;
    let marker_path = tree.join(MARKER);
    if !marker_path.try_exists()? {
        let commit = fs::read(tree.join("build.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<BuildHeader>(&b).ok())
            .and_then(|h| h.multiplet_commit)
            .filter(|s| !s.is_empty());
        let marker = ReleaseMarker {
            name: name.as_str().to_owned(),
            commit,
            sealed_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64(),
            artifact: digest.map(str::to_owned),
        };
        let mut bytes = serde_json::to_vec(&marker)?;
        bytes.push(b'\n');
        write_atomic(&marker_path, &bytes, 0o644)?;
    }
    if tree != target {
        fs::rename(tree, &target)?;
    }
    Ok(())
}

/// Publish a staged partial directory under `<root>/releases/` into its immutable release slot.
pub fn publish(
    root: &Path,
    partial: &Path,
    commit: &ReleaseName,
    expected: &str,
) -> Result<PublishReceipt> {
    let releases = root.join("releases");
    let leaf = partial.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if partial.parent() != Some(releases.as_path())
        || !leaf.starts_with(&format!(".{}.", commit.as_str()))
        || !leaf.ends_with(".partial")
        || !fs::symlink_metadata(partial)?.is_dir()
    {
        return Err("expected a private transfer directory under releases".into());
    }
    if partial.join(MARKER).symlink_metadata().is_ok() {
        return Err("incoming transfer already contains a release seal".into());
    }
    let build_bytes = fs::read(partial.join("build.json"))
        .map_err(|_| "missing runtime build receipt")?;
    let build: serde_json::Value = serde_json::from_slice(&build_bytes)?;
    if build["multiplet_commit"].as_str() != Some(commit.as_str()) || artifact(partial)? != expected
    {
        return Err("incoming release differs from the prepared build".into());
    }
    verify_release_binaries(partial)?;
    if nix::unistd::Uid::effective().is_root() {
        let status = Command::new("chown")
            .args(["-hR", "root:root", "--"])
            .arg(partial)
            .status()?;
        if !status.success() {
            return Err("chown root:root on staged release failed".into());
        }
    }
    fs::set_permissions(partial, fs::Permissions::from_mode(0o755))?;

    let guard = File::open(&releases)?;
    guard.lock()?;

    let alternate = ReleaseName::parse(&format!("{}.{expected}", commit.as_str()))?;
    let original = releases.join(commit.as_str());
    let exists_dir = |p: &Path| -> Result<bool> {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => Ok(true),
            Ok(_) => Err(format!("invalid release directory {}", p.display()).into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    };
    let name = if exists_dir(&releases.join(alternate.as_str()))? {
        alternate
    } else if exists_dir(&original)?
        && fs::read(original.join(MARKER))
            .ok()
            .and_then(|b| serde_json::from_slice::<ReleaseMarker>(&b).ok())
            .and_then(|m| m.artifact)
            .as_deref()
            != Some(expected)
    {
        alternate
    } else {
        commit.clone()
    };

    let target = releases.join(name.as_str());
    if exists_dir(&target)? {
        let marker: ReleaseMarker = serde_json::from_slice(
            &fs::read(target.join(MARKER)).map_err(|_| "missing release seal")?,
        )?;
        if marker.artifact.as_deref() != Some(expected)
            || marker.commit.as_deref() != Some(commit.as_str())
        {
            return Err("existing release seal differs from the prepared build".into());
        }
        let mut copy = Command::new("rsync");
        copy.args([
            "-a",
            "--no-owner",
            "--no-group",
            "--checksum",
            "--delete",
            "--filter=P /harness/***",
            "--filter=P /runtime/",
        ]);
        for exclude in EXCLUDES {
            copy.arg(format!("--exclude={exclude}"));
        }
        let repaired = copy
            .arg("--")
            .arg(partial.join(""))
            .arg(target.join(""))
            .output()?;
        if !repaired.status.success() {
            return Err(format!(
                "repairing the sealed release failed: {}",
                String::from_utf8_lossy(&repaired.stderr)
            )
            .into());
        }
        // Keep healthy original build.json timestamp unless another field changed.
        let mut orig: serde_json::Value = fs::read(target.join("build.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(serde_json::Value::Null);
        if let Some(obj) = orig.as_object_mut() {
            obj.insert("created_at".into(), build["created_at"].clone());
        }
        if orig != build {
            fs::rename(partial.join("build.json"), target.join("build.json"))?;
        }
        seal_dir(root, &target, &name, Some(expected))?;
    } else {
        seal_dir(root, partial, &name, Some(expected))?;
    }
    Ok(PublishReceipt {
        sealed: name.as_str().to_owned(),
        path: target,
        commit: commit.as_str().to_owned(),
        artifact: expected.to_owned(),
    })
}

/// Copy a locally staged release into `<root>/releases/.<commit>.XXXX.partial` and publish it.
pub fn publish_local(tree: &Path, root: &Path, commit: &ReleaseName) -> Result<PublishReceipt> {
    if !root.is_absolute() {
        return Err("expected an absolute node root".into());
    }
    let expected = artifact(tree)?;
    let releases = root.join("releases");
    let uid = nix::unistd::Uid::current().as_raw();
    let gid = nix::unistd::Gid::current().as_raw();

    let status = Command::new("sudo")
        .args(["-n", "install", "-d", "-m", "755", "--"])
        .arg(&releases)
        .status()?;
    if !status.success() {
        return Err(format!("creating {} failed ({status})", releases.display()).into());
    }
    let mktemp = Command::new("sudo")
        .args(["-n", "mktemp", "-d", "--suffix=.partial", "--"])
        .arg(releases.join(format!(".{}.XXXXXXXXXXXX", commit.as_str())))
        .output()?;
    if !mktemp.status.success() {
        return Err(format!(
            "creating staging dir under {} failed: {}",
            releases.display(),
            String::from_utf8_lossy(&mktemp.stderr).trim()
        )
        .into());
    }
    let partial = PathBuf::from(String::from_utf8(mktemp.stdout)?.trim());
    let chown = Command::new("sudo")
        .args(["-n", "chown", &format!("{uid}:{gid}"), "--"])
        .arg(&partial)
        .status()?;
    if !chown.success() {
        let _ = Command::new("sudo")
            .args(["-n", "rm", "-rf", "--"])
            .arg(&partial)
            .status();
        return Err("chown of staging directory failed".into());
    }

    let copy_and_publish = (|| -> Result<PublishReceipt> {
        let canonical = releases.join(commit.as_str());
        let alternate = releases.join(format!("{}.{expected}", commit.as_str()));
        let app = root.join("app");
        let basis = [&alternate, &canonical, &app]
            .into_iter()
            .find(|p| p.is_dir());

        let mut rsync = Command::new("rsync");
        rsync.env("LC_ALL", "C").args([
            "-a",
            "--no-owner",
            "--no-group",
            "--checksum",
            "--protect-args",
        ]);
        if let Some(basis) = basis {
            rsync.arg(format!("--copy-dest={}", basis.display()));
        }
        for rule in EXCLUDES.iter().filter(|r| **r != "/build.json") {
            rsync.arg(format!("--exclude={rule}"));
        }
        let status = rsync
            .arg("--")
            .arg(tree.join(""))
            .arg(partial.join(""))
            .status()?;
        if !status.success() {
            return Err(format!("rsync into {} failed ({status})", partial.display()).into());
        }
        let out = Command::new("sudo")
            .args(["-n", "--"])
            .arg(partial.join("bin/release-tree"))
            .arg("publish")
            .arg(root)
            .arg(&partial)
            .arg(commit.as_str())
            .arg(&expected)
            .output()?;
        io::Write::write_all(&mut io::stderr(), &out.stderr)?;
        if !out.status.success() {
            return Err(format!("publishing staged release failed ({})", out.status).into());
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    })();

    let _ = Command::new("sudo")
        .args(["-n", "rm", "-rf", "--"])
        .arg(&partial)
        .status();
    copy_and_publish
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{activate, inventory::PACKAGED_BINARIES};
    use std::os::unix::fs::MetadataExt;

    fn put(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn independent_builds_never_replace_a_pinned_release_and_reject_python_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let transfer = |id: &str, bytes: &[u8]| {
            let tree = root.join(format!("releases/.abcdef.{id}.partial"));
            put(&tree.join("bin/tool"), bytes);
            let native = fs::read("/bin/true").unwrap();
            let mut checksums = format!("{:x}  bin/tool\n", Sha256::digest(bytes));
            for group in PACKAGED_BINARIES {
                for &program in group.binaries {
                    put(&tree.join("bin").join(program), &native);
                    checksums.push_str(&format!("{:x}  bin/{program}\n", Sha256::digest(&native)));
                }
            }
            put(&tree.join("bin/native.sha256"), checksums.as_bytes());
            put(
                &tree.join("build.json"),
                br#"{"multiplet_commit":"abcdef","created_at":1}"#,
            );
            put(&tree.join("ops/entry"), b"release source");
            tree
        };
        let commit = ReleaseName::parse("abcdef").unwrap();

        // Python files in a release are refused.
        let bad_py = transfer("py", b"x");
        put(&bad_py.join("ops/stray.py"), b"print(1)\n");
        assert!(artifact(&bad_py).is_err());

        let first = transfer("one", b"built here");
        let second = transfer("two", b"built elsewhere");
        let a = artifact(&first).unwrap();
        let b = artifact(&second).unwrap();
        assert_ne!(a, b);
        let (first_name, second_name) = std::thread::scope(|threads| {
            let first_run = threads.spawn(|| publish(root, &first, &commit, &a).unwrap().sealed);
            let second_run = threads.spawn(|| publish(root, &second, &commit, &b).unwrap().sealed);
            (first_run.join().unwrap(), second_run.join().unwrap())
        });
        assert_ne!(first_name, second_name);
        assert!(first_name == "abcdef" || second_name == "abcdef");
        let original = root.join("releases").join(&first_name);
        let tool = original.join("bin/tool");
        let inode = tool.metadata().unwrap().ino();
        activate(root, &ReleaseName::parse(&first_name).unwrap(), None).unwrap();
        let again = transfer("three", b"built elsewhere");
        assert_eq!(publish(root, &again, &commit, &b).unwrap().sealed, second_name);
        assert_eq!(tool.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read(&tool).unwrap(), b"built here");
        assert_eq!(root.join("app").canonicalize().unwrap(), original);

        // Repair replaces damaged bytes while preserving operator files in harness/.
        put(&original.join("harness/operator-file"), b"owned");
        put(&tool, b"damaged executable");
        let repair = transfer("repair", b"built here");
        fs::set_permissions(repair.join("ops/entry"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(publish(root, &repair, &commit, &a).is_err());
        assert_eq!(fs::read(&tool).unwrap(), b"damaged executable");
        fs::set_permissions(
            repair.join("ops/entry"),
            original.join("ops/entry").metadata().unwrap().permissions(),
        )
        .unwrap();
        assert_eq!(publish(root, &repair, &commit, &a).unwrap().sealed, first_name);
        assert_eq!(fs::read(&tool).unwrap(), b"built here");
        assert_eq!(
            fs::read(original.join("harness/operator-file")).unwrap(),
            b"owned"
        );
    }
}
