//! Per-fleet runtime versions: each fleet runs the harness binary and apps of one release.
//!
//! On a node with immutable releases (`<root>/releases/<name>/`, `<root>/app` a link to
//! the current one), a release's runtime is its harness binary (`harness/agents`) and its
//! views (`runtime/views`: the session app and every module it imports). A deploy that
//! changes the runtime does not retire fleets running on an older one. The rule:
//!
//! - A fresh fleet (no agent journal yet) starts on the release these services run from and
//!   is pinned to it (its record's `harness.pins.release`). Every later start (a
//!   resume, a recovery, a drain's resume) runs its pinned release: a pin never moves.
//! - The services speak one runtime contract (`contract`). A fleet whose pinned release
//!   speaks another, or whose release is gone, cannot continue its journals (NotResumable):
//!   it starts again from its files on the current release. Only a contract break moves a
//!   fleet. Release GC keeps every release a fleet is pinned to.
//!
//! Off versioned releases (a source checkout, unit tests) there is one runtime, as before.

use std::path::{Path, PathBuf};

use multiplet_kernel::{Error, Result};

pub const BINARY: &str = "harness/agents";
pub const LOCK: &str = "runtime/affordance.lock.json";

/// The runtime contract a release's dependency lock (`runtime/affordance.lock.json`)
/// states: its `runtime_break` (absent: 0), Multiplet's break flag for the interface the
/// node's services give a runtime (the deployment JSON, control inbox, CLI, and the files
/// they read; the executor's interface to the apps). Bump it with any change to that
/// interface an earlier release's runtime cannot take. Affordance's `harness_contract` is
/// not part of it: it is between a binary and its own journals, and a fleet keeps both (its
/// pinned release), so a harness contract change alone retires no fleet. None when
/// the lock cannot be read.
pub fn contract(release: &Path) -> Option<i64> {
    #[derive(serde::Deserialize)]
    struct Lock {
        #[serde(default)]
        runtime_break: i64,
    }
    multiplet_kernel::fs::read::<Lock>(&release.join(LOCK)).ok().flatten().map(|lock| lock.runtime_break)
}

fn shown(contract: Option<i64>) -> String {
    contract.map_or_else(|| "unknown".into(), |c| c.to_string())
}

/// The release a start runs: `current` for a fresh fleet (or a fleet pinned before pins
/// named releases), else its pinned release. NotResumable if the pin is gone or speaks
/// another contract than `current`.
pub fn pinned(current: &Path, pin: Option<&str>, continuation: bool) -> Result<PathBuf> {
    let name = match pin {
        Some(name) if continuation && !name.is_empty() && Some(std::ffi::OsStr::new(name)) != current.file_name() => name,
        _ => return Ok(current.to_path_buf()),
    };
    let release = current.parent().unwrap_or(Path::new("/")).join(name);
    // A control error caused by `runtime_incompatible`, as the harness tells NotResumable.
    let not_resumable = |message: String| Error::control(message).with_cause("runtime_incompatible");
    if !release.join(BINARY).is_file() {
        return Err(not_resumable(format!(
            "this fleet runs Multiplet's agent runtime of release {name}, which this node no longer has, so its agent journals cannot be replayed"
        )));
    }
    let (theirs, ours) = (contract(&release), contract(current));
    if theirs != ours {
        return Err(not_resumable(format!(
            "this fleet runs Multiplet's agent runtime of release {name} (contract {}), which this node's release {} (contract {}) cannot run, so its agent journals cannot be replayed",
            shown(theirs), current.file_name().unwrap_or_default().to_string_lossy(), shown(ours)
        )));
    }
    Ok(release)
}

/// Point `config` at the runtime of `release`: its harness binary, and every app view that
/// lies in a release (through the `app` link or not) read from `release`'s tree. Anything
/// else (tokenizers, shared by every release) is left as it is.
pub fn on<'a>(release: &Path, binary: &mut Option<String>, views: impl IntoIterator<Item = &'a mut String>) -> Result<()> {
    let base = multiplet_kernel::fs::resolve(release.parent().unwrap_or(Path::new("/")))?;
    if release.join(BINARY).is_file() {
        *binary = Some(release.join(BINARY).to_string_lossy().into_owned());
    }
    let moved = |view: &str| {
        let resolved = multiplet_kernel::fs::resolve(Path::new(view)).ok()?;
        let mut parts = resolved.strip_prefix(&base).ok()?.components();
        parts.next()?;
        parts.clone().next()?;
        Some(release.join(parts.as_path()).to_string_lossy().into_owned())
    };
    for view in views {
        if let Some(path) = moved(view) { *view = path; }
    }
    Ok(())
}
