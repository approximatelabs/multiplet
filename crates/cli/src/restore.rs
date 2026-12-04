//! Restores for dataset and archive downloads using `multiplet_archive::restore::materialize`
//! on the local filesystem.
use crate::*;
use multiplet_archive::restore as shared;
use std::path::Path;

/// A CLI error as the spec crate's (which the shared crate raises).
fn to_spec(e: Error) -> multiplet_spec::Error {
    multiplet_spec::Error::new(shared::class(&e.class), e.message)
}

/// The real filesystem, but a symlink where a directory should be is refused (config::mkdir).
struct Host;
impl shared::Host for Host {
    fn mkdir(&self, root: &Path) -> multiplet_spec::Result<()> {
        config::mkdir(root, None).map_err(to_spec)
    }
}

/// Materialize `entries` from `reader` into `root`, stripping `strip`, applying `rename`,
/// normalizing file modes when `plain` is set, optionally keeping `.multiplet/` entries when
/// `reserved` is true, and writing with up to `workers` worker threads.
pub fn materialize(
    reader: &archive_pull::Reader,
    root: &Path,
    entries: &[Value],
    strip: &str,
    rename: &std::collections::BTreeMap<String, String>,
    plain: bool,
    reserved: bool,
    workers: usize,
) -> Result<()> {
    let plain_mode = |m: &serde_json::Value| -> multiplet_spec::Result<i64> {
        let mode = m.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| multiplet_spec::Error::new("InvalidType", "invalid file mode"))?;
        Ok(i64::from(archive_pull::plain_mode(mode)))
    };
    let mode: &(dyn Fn(&serde_json::Value) -> multiplet_spec::Result<i64> + Sync) = if plain { &plain_mode } else { shared::Options::default().mode };
    let options = shared::Options {
        strip,
        rename,
        times: true,
        mode,
        keep_reserved: reserved,
        workers,
    };
    shared::materialize(&Host, reader, root, entries, &options)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn set_file_mtime_handles_unreadable_modes_symlinks_and_edge_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o000, 0o200] {
            let file = dir.path().join(format!("mode-{mode:o}"));
            std::fs::write(&file, b"data").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            let ts = shared::FileTimestamp {
                secs: 1_704_164_645,
                nanos: 123_456_000,
            };
            shared::utime(&file, &file, ts, false).unwrap();
            let meta = std::fs::symlink_metadata(&file).unwrap();
            assert_eq!((meta.mtime(), meta.mtime_nsec()), (1_704_164_645, 123_456_000));
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Symlink target's mtime must not be changed (AT_SYMLINK_NOFOLLOW).
        let target = dir.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        let before = std::fs::symlink_metadata(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        shared::utime(
            &link, &link,
            shared::FileTimestamp {
                secs: 1_000_000_000,
                nanos: 500,
            },
            false,
        )
        .unwrap();
        let after = std::fs::symlink_metadata(&target).unwrap();
        assert_eq!((after.mtime(), after.mtime_nsec()), (before.mtime(), before.mtime_nsec()));

        // Edge timestamps must never panic.
        for (raw, expected) in [
            ("1969-12-31T23:59:59.500000Z", Some(shared::FileTimestamp { secs: -1, nanos: 500_000_000 })),
            ("9999-12-31T23:59:59.999999Z", Some(shared::FileTimestamp { secs: 253_402_300_799, nanos: 999_999_000 })),
            ("2016-12-31T23:59:60.500000Z", Some(shared::FileTimestamp { secs: 1_483_228_799, nanos: 999_999_999 })),
            ("not-a-timestamp", None),
        ] {
            let size = 4.into();
            let item = transfer::RemoteEntry { kind: Some("file"), name: None, size: Some(&size), mtime: Some(raw) };
            assert_eq!(item.file_mtime(4), expected, "raw={raw}");
        }
    }
}
