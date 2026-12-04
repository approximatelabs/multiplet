//! Verify a written run version against its manifest, and list its files for a
//! copy. Every blob the manifest names must be there with its size (``only``: the blobs
//! re-read and hashed; the others checked by size), nothing else may be in the folder but
//! the manifest. The answer lists ``blobs/<sha256>`` and then ``manifest.json`` (whose
//! sha256 is the version's digest): what an object-store copy uploads, the manifest last.
use crate::cache;
use multiplet_spec::datasets as fmt;
use multiplet_spec::{Error, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const FORMAT: &str = "multiplet-archive-seal/2";
pub const MANIFEST: &str = "manifest.json";
pub const HASH_THREADS: usize = 8;

/// Build an archive data error (`DataError`).
fn archive_error(message: String) -> Error {
    Error::new("DataError", message)
}

/// ``(size, sha256)`` of a file read once.
fn hash(path: &Path, step: Option<&(dyn Fn() + Sync)>) -> Result<(u64, String)> {
    let mut f = std::fs::File::open(path).map_err(|e| Error::new("IoError", format!("{e}: {}", path.display())))?;
    let mut reading = cache::Reading::new(f.as_raw_fd());
    let (mut sha, mut size, mut buf) = (Sha256::new(), 0u64, vec![0u8; 4 << 20]);
    let result = loop {
        match f.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                sha.update(&buf[..n]);
                size += n as u64;
                reading.advance(size);
                if let Some(step) = step {
                    step();
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break Err(Error::new("IoError", format!("{e}: {}", path.display()))),
        }
    };
    reading.close();
    result.map(|()| (size, format!("{:x}", sha.finalize())))
}

/// Scan one directory into subdirectories (following symlinks to classify directories) and
/// non-directory entries in directory order; an unreadable directory yields empty lists.
fn scan(folder: &Path) -> (Vec<(String, bool)>, Vec<String>) {
    let (mut dirs, mut names) = (vec![], vec![]);
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let link = entry.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            if std::fs::metadata(entry.path()).map(|m| m.is_dir()).unwrap_or(false) {
                dirs.push((name, link));
            } else {
                names.push(name);
            }
        }
    }
    (dirs, names)
}

/// ``{format, digest, files: [{path, size,
/// sha256}], bytes, new}`` for the version folder at ``path``; an ArchiveError names each
/// problem (the first 20).
pub fn seal(path: &Path, only: Option<&[String]>, threads: usize, progress: Option<&(dyn Fn(bool) + Sync)>) -> Result<serde_json::Value> {
    let root = path.to_path_buf();
    let manifest_path = root.join(MANIFEST);
    let data = std::fs::read(&manifest_path).map_err(|e| {
        let e = crate::restore::os_error(e, &manifest_path);
        archive_error(format!("{}: no readable version manifest ({})", root.display(), e.message))
    })?;
    let manifest = multiplet_spec::json::parse(&data)
        .and_then(|m| fmt::check(&m, false, None, None))
        .map_err(|e| archive_error(format!("{}: no readable version manifest ({})", root.display(), e.message)))?;
    let want: BTreeMap<_, _> = fmt::Blob::table(&manifest["blobs"])?
        .into_iter().map(|blob| {
            let size = blob.byte_len().unwrap_or(u64::MAX);
            (blob.sha256, size)
        }).collect();
    let (mut problems, mut found) = (Vec::<String>::new(), BTreeSet::new());
    // Walk root top down; symlinks to directories are listed but not followed.
    let mut stack: Vec<PathBuf> = vec![root.clone()];
    while let Some(folder) = stack.pop() {
        let rel = folder.strip_prefix(&root).unwrap_or(Path::new("")).to_string_lossy().into_owned();
        let rel = if rel.is_empty() { ".".to_string() } else { rel };
        let (mut dirs, names) = scan(&folder);
        for name in names {
            let full = folder.join(&name);
            let shown = full.strip_prefix(&root).unwrap_or(&full).display().to_string();
            let meta = std::fs::symlink_metadata(&full);
            let regular = meta.as_ref().map(|m| m.file_type().is_file()).unwrap_or(false);
            if !regular {
                problems.push(format!("{shown}: not a regular file"));
            } else if rel == "blobs" && want.contains_key(&name) {
                found.insert(name);
            } else if !(rel == "." && name == MANIFEST) {
                problems.push(format!("{shown}: not in the manifest"));
            }
        }
        if rel == "." {
            let extra: BTreeSet<&String> = dirs.iter().map(|(d, _)| d).filter(|d| *d != "blobs").collect();
            problems.extend(extra.iter().map(|d| format!("{d}/: not in the manifest")));
            dirs.retain(|(d, _)| d == "blobs");
        }
        for (d, link) in dirs.into_iter().rev() {
            if !link {
                stack.push(folder.join(d));
            }
        }
    }
    problems.extend(want.keys().filter(|sha| !found.contains(*sha)).map(|sha| format!("blobs/{sha}: missing")));
    let check: Vec<String> = match only {
        None => found.iter().cloned().collect(),
        Some(only) => only.iter().filter(|s| found.contains(*s)).cloned().collect::<BTreeSet<_>>().into_iter().collect(),
    };
    // Hashed in parallel (at most ``threads``); every hash finishes, the first error in order is raised.
    let step = progress.map(|p| move || p(false));
    let results: Vec<std::sync::Mutex<Option<Result<(u64, String)>>>> = check.iter().map(|_| Default::default()).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1).min(check.len().max(1)) {
            scope.spawn(|| loop {
                let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(sha) = check.get(n) else { break };
                let r = hash(&root.join("blobs").join(sha), step.as_ref().map(|s| s as &(dyn Fn() + Sync)));
                *results[n].lock().unwrap() = Some(r);
            });
        }
    });
    let mut hashed = BTreeMap::new();
    for (sha, r) in check.iter().zip(results) {
        hashed.insert(sha.clone(), r.into_inner().unwrap().expect("every hash ran")?);
        if let Some(p) = progress {
            p(true);
        }
    }
    for sha in &found {
        let (size, digest) = match hashed.get(sha) {
            Some(h) => h.clone(),
            None => (std::fs::metadata(root.join("blobs").join(sha)).map(|m| m.len())
                .map_err(|e| Error::new("IoError", e.to_string()))?, sha.clone()),
        };
        if size != want[sha] || &digest != sha {
            problems.push(format!("blobs/{sha}: does not match its sha256 and size"));
        }
    }
    if !problems.is_empty() {
        problems.truncate(20);
        return Err(archive_error(format!("the version does not match its manifest: {}", problems.join("; "))));
    }
    let digest = format!("{:x}", Sha256::digest(&data));
    let mut files: Vec<serde_json::Value> =
        want.iter().map(|(sha, size)| serde_json::json!({"path": format!("blobs/{sha}"), "size": size, "sha256": sha})).collect();
    files.push(serde_json::json!({"path": MANIFEST, "size": data.len(), "sha256": digest}));
    let total: u64 = want.values().sum::<u64>() + data.len() as u64;
    Ok(serde_json::json!({"format": FORMAT, "digest": digest, "files": files, "bytes": total, "new": check}))
}
