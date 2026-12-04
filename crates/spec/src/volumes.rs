//! Volumes (fleet/v1 `spec.storage.<name>`; internal `spec.volumes`): where a volume may be
//! mounted in a guest.
//!
//! A volume is a directory every VM of the fleet mounts at its `mount` path over the
//! fleet's NFS server. A read-only volume is a dataset version served from the node's
//! cache; a writable one is the fleet's own directory, empty or a copy of a dataset version
//! (spec/DATASETS.md, node/api/SPEC.md "Volumes"). `shared` at `/shared` is the volume the
//! fleet-file defaults give a fleet, and is otherwise like any other.
//!
//! Mount paths are plain absolute paths: segments of letters, digits, `.`, `_` and `-` (not
//! starting with `.` or `-`), at most 8 deep and 255 bytes. Not `/`, not the guest's own
//! directories (SYSTEM, or under them), and no two volumes may overlap (one the other or
//! inside it). The guest's boot arguments carry them, so they are short and need no quoting.
use crate::errors::{spec, Result};
use regex::Regex;
use std::sync::LazyLock;

pub static MAX_VOLUMES: LazyLock<i64> = LazyLock::new(|| crate::limit_registry::default("max_volumes_per_fleet") as i64);
static MOUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new("^(/[A-Za-z0-9_][A-Za-z0-9._-]{0,63}){1,8}$").unwrap());
const MAX_MOUNT: usize = 255;

/// The guest's own directories: a volume mounted at or under one would hide or replace what
/// the image and the platform put there (/fleet is the registry, /home the agent's home,
/// /tmp and /var its scratch).
const SYSTEM: [&str; 23] = [
    "/bin", "/boot", "/dev", "/etc", "/fleet", "/home", "/lib", "/lib32", "/lib64", "/libx32", "/lost+found", "/media",
    "/opt", "/proc", "/root", "/run", "/sbin", "/snap", "/srv", "/sys", "/tmp", "/usr", "/var",
];

fn under(path: &str, top: &str) -> bool {
    path == top || path.strip_prefix(top).is_some_and(|rest| rest.starts_with('/'))
}

/// `value` if it is a mount path a volume may use; a spec error otherwise.
pub fn mount_path(value: Option<&str>, label: &str) -> Result<String> {
    let path = value.filter(|p| p.chars().count() <= MAX_MOUNT && MOUNT.is_match(p)).ok_or_else(|| {
        spec(format!("{label} must be an absolute path of letters, digits, '.', '_' and '-' segments (at most 8 deep), e.g. /data/corpus"))
    })?;
    if let Some(top) = SYSTEM.iter().find(|top| under(path, top)) {
        return Err(spec(format!("{label}: {path} is the guest's own {top}; mount the volume elsewhere, e.g. /data/<name>")));
    }
    Ok(path.to_string())
}

/// A spec error when two of `mounts` (`(label, path)`) are the same or one is inside another.
pub fn overlaps(mounts: &[(String, String)]) -> Result<()> {
    let mut items: Vec<_> = mounts.iter().collect();
    items.sort_by(|a, b| a.1.cmp(&b.1));
    for (index, (label, path)) in items.iter().enumerate() {
        if let Some((other, path2)) = items[index + 1..].iter().find(|(_, p)| under(p, path)) {
            return Err(spec(format!(
                "{label} {path} and {other} {path2} overlap: each volume needs a mount of its own, not inside another's"
            )));
        }
    }
    Ok(())
}
