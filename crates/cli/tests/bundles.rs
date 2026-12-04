use flate2::{write::GzEncoder, Compression};
use multiplet_cli::transfer;
use std::{fs, os::unix::fs::PermissionsExt};
use tar::{Builder, EntryType, Header};

fn build_tar_gz(write_entries: impl FnOnce(&mut Builder<GzEncoder<fs::File>>)) -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("bundle.tar.gz");
    let file = fs::File::create(&bundle).unwrap();
    let enc = GzEncoder::new(file, Compression::fast());
    let mut builder = Builder::new(enc);
    write_entries(&mut builder);
    let enc = builder.into_inner().unwrap();
    enc.finish().unwrap();
    (root, bundle)
}

#[test]
fn extracts_regular_files_modes_and_internal_links() {
    let (root, bundle) = build_tar_gz(|tar| {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_mode(0o755);
        h.set_size(5);
        h.set_mtime(1_700_000_000);
        h.set_cksum();
        tar.append_data(&mut h, "bin/run.sh", &b"hello"[..]).unwrap();

        let mut link = Header::new_gnu();
        link.set_entry_type(EntryType::Symlink);
        link.set_mode(0o777);
        link.set_size(0);
        tar.append_link(&mut link, "bin/latest", "run.sh").unwrap();
    });
    let dest = root.path().join("dest");
    transfer::extract(&bundle, &dest).unwrap();
    assert_eq!(fs::read(dest.join("bin/run.sh")).unwrap(), b"hello");
    assert_eq!(
        fs::metadata(dest.join("bin/run.sh")).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_link(dest.join("bin/latest")).unwrap(),
        std::path::Path::new("run.sh")
    );
}

#[test]
fn test_a_bundle_with_a_link_out_is_refused_and_nothing_is_left() {
    // Relative symlink escaping the destination directory.
    let (root, bundle) = build_tar_gz(|tar| {
        let mut safe = Header::new_gnu();
        safe.set_entry_type(EntryType::Regular);
        safe.set_mode(0o644);
        safe.set_size(4);
        safe.set_cksum();
        tar.append_data(&mut safe, "good.txt", &b"data"[..]).unwrap();

        let mut escape = Header::new_gnu();
        escape.set_entry_type(EntryType::Symlink);
        escape.set_mode(0o777);
        escape.set_size(0);
        tar.append_link(&mut escape, "escape", "../outside.txt").unwrap();
    });
    let dest = root.path().join("dest");
    let err = transfer::extract(&bundle, &dest).unwrap_err();
    assert!(err.message.contains("outside the destination"), "{}", err.message);
    assert!(!dest.exists(), "destination must not be left behind on refused bundle");

    // Absolute symlink target.
    let (root, bundle) = build_tar_gz(|tar| {
        let mut abs = Header::new_gnu();
        abs.set_entry_type(EntryType::Symlink);
        abs.set_mode(0o777);
        abs.set_size(0);
        tar.append_link(&mut abs, "abs", "/etc/passwd").unwrap();
    });
    let dest = root.path().join("dest");
    let err = transfer::extract(&bundle, &dest).unwrap_err();
    assert!(err.message.contains("absolute path"), "{}", err.message);
    assert!(!dest.exists());

    // Hardlink escaping destination.
    let (root, bundle) = build_tar_gz(|tar| {
        let mut hard = Header::new_gnu();
        hard.set_entry_type(EntryType::Link);
        hard.set_mode(0o644);
        hard.set_size(0);
        tar.append_link(&mut hard, "hard", "../../secret").unwrap();
    });
    let dest = root.path().join("dest");
    assert!(transfer::extract(&bundle, &dest).is_err());
    assert!(!dest.exists());
}

#[test]
fn refuses_corrupt_bundle_without_creating_destination() {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("corrupt.tar.gz");
    fs::write(&bundle, b"not a tar or gzip archive").unwrap();
    let dest = root.path().join("dest");
    assert!(transfer::extract(&bundle, &dest).is_err());
    assert!(!dest.exists());
}
