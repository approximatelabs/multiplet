//! Garbage-collect unused immutable releases without removing any live, pinned, or rollback release.
use super::{
    config::{ReleaseTunables, Result},
    current, directories,
    publish::{ReleaseMarker, MARKER},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};


#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    pub kept: BTreeMap<String, String>,
    pub removed: Vec<String>,
}

pub fn runtimes(control: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut out = BTreeMap::new();
    let projects = control.join("projects");
    let entries = match projects.read_dir() {
        Err(e) if e.kind() == ErrorKind::NotFound && control.is_dir() => return Ok(out),
        result => result?,
    };
    for entry in entries {
        let entry = entry?;
        let runtime = entry.path().join("runtime");
        if runtime.try_exists()? {
            out.insert(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "non-UTF8 fleet name")?,
                runtime,
            );
        }
    }
    Ok(out)
}

fn note_paths(
    text: &str,
    prefix: &str,
    names: &BTreeMap<String, PathBuf>,
    mut note: impl FnMut(&str),
) {
    for (index, _) in text.match_indices(prefix) {
        let rest = &text[index + prefix.len()..];
        let segment = rest.split(['/', '\0', '\n']).next().unwrap_or("");
        for (end, _) in segment
            .char_indices()
            .filter(|(_, ch)| matches!(ch, ':' | ' ' | '"' | '\''))
        {
            if names.contains_key(&segment[..end]) {
                note(&segment[..end]);
            }
        }
        if names.contains_key(segment) {
            note(segment);
        }
    }
}

fn vanished_or_private(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)
        || e.raw_os_error() == Some(libc::ESRCH)
}

fn proc_users(
    prefix: &str,
    names: &BTreeMap<String, PathBuf>,
) -> Result<BTreeMap<String, BTreeSet<u32>>> {
    let mut found = BTreeMap::<String, BTreeSet<u32>>::new();
    let mut long = BTreeMap::<(u64, u64), BTreeSet<u32>>::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let dir = entry.path();
        let mut note = |text: &str| {
            note_paths(text, prefix, names, |name| {
                found.entry(name.to_owned()).or_default().insert(pid);
            })
        };
        let mut link = |path: PathBuf| -> io::Result<()> {
            match fs::read_link(&path) {
                Ok(target) => note(&target.to_string_lossy()),
                Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                    match fs::metadata(&path) {
                        Ok(m) if m.nlink() != 0 => {
                            long.entry((m.dev(), m.ino())).or_default().insert(pid);
                        }
                        Ok(_) => {
                            return Err(io::Error::other(format!(
                                "cannot locate unlinked object at {}",
                                path.display()
                            )))
                        }
                        Err(e) if vanished_or_private(&e) => (),
                        Err(e) => return Err(e),
                    }
                }
                Err(e) if !vanished_or_private(&e) => return Err(e),
                _ => (),
            }
            Ok(())
        };
        for key in ["cwd", "root", "exe"] {
            link(dir.join(key))?;
        }
        match dir.join("fd").read_dir() {
            Ok(entries) => {
                for fd in entries {
                    match fd {
                        Ok(fd) => link(fd.path())?,
                        Err(e) if vanished_or_private(&e) => (),
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Err(e) if vanished_or_private(&e) => (),
            Err(e) => return Err(e.into()),
        }
        for key in ["cmdline", "environ", "maps"] {
            match fs::read(dir.join(key)) {
                Ok(bytes) => note(&String::from_utf8_lossy(&bytes)),
                Err(e) if vanished_or_private(&e) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    if !long.is_empty() {
        use multiplet_archive::runfolder::{short, walk};
        for (name, tree) in names {
            let mut failed = None;
            walk(tree, &mut |_, e| failed = Some(e), &mut |dir, _, files| {
                let reachable = short(dir)?;
                let mut check = |path: &Path| -> io::Result<()> {
                    let m = fs::symlink_metadata(path)?;
                    if let Some(pids) = long.get(&(m.dev(), m.ino())) {
                        found.entry(name.clone()).or_default().extend(pids);
                    }
                    Ok(())
                };
                check(&reachable.path)?;
                for file in files {
                    check(&reachable.path.join(file))?;
                }
                Ok(())
            })?;
            if let Some(e) = failed {
                return Err(e.into());
            }
        }
    }
    Ok(found)
}

fn visit_strings(v: &Value, f: &mut impl FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Object(o) => o.values().for_each(|v| visit_strings(v, f)),
        Value::Array(a) => a.iter().for_each(|v| visit_strings(v, f)),
        _ => (),
    }
}

pub fn collect(
    root: &Path,
    control: Option<&Path>,
    protect: Option<&str>,
    keep_override: Option<usize>,
    tunables: &ReleaseTunables,
    dry: bool,
) -> Result<GcReport> {
    let keep = keep_override.unwrap_or(tunables.keep_releases);
    let base = root.join("releases");
    let trees = directories(&base)?;
    let names: Vec<_> = trees
        .keys()
        .filter(|n| !n.starts_with('.'))
        .cloned()
        .collect();
    let mut kept = BTreeMap::new();
    let Some(live) = current(&root.join("app")) else {
        for name in names {
            kept.insert(name, "the node is not on versioned releases".to_owned());
        }
        return Ok(GcReport {
            kept,
            removed: Vec::new(),
        });
    };
    let prefix = format!("{}/", base.canonicalize()?.display());
    let used = proc_users(&prefix, &trees)?;
    let mut pins = BTreeMap::<String, Vec<String>>::new();
    let mut configured = BTreeSet::new();

    if let Some(control) = control {
        for (fleet, runtime) in runtimes(control)? {
            // A fleet pinned to a release keeps it, running or paused.
            let work = runtime.parent().unwrap_or(&runtime);
            let held = resources::harness_record::read(work).map_err(|e| format!("{}: {e}", work.display()))?;
            if let Some(release) = held.pins.as_ref().filter(|pins| !pins.identity.is_empty()).and_then(|pins| pins.release.clone()).filter(|s| !s.is_empty()) {
                pins.entry(release).or_default().push(fleet.clone());
            }
            if held.process.as_ref().is_some_and(|process| process.alive()) {
                let cfg_path = runtime.join("affordance.json");
                if let Ok(cfg_bytes) = fs::read(&cfg_path) {
                    let config: Value = serde_json::from_slice(&cfg_bytes)?;
                    visit_strings(&config, &mut |s| {
                        note_paths(s, &prefix, &trees, |n| {
                            configured.insert(n.to_owned());
                        })
                    });
                }
            }
        }
    }

    let mut by_age = Vec::new();
    for name in &names {
        let path = &trees[name];
        let time = fs::read(path.join(MARKER))
            .ok()
            .and_then(|b| serde_json::from_slice::<ReleaseMarker>(&b).ok())
            .map(|m| m.sealed_at)
            .unwrap_or_else(|| {
                path.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .unwrap_or_default()
                    .as_secs_f64()
            });
        by_age.push((name, time));
    }
    by_age.sort_by(|a, b| b.1.total_cmp(&a.1));
    let newest: BTreeSet<_> = by_age.into_iter().take(keep).map(|(n, _)| n).collect();

    let mut removed = Vec::new();
    for name in &names {
        let why = if name == &live {
            "current".to_owned()
        } else if Some(name.as_str()) == protect {
            "being deployed".to_owned()
        } else if let Some(pids) = used.get(name) {
            format!(
                "in use by pid {}",
                pids.iter()
                    .take(8)
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else if configured.contains(name) {
            "named by a running harness's configuration".to_owned()
        } else if let Some(fleets) = pins.get(name) {
            format!(
                "the runtime of {} fleet(s): {}",
                fleets.len(),
                fleets[..fleets.len().min(4)].join(", ")
            )
        } else if newest.contains(name) {
            format!("among the {keep} newest")
        } else {
            removed.push(name.clone());
            continue;
        };
        kept.insert(name.clone(), why);
    }

    let now = SystemTime::now();
    let partial_ttl = Duration::from_secs(tunables.partial_ttl_secs);
    for (name, path) in &trees {
        if let Some(partial) = name
            .strip_prefix('.')
            .and_then(|s| s.strip_suffix(".partial"))
        {
            if !protect.is_some_and(|p| {
                partial == p
                    || partial
                        .split_once('.')
                        .is_some_and(|(commit, _)| commit == p)
            }) && !used.contains_key(name)
                && now
                    .duration_since(path.metadata()?.modified()?)
                    .unwrap_or_default()
                    > partial_ttl
            {
                removed.push(name.clone());
            }
        }
    }
    if !dry {
        for name in &removed {
            fs::remove_dir_all(&trees[name])?;
        }
    }
    Ok(GcReport { kept, removed })
}
