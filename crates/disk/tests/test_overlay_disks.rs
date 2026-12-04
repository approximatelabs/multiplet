//! Tests of image guest features declared by agent-boot and repeated reuse of an
//! authorized image.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use common::imagesys::*;
use multiplet_disk::images::{self, Images};

fn features(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn agent_boot() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../node/platform/guest/agent-boot");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn test_the_guest_agent_boot_declares_and_mounts_volumes() {
    let text = agent_boot();
    assert!(images::parse_guest_features(&text).contains("volume-mounts"));
    assert!(text.contains("\"$NFS:$export_path\" \"$target\""));
    assert!(text.contains("mount -t nfs4 -o \"$mode\",vers=4.2"));
}

// ---------------------------------------------------------------- Guest features

#[test]
fn test_agent_boot_declares_the_features_the_host_relies_on() {
    let text = agent_boot();
    assert_eq!(images::parse_guest_features(&text), features(&["overlay-root", "ready-marker", "volume-mounts"]));
    assert!(text.contains("MULTIPLET_READY "));
    assert!(text.contains("overlay_root="));
}

#[test]
fn test_features_are_read_from_the_image_and_cached() {
    let directory = scratch();
    let tree = directory.path().join("tree");
    let boot = tree.join("usr/local/sbin/agent-boot");
    std::fs::create_dir_all(boot.parent().unwrap()).unwrap();
    std::fs::write(&boot, "#!/bin/bash\n# multiplet-guest-features: ready-marker overlay-root\nset -eu\n").unwrap();
    let image = directory.path().join("prepared.ext4");
    ext4_image(&image, &tree, 8);
    let images = Images::default();
    let expected: BTreeSet<String> = ["overlay-root", "ready-marker"].map(str::to_owned).into();
    assert_eq!(images.guest_features(&image), expected);
    // Cached against the file's identity: the same size, mtime and inode are not read again.
    let modified = std::fs::metadata(&image).unwrap().modified().unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&image).unwrap();
    std::os::unix::fs::FileExt::write_at(&file, &[0; 4096], 1024).unwrap(); // the superblock
    file.set_modified(modified).unwrap();
    assert_eq!(images.guest_features(&image), expected);
    // Once it changes it is read again; not an ext4 image any more: no features.
    file.set_modified(modified + std::time::Duration::from_secs(1)).unwrap();
    let error = multiplet_disk::ext4::read_file(&image, images::GUEST_BOOT_PATH, 1024).unwrap_err();
    assert_eq!(error.errno(), Some(libc::EUCLEAN));
    assert_eq!(images.guest_features(&image), BTreeSet::new());
    assert_eq!(images.guest_features(&directory.path().join("missing")), BTreeSet::new());
    assert_eq!(images::parse_guest_features("#!/bin/sh\necho old agent-boot\n"), BTreeSet::new());
}

// ---------------------------------------------------------------- Reuse keeps the lower image

#[test]
fn test_a_repeated_reuse_never_remounts_an_authorized_image() {
    require("ssh-keygen");
    let directory = scratch();
    let (work, store) = (directory.path().join("work"), directory.path().join("store/tag"));
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir(directory.path().join("empty")).unwrap();
    ext4_image(&store.join("root.ext4"), &directory.path().join("empty"), 8);
    // An authorize is one edit of the image (debugfs -w).
    let authorized = Arc::new(Mutex::new(0));
    let sys = FakeSys::default();
    let count = authorized.clone();
    set(&sys.image_tool, Box::new(move |tool: &[&str], image: &Path, input: Option<&str>, _: f64| {
        if tool[0] == "debugfs" { *count.lock().unwrap() += 1; }
        unconfined(tool, image, input)
    }));
    let (images, _sys) = images_over(sys);
    images.reuse_from_store(&work, "worker", &store).unwrap();
    assert_eq!(*authorized.lock().unwrap(), 1);
    images.reuse_from_store(&work, "worker", &store).unwrap();
    assert_eq!(*authorized.lock().unwrap(), 1);
    // A crash between copy and authorize (no prepared.json) still authorizes.
    std::fs::remove_file(work.join("images/worker/prepared.json")).unwrap();
    images.reuse_from_store(&work, "worker", &store).unwrap();
    assert_eq!(*authorized.lock().unwrap(), 2);
}
