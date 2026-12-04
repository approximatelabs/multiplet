//! Security and reliability guards for disk JSON parsing, atomic writes, OS paths, and unmount cleanup.
mod common;

#[test]
fn deeply_nested_json_fails_without_overwriting_existing_manifest() {
    let doc = format!(r#"{{"unused":{}0{}}}"#, "[".repeat(100_000), "]".repeat(100_000));
    let tmp = tempfile::tempdir().unwrap();
    let image = tmp.path().join("images/base");
    let store = tmp.path().join("store");
    std::fs::create_dir_all(&image).unwrap();
    std::fs::create_dir(&store).unwrap();
    std::fs::write(image.join("prepared.ext4"), b"image").unwrap();
    std::fs::write(image.join("prepared.json"), doc).unwrap();
    std::fs::write(store.join("manifest.json"), "previous").unwrap();

    assert!(multiplet_disk::images::Images::default()
        .publish_to_store(tmp.path(), "base", &store)
        .is_err());
    assert_eq!(std::fs::read_to_string(store.join("root.ext4")).unwrap(), "image");
    assert_eq!(std::fs::read_to_string(store.join("manifest.json")).unwrap(), "previous");
}

#[test]
fn image_operations_preserve_non_utf8_paths_and_parent_symlinks() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    common::imagesys::require("ssh-keygen");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let work = root.join(OsStr::from_bytes(b"work-\xff"));
    let images = multiplet_disk::images::Images::default();
    images.keys(&work).unwrap();
    assert!(work.join("keys/id_ed25519").exists());

    // The target keeps its symlink: `a/link/../root.ext4` is `b/root.ext4`. Its partial was
    // made beside `a` (tempfile's lexical path) and is gone.
    std::fs::create_dir(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("b/sub")).unwrap();
    std::os::unix::fs::symlink(root.join("b/sub"), root.join("a/link")).unwrap();
    std::fs::write(root.join("source"), b"image").unwrap();
    assert!(images.copy_atomic(&root.join("source"), &root.join("a/link/../root.ext4"), 60.0).unwrap());
    assert_eq!(std::fs::read(root.join("b/root.ext4")).unwrap(), b"image");
    assert_eq!(std::fs::read_dir(root.join("a")).unwrap().count(), 1); // the link alone
}

#[test]
fn a_failed_preparation_unmounts_and_reports_its_own_error() {
    use common::imagesys::*;
    let tmp = scratch();
    let root = tmp.path();
    std::fs::write(root.join("golden.ext4"), b"golden").unwrap();
    let config = serde_json::json!({"goldenImage": root.join("golden.ext4"), "guestBoot": root.join("missing")});
    let (images, sys) = images_over(FakeSys::default());
    let err = images.base_copy(root, "x", &config, None).unwrap_err();
    assert_eq!(err.errno(), Some(libc::ENOENT), "{err:?}");
    let mount = root.join("images/x/mount");
    assert_eq!(*sys.calls.lock().unwrap(), vec![format!("mount {}", mount.display()), format!("unmount {}", mount.display())]);
    assert_eq!(std::fs::read(root.join("images/x/prepared.ext4")).unwrap(), b"golden");
}
